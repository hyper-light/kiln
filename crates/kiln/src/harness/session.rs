//! One agent session on a machine: the harness process, its adapter and its state. The process
//! lives as long as the session (not as long as any browser); when it exits, the session stays and
//! can be continued where it left off (the harness's own resume), automatically when a person
//! sends it a message.

use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

use futures::{FutureExt as _, StreamExt as _};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::Instrument as _;

use super::core::{Core, Update};
use super::kinds::{Kind, Protocol};
use super::model::{Body, Command, ExitInfo, Level, State, Status, Task, ToolKind};

fn is_zero_epoch(n: &u64) -> bool {
    *n == 0
}

/// A session held in an OCI container of its own on its workspace's Slates volume (docs/agentic.md W9;
/// `crate::sandbox::container`): the image it runs in, its runner's (`[agent] container_image`). Apart from
/// [`Isolation`], which is a microVM's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InContainer {
    pub image: String,
}

/// An isolated session's boundary (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d steps 17 and 32), as kiln's T4 isolation
/// named it: its kind, the image it boots once one is chosen, and its microVM's size where its start
/// gave one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Isolation {
    /// `microvm`: a microVM of its own.
    pub kind: String,
    /// The image it boots, once chosen (step 31's choice per harness and project).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image: Option<String>,
    /// The person whose volume its harness's configuration is on (`owner`, `user:<id>`; kiln plan
    /// step 18, `harness::isolated::home`): whom it acts for, set by kiln from who started it (its
    /// parent's, for an isolated agent's agents), never from what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub person: Option<String>,
    /// Its microVM's vCPUs, as CPUs (Shards' `--cpus`): what its placement asks and its claim holds
    /// (step 32), never what its harness would need as a process. None: its start gave none, so its
    /// placement asks none and it's charged what it's measured using.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<f64>", optional))]
    pub cpus: Option<kiln_ci::sched::state::Cpus>,
    /// Its microVM's memory, bytes (Shards' `--memory`), asked and held as its vCPUs are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub memory: Option<u64>,
    /// The bytes its agent's volumes may hold (P6.2, `crate::agentdefs::volumes::bytes`): what its placement asks of
    /// its machine's disk and its claim holds, set by kiln from the definition it starts from. None: it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disk: Option<u64>,
}

impl Isolation {
    /// The kind every isolated session has today.
    pub const MICROVM: &'static str = "microvm";

    /// A microVM of its own, its image not yet chosen and its size not given.
    pub fn microvm() -> Self {
        Self { kind: Self::MICROVM.to_owned(), image: None, person: None, cpus: None, memory: None, disk: None }
    }
}

/// Where a session's harness runs (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17;
/// docs/isolation.md): a process of its machine's, or its image's member in a microVM of its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentRuns"))]
#[serde(tag = "in", rename_all = "snake_case")]
pub enum Runs {
    /// A process of its machine's, by its pid there.
    Host { pid: u32 },
    /// Its image's member in a microVM of its own.
    Microvm {
        /// The microVM, by the name the machine's microVMs give it (Hex's), where they give one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        vm: Option<String>,
        /// Its image, pinned by its digest (`NAME@sha256:…`).
        image: String,
        /// The process of its machine's that its run's handle says it is (`Duplex::host_pid`): none,
        /// a microVM's member being no process of the machine's. Said even so, so a check reads it
        /// rather than an absence.
        host_pid: Option<u32>,
        /// The agent-control link its run is driven over into the microVM, as each end says it
        /// negotiated (Shards' `control::LinkReport`, step 11), once it's made: none before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        control: Option<Link>,
        /// What it reaches past the microVM, of what its image grants (step 17 part 6): its session's
        /// own provider's or sign-in's destinations, or its image's whole and why. None from a runner
        /// before it.
        // Boxed: unboxed, this variant is 232 bytes beside `Host`'s pid, past clippy's
        // `large_enum_variant` bound.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        reach: Option<Box<crate::sandbox::narrow::Reach>>,
        /// What its launch gave its run as it started ([`Granted`]): the base its live overrides change. None from
        /// a runner before it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        granted: Option<Box<Granted>>,
    },
}

/// What a microVM session's launch gave its harness as it started (kiln plan 01a1dd2e…, P5.2's page: its base
/// beside its live overrides, `sessions.grants`), as the runner launched it: its working folder, the machine's folders
/// it sees, each where it sees it and whether it may write it, and its credentials by reference, each with the hosts
/// it is filled in toward at the microVM's egress (Shards' D242; never a value or a placeholder).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentGranted"))]
pub struct Granted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folder: Option<String>,
    #[serde(default)]
    pub volumes: Vec<GrantedVolume>,
    #[serde(default)]
    pub secrets: Vec<GrantedSecret>,
}

/// A folder of the machine's a microVM session's harness sees ([`Granted`]): its path on the machine, where the
/// harness sees it, and whether it may write it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentGrantedVolume"))]
pub struct GrantedVolume {
    pub host: String,
    pub at: String,
    pub writable: bool,
}

/// A credential a microVM session's harness was granted by reference ([`Granted`]): its reference and the hosts it is
/// filled in toward.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentGrantedSecret"))]
pub struct GrantedSecret {
    pub name: String,
    pub toward: Vec<String>,
}

impl Granted {
    /// What a run's launch gave it, as its held run keeps it (`sandbox::held::Declared`).
    pub fn of(d: &crate::sandbox::held::Declared) -> Self {
        Granted {
            folder: d.folder.clone(),
            volumes: d.shares.iter().map(|s| GrantedVolume { host: s.host.clone(), at: s.at.clone(), writable: s.writable }).collect(),
            secrets: d.credentials.iter().map(|(name, toward)| GrantedSecret { name: name.clone(), toward: toward.clone() }).collect(),
        }
    }
}

/// The agent-control link a session's harness is driven over into its microVM, as each end says its
/// TLS 1.3 handshake negotiated (`kiln_seams::sandbox::Link`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentLink"))]
pub struct Link {
    /// The controller's, on the machine.
    pub controller: kiln_ci::facts::Negotiated,
    /// The endpoint's own report, from inside the microVM.
    pub endpoint: kiln_ci::facts::Negotiated,
    /// The lanes its controller was granted on it, by Shards' names (`control`, `stdout:0`,
    /// `stderr:0`, `stdin:0`, `exec`, `log:run`, `socket`, `mcp:0`). Always said.
    #[serde(default)]
    pub lanes: Vec<String>,
}

impl From<kiln_seams::sandbox::Link> for Link {
    fn from(l: kiln_seams::sandbox::Link) -> Self {
        Self { controller: l.controller, endpoint: l.endpoint, lanes: l.lanes }
    }
}

/// A start of a session's harness in kiln's record of what it started for the session (kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 17): when, where it ran and how it ended, kept as long as
/// the session is, so a harness that ran and ended between two looks at the machine's processes is
/// still seen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentStart"))]
pub struct Start {
    /// Unix ms kiln started it, or took it over from its image before (an in-place upgrade).
    pub at: i64,
    /// Where it ran, as `runs` said as it started (the link it comes to be driven over is `runs`').
    pub runs: Runs,
    /// How it ended: none while it runs, and none once it's handed on to kiln's next image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ended: Option<Ended>,
    /// What its microVM measured (P7.1): how long it took to start and how it started, and, once it ended, what it
    /// lived on. None for a run of the machine's, or one its boundary measures nothing of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub measured: Option<Measured>,
}

/// The variant of its definition's experiment a session runs as (kiln plan 01a1dd2ea7a777a28970a43fc5f766d0 P7.1):
/// drawn by its variants' weights as it started.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentExperiment"))]
pub struct Assigned {
    pub experiment: String,
    pub arm: String,
}

/// What a start of a session's harness in a microVM measured (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d P7.1, a
/// deployment experiment's measures), each from Hex where Hex says it: its start, from its launch asked to its member
/// running, and how its microVM started (Hex's `Usage::started_from`: `booted`, `saved`, `restored`, `replaced`,
/// `warm`; `swapped` where its member was swapped into the microVM its session ran in, P6c.5); once it ended, its
/// VM's CPU time over its run and its footprint, steady (its last) and peak (the most).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentMeasured"))]
pub struct Measured {
    /// Its start, from its launch asked to its member running, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub start_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub started_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cpu_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub window_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub footprint_steady_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub footprint_peak_bytes: Option<u64>,
    /// The build of its image its start ran, in microseconds: none where its machine held its image already, built by
    /// an earlier start or ahead of it as its Agentfile was saved (kiln plan 01a1dd2e… P4.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub built_us: Option<u64>,
}

/// How a start of a session's harness ended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentEnded"))]
pub struct Ended {
    /// Unix ms its end was seen.
    pub at: i64,
    /// Its exit code: none where a signal or kiln's stop ended it, or its code wasn't seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub code: Option<i32>,
}

/// What an isolated session's run keeps beside its person's volume (kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 17, goal 65's finding): whose volume, the Agentfile and
/// image its conversation runs in, and where its harness keeps its conversations as its launch laid
/// them out (`kept_in`, part 7), once its harness has said the conversation's id; none for a run of
/// the machine's, or one that acts for no person.
fn ran_in_of(spec: &Spec, runs: Option<&Runs>, conversation: Option<&str>, kept_in: Option<&str>) -> Option<(String, crate::harness::isolated::home::RanIn)> {
    let Some(Runs::Microvm { image, .. }) = runs else {
        return None;
    };
    let conversation = conversation.filter(|c| !c.is_empty())?;
    let isolation = spec.isolation.as_ref()?;
    let person = isolation.person.clone()?;
    let kept = isolation.image.as_deref().map(str::trim).filter(|n| n.starts_with(crate::sandbox::isolated::KEPT));
    let (agentfile, digest) = match kept {
        Some(name) => (name.to_owned(), crate::util::sha256_hex(spec.agentfile.as_deref()?.as_bytes())),
        None => {
            let b = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == spec.kind)?;
            (b.name.to_owned(), crate::util::sha256_hex(b.text.as_bytes()))
        }
    };
    Some((person, crate::harness::isolated::home::RanIn { conversation: conversation.to_owned(), agentfile, digest, image: image.clone(), kept_in: kept_in.map(str::to_owned) }))
}

/// Keeps, beside its person's volume, which image `s`'s conversation runs in and where its harness keeps
/// it (`kept_in`, its run's: `sandbox::held::Held::kept_in`; [`ran_in_of`]), off the runtime's threads,
/// done before its run's start or end goes on, so a run that follows finds it: a pick-up goes on there,
/// and a history finds it there (`aisessions`, a history's `isolation`).
async fn keep_ran_in(s: &Session, files: &Files, kept_in: Option<&str>) {
    let Some(homes) = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.homes().map(std::path::Path::to_path_buf)) else {
        return;
    };
    let (runs, conversation) = {
        let core = s.core.lock();
        (core.state.runs.clone(), core.state.harness_session.clone())
    };
    let spec = s.spec.lock().clone();
    let Some((person, ran)) = ran_in_of(&spec, runs.as_ref(), conversation.as_deref(), kept_in) else {
        return;
    };
    let dir = match crate::harness::isolated::home::ran_in_dir(&homes, &person, &spec.kind) {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!(session = %s.id, error = %e, "where its conversation ran isn't kept beside its person's volume");
            return;
        }
    };
    let failed = match crate::rt::blocking(move || crate::harness::isolated::home::keep_ran_in(&dir, &ran)).await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(e) => Some(format!("{e:#}")),
    };
    if let Some(e) = failed {
        tracing::warn!(session = %s.id, error = %e, "where its conversation ran isn't kept beside its person's volume");
    }
}

/// What a microVM's session says where its run keeps its image's destinations whole because kiln
/// couldn't tell what it uses (`narrow::Whole::is_fallback`): none for a narrowed run, or one whose
/// image's destinations are all its own.
fn whole_notice(runs: &Runs) -> Option<String> {
    let Runs::Microvm { reach: Some(reach), .. } = runs else {
        return None;
    };
    match reach.as_ref() {
        crate::sandbox::narrow::Reach::Whole { why } if why.is_fallback() => {
            Some(format!("Its network isn't narrowed to its own provider or sign-in, as {why}: it keeps every destination its image names."))
        }
        _ => None,
    }
}

/// What to start.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Spec {
    /// The caller-scoped key for its source-side delivery record. Only the authorizing server sets it.
    #[serde(skip)]
    pub start_key: Option<String>,
    /// Digest of the locally authorized batch that created this session, retained across takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_request: Option<String>,
    /// Harness id ("claude", "codex", ...).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Continue this harness session (its own id) instead of starting a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// The first message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The terminal session (shell) this agent belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// Environment captured from that shell (`kiln spawn`), applied over the machine's own, kiln's
    /// own variables (`KILN_*`) left out of both (`super::kinds`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    /// Offer the harness's skip-all-permissions mode (it is never the default, only a choice).
    /// On unless a session says otherwise, so a person can always choose it.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub allow_bypass: bool,
    /// How much its launcher let it do unasked as kiln started it: its `mode` then, on kiln's one scale of modes
    /// (`lineage::Level`), so it means the same in whichever harness it goes on in. Kiln's alone to set
    /// (`Registry::open_as`, never what a start asks), set once and carried as it's restarted, moved, taken up or
    /// switched to another harness: what its permissions are judged by beside its mode now, which its harness reports
    /// and which neither it nor its harness can raise past this (the person's rule, 2026-11-18: an agent never raises its
    /// own permission; docs/agentic.md W6). None: not set yet ([`Spec::launched_level`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched: Option<super::lineage::Level>,
    /// Run this executable instead of the harness's usual one (a custom install, tests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// The effort / reasoning level to start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The speed to start at (`State::speed`: "" standard); None: the harness's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// The most subagents it runs at once (as `State::max_subagents`): Codex takes it as its own
    /// limit when it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_subagents: Option<u32>,
    /// With `resume`: continue only up to this point of that session (a message or turn id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<String>,
    /// With `resume`: a new session that branches off it, leaving it as it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fork: bool,
    /// With `resume`: it takes over that session, found running as this process (which is being
    /// ended): the harness starts only once the process is gone, never beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_pid: Option<u32>,
    /// With `takeover_pid`: that session runs outside kiln, so kiln ends its process itself (asks
    /// it to quit, then kills it) rather than only waiting for it to end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub takeover_stop: bool,
    /// Reach (`crate::reach`): the agent's tools for running commands on other runners. None:
    /// it has them; `"off"`: it does not; anything else: where its commands go unless it says
    /// otherwise (a runner's name, or `linux/amd64`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach: Option<String>,
    /// The agent that started it (`harness::lineage`): kiln sets it from who asked, never from
    /// what was asked (`POST /api/harness/sessions` drops it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The plan run it does a step of (`plans::agents`): set by kiln, never from what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_run: Option<String>,
    /// Its definition's experiment's variant it was drawn as it started (P7.1, `agentdefs::experiments::assign`):
    /// kept for its life. Set by kiln, never from what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<Assigned>,
    /// What it helps with when it's a card's helper (`harness::about`: `about`, answering what a
    /// person tapped in its parent's conversation): no row of Mission Control, its parent not told
    /// of it, ended once no card reads it. Set by kiln, never from what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    /// It's its parent's subagent (`harness::lineage::start_subagent`): kiln started it for one of
    /// its parent's goals or plan steps, on its parent's machine with its parent's settings, and it
    /// shows in its parent's chat rather than as an agent of its own. Set by kiln, never from what
    /// was asked (`POST /api/harness/sessions` drops it). Its machine copies its parent's
    /// environment and program into it as it opens ([`super::host::Host::open`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent: bool,
    /// Where it works (`crate::workspace`): a Slates volume laid over its folder, made on its machine before it
    /// starts and kept with it (its own, or another agent's it works in), or its folder itself (`kind: folder`); none:
    /// its folder, as it was before volumes were the default (docs/agentic.md W2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<crate::workspace::Workspace>,
    /// How it's held when not as a process on its machine: in a microVM of its own (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
    /// steps 17 and 32). Set from what was asked, or from its parent's: an isolated agent's agents
    /// are isolated too. A machine that can't hold it so refuses it, never running it as a process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    /// How it's held in a container of its own, where its runner's engine is `container` (docs/agentic.md W9): set as
    /// it's placed, from its runner's container facts. A machine whose agents can't run in containers refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<InContainer>,
    /// The text of the Agentfile `isolation`'s image names where it's one of a person's own
    /// (`agentfile:<id>`), as kiln's server read it from their Agentfiles as it started, at its
    /// latest version (`harness::lineage::kept_agentfile`), for its machine to build its microVM
    /// from. Set by kiln, never from what was asked (`POST /api/harness/sessions` drops it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agentfile: Option<String>,
    /// The secrets a build of that Agentfile is given (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
    /// decision 6, P4.7; a person's secrets reach their sessions too since 2026-11-18, by their
    /// environments alone: [`Spec::agentenv`]): each its `LABEL kiln.secret.<ID>=user:<NAME>` names, read
    /// by kiln's server from its person's own as it started (`secrets::mine::for_build`). Set by kiln, never from what
    /// was asked; its machine takes them out of the session as it starts it, for its build alone, so
    /// no copy of the session (a move, a hand-over, a resume) carries them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_secrets: Vec<crate::secrets::mine::BuildSecret>,
    /// Its environment (docs/agents.md, "Environments"), as kiln's server resolved it as it started:
    /// its secrets' values opened. Set by kiln, never from what was asked; its machine takes it out of
    /// the session as it starts it and keeps it in memory alone, so no record or copy of the session
    /// carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agentenv: Option<super::agentenv::Resolved>,
    /// What a person branched it from (`Command::Branch`): a session's id, or `<session>/<task>`
    /// for one of that session's harness's own subagents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant_of: Option<String>,
    /// Its claim on this machine, when a runner's owner placed it here (AUDIT M4,
    /// `crate::reach::place::Claim`): this runner holds its room from its start to its end, in
    /// the same ledger as CI legs and commands. Set by kiln, never from what was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<crate::reach::place::Claim>,
    /// Whom it acts for, the person whose words its opening prompt (`prompt`) is
    /// (`lineage::person_of`'s form: `owner`, `user:<id>`; kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 35): its input admits that prompt as theirs, held to
    /// no depth (`mail::person`). Set by kiln, never from what was asked; none from a server before
    /// it, or for a start that acts for no person, and the prompt is then held to the depth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opener: Option<String>,
    /// The folders its harness is given past its own as it starts, as it sees them: those a person gave the running
    /// session (`State::overrides`' volumes, `harness::overrides::dirs`), put here by its session at each start of its
    /// harness. Never what was asked, and never kept: its state is their record.
    #[serde(skip)]
    pub dirs: Vec<super::overrides::Dir>,
    /// The most egress its microVM may be granted while it runs, each `host:port` (kiln plan 01a1dd2e…, P6b.4; Shards'
    /// `ImageSpec::egress_ceiling`): its person's or org's policy (`[agents] egress_ceiling`), as kiln's server set it
    /// as it opened, declared at each launch of its microVM. Set by kiln, never from what was asked
    /// (`Registry::open_as` sets it over what came).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_ceiling: Vec<String>,
    /// The components a person swapped into the running session, laid in its microVM as it launches (kiln plan
    /// 01a1dd2e…, P6c.3; `State::overrides`' components, `harness::overrides::laid`), put here by its session at each
    /// start of its harness. Never what was asked, and never kept: its state is their record.
    #[serde(skip)]
    pub components: Vec<kiln_seams::sandbox::ComponentAt>,
    /// Its agent's volumes (P6.2, `crate::agentdefs::volumes`), plugged into its microVM by their names in its machine's
    /// store as its harness starts, where they outlive it for its agent's next session there. Set by kiln from the
    /// definition it starts from, never from what was asked (`POST /api/harness/sessions` drops them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::agentdefs::volumes::Given>,
}

/// The id of session `session`'s opening prompt (`Spec::prompt`), its own (CP-T3.2): made once,
/// the same if it's ever made again.
pub fn opening_prompt_id(session: &str) -> String {
    crate::util::derive_id(&["first-prompt", session])
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

impl Spec {
    /// How much its launcher lets it do unasked: `launched` where kiln set it, else its `mode`'s level (a start kiln
    /// hasn't set it on yet, or one begun from a spec an older kiln kept), a mode kiln can't place asking.
    pub fn launched_level(&self) -> super::lineage::Level {
        self.launched.unwrap_or_else(|| super::lineage::level(&self.kind, self.mode.as_deref().unwrap_or_default()).unwrap_or(super::lineage::Level::Ask))
    }
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            start_key: None,
            start_request: None,
            claim: None,
            kind: String::new(),
            cwd: None,
            model: None,
            mode: None,
            resume: None,
            prompt: None,
            name: None,
            shell: None,
            env: Vec::new(),
            allow_bypass: true,
            launched: None,
            program: None,
            effort: None,
            speed: None,
            max_subagents: None,
            resume_at: None,
            fork: false,
            takeover_pid: None,
            takeover_stop: false,
            reach: None,
            parent: None,
            plan_run: None,
            experiment: None,
            helper: None,
            subagent: false,
            workspace: None,
            isolation: None,
            container: None,
            agentfile: None,
            build_secrets: Vec::new(),
            agentenv: None,
            variant_of: None,
            opener: None,
            dirs: Vec::new(),
            egress_ceiling: Vec::new(),
            components: Vec::new(),
            volumes: Vec::new(),
        }
    }
}

/// A pending approval, as lists show it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ApprovalBrief {
    pub id: String,
    pub tool: ToolKind,
    pub tool_name: String,
    pub title: String,
    pub at: i64,
    /// The subagent that asks, as its request names it (`Approval::agent`): a list says whose it
    /// is without the agent's whole state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub agent: Option<String>,
}

/// A native subagent as lists show it. Its work still belongs to its harness's task, not a
/// separate kiln session, so this is tracking only and carries no execution settings or output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SubagentBrief {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tool_id: Option<String>,
    pub description: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_task: Option<String>,
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ended: Option<i64>,
    /// What it's doing now, in a line (`Task::last_tool`): where it is, not what it made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_tool: Option<String>,
    /// A person can pause it (as `Task::pausable`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pausable: bool,
    /// A person paused it (as `Task::paused_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub paused_at: Option<i64>,
    /// What a person lets it do (as `Task::perms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub perms: Option<super::model::Perms>,
}

impl SubagentBrief {
    pub(super) fn of(tasks: &[Task]) -> Vec<Self> {
        tasks
            .iter()
            .filter(|t| t.subagent())
            .map(|t| Self {
                id: t.id.clone(),
                tool_id: t.tool_id.clone(),
                description: super::model::clip_middle(&t.description, 200).0,
                status: t.status.clone(),
                parent_task: t.parent_task.clone(),
                started: t.started,
                ended: t.ended,
                last_tool: t.last_tool.as_deref().map(|s| super::model::clip_middle(s, 200).0),
                pausable: t.pausable,
                paused_at: t.paused_at,
                perms: t.perms.clone(),
            })
            .collect()
    }
}

/// How a session stands for its machine's agent limit (`super::limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// At work: on a turn (waiting on a person in the middle of one too), or between turns with
    /// subagents it sent off still at work.
    Yes,
    /// Its harness starting: at work if it was let go to work (it's new, it was sent something, a
    /// person started it again), as its machine keeps it until it's on a turn or isn't.
    Starting,
    /// Finished, ready, paused, ended, or its machine away.
    No,
}

impl Work {
    /// How a session with `status` stands: `paused` at a usage limit, `subagents` any it sent off
    /// still at work.
    pub fn of(status: Status, paused: bool, subagents: bool) -> Self {
        match status {
            Status::Running | Status::Waiting => Self::Yes,
            // Paused at a usage limit: nothing goes to its harness until it goes on.
            Status::Starting if !paused => Self::Starting,
            Status::Idle if !paused && subagents => Self::Yes,
            _ => Self::No,
        }
    }

    /// As its state says it, on its machine.
    pub fn in_state(s: &State) -> Self {
        Self::of(s.status, s.pause.is_some(), s.tasks.iter().any(|t| t.subagent() && t.live()))
    }
}

/// Goals an agent paused for a person, until someone resumes them (`Info::held`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "HeldGoals"))]
pub struct Held {
    /// Why, as the stack says it ("Paused by the agent: …").
    pub why: String,
    /// The plan it waits for you to look at first, when that's why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan: Option<String>,
    /// Unix ms it paused.
    pub since: i64,
}

/// The original non-secret launch restrictions an elected owner needs in addition to conversation state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverySettings {
    #[serde(default)]
    pub egress_ceiling: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<crate::agentdefs::volumes::Given>,
    #[serde(default)]
    pub opener: Option<String>,
}

impl RecoverySettings {
    pub(crate) fn of(s: &Spec) -> Option<Box<Self>> {
        let settings = Self { egress_ceiling: s.egress_ceiling.clone(), volumes: s.volumes.clone(), opener: s.opener.clone() };
        (settings != Self::default()).then(|| Box::new(settings))
    }
}

/// A session as lists show it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentInfo"))]
pub struct Info {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(skip))]
    pub start_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(skip))]
    pub recovery: Option<Box<RecoverySettings>>,
    /// Omitted detail fields in the owner's bounded control projection.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[cfg_attr(test, ts(as = "Option<std::collections::BTreeMap<String, crate::harness::state_view::Descriptor>>", optional))]
    pub deferred: std::collections::BTreeMap<String, super::state_view::Descriptor>,
    pub id: String,
    pub kind: String,
    pub kind_name: String,
    /// "local" or "agent:<machine>" (set by the server).
    #[serde(default)]
    pub target: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub shell: Option<String>,
    pub cwd: String,
    /// The working tree its work is in (`State::tree`): what's asked of git about its work is
    /// asked there ([`Info::work_dir`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tree: Option<String>,
    pub created_at: i64,
    pub status: Status,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness_session: Option<String>,
    #[serde(default)]
    pub approvals: Vec<ApprovalBrief>,
    #[serde(default)]
    pub queued: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub admission: Option<super::admission::Capacity>,
    /// What waits in its queue, each message by its id and a digest of its words (as
    /// `State::queue`): the server's, for the messages kiln keeps there itself
    /// (`super::queued`). Lists don't show it.
    #[serde(skip)]
    pub queue: Vec<super::queued::Queued>,
    /// The bounded index does not cover the whole queue: absence is not proof of removal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queue_partial: bool,
    /// The owner's queue revision, for targeted reads when the bounded index is incomplete.
    #[serde(skip)]
    pub queue_revision: Option<String>,
    #[serde(skip)]
    pub queue_next: Option<usize>,
    /// kiln's own messages its harness was handed lately (a goal stack's words, a parent's news),
    /// each by its id and a digest of the words it had then, as its timeline shows them: the
    /// server's (`super::queued::Kept::look`). Lists don't show it.
    #[serde(skip)]
    pub said: Vec<super::model::Given>,
    #[serde(default)]
    pub tasks_running: usize,
    /// Native harness subagents, including finished work, for the list's child disclosure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentBrief>,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub activity: Option<String>,
    pub last_activity: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub exit: Option<ExitInfo>,
    /// What the person first asked for.
    #[serde(default)]
    pub goal: String,
    /// The goal the harness itself pursues, and how it stands (see `State::objective`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub objective: Option<super::model::Objective>,
    /// The agent's latest words, shortened. A row of the sessions' list read lean (W21-R02,
    /// `GET /api/harness/sessions?lean=1`) says nothing of them when there are some: a page asks for
    /// those of the rows it shows (docs/agents.md, "The snapshot, lean"). So a reader's type may find none.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<String>", optional))]
    pub summary: String,
    /// What it is doing right now, in plain words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub doing: Option<String>,
    /// Its writer's epoch ([`State::epoch`]): a machine that announces a copy from before the
    /// session went on elsewhere lets go of it.
    #[serde(default, skip_serializing_if = "is_zero_epoch")]
    pub epoch: u64,
    #[serde(default)]
    pub todos_done: u32,
    #[serde(default)]
    pub todos_total: u32,
    #[serde(default)]
    pub files_changed: u32,
    #[serde(default)]
    pub lines_added: u32,
    #[serde(default)]
    pub lines_removed: u32,
    /// How full the context window is, 0–100, when the harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_pct: Option<u8>,
    /// Unix ms the current turn started (None when idle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub turn_started: Option<i64>,
    /// The plan limits of the account it runs on (as `State::limits`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<super::model::Limit>,
    /// That account, as `State::account` (never an address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan: Option<String>,
    /// Tasks it left running with no turn under way (as `State::left_behind`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub left_behind: u32,
    /// Where its commands may run besides its machine (as `State::reach`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reach: Option<String>,
    /// It waits for a usage limit to reset (as `State::pause`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pause: Option<super::model::Pause>,
    /// A person paused it: its processes stopped since (as `State::frozen`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub frozen: Option<i64>,
    /// What a person lets it do (as `State::perms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub perms: Option<super::model::Perms>,
    /// Since when it waits for room on its machine to go to work (as `State::room_wait`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_wait: Option<i64>,
    /// How its last turn ended (as `State::last_turn`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_turn: Option<super::model::TurnEnd>,
    /// Kiln doesn't keep it going when it stops part-way (`goals::keep`; set on the server).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_off: bool,
    /// Its goals wait on a person: it paused them for you, until you resume them (`goals::held_stacks`;
    /// set on the server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub held: Option<Held>,
    /// What of its messages couldn't be read (`crate::wire::unread`; set on the server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub refused: Option<crate::wire::unread::Kept>,
    /// At a usage limit it goes on on another machine with room (as `State::move_on_limit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub move_on_limit: bool,
    /// It waits for its limit's reset instead (as `State::wait_at_limit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait_at_limit: bool,
    /// Where it goes on then (as `State::move_plan`).
    #[serde(default, skip_serializing_if = "super::model::MovePlan::is_empty")]
    pub move_plan: super::model::MovePlan,
    /// Where it pauses as its limits fill (as `State::pause_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pause_at: Option<u8>,
    /// The most subagents it runs at once (as `State::max_subagents`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub max_subagents: Option<u32>,
    /// The agent that started it (as `Spec::parent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<String>,
    /// The plan run it does a step of (as `Spec::plan_run`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan_run: Option<String>,
    /// The deployment experiment's variant it runs as (as `Spec::experiment`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub experiment: Option<Assigned>,
    /// What it helps with when it's a card's helper (as `Spec::helper`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub helper: Option<String>,
    /// Its parent's subagent (as `Spec::subagent`): lists show it in its parent's chat and on its
    /// parent's row, not as an agent of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent: bool,
    /// What a person branched it from (as `Spec::variant_of`): once it's done, Keep hands its result
    /// to its parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub variant_of: Option<String>,
    /// It was started without its harness's skip-every-check mode (`Spec::allow_bypass` off), so
    /// an agent it starts can't have it either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_bypass: bool,
    /// How much its launcher let it do unasked as it started (as `Spec::launched`), never what its harness reports
    /// since: what its permissions are judged by beside its mode now (`lineage::granted`). None: a session an older
    /// kiln began, held to its harness's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "\"plan\" | \"ask\" | \"accept_edits\" | \"auto\" | \"bypass\""))]
    pub launched: Option<super::lineage::Level>,
    /// Where it works, when its start decided (as `Spec::workspace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub workspace: Option<crate::workspace::Workspace>,
    /// Its isolation, when it's held in a microVM of its own (as `Spec::isolation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub isolation: Option<Isolation>,
    /// Its container, when it's held in one of its own (as `Spec::container`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub container: Option<InContainer>,
    /// The environment it runs with (docs/agents.md, "Environments"), as its machine holds it: the version
    /// its harness started with. None: its machine's user's. Its runner says it; the server gives it again
    /// to a runner process that announces the session without the one kiln keeps it runs with
    /// (`crate::agentenvs::resolve::opened`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub agentenv: Option<crate::agentenvs::Brief>,
    /// Where its harness runs now (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17): a process of
    /// its machine's, by its pid, or its image's member in a microVM of its own, which no host pid
    /// is. None while none runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub runs: Option<Runs>,
    /// kiln's record of each start of its harness on its machine: when, where it ran, how it ended.
    /// A row of the sessions' list read lean says nothing of them, nor of `runs` (W21-R02: no list
    /// reads either), so a reader's type may find none.
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<Vec<Start>>", optional))]
    pub starts: Vec<Start>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Info {
    /// Where git is asked about its work: the working tree its latest change is in, else its
    /// folder (an agent in a worktree commits and pushes from there, not from the checkout it
    /// started in).
    pub fn work_dir(&self) -> &str {
        self.tree.as_deref().filter(|t| !t.is_empty()).unwrap_or(&self.cwd)
    }

    /// At work now, as Mission control shows it working, or needing you in the middle of a turn:
    /// starting, on a turn (waiting on a person for an approval or an answer included), or between
    /// turns with subagents it sent off still at work. What its machine's agent limit counts
    /// (`super::limit`): a finished, ready, paused or ended session doesn't, nor does one whose
    /// goals wait for a person.
    pub fn at_work(&self) -> bool {
        Work::of(self.status, self.pause.is_some(), self.subagents.iter().any(|t| super::model::live_task(&t.status))) != Work::No
    }

    /// Refresh the live fields from the session's state.
    pub fn apply(&mut self, s: &State) {
        self.admission.clone_from(&s.admission);
        self.deferred = s.view.as_ref().map(|v| v.deferred.clone()).unwrap_or_default();
        if !s.name.is_empty() {
            self.name.clone_from(&s.name);
        }
        self.status = s.status;
        self.title.clone_from(&s.title);
        self.model.clone_from(&s.model);
        self.mode.clone_from(&s.mode);
        // Kiln's own record of its grant, which a mode set by command moves (a runner from before it says none).
        if s.launched.is_some() {
            self.launched = s.launched;
        }
        if !s.cwd.is_empty() {
            self.cwd.clone_from(&s.cwd);
        }
        self.tree.clone_from(&s.tree);
        self.harness_session.clone_from(&s.harness_session);
        self.epoch = s.epoch;
        self.approvals = s
            .approvals
            .iter()
            .map(|a| ApprovalBrief { id: a.id.clone(), tool: a.tool, tool_name: a.tool_name.clone(), title: a.title.clone(), at: a.at, agent: a.agent.clone() })
            .collect();
        self.queued = s.view.as_ref().map_or(s.queue.len(), |v| v.counts.queue);
        let deferred = s.view.as_ref().filter(|v| v.deferred.contains_key("queue"));
        let made = if deferred.is_none() { super::state_view::queue_index(&s.queue, 0, super::state_view::FRAME).ok() } else { None };
        let index = match deferred {
            Some(view) => view.queue_index.as_ref(),
            None => made.as_ref(),
        };
        self.queue = Vec::new();
        self.queue_partial = true;
        self.queue_next = None;
        if let Some(index) = index {
            self.queue_partial = !(index.complete && index.entries.len() == self.queued && index.next.is_none());
            self.queue_next = index.next;
            if self.queue.try_reserve(index.entries.len()).is_err() {
                self.queue_partial = true;
                self.queue_next = Some(0);
            } else {
                for entry in &index.entries {
                    match u64::from_str_radix(&entry.digest, 16) {
                        Ok(digest) => {
                            let mut id = String::new();
                            if id.try_reserve(entry.id.len()).is_err() {
                                self.queue_partial = true;
                                self.queue_next = Some(0);
                                break;
                            }
                            id.push_str(&entry.id);
                            self.queue.push(super::queued::Queued { id, digest, len: entry.len });
                        }
                        Err(_) => self.queue_partial = true,
                    }
                }
            }
        }
        self.queue_revision = s.view.as_ref().and_then(|v| v.revisions.get("queue")).cloned();
        if self.queue_partial && self.queue_revision.is_none() && s.view.is_none() {
            self.queue_revision = super::state_view::field_revision(s, "queue").ok();
        }
        // Attention plan 01a199e1b177752e84dad5dc990e6a15: pending/paused tasks
        // still hold work; Finished must never hide them.
        self.tasks_running = s.tasks.iter().filter(|t| t.live()).count();
        self.subagents = SubagentBrief::of(&s.tasks);
        self.cost_usd = s.usage.cost_usd;
        self.activity.clone_from(&s.activity);
        self.exit.clone_from(&s.exit);
        self.goal = super::model::clip_middle(&s.goal, 200).0;
        self.objective.clone_from(&s.objective);
        self.summary = super::model::clip_middle(&s.summary, 300).0;
        self.doing.clone_from(&s.doing);
        let total = u32::try_from(s.todos.len()).unwrap_or(u32::MAX);
        self.todos_total = total;
        self.todos_done = u32::try_from(s.todos.iter().filter(|t| t.status == "completed").count()).unwrap_or(total);
        if let Some(view) = &s.view {
            self.queued = view.counts.queue;
            self.tasks_running = view.counts.tasks_running;
            self.todos_total = u32::try_from(view.counts.todos).unwrap_or(u32::MAX);
            self.todos_done = u32::try_from(view.counts.todos_done).unwrap_or(u32::MAX);
        }
        self.files_changed = s.files_changed;
        self.lines_added = s.lines_added;
        self.lines_removed = s.lines_removed;
        self.context_pct = match (s.usage.context_tokens, s.usage.context_window) {
            (Some(t), Some(w)) if w > 0 => u8::try_from((t.saturating_mul(100) / w).min(100)).ok(),
            _ => None,
        };
        self.turn_started = s.turn_started;
        // What its harness was handed, added to what was known (a runner started again knows less).
        for g in &s.given {
            super::queued::note_given(&mut self.said, &g.id, g.digest.clone());
        }
        self.limits.clone_from(&s.limits);
        self.account.clone_from(&s.account);
        self.plan.clone_from(&s.plan);
        self.left_behind = s.count_left_behind();
        self.reach.clone_from(&s.reach);
        self.pause.clone_from(&s.pause);
        self.frozen = s.frozen;
        self.perms.clone_from(&s.perms);
        self.room_wait = s.room_wait;
        self.last_turn.clone_from(&s.last_turn);
        self.move_on_limit = s.move_on_limit;
        self.wait_at_limit = s.wait_at_limit;
        self.move_plan.clone_from(&s.move_plan);
        self.pause_at = s.pause_at;
        self.max_subagents = s.max_subagents;
        self.runs.clone_from(&s.runs);
        self.starts.clone_from(&s.starts);
    }

    /// The parts lists care about changed (activity timestamps aside, the words of what's queued: a
    /// message edited while it waits changes nothing they show, and what kiln's own were handed). Field by
    /// field where each is, neither side copied: both were copied whole for each state a session's owner
    /// took (goal 4, plan 01a1a59c2a9c step 5: about 1,700 a second in the lab's many-sessions profile).
    /// Every field is named, so one added to `Info` is said here too, or this doesn't build.
    pub fn differs(&self, o: &Self) -> bool {
        let Self { start_request, recovery, admission, deferred, id, kind, kind_name, target, name, shell, cwd, tree, created_at, status, title, model, mode, harness_session, approvals, queued, queue: _, queue_partial, queue_revision, queue_next: _, said: _, tasks_running, subagents, cost_usd, activity, last_activity: _, exit, goal, objective, summary, doing, epoch, todos_done, todos_total, files_changed, lines_added, lines_removed, context_pct, turn_started, limits, account, plan, left_behind, reach, pause, frozen, perms, room_wait, last_turn, keep_off, held, refused, move_on_limit, wait_at_limit, move_plan, pause_at, max_subagents, parent, plan_run, experiment, helper, subagent, variant_of, no_bypass, launched, workspace, isolation, container, agentenv, runs, starts } = self;
        !(*start_request == o.start_request && *recovery == o.recovery
            && *deferred == o.deferred
            && *admission == o.admission
            && *queue_partial == o.queue_partial
            && (!*queue_partial || *queue_revision == o.queue_revision)
            && *id == o.id
            && *kind == o.kind
            && *kind_name == o.kind_name
            && *target == o.target
            && *name == o.name
            && *shell == o.shell
            && *cwd == o.cwd
            && *tree == o.tree
            && *created_at == o.created_at
            && *status == o.status
            && *title == o.title
            && *model == o.model
            && *mode == o.mode
            && *harness_session == o.harness_session
            && *approvals == o.approvals
            && *queued == o.queued
            && *tasks_running == o.tasks_running
            && *subagents == o.subagents
            && *cost_usd == o.cost_usd
            && *activity == o.activity
            && *exit == o.exit
            && *goal == o.goal
            && *objective == o.objective
            && *summary == o.summary
            && *doing == o.doing
            && *epoch == o.epoch
            && *todos_done == o.todos_done
            && *todos_total == o.todos_total
            && *files_changed == o.files_changed
            && *lines_added == o.lines_added
            && *lines_removed == o.lines_removed
            && *context_pct == o.context_pct
            && *turn_started == o.turn_started
            && *limits == o.limits
            && *account == o.account
            && *plan == o.plan
            && *left_behind == o.left_behind
            && *reach == o.reach
            && *pause == o.pause
            && *frozen == o.frozen
            && *perms == o.perms
            && *room_wait == o.room_wait
            && *last_turn == o.last_turn
            && *keep_off == o.keep_off
            && *held == o.held
            && *refused == o.refused
            && *move_on_limit == o.move_on_limit
            && *wait_at_limit == o.wait_at_limit
            && *move_plan == o.move_plan
            && *pause_at == o.pause_at
            && *max_subagents == o.max_subagents
            && *parent == o.parent
            && *plan_run == o.plan_run
            && *experiment == o.experiment
            && *helper == o.helper
            && *subagent == o.subagent
            && *variant_of == o.variant_of
            && *no_bypass == o.no_bypass
            && *launched == o.launched
            && *workspace == o.workspace
            && *isolation == o.isolation
            && *container == o.container
            && *agentenv == o.agentenv
            && *runs == o.runs
            && *starts == o.starts)
    }
}

/// Where a session's updates go (the server's registry, or the uplink to it): straight to where they go ([`To`]), or,
/// a runner's, kept in its conversation store on the way, in the session's own turn (`crate::convo::store::tee_held`).
/// Either way a sender waits for room: nothing is dropped.
#[derive(Clone, Debug)]
pub enum Sink {
    To(To),
    Kept(Arc<crate::convo::store::Tee>),
}

/// Where a session's updates go past any store: a queue (`crate::memory::queue`) bounded in bytes (the server's own
/// sessions', goal 11, plan 01a1a87b2e56 step 3) or in places (a runner's, on their way to its loop, whose uplink bounds
/// them in bytes; goal 5, plan 01a1a59c2aae), or a channel's sending end (tests').
#[derive(Clone, Debug)]
pub enum To {
    Bounded(crate::memory::queue::Sender<Local>),
    Channel(async_channel::Sender<(String, Update)>),
    /// A runner's: each update with when it was handed on ([`Taken`]; goal 10, plan 01a1a87b2dae step 5).
    Stamped(crate::memory::queue::Sender<Taken>),
}

/// An update of session `session` on a runner's way to the server, with when its session handed it on: when
/// the runner took it in, which its frame says how long before it was made (`crate::wire::stamp`; goal 10, plan
/// 01a1a87b2dae step 5). What waits between (the store's room, the runner's loop) is the runner's.
#[derive(Debug)]
pub struct Taken {
    pub session: String,
    pub update: Update,
    pub at: std::time::Instant,
}

/// What a session of the server's own machine hands the server's registry ([`To::Bounded`]): its updates, then, the last
/// thing its task hands on, that the task is gone ([`Sink::gone`]).
#[derive(Debug)]
pub enum Local {
    Said(String, Update),
    Gone(String),
}

impl crate::memory::queue::Weigh for Local {
    fn weight(&self) -> usize {
        match self {
            Local::Said(session, update) => crate::memory::queue::Weigh::weight(session).saturating_add(crate::memory::queue::Weigh::weight(update)),
            Local::Gone(session) => crate::memory::queue::Weigh::weight(session),
        }
    }
}

/// Hands an update of a session of the server's own machine to its registry ([`Local::Said`]): what an error gives back is
/// what went (a task's end is said by [`Sink::gone`] alone).
async fn said(q: &crate::memory::queue::Sender<Local>, (session, update): (String, Update)) -> Result<(), async_channel::SendError<(String, Update)>> {
    q.send(Local::Said(session, update)).await.map_err(|e| {
        async_channel::SendError(match e.0 {
            Local::Said(session, update) => (session, update),
            Local::Gone(session) => (session, Update::Closed),
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendForOutcome {
    Sent,
    Founded,
    Fenced,
}

impl Sink {
    /// Hands an update on, waiting while there's no room for it: an error, with it, once no one takes
    /// updates any more. A runner's sink notes when ([`To::Stamped`]), and keeps it in its store first ([`Sink::Kept`]).
    /// A provider's updates retain its epoch and order through local persistence. While one
    /// provider waits for its founder commit or disk, the runner can still process Raft frames.
    async fn send_for(&self, s: &Session, update: Update) -> Result<(), async_channel::SendError<(String, Update)>> {
        self.send_for_outcome(s, update).await.map(|_| ())
    }

    /// Like [`send_for`], returning whether the update founded a new Raft group (`Founded`),
    /// was fenced (`Fenced`), or flowed normally (`Sent`).
    async fn send_for_outcome(&self, s: &Session, update: Update) -> Result<SendForOutcome, async_channel::SendError<(String, Update)>> {
        let Some(host) = s.host.as_ref().and_then(std::sync::Weak::upgrade) else {
            self.send((s.id.clone(), update)).await?;
            return Ok(SendForOutcome::Sent);
        };
        let Some(inbox) = host.inbox() else {
            self.send((s.id.clone(), update)).await?;
            return Ok(SendForOutcome::Sent);
        };
        if matches!(update, Update::Archived) {
            // Reversible archive emits no terminal store row; deliver directly without Raft fencing.
            self.send_direct(s, update).await?;
            return Ok(SendForOutcome::Sent);
        }
        let epoch = s.epoch();
        let mut tries = 0i64;
        let mut outcome = SendForOutcome::Sent;
        loop {
            if s.fencing.load(std::sync::atomic::Ordering::Acquire) { return Ok(SendForOutcome::Fenced); }
            let manager = match inbox.session_authority() {
                Ok(None) => {
                    self.send((s.id.clone(), update)).await?;
                    return Ok(SendForOutcome::Sent);
                }
                Ok(Some(manager)) => manager,
                Err(_) => return Err(async_channel::SendError((s.id.clone(), update))),
            };
            let Some(store) = manager.store() else { return Err(async_channel::SendError((s.id.clone(), update))); };
            match crate::agent::journal_session_update(&manager, &store, s, epoch, &update).await {
                Ok(crate::agent::SessionJournal::Fenced) => {
                    if matches!(update, Update::Closed) {
                        // Bugbash #15 (M3) & RT-Fix-2 (#4): transient Raft custody loss during
                        // explicit close must never swallow `Update::Closed`; persist local close
                        // tombstone, submit durable close intent to conversation Raft (forwarding
                        // to voters / leader), and let the update propagate.
                        let at = crate::util::now_ms();
                        store.put(vec![crate::convo::rows::Row::Closed { session: s.id.clone(), at }]);
                        if let Err(e) = manager.propose_close(&s.id, at) {
                            tracing::warn!(session = %s.id, error = %format!("{e:#}"), "forwarding fenced session close to conversation Raft failed");
                        }
                        break;
                    }
                    return Ok(SendForOutcome::Fenced);
                }
                Ok(crate::agent::SessionJournal::Founded) => {
                    host.replay_founded(&s.id, epoch).await;
                    outcome = SendForOutcome::Founded;
                    break;
                }
                Ok(crate::agent::SessionJournal::Current) => break,
                Err(e) => {
                    tries = tries.saturating_add(1);
                    tracing::warn!(session=%s.id, %epoch, error=%format!("{e:#}"), "retrying the provider's session journal");
                    crate::rt::sleep_until(std::time::Instant::now() + crate::events::backoff(tries)).await;
                }
            }
        }
        self.send_direct(s, update).await?;
        Ok(outcome)
    }

    /// Forwards an update straight to the transport sink without re-journaling it through
    /// conversation Raft (used for initial snapshot `Meta`/`State`/`Changes`/`Reset { from: None }`
    /// already coalesced into the single founding `Row::Session` commit).
    async fn send_direct(&self, s: &Session, update: Update) -> Result<(), async_channel::SendError<(String, Update)>> {
        let next = match self { Sink::To(next) => next, Sink::Kept(tee) => tee.next() };
        let taken = Taken { session: s.id.clone(), update, at: std::time::Instant::now() };
        next.send_taken(taken).await.map_err(|e| async_channel::SendError((e.0.session, e.0.update)))
    }

    pub async fn send(&self, update: (String, Update)) -> Result<(), async_channel::SendError<(String, Update)>> {
        let (to, t) = match self {
            Sink::To(To::Bounded(q)) => return said(q, update).await,
            Sink::To(To::Channel(c)) => return c.send(update).await,
            Sink::To(to) => (to, Taken { session: update.0, update: update.1, at: std::time::Instant::now() }),
            Sink::Kept(tee) => {
                let t = Taken { session: update.0, update: update.1, at: std::time::Instant::now() };
                tee.keep(&t).await;
                (tee.next(), t)
            }
        };
        to.send_taken(t).await.map_err(|e| async_channel::SendError((e.0.session, e.0.update)))
    }

    /// Session `session`'s task is gone, whatever ended it: the last thing it hands on, after all it said. The server's own
    /// registry lets go then of what it held for the session until nothing it said could still be on its way (a close's hold:
    /// `super::copies::Shard::close`, HARNESS-4); a runner's sink and a test's take nothing for it.
    pub async fn gone(&self, session: &str) {
        if let Sink::To(To::Bounded(q)) = self {
            let _ = q.send(Local::Gone(session.to_owned())).await;
        }
    }
}

impl To {
    /// Hands on an update taken in before: when it was taken in goes with it where this keeps that ([`To::Stamped`]).
    async fn send_taken(&self, t: Taken) -> Result<(), Box<async_channel::SendError<Taken>>> {
        let Taken { session, update, at } = t;
        let back = |(session, update): (String, Update)| Box::new(async_channel::SendError(Taken { session, update, at }));
        match self {
            To::Stamped(q) => q.send(Taken { session, update, at }).await.map_err(Box::new),
            To::Bounded(q) => said(q, (session, update)).await.map_err(|e| back(e.0)),
            To::Channel(c) => c.send((session, update)).await.map_err(|e| back(e.0)),
        }
    }
}

impl From<crate::memory::queue::Sender<Taken>> for To {
    fn from(q: crate::memory::queue::Sender<Taken>) -> Self {
        To::Stamped(q)
    }
}

impl From<crate::memory::queue::Sender<Local>> for To {
    fn from(q: crate::memory::queue::Sender<Local>) -> Self {
        To::Bounded(q)
    }
}

impl From<async_channel::Sender<(String, Update)>> for To {
    fn from(c: async_channel::Sender<(String, Update)>) -> Self {
        To::Channel(c)
    }
}

impl From<crate::memory::queue::Sender<Taken>> for Sink {
    fn from(q: crate::memory::queue::Sender<Taken>) -> Self {
        Sink::To(To::Stamped(q))
    }
}

impl From<crate::memory::queue::Sender<Local>> for Sink {
    fn from(q: crate::memory::queue::Sender<Local>) -> Self {
        Sink::To(To::Bounded(q))
    }
}

impl From<async_channel::Sender<(String, Update)>> for Sink {
    fn from(c: async_channel::Sender<(String, Update)>) -> Self {
        Sink::To(To::Channel(c))
    }
}

/// What a session needs from the machine that holds it: where it keeps the files attached to
/// its messages, how it collects ones that arrived separately (uploaded, or sent in pieces from
/// the server), and how it starts another session (a branch).
/// What gives the ids of the messages a session took, by its id, to go with it as it moves.
pub type CarriedIds = Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, Result<Vec<(String, String)>, String>> + Send + Sync>;

/// Fences a session's inbox as it moves to another machine (`true`), or lifts the fence (`false`:
/// its move failed, and it goes on here) ([`super::host::Host::moving_fence`]).
pub type FenceFor = Arc<dyn Fn(String, bool) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The machine's decision on a try at handing a session to its newer runner process (the try, the
/// session), or (`true`) made now, not taken over, if there's none yet
/// ([`super::host::Host::settle`]).
pub type SettleFor = Arc<dyn Fn(String, String, bool) -> futures::future::BoxFuture<'static, Result<Option<super::host::Decided>, String>> + Send + Sync>;

#[derive(Clone)]
pub struct Files {
    pub host: Option<std::sync::Weak<super::host::Host>>,
    pub dir: std::path::PathBuf,
    pub take: Arc<dyn Fn(&str) -> Option<std::path::PathBuf> + Send + Sync>,
    /// A branch: another session on this machine. Its id, or why it couldn't start.
    pub spawn: Arc<dyn Fn(Spec) -> Result<String, String> + Send + Sync>,
    /// The session went on on another machine: this one lets go of it (it isn't closed).
    pub release: Arc<dyn Fn(&str) + Send + Sync>,
    /// The ids of the messages a session took that go with it when it moves ([`super::host::Host::carried`]).
    pub carried: CarriedIds,
    /// Its inbox fenced before its conversation goes to the machine it moves to, or lifted when
    /// the move fails (CP-T3.2).
    pub fence: FenceFor,
    /// How a try at handing it to this machine's newer runner process went, as the machine decided
    /// it (CP-T3.2).
    pub settle: SettleFor,
    /// Whether it may go to work now: room on its machine, nobody waiting longer; at work already,
    /// it may (`super::host::Host::room_for`). Asked with its core in hand: what it takes is never
    /// waited on there.
    pub room: Arc<dyn Fn() -> bool + Send + Sync>,
    /// How it stands for its machine's agent limit now, and whether anything waits to go to its
    /// harness (`super::host::Host::stands`).
    pub work: Arc<dyn Fn(Work, bool) + Send + Sync>,
}

/// What a session that moved here starts from (`super::moving`): its timeline and state as they
/// were, and for a harness that takes one, the history of its new thread.
pub struct Seed {
    pub events: Vec<super::model::Event>,
    pub state: State,
    pub items: Option<Vec<serde_json::Value>>,
    /// Where it came from: the runner and its folder there.
    pub from: String,
    pub from_cwd: String,
    /// Its turn was interrupted to move: it picks the turn up here.
    pub picks_up: bool,
    /// Said with the move (its folder isn't here, so it works in home).
    pub note: Option<String>,
    /// Not a move: the session is started again here after a restart, its timeline and state
    /// taken from the conversation store (`crate::convo`).
    pub restored: bool,
    /// Where its folder stood in the sync log on the machine it left: it goes on once the folder
    /// here has taken the log that far.
    pub synced: Option<crate::sync::runner::Mark>,
    /// Not from another machine: an older runner process of this one handed it over, taking its
    /// leave (`super::handing`). Same folder, same record: only the process holding it changed.
    pub local: bool,
}

impl Seed {
    pub(super) fn start_epoch(&self) -> anyhow::Result<u64> {
        if self.restored { return Ok(self.state.epoch); }
        self.state.epoch.checked_add(1).ok_or_else(|| anyhow::anyhow!("session ownership epoch exhausted"))
    }
}

/// A preparation failure never converts a communication into a text-only prompt.
#[derive(Debug, Clone, Copy)]
pub(super) enum PreparationCode { AttachmentUnavailable, WorkerUnavailable }

pub(super) struct PreparationFailure { pub message: Option<String>, pub code: PreparationCode }

fn attachment_digest(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    use sha2::Digest as _;
    struct DigestWriter(sha2::Sha256);
    impl std::io::Write for DigestWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> { self.0.update(bytes); Ok(bytes.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > super::host::ATTACHMENT_MAX { return Err(std::io::Error::other("attachment is not a bounded regular file")); }
    let mut digest = DigestWriter(sha2::Sha256::new());
    std::io::copy(&mut std::fs::File::open(path)?, &mut digest)?;
    Ok(digest.0.finalize().to_vec())
}

/// Completed source and destination files are immutable. Only a newly created destination is
/// removed on failure; an earlier completed materialization is verified and never overwritten.
fn immutable_attachment(path: &std::path::Path, source: Option<&std::path::Path>, bytes: &[u8]) -> std::io::Result<()> {
    use sha2::Digest as _;
    use std::io::Write as _;
    let expected = match source { Some(source) => attachment_digest(source)?, None => sha2::Sha256::digest(bytes).to_vec() };
    let opened = std::fs::OpenOptions::new().write(true).create_new(true).open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if attachment_digest(path)? == expected { return Ok(()); }
            return Err(std::io::Error::other("completed attachment materialization differs"));
        }
        Err(error) => return Err(error),
    };
    let written = (|| {
        match source {
            Some(source) => { std::io::copy(&mut std::fs::File::open(source)?, &mut file)?; }
            None => file.write_all(bytes)?,
        }
        file.sync_all()?;
        if attachment_digest(path)? != expected { return Err(std::io::Error::other("attachment materialization changed its bytes")); }
        Ok(())
    })();
    if written.is_err() { drop(file); let _ = std::fs::remove_file(path); }
    written
}

/// True when `path` is an existing regular file directly inside `dir` (no traversal or symlink
/// escape), so `Command::QueueEdit` can keep attachments already stored for this session.
fn existing_in_dir(dir: &std::path::Path, path: &str) -> bool {
    let Ok(root) = std::fs::canonicalize(dir) else { return false };
    let Ok(file) = std::fs::canonicalize(path) else { return false };
    file.parent() == Some(root.as_path()) && file.is_file()
}

/// All attachments or an explicit failure. Each attachment gets an immutable on-disk `path` and
/// drops its inline `data_base64` so `State` stays small; harnesses that take images inline encode
/// them from `path` off-shard right before writing to stdin (`expand_writes`).
fn store_attachments(files: &Files, msg: &str, list: Vec<super::model::Attachment>) -> std::io::Result<Vec<super::model::Attachment>> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    std::fs::create_dir_all(&files.dir)?;
    let mut out = Vec::with_capacity(list.len());
    for (i, mut a) in list.into_iter().enumerate() {
        if a.file_id.is_none()
            && a.data_base64.is_empty()
            && a.path.as_deref().is_some_and(|p| existing_in_dir(&files.dir, p))
        {
            out.push(a);
            continue;
        }
        let index = i.to_string();
        let tag = crate::util::derive_id(&["harness-materialized-v1", msg, &index, &a.name, a.file_id.as_deref().unwrap_or(&a.data_base64)]);
        let name: String = a.name.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).take(80).collect();
        let name = if name.trim_matches('.').is_empty() { format!("file-{i}") } else { name };
        let path = files.dir.join(format!("{tag}-{name}"));
        let source = match a.file_id.as_deref() {
            Some(file) => Some((files.take)(file).ok_or_else(|| std::io::Error::other("completed attachment input is unavailable"))?),
            None => None,
        };
        let bytes = match &source {
            Some(_) => Vec::new(),
            None => {
                let bytes = b64.decode(a.data_base64.as_bytes()).map_err(|_| std::io::Error::other("attachment bytes are invalid"))?;
                if bytes.is_empty() || u64::try_from(bytes.len()).map_or(true, |length| length > super::host::ATTACHMENT_MAX) { return Err(std::io::Error::other("attachment bytes are absent or exceed their bound")); }
                bytes
            }
        };
        immutable_attachment(&path, source.as_deref(), &bytes)?;
        a.data_base64.clear();
        a.file_id = None;
        a.path = Some(path.to_string_lossy().into_owned());
        out.push(a);
    }
    Ok(out)
}

/// The longest name a session takes.
pub(crate) const MAX_NAME: usize = 80;

/// Names a session (the "rename" control: the console, `/rename`, a broadcast): in kiln's lists,
/// and kept across restarts in its spec. Returns the control to pass on when the harness names
/// its conversations too (Claude Code, Codex). An empty name gives it back its harness's name.
fn name_session(s: &Session, value: Option<&serde_json::Value>) -> Option<Command> {
    let name: String = value.and_then(serde_json::Value::as_str).unwrap_or("").trim().chars().take(MAX_NAME).collect();
    let kind_name = s.info.lock().kind_name.clone();
    s.spec.lock().name = (!name.is_empty()).then(|| name.clone());
    let mut core = s.core.lock();
    core.state.name = if name.is_empty() { kind_name } else { name.clone() };
    core.touch_state();
    let harness_names = core.meta.controls.iter().any(|c| c.id == "rename");
    (harness_names && !name.is_empty()).then(|| Command::Control { id: "rename".into(), value: Some(serde_json::Value::String(name)) })
}

/// Where its commands may run besides its machine (the "reach" control, as `Spec::reach`): ""
/// anywhere it needs, "off" only its own machine, else a runner or platform it prefers. Kept in
/// its spec (its harness takes it when it next starts) and shown in its state. Whether it changed.
fn set_reach(s: &Session, value: Option<&serde_json::Value>) -> bool {
    let v = value.and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
    let reach = (!v.is_empty()).then(|| v.chars().take(MAX_NAME).collect::<String>());
    {
        let mut spec = s.spec.lock();
        if spec.reach == reach {
            return false;
        }
        spec.reach.clone_from(&reach);
    }
    let mut core = s.core.lock();
    core.state.reach = reach;
    core.touch_state();
    true
}

/// How its harness takes an override it took ([`take_override`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restarts {
    /// It has nothing more to do.
    No,
    /// It starts again with its folders (on its machine's host, a harness that takes them only as it starts).
    Folders,
    /// It starts again with the component swapped in or given back (on its machine's host, from where kiln installed it).
    Component,
    /// Its member is swapped for itself with the component in its microVM, kiln starting no new microVM for it.
    InPlace,
}

/// A person's change to a live override of it (`Command::Override`, kiln plan 01a1dd2e…, P6b.4 and P6c.3;
/// `super::overrides`), taken in place: checked as the server checks it (it can come by the generic command route too),
/// taken into its record, given to its microVM live where its harness runs in one (`run`), and a volume's folder to its
/// harness (`adapter`, while it runs) among its allowed folders and to kiln's scope, how each took it said in its record.
/// What it refuses is said in its timeline, and nothing changes. Says how its harness takes it: by starting again, with
/// its folders (one that takes them only as it starts, on its machine's host) or with a component at its own path (in a
/// microVM, swapped for itself there; on its machine's host, installed in its session's folder as it starts,
/// [`lay_components`], so no download holds up what its harness says meanwhile).
async fn take_override(s: &Session, change: super::overrides::Change, run: Option<Arc<crate::sandbox::held::Held>>, adapter: Option<&mut super::kinds::Adapter>, kind: &Kind, files: &Files) -> Restarts {
    use super::overrides as o;
    let microvm = s.spec.lock().isolation.is_some();
    let said = |core: &mut Core, level: Level, text: String| core.upsert(&format!("override:{}", Core::now()), None, Body::Notice { level, text });
    let component = matches!(change, o::Change::Swap { .. } | o::Change::Restore { .. });
    let at_harness = o::at_harness(&change, kind.id);
    if let Err(why) = o::check(&change, microvm, kind.id) {
        said(&mut s.core.lock(), Level::Warn, format!("Not changed: {why}"));
        return Restarts::No;
    }
    // In a microVM, where its machine's microVMs lay components, and swap its harness for itself in place for its own.
    if microvm && component {
        let holds = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.microvm()).map(|v| v.sandbox.holds()).unwrap_or_default();
        if !holds.components || (at_harness && !holds.swaps) {
            said(&mut s.core.lock(), Level::Warn, format!("Not changed: {}", crate::sandbox::isolated::NO_COMPONENTS));
            return Restarts::No;
        }
    }
    let taken = {
        let mut core = s.core.lock();
        // In a microVM, within what its launch declared too (its plug roots, its egress ceiling).
        let fitted = if microvm { o::fits(&change, &core.state.overrides) } else { Ok(()) };
        match fitted.and_then(|()| o::take(&mut core.state.overrides, &change)) {
            Ok(taken) => {
                core.touch_state();
                taken
            }
            Err(why) => {
                said(&mut core, Level::Warn, format!("Not changed: {why}"));
                return Restarts::No;
            }
        }
    };
    let removed = match &taken {
        o::Taken::Same => return Restarts::No,
        o::Taken::Removed(r) => Some(r.clone()),
        o::Taken::Added => None,
    };
    let running = adapter.is_some();
    if component {
        let mut core = s.core.lock();
        let place = o::place_of(&core.state.overrides, &change);
        if !microvm
            && let Some(o::Place::Component(i)) = place
            && let Some(h) = core.state.overrides.components.get_mut(i)
        {
            h.host = Some(o::Took::NextStart { how: "kiln installs it in the session's own folder as its harness starts again, and runs it from there".to_owned() });
        }
        // Its harness's own, in a microVM: laid as its harness is swapped for itself there (or as it next starts).
        if microvm
            && at_harness
            && let Some(place) = place
        {
            o::set_took(&mut core.state.overrides, place, o::Took::NextStart { how: "its microVM lays it as its harness starts again there, in the same microVM".to_owned() });
        }
        core.touch_state();
        drop(core);
        if at_harness || !microvm {
            return match (running, microvm) {
                (false, _) => Restarts::No,
                (true, true) => Restarts::InPlace,
                (true, false) => Restarts::Component,
            };
        }
    }
    // Its microVM's part, live: added, or let go of.
    if microvm && let Some(seam) = o::seam_change(&change, removed.as_ref()) {
        let took = match &run {
            Some(held) => Some(held.change(seam).await),
            None => None,
        };
        // Register/unregister host-published microVM ports so `browser::ports::allowed` accepts
        // "Open on your device" connections for microVM dev servers.
        if matches!(took, Some(Ok(())) | None) {
            match &change {
                o::Change::Publish(p) => crate::browser::ports::allow_published(&s.id, p.host_port),
                o::Change::Unpublish(k) => crate::browser::ports::disallow_published(&s.id, k.host_port),
                _ => {}
            }
        }
        let mut core = s.core.lock();
        match (o::place_of(&core.state.overrides, &change), took) {
            (Some(place), Some(r)) => o::set_took(&mut core.state.overrides, place, o::microvm_took(r)),
            (Some(place), None) => o::set_took(&mut core.state.overrides, place, o::Took::NextStart { how: "its microVM takes it as its harness next starts there".to_owned() }),
            (None, Some(Err(why))) => said(&mut core, Level::Warn, format!("Its microVM still holds it: it refused to let go of it ({why})")),
            (None, _) => {}
        }
        core.touch_state();
    }
    // A volume's: its harness's allowed folders, and kiln's scope.
    if !matches!(change, o::Change::Add(_) | o::Change::Remove(_)) {
        return Restarts::No;
    }
    let mut core = s.core.lock();
    let dirs = o::dirs(&core.state.overrides);
    let added = match &change {
        o::Change::Add(v) => dirs.iter().find(|d| d.at == v.at).cloned(),
        _ => None,
    };
    let taking = match adapter {
        Some(a) => a.dirs_changed(&mut core, &dirs, added.as_ref()),
        None => o::Taking::NextStart("as its harness next starts".to_owned()),
    };
    let again = running && !microvm && matches!(taking, o::Taking::NextStart(_));
    if let o::Change::Add(v) = &change
        && let Some(h) = core.state.overrides.volumes.iter_mut().find(|h| h.volume == *v)
    {
        h.harness = o::harness_took(taking);
        h.scope = o::scope_took(v);
    }
    core.touch_state();
    if again { Restarts::Folders } else { Restarts::No }
}

/// The components a person swapped in (`super::overrides`, P6c.3), given its harness `kind` as it starts: laid in its
/// microVM (`spec.components`) where its machine's microVMs lay them, else each said refused; on its machine's host, the
/// harness's own installed in the session's folder where it isn't (its first start with it, or a session moved here)
/// and run from there (`spec.program`), and the versions it no longer runs let go of. One that can't be installed (its
/// bytes not its pin's, its source unreachable) is said refused, kept to be tried again as it next starts, and its
/// harness starts with its machine's own meanwhile.
async fn lay_components(s: &Session, files: &Files, kind: &Kind, spec: &mut Spec) {
    use super::overrides as o;
    if spec.isolation.is_some() {
        let holds = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.microvm()).map(|v| v.sandbox.holds()).unwrap_or_default();
        let mut core = s.core.lock();
        if core.state.overrides.components.is_empty() {
            return;
        }
        if holds.components {
            spec.components = o::laid(&core.state.overrides, kind.id);
            let laid: Vec<String> = spec.components.iter().map(|c| c.at.clone()).collect();
            for h in core.state.overrides.components.iter_mut().filter(|h| laid.contains(&h.component.path)) {
                h.microvm = Some(o::Took::Now { how: "its microVM laid it over its image's own as its harness started there".to_owned() });
            }
            core.touch_state();
            return;
        }
        for h in &mut core.state.overrides.components {
            h.microvm = Some(o::Took::Refused { why: format!("its microVM didn't take it: {}", crate::sandbox::isolated::NO_COMPONENTS) });
        }
        core.touch_state();
        return;
    }
    let held = o::harness_component(&s.core.lock().state.overrides, kind.id).map(|h| h.component.clone());
    let installed = match &held {
        Some(c) => Some(super::components::installed(&files.dir, c, kind.program).await),
        None => None,
    };
    let dir = files.dir.clone();
    let keep = held.clone();
    let _ = crate::rt::blocking(move || super::components::prune(&dir, keep.as_ref())).await;
    let (Some(c), Some(installed)) = (held, installed) else { return };
    let mut core = s.core.lock();
    let took = match &installed {
        Ok(exe) => {
            spec.program = Some(exe.to_string_lossy().into_owned());
            o::Took::Now { how: format!("its harness runs it from {}, where kiln installed it", exe.display()) }
        }
        Err(why) => {
            let text = format!("{} starts with its machine's own: kiln couldn't install {} ({why})", kind.name, c.source);
            core.upsert(&format!("override:{}", Core::now()), None, Body::Notice { level: Level::Warn, text });
            o::Took::Refused { why: format!("kiln couldn't install it: {why}") }
        }
    };
    if let Some(h) = core.state.overrides.components.iter_mut().find(|h| h.component == c) {
        h.host = Some(took);
    }
    core.touch_state();
}

/// What a person changed of it while it ran before (`super::overrides`), given again as its harness starts: its
/// microVM's ports, egress, networks and volumes, each live once its run is there (`run`; a restart, a resume, a
/// restore each start one), and its volumes' folders, which its harness took as it started (`Spec::dirs`).
async fn reapply_overrides(s: &Session, run: Option<Arc<crate::sandbox::held::Held>>) {
    use super::overrides as o;
    let changes = {
        let mut core = s.core.lock();
        // What its microVM's launch declared of the changes it takes live, for each change asked of it from now on.
        if let Some(held) = &run {
            let declared = held.declared();
            if core.state.overrides.roots != declared.plug_roots || core.state.overrides.ceiling != declared.egress_ceiling {
                core.state.overrides.roots.clone_from(&declared.plug_roots);
                core.state.overrides.ceiling.clone_from(&declared.egress_ceiling);
                core.touch_state();
            }
        }
        // A connection held from before each grant on a network named its parts (Shards' D285) granted nothing, default
        // deny, and no microVM took one (Hex's refused every change): let go of, once.
        if core.state.overrides.networks.iter().any(|h| h.network.grant.is_none()) {
            core.state.overrides.networks.retain(|h| h.network.grant.is_some());
            core.touch_state();
        }
        if core.state.overrides.ports.is_empty() && core.state.overrides.egress.is_empty() && core.state.overrides.networks.is_empty() && core.state.overrides.volumes.is_empty() {
            return;
        }
        for h in &mut core.state.overrides.volumes {
            if matches!(h.harness, o::Took::NextStart { .. }) {
                h.harness = o::Took::Now { how: "its harness took it as it started".to_owned() };
            }
        }
        core.touch_state();
        o::changes(&core.state.overrides)
    };
    let Some(held) = run else { return };
    for (place, change) in changes {
        let took = o::microvm_took(held.change(change).await);
        o::set_took(&mut s.core.lock().state.overrides, place, took);
    }
    s.core.lock().touch_state();
}

/// The "reach" setting in words, for the timeline.
fn reach_words(reach: Option<&str>) -> String {
    match reach {
        None => "Its commands can run on any runner it needs".to_owned(),
        Some("off") => "Its commands run only on its own machine".to_owned(),
        Some(r) => format!("Its commands can run on other runners, {r} first"),
    }
}

/// A command as the adapter should see it (attachments stored first; another agent's or a
/// harness's message steering, [`super::queued::steers`]).
pub(super) async fn prepare(files: &Files, c: Command) -> Result<Command, PreparationFailure> {
    let c = match c {
        Command::Send { id, text, mode: super::model::SendMode::Queue, attachments, overrides, reply_to, task } if super::queued::steers(&id) => {
            Command::Send { id, text, mode: super::model::SendMode::Steer, attachments, overrides, reply_to, task }
        }
        c => c,
    };
    match c {
        Command::Send { id, text, mode, attachments, overrides, reply_to, task } if !attachments.is_empty() => {
            let files = files.clone();
            let msg = id.clone();
            let stored = crate::rt::blocking(move || store_attachments(&files, &msg, attachments)).await
                .map_err(|_| PreparationFailure { message: Some(id.clone()), code: PreparationCode::WorkerUnavailable })?
                .map_err(|_| PreparationFailure { message: Some(id.clone()), code: PreparationCode::AttachmentUnavailable })?;
            Ok(Command::Send { id, text, mode, attachments: stored, overrides, reply_to, task })
        }
        Command::QueueEdit { id, text, attachments: Some(attachments) } if !attachments.is_empty() => {
            let files = files.clone();
            let msg = id.clone();
            let stored = crate::rt::blocking(move || store_attachments(&files, &msg, attachments)).await
                .map_err(|_| PreparationFailure { message: Some(id.clone()), code: PreparationCode::WorkerUnavailable })?
                .map_err(|_| PreparationFailure { message: Some(id.clone()), code: PreparationCode::AttachmentUnavailable })?;
            Ok(Command::QueueEdit { id, text, attachments: Some(stored) })
        }
        other => Ok(other),
    }
}

async fn preparation_failed(s: &Session, failure: PreparationFailure) {
    let input = s.core.lock().input.clone();
    if let Some(input) = input && let Some(message) = &failure.message {
        let epoch = input.controller.lock().lease(message).map(|lease| lease.epoch);
        if let Some(epoch) = epoch {
            // Still replayable; no provider-flight intent was persisted and no partial
            // prompt was emitted. Connection/owner recovery may retry the original.
            let _ = input.inbox.stage_pending(&s.id, message, epoch, super::admission::Stage::Carried).await;
            let mut controller = input.controller.lock();
            let _ = controller.stage(message, super::admission::Stage::Carried);
            let _ = controller.unavailable();
            let token = controller.lease(message).and_then(|lease| lease.token);
            let capacity = controller.capacity();
            drop(controller);
            let mut core = s.core.lock();
            core.state.admission = Some(capacity.clone());
            if let Some(token) = token { core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token, epoch, cause: super::admission::WaitCause::SourceUnavailable, capacity }) }); }
        }
    }
    let mut core = s.core.lock();
    core.upsert("attachment-preparation-unavailable", None, super::model::Body::Notice { level: Level::Error, text: format!("Communication retained: attachment preparation is unavailable ({:?}). No partial prompt was sent.", failure.code) });
    core.touch_state();
    drop(core);
    s.input_changed();
}

enum Ctl {
    Cmd(Box<Command>),
    OwnedControl { manager: std::sync::Weak<crate::convo::raft::Manager>, epoch: u64, command: Box<Command>, reply: futures::channel::oneshot::Sender<bool> },
    /// Owned Reach state or its input's admission changed; publish through this driver, never a
    /// stale parallel snapshot. A session takes it as [`Ctl::Room`] too: what its input held may go
    /// now, and a start asked while its harness was down may happen.
    OwnedChanged,
    /// A persisted legacy promotion changed; its body work stays on this owner.
    Promotion,
    /// Automatic archive inspects after previously accepted commands reach this actor.
    ArchiveQuiet(futures::channel::oneshot::Sender<bool>),
    Close,
    /// Reversible archive stop (Bugbash #15): stops the harness cleanly and emits `Update::Archived`
    /// without recording a terminal `Row::Closed` tombstone.
    Archive,
    /// This image of the process ends next (an in-place upgrade): the harness process, still
    /// running, goes to the next one.
    HandOver(futures::channel::oneshot::Sender<Result<Option<Box<Handed>>, String>>),
    /// It went on on another machine: it stops here, and isn't closed.
    LetGo,
    /// There may be room on its machine for it to go to work: what waited for that goes, if it
    /// may now (`super::limit`).
    Room,
    /// Its hand-over to this process is recorded (docs/ci.md W27-R08: a blue/green upgrade's): it
    /// goes on at this epoch, its state saying so.
    Epoch(u64),
    /// Its harness's hook asks before a tool call (Codex's, `codex::hook_args`): the answer goes to
    /// `reply`, at once or once what holds the call lets it go (`hold`).
    Hook(serde_json::Value, futures::channel::oneshot::Sender<serde_json::Value>),
}

/// A session handed from this image of the process to the next (an in-place upgrade) with its
/// harness process still running: the next image goes on with that very process, where this one
/// stopped, so nothing the agent was doing is cut short.
#[derive(Serialize, Deserialize)]
pub struct Handed {
    /// The harness it runs in now (a switch may have changed it from its spec's).
    pub kind: String,
    pub process: crate::proc::Detached,
    pub core: super::core::Frozen,
    pub adapter: super::kinds::Frozen,
    /// What the harness wrote after its last whole line (base64): the rest of that line follows.
    pub partial: String,
}

/// A harness process taken over from this process's previous image, still running.
struct Adopt {
    process: crate::proc::Detached,
    adapter: super::kinds::Adapter,
    partial: Vec<u8>,
}

/// A running session, as its machine holds it.
pub struct Session {
    node_controls: super::asked::Asked,
    pub id: String,
    host: Option<std::sync::Weak<super::host::Host>>,
    fencing: std::sync::atomic::AtomicBool,
    fence_error: Mutex<Option<futures::channel::oneshot::Sender<String>>>,
    pub spec: Mutex<Spec>,
    pub created_at: i64,
    pub core: Mutex<Core>,
    info: Mutex<Info>,
    /// What it's told (commands, a hook's word, a hand-over's ask), in order: a lock-free queue (goal 5,
    /// plan 01a1a59c2aae, its top goal), unbounded as the channel it was. An async-channel's wait took
    /// event-listener's `Mutex`, on each sender's shard (its lane's, a hook's) and on the session's own as
    /// it waited.
    ctl: crate::memory::queue::Sender<Ctl>,
    /// The process's pid while it runs.
    pub pid: Mutex<Option<u32>>,
    /// A turn of its is under way: set as one starts, cleared only as one ends (its harness ending
    /// leaves it set), so the record a restart reads says which turns it cut short.
    pub turn_open: std::sync::atomic::AtomicBool,
    /// What its harness runs, as last seen (`survivors`): the harness process, and what's under it
    /// with what it left running.
    pub ran: Mutex<(Option<super::survivors::Ran>, Vec<super::survivors::Ran>)>,
    /// What it started that still runs once what started it is gone, each shown as a task
    /// (`left-<pid>`) and stoppable from kiln.
    pub left: Mutex<Vec<super::survivors::Ran>>,
    /// It's on its way to another machine: messages sent to it from now on go where it goes, so
    /// it takes none here (CP-T3.2). A message is checked against it and handed over under this
    /// lock, and a move sets it and gathers what it was sent under it too: none slips in between.
    moving: Mutex<bool>,
    prompted: std::sync::atomic::AtomicBool,
    /// Retained context awaiting provider consumption, persisted by the host across restarts.
    pub(super) carried: Mutex<Option<Vec<serde_json::Value>>>,
    /// Its loop has ended (`close_wait`'s wait: an archive isn't complete while it can still run).
    ended: std::sync::atomic::AtomicBool,
    ended_changed: crate::rt::Changed,
    pub(crate) owned_reach: Mutex<std::collections::HashMap<String, std::sync::Arc<crate::reach::owned::Run>>>,
    /// Its environment (docs/agents.md, "Environments"), its secrets' values opened: taken out of its
    /// spec as it opens (`Spec::agentenv`), replaced by `Command::Agentenv`, and given to its harness
    /// at its every start here (a restart, a crash's). In this process's memory alone: no record of
    /// it (`resume_spec`, the host's record, a move, a hand-over) carries it.
    agentenv: Mutex<Option<super::agentenv::Resolved>>,
}

#[cfg(test)]
impl Session {
    /// A session no task runs, at `epoch` (tests elsewhere in the harness): what it's told waits in its command channel,
    /// whose receiving end the caller holds (dropped, the channel closes), so what it was handed stays handed.
    pub(crate) fn idle_for_tests(id: &str, epoch: u64) -> (Self, Box<dyn std::any::Any + Send>) {
        let (ctl, rx) = crate::memory::queue::unbounded::<Ctl>(&crate::memory::owners::CHANNELS);
        let s = Session {
            node_controls: Default::default(),
            host: None, fencing: Default::default(), fence_error: Default::default(),
            id: id.into(),
            spec: Mutex::new(Spec::default()),
            created_at: 0,
            core: Mutex::new(Core::new()),
            info: Mutex::new(Info::default()),
            ctl,
            pid: Mutex::new(None),
            turn_open: std::sync::atomic::AtomicBool::new(false),
            ran: Mutex::new((None, Vec::new())),
            left: Mutex::new(Vec::new()),
            moving: Mutex::new(false),
            prompted: std::sync::atomic::AtomicBool::new(false),
            carried: Mutex::new(None),
            ended: std::sync::atomic::AtomicBool::new(false),
            ended_changed: crate::rt::Changed::new(),
            owned_reach: Mutex::new(std::collections::HashMap::new()),
            agentenv: Mutex::new(None),
        };
        s.core.lock().state.epoch = epoch;
        (s, Box::new(rx))
    }
}

impl Session {
    pub(crate) async fn promotion_changed(&self) -> Result<(), String> { self.ctl.send(Ctl::Promotion).await.map_err(|_| "the legacy session owner stopped before its persisted transition could progress".to_owned()) }
    pub(super) fn input_changed(&self) { let _ = self.ctl.try_send(Ctl::OwnedChanged); }
    /// Host receipts and ordinary State frames share the session owner's ordered output.
    pub(super) fn mail_flow(&self, event: super::admission::FlowEvent) {
        {
            let mut core = self.core.lock();
            let capacity = core.input.as_ref().map(|input| input.controller.lock().capacity()).unwrap_or_else(|| event.capacity().clone());
            core.state.admission = Some(capacity);
            core.out.push(Update::MailFlow { event: Box::new(event) });
            core.touch_state();
        }
        self.input_changed();
    }
    pub fn info(&self) -> Info {
        let mut i = self.info.lock().clone();
        let mut core = self.core.lock();
        core.sync_owned_reach();
        i.apply(&core.state);
        i
    }

    /// Its harness started, or was taken over, as `p` holds it (kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 17): where it runs now, and a start in kiln's record. A
    /// start still open there is the same process taken over from kiln's image before (an in-place
    /// upgrade), or one whose end went unseen, which ends now.
    fn began(&self, p: &crate::proc::Duplex) {
        let runs = match (p.boundary(), p.host_pid()) {
            (Some(held), host_pid) => Runs::Microvm { vm: held.id(), image: held.image().to_owned(), host_pid, control: None, reach: Some(Box::new(held.reach().clone())), granted: Some(Box::new(Granted::of(held.declared()))) },
            (None, Some(pid)) => Runs::Host { pid },
            // A `Duplex` is a process of the machine's or a boundary's run: there's no third.
            (None, None) => return,
        };
        let now = Core::now();
        let mut core = self.core.lock();
        let starts = &mut core.state.starts;
        let open = starts.last().is_some_and(|l| l.ended.is_none());
        let taken_over = open && starts.last().is_some_and(|l| l.runs == runs);
        if !taken_over {
            if open && let Some(l) = starts.last_mut() {
                l.ended = Some(Ended { at: now, code: None });
            }
            starts.push(Start { at: now, runs: runs.clone(), ended: None, measured: p.boundary().and_then(|h| h.measured()) });
        }
        // Its image's destinations kept whole for want of knowing what its session uses: said, never
        // a silent widening (ROOT, 2026-11-13), once for each start.
        if let Some(text) = whole_notice(&runs).filter(|_| !taken_over) {
            core.upsert(&format!("harness-reach:{now}"), None, Body::Notice { level: Level::Warn, text });
        }
        core.state.runs = Some(runs);
        core.touch_state();
    }

    /// The agent-control link its harness is driven over was made: where it runs says it.
    fn linked(&self, link: Link) {
        let mut core = self.core.lock();
        if let Some(Runs::Microvm { control, .. }) = core.state.runs.as_mut() {
            *control = Some(link);
            core.touch_state();
        }
    }

    /// Its harness ended, `code` its exit code where it was seen: nothing runs, and kiln's record of
    /// its start says how it ended and what its boundary `held` measured of it (P7.1).
    fn ended_run(&self, code: Option<i32>, held: Option<std::sync::Arc<crate::sandbox::held::Held>>) {
        let now = Core::now();
        let measured = held.and_then(|h| h.measured());
        let mut core = self.core.lock();
        if let Some(l) = core.state.starts.last_mut().filter(|l| l.ended.is_none()) {
            l.ended = Some(Ended { at: now, code });
            if measured.is_some() {
                l.measured = measured;
            }
        }
        core.state.runs = None;
        core.touch_state();
    }

    /// Its epoch ([`State::epoch`]): how many times it went on on another machine.
    pub fn epoch(&self) -> u64 {
        self.core.lock().state.epoch
    }

    /// It's on its way to another machine: it takes no messages here.
    pub fn is_moving(&self) -> bool {
        *self.moving.lock()
    }

    /// It's being handed to another runner process of this machine (blue/green): it takes no
    /// messages from now on (each refused `Moved`; sent again, it goes where the session went).
    pub fn stop_taking(&self) {
        *self.moving.lock() = true;
    }

    /// The transfer owner calls this only before an offer or after authoritative abort. An
    /// uncertain/committed transfer must retain its existing acceptance fence.
    pub(super) fn resume_taking(&self) { *self.moving.lock() = false; }

    /// Hands `c` to the session. False when it can't take it: it has ended, or `c` is a message
    /// and the session is on its way to another machine.
    pub fn command(&self, c: Command) -> bool {
        let moving = self.moving.lock();
        if *moving && is_message(&c) {
            return false;
        }
        self.ctl.try_send(Ctl::Cmd(Box::new(c))).is_ok()
    }

    /// A node operator's native control is checked by this session's actor at execution.
    pub(crate) async fn owned_control(self: &Arc<Self>, manager: &Arc<crate::convo::raft::Manager>, epoch: u64, id: &str, command: Command) -> super::registry::Sent {
        use super::{asked::{Kind, Taken}, registry::Sent};
        let scope = format!("node-control:{epoch}");
        let (_, previous) = self.node_controls.take_command(&self.id, &scope, id, Kind::default(), &command);
        let rx = match previous {
            Taken::Answered(sent) => return sent,
            Taken::Waiting(rx) => rx,
            Taken::New(rx) => {
                let (reply, result) = futures::channel::oneshot::channel();
                let queued = self.ctl.try_send(Ctl::OwnedControl { manager: Arc::downgrade(manager), epoch, command: Box::new(command), reply }).is_ok();
                let (s, id) = (self.clone(), id.to_owned());
                crate::rt::spawn(async move {
                    let sent = if queued {
                        match crate::rt::timeout(crate::hub::COMMAND_WITHIN, result).await {
                            Ok(Ok(true)) => Sent::Taken,
                            Ok(Ok(false)) => Sent::Rejected { code: crate::wire::channel::Refusal::StaleEpoch, why: "session no longer handles controls at this epoch".into() },
                            _ => Sent::Unanswered("session control outcome is unknown".into()),
                        }
                    } else { Sent::Unreachable };
                    s.node_controls.answered(&s.id,&scope,&id,&sent,Instant::now());
                });
                rx
            }
        };
        rx.await.unwrap_or_else(|_| Sent::Unanswered("session control receipt closed".into()))
    }

    pub fn close(&self) {
        self.stop_owned_reach(None);
        let _ = self.ctl.try_send(Ctl::Close);
    }

    #[cfg_attr(not(any(unix, test)), allow(dead_code))]
    pub(crate) async fn publish_owned_change(&self)->Result<(),String>{
        self.ctl.send(Ctl::OwnedChanged).await.map_err(|_|"the owning session stopped publishing state".to_owned())
    }

    /// Whether it's quiet for an automatic archive, said now (attention plan 01a199e1b177752e84dad5dc990e6a15): its state
    /// has nothing under way or waiting, nothing waits for its actor, and its actor, the only one that knows what else
    /// it holds (input carried for its next start, a skill run waiting for room, a move, a switch, a reload), holds none
    /// of it. Asked only with nothing ahead of the question, so the answer is its actor's next step, never behind a
    /// backlog; anything else is "not now", and the next maintenance pass asks again. The archive's fence keeps new
    /// input out meanwhile (`Host::archive_if_quiet`).
    pub(crate) async fn archive_quiet(&self)->Result<bool,String>{
        if !self.archive_quiet_now(false) || !self.ctl.is_empty(){return Ok(false);}
        let(reply,answer)=futures::channel::oneshot::channel();
        if self.ctl.try_send(Ctl::ArchiveQuiet(reply)).is_err(){return Ok(false);}
        answer.await.map_err(|_|"the session ended before it said whether it's quiet".to_owned())
    }

    fn archive_quiet_now(&self,pending_local:bool)->bool{
        let mut core=self.core.lock();core.sync_owned_reach();let state=&core.state;
        !pending_local && !self.turn_open.load(Ordering::Acquire)
            && state.status==Status::Idle && state.turn_started.is_none() && state.queue.is_empty()
            && state.approvals.is_empty() && !state.tasks.iter().any(|task|task.live())
            && state.pause.is_none() && state.room_wait.is_none() && state.frozen.is_none()
            && state.switching.is_none() && !state.manual_resume && !core.hold
    }

    /// Whether this session has reached a clean turn boundary with all staged/retained/receipt
    /// inputs flushed and no live owned-reach runs remaining (Part 3 pre-handover quiesce).
    pub(crate) fn quiesced_for_handover(&self) -> bool {
        if self.turn_open.load(Ordering::Acquire) {
            return false;
        }
        let core = self.core.lock();
        let idle = !matches!(core.state.status, Status::Running | Status::Starting);
        let flushed = core.input_stages.is_empty() && core.input_retained.is_empty() && core.input_receipts.is_empty();
        drop(core);
        idle && flushed && self.owned_reach.lock().is_empty()
    }

    /// Cleanly stop any remaining owned-reach runs before handover so they are drained rather than
    /// marked lost when the runner process switches.
    pub(crate) fn drain_owned_reach(&self) {
        self.stop_owned_reach(None);
    }

    fn stop_owned_reach(&self, task:Option<&str>){
        for run in self.owned_reach.lock().values().filter(|run|task.is_none_or(|id|id==run.id)){run.stop();}
    }

    /// Attention plan 01a199e1b177752e84dad5dc990e6a15: don't report an archive
    /// complete while the harness or its commands can still be running.
    pub async fn close_wait(&self) {
        self.stop_owned_reach(None);
        let _ = self.ctl.send(Ctl::Close).await;
        self.wait_for_end().await;
    }

    /// Stops the harness cleanly for a reversible archive (`Ctl::Archive` -> `Update::Archived`),
    /// waiting until its process and driver task exit without recording `Row::Closed`.
    pub async fn archive_wait(&self) {
        self.stop_owned_reach(None);
        let _ = self.ctl.send(Ctl::Archive).await;
        self.wait_for_end().await;
    }

    pub(crate) async fn fence_and_wait(&self) -> anyhow::Result<()> {
        self.fencing.store(true, std::sync::atomic::Ordering::Release);
        self.stop_owned_reach(None);
        let (tx, rx) = futures::channel::oneshot::channel();
        *self.fence_error.lock() = Some(tx);
        let _ = self.ctl.send(Ctl::LetGo).await;
        let result = futures::select! {
            () = self.wait_for_end().fuse() => Ok(()),
            why = rx.fuse() => Err(anyhow::anyhow!("{}",why.unwrap_or_else(|_| "provider fence reply closed".into()))),
        };
        drop(self.fence_error.lock().take());
        result
    }

    async fn wait_for_end(&self) {
        loop {
            let ended = self.ended_changed.listen();
            if self.ended.load(Ordering::Acquire) {
                return;
            }
            ended.await;
        }
    }

    /// Its harness's hook asks about a tool call (`input`, as the harness gives it): the hook's
    /// answer, once the session gives it (a call a person holds waits for them). Nothing (`{}`) lets
    /// the call go: the session ended, or nothing holds it.
    pub async fn hook(&self, input: serde_json::Value) -> serde_json::Value {
        let (tx, rx) = futures::channel::oneshot::channel();
        if self.ctl.send(Ctl::Hook(input, tx)).await.is_err() {
            return serde_json::json!({});
        }
        rx.await.unwrap_or_else(|_| serde_json::json!({}))
    }

    /// There may be room on its machine now for it to go to work ([`Ctl::Room`]).
    pub fn room(&self) {
        let _ = self.ctl.try_send(Ctl::Room);
    }

    /// It goes on at `epoch` ([`Ctl::Epoch`]): its hand-over to this process is recorded.
    pub fn go_on_at(&self, epoch: u64) {
        let _ = self.ctl.try_send(Ctl::Epoch(epoch));
    }

    /// Hand its harness process to this process's next image (an in-place upgrade, next):
    /// `None` when none runs, or it couldn't be handed over (it was stopped then, and starts again
    /// in the next image, continuing its conversation).
    pub async fn hand_over(&self) -> Result<Option<Box<Handed>>, String> {
        let (tx, rx) = futures::channel::oneshot::channel();
        self.ctl.send(Ctl::HandOver(tx)).await.map_err(|_| "the source owner cannot prepare its live provider handover".to_owned())?;
        rx.await.map_err(|_| "the source provider handover did not complete".to_owned())?
    }

    /// It went on on another machine since: its harness here stops and this machine lets go of
    /// it, without closing it (its viewers follow it there).
    pub fn let_go(&self) {
        self.stop_owned_reach(None);
        let _ = self.ctl.try_send(Ctl::LetGo);
    }

    /// Everything a new viewer (or a restarted server) needs, starting with the announcement.
    pub fn snapshot(&self) -> Vec<Update> {
        let mut out = vec![Update::Open { info: Box::new(self.info()), since: None }];
        out.extend(self.core.lock().snapshot(256 * 1024));
        out
    }

    /// A task's output after byte `since` (its last `TASK_TAIL` bytes without one), read where the
    /// harness keeps it: `{data, offset, live, truncated}` (ask from `offset` next), or `{error}`.
    /// Native Codex children return a replaceable transcript snapshot (`reset: true`).
    /// Blocking (reads a file).
    pub fn task_output(&self, task: &str, since: Option<u64>) -> serde_json::Value {
        use serde_json::json;
        let (t, kept, session, cwd, env, codex) = {
            let core = self.core.lock();
            let spec = self.spec.lock();
            let codex = core.harness.as_deref().map_or(spec.kind == "codex", |h| h == "Codex");
            let t = core.state.tasks.iter().find(|x| x.id == task).cloned();
            if codex && let Some(t) = t.as_ref().filter(|t| t.class.as_deref() == Some("agent")) {
                return codex_task_output(&core, t);
            }
            // Claude Code names its folder for the folder it works in as it sees it (`sandbox::isolated::Seen`).
            let cwd = crate::sandbox::isolated::said(crate::sandbox::isolated::Seen::of(&spec).as_ref(), &core.state.cwd);
            (t, core.task_output.get(task).cloned(), core.state.harness_session.clone(), cwd, spec.env.clone(), codex)
        };
        let Some(t) = t else { return json!({"error": "no such task in this session"}) };
        // Kept by kiln (a harness that streams it).
        if let Some(k) = kept {
            let (bytes, offset, truncated) = k.since(since.unwrap_or_else(|| k.total.saturating_sub(TASK_TAIL)));
            return json!({"data": String::from_utf8_lossy(&bytes), "offset": offset, "live": t.live(), "truncated": truncated});
        }
        // A file the harness writes (Claude Code: while the task lives).
        let Some(path) = t.output.clone().or_else(|| (!codex).then(|| claude_task_file(&env, &cwd, session.as_deref(), task)).flatten()) else {
            return json!({"error": "this task's output is not kept anywhere kiln can read", "live": t.live()});
        };
        let p = std::path::Path::new(&path);
        let named = p.extension().and_then(|e| e.to_str()) == Some("output") && p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) == Some("tasks");
        if !named || !p.is_absolute() {
            return json!({"error": "not a task output file", "live": t.live()});
        }
        read_tail(p, since).map_or_else(
            || json!({"data": "", "offset": since.unwrap_or(0), "live": t.live(), "gone": true}),
            |(data, offset, truncated)| json!({"data": data, "offset": offset, "live": t.live(), "truncated": truncated, "path": path}),
        )
    }

    /// What resuming this session takes: its spec with the harness's session id to continue.
    /// What its harness keeps as its own record of the conversation, for the conversation store
    /// to follow (`crate::convo::record`): none until the harness has a session of its own. Its
    /// locks are taken one at a time.
    pub fn record_source(&self) -> Option<crate::convo::record::Source> {
        let (env, first) = {
            let spec = self.spec.lock();
            (spec.env.clone(), spec.kind.clone())
        };
        let (harness, own) = {
            let core = self.core.lock();
            (core.harness.clone(), core.state.harness_session.clone())
        };
        // The harness it runs in now (a switch changes it), else the one it started in.
        let kind = harness.as_deref().and_then(|name| Kind::all().iter().find(|k| k.name == name)).or_else(|| Kind::get(&first))?;
        let harness_session = own.filter(|h| !h.is_empty())?;
        let active_ms = self.info.lock().last_activity;
        Some(crate::convo::record::Source { session: self.id.clone(), epoch: self.epoch(), kind, env, harness_session, active_ms })
    }

    pub fn resume_spec(&self) -> Spec {
        let mut s = self.spec.lock().clone();
        let core = self.core.lock();
        if let Some(h) = core.state.harness_session.clone() {
            s.resume = Some(h);
        }
        // Where it is now, not where it started: its own session, settings as last chosen.
        if self.prompted.load(std::sync::atomic::Ordering::Relaxed) {
            s.prompt = None;
        }
        s.resume_at = None;
        s.fork = false;
        if !core.state.effort.is_empty() {
            s.effort = Some(core.state.effort.clone());
        }
        // Standard too, once it has a faster speed to choose: its harness's own settings may name one.
        if !core.state.speed.is_empty() || !core.meta.speeds.is_empty() {
            s.speed = Some(core.state.speed.clone());
        }
        if !core.state.mode.is_empty() {
            s.mode = Some(core.state.mode.clone());
        }
        if !core.state.model.is_empty() {
            s.model = Some(core.state.model.clone());
        }
        s.max_subagents = core.state.max_subagents;
        s
    }
}

/// An environment as a session's timeline names it; none, the machine's user's.
fn agentenv_words(agentenv: Option<&super::agentenv::Resolved>) -> String {
    match agentenv {
        Some(e) => format!("Environment {} (version {})", e.name, e.version),
        None => "The machine's user's environment".to_owned(),
    }
}

/// Its environment's `machine` variables the machine's user hasn't (`user`), said in its timeline as
/// its harness starts with each left unset (docs/agents.md, "What one is").
fn unset_machine_vars(s: &Session, env: &super::agentenv::Resolved, user: &[(String, String)]) {
    let missing = super::agentenv::missing(env, user);
    if missing.is_empty() {
        return;
    }
    let names: Vec<String> = missing.iter().map(|(k, of)| if k == of { k.clone() } else { format!("{k} (from {of})") }).collect();
    let text = format!("This machine's user has no {}: environment {} leaves {} unset", names.join(", "), env.name, if missing.len() == 1 { "it" } else { "them" });
    s.core.lock().upsert(&format!("agentenv-unset:{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text });
}

/// Its session reset (`Command::Reset`; docs/agents.md, "Reset"; Ada, 2026-11-21: "clear all pending messages, actions,
/// etc., kill and then restart the agent in a fresh harness"), once its harness is down, so no callback of the process
/// it ran races what ends here, and after that process's end gave kiln's queue back what its adapter held. Everything
/// it had pending ends: kiln's queue and its subagents' queues; every communication its journal holds that never came to
/// an end at its epoch, cancelled, each one's sender told so (what an earlier stay here left goes too); a hold, a pause
/// and the input it had yet to flush. Its admission takes messages again (`Controller::reset`), and its timeline says
/// who reset it and why, what ended, and, where its journal couldn't be written, that it takes none until it can. Its
/// conversation, goals, plan and settings stay. How many messages ended.
async fn reset_session(s: &Session, by: Option<&str>, why: Option<&str>, harness: &str) -> usize {
    use super::admission::{CancelReason, Disposition, FlowEvent};
    let (mut ended, input, epoch, frozen) = {
        let mut core = s.core.lock();
        let mut ended: std::collections::BTreeSet<String> = core.state.queue.drain(..).map(|q| q.id).collect();
        for t in &mut core.state.tasks {
            ended.extend(t.queue.drain(..).map(|q| q.id));
        }
        core.hold = false;
        core.limit_ask = None;
        core.state.switching = None;
        core.state.pause = None;
        let frozen = core.state.frozen.take().is_some();
        core.input_stages.clear();
        core.input_retained.clear();
        core.input_receipts.clear();
        core.input_legacy_flights.clear();
        core.drop_unfinished(true);
        core.touch_state();
        (ended, core.input.clone(), core.state.epoch, frozen)
    };
    if frozen {
        let _ = crate::headroom::pause(&s.id, false);
    }
    let mut failed = None;
    let mut events = Vec::new();
    if let Some(input) = &input {
        let cancelled = Disposition::Cancelled { reason: CancelReason::User };
        let journal = match input.inbox.let_go_left_behind(&s.id, epoch).await {
            Ok(_) => input.inbox.end_pending(&s.id, epoch, &cancelled).await,
            Err(e) => Err(e),
        };
        match journal {
            Ok(disposed) => {
                let mut c = input.controller.lock();
                for d in &disposed {
                    let _ = c.finish(&d.lease.message, d.disposition.clone(), input.now_ns(), false);
                }
                if let Err(e) = c.reset() {
                    failed = Some(format!("{e:?}"));
                }
                let capacity = c.capacity();
                for d in disposed {
                    if let Some(token) = d.lease.token {
                        events.push(FlowEvent::Disposed { token, epoch: d.lease.epoch, disposition: d.disposition, capacity: capacity.clone() });
                    }
                    ended.insert(d.lease.message);
                }
                events.push(FlowEvent::Capacity { capacity });
            }
            Err(e) => failed = Some(e.to_string()),
        }
    }
    let mut core = s.core.lock();
    if let Some(input) = &input {
        core.state.admission = Some(input.controller.lock().capacity());
    }
    for event in events {
        core.out.push(Update::MailFlow { event: Box::new(event) });
    }
    let who = by.map(str::trim).filter(|b| !b.is_empty()).unwrap_or("kiln");
    let because = why.map(str::trim).filter(|w| !w.is_empty()).map(|w| format!(" ({w})")).unwrap_or_default();
    let messages = match ended.len() {
        0 => "nothing it was sent was pending".to_owned(),
        1 => "the 1 message pending for it cancelled".to_owned(),
        n => format!("the {n} messages pending for it cancelled"),
    };
    let intake = failed.as_deref().map(|why| format!("; its intake couldn't be opened again ({why}): it takes no messages until it can")).unwrap_or_default();
    let text = format!("Reset by {who}{because}: {messages}, its tasks stopped and its queue emptied; {harness} starts again fresh, the conversation going on{intake}");
    let level = if failed.is_some() { Level::Warn } else { Level::Info };
    core.upsert(&format!("reset-{}", Core::now()), None, Body::Notice { level, text });
    core.touch_state();
    ended.len()
}

/// Stop what it left running that kiln took back over: one (its task id), or all of them.
async fn stop_left(s: &Arc<Session>, task: Option<&str>) {
    let pid: Option<u32> = task.and_then(|t| t.strip_prefix(super::survivors::LEFT)).and_then(|p| p.parse().ok());
    let roots: Vec<super::survivors::Ran> = s.left.lock().iter().filter(|r| task.is_none() || Some(r.pid) == pid).cloned().collect();
    if roots.is_empty() {
        return;
    }
    let stopping = roots.clone();
    let _ = crate::rt::blocking(move || stopping.iter().for_each(super::survivors::stop_tree)).await;
    let gone: std::collections::HashSet<u32> = roots.iter().map(|r| r.pid).collect();
    s.left.lock().retain(|r| !gone.contains(&r.pid));
    s.ran.lock().1.retain(|r| !gone.contains(&r.pid));
    let mut core = s.core.lock();
    for t in core.state.tasks.iter_mut().filter(|t| t.id.strip_prefix(super::survivors::LEFT).and_then(|p| p.parse::<u32>().ok()).is_some_and(|p| gone.contains(&p))) {
        t.status = "stopped".to_owned();
        t.ended = Some(Core::now());
    }
    core.touch_state();
}

/// Native Codex subagents whose work kiln never read, in a session that runs another harness now
/// (it switched before kiln read them): their work comes from Codex's own record of their threads,
/// read off the event loop; no Codex is asked. It shows at the next flush.
fn read_unread_children(s: &Arc<Session>) {
    let unread = super::codex::unread_children(&s.core.lock());
    if unread.is_empty() {
        return;
    }
    let home = super::handoff::codex_home(&s.spec.lock().env);
    let s = Arc::clone(s);
    crate::rt::spawn(async move {
        let Ok(read) = crate::rt::blocking(move || super::codex::read_rollouts(&home, unread)).await else { return };
        let mut core = s.core.lock();
        for (thread, records) in read {
            super::codex::child_from_rollout(&mut core, &thread, &super::codex::rollout_turns(&records));
        }
    });
}

fn read_state(core: &mut Core, client: String, read: super::state_view::Read) {
    let empty = serde_json::json!({"t":"reply", "client":client, "value":{"result":null}});
    let envelope = serde_json::to_vec(&empty).map_or(super::state_view::FRAME, |v| v.len());
    let stamp = format!(",\"taken_us\":{}", u64::MAX).len();
    let room = crate::proto::harness_json_room(&core.session_id, super::state_view::FRAME);
    let budget = room.saturating_sub(envelope).saturating_sub(stamp);
    let value = match super::state_view::read(&core.state, &read, budget) {
        Ok(result) => serde_json::json!({"result":result}),
        Err(code) => serde_json::json!({"error":{"code":code}}),
    };
    core.reply(client, value);
}

/// The grant a command it takes gives it, when it gives one (the person's rule, 2026-11-18; docs/agentic.md W6): a mode
/// set by command is how much it may do unasked from now, as kiln records it (`Spec::launched`, `State::launched`). Kiln
/// sends it one only as a person asks (any mode) or as an agent may (no higher than its own grant, its own mode or a
/// child's: `lineage::may_command` refuses the rest before it's sent), so a person's raise is a grant, and one lowered
/// by anyone is the grant from then. What its harness reports of its mode never is. A mode kiln can't place asks.
fn grant_of(kind: &Kind, c: &Command) -> Option<super::lineage::Level> {
    let Command::SetMode { mode } = c else { return None };
    Some(super::lineage::level(kind.id, mode).unwrap_or(super::lineage::Level::Ask))
}

/// The grant permission control `id`, set to `value`, gives session `core` once its adapter has taken it (the person's
/// rule, 2026-11-18; docs/agentic.md W6): Codex's approvals and sandbox name kiln's own mode for the pair, which its
/// adapter computes as it takes them (never Codex's word on it), and an ACP agent's mode option names its mode in its own
/// words; a pair or a word kiln can't place asks. None for a control that sets no permission. Kiln sends one only as a
/// person asks: an agent's is refused before it's sent (`lineage::may_command`), so it's a person's grant, as their
/// `set_mode` is ([`grant_of`]).
pub(super) fn control_grant(kind: &Kind, core: &Core, id: &str, value: Option<&serde_json::Value>) -> Option<super::lineage::Level> {
    let meta = serde_json::to_value(&core.meta).ok();
    if !super::lineage::permission_control(meta.as_ref(), id) {
        return None;
    }
    let placed = match kind.protocol {
        Protocol::CodexAppServer => super::lineage::level(kind.id, &core.state.mode),
        Protocol::Acp(_) => value.and_then(serde_json::Value::as_str).and_then(|v| super::lineage::level(kind.id, v)),
        _ => None,
    };
    Some(placed.unwrap_or(super::lineage::Level::Ask))
}

/// The id and value of the control command `c` sets, when it's one ([`control_grant`] judges it once it's taken).
fn control_set(c: &Command) -> Option<(String, Option<serde_json::Value>)> {
    match c {
        Command::Control { id, value } => Some((id.clone(), value.clone())),
        _ => None,
    }
}

/// Records the grant command `c` gives session `s` ([`grant_of`]) ([`record_grant`]).
fn granted_by(s: &Session, kind: &Kind, c: &Command) {
    if let Some(level) = grant_of(kind, c) {
        record_grant(s, level);
    }
}

/// Records grant `level` in session `s`'s spec (carried as it's restarted, moved or taken up) and its state (which
/// carries it to the server's copy: `Info::apply`), and has its workspace's write policy follow it
/// (`workspace::follow_grant`).
fn record_grant(s: &Session, level: super::lineage::Level) {
    let workspace = {
        let mut spec = s.spec.lock();
        spec.launched = Some(level);
        spec.workspace.clone()
    };
    {
        let mut core = s.core.lock();
        if core.state.launched != Some(level) {
            core.state.launched = Some(level);
            core.touch_state();
        }
    }
    crate::workspace::follow_grant(workspace.as_ref(), level);
}

fn at_state(core: &mut Core, client: String, revision: &str, command: Command, apply: impl FnOnce(&mut Core, Command)) -> bool {
    use super::state_view::Error;
    let id = match &command {
        Command::QueueEdit { id, .. } | Command::QueueRemove { id } | Command::QueueMove { id, .. }
        | Command::QueueSteer { id } | Command::QueueSendNow { id } => Some(id),
        _ => None,
    };
    let check = super::state_view::field_revision(&core.state, "queue").and_then(|current| {
        if current != revision { return Err(Error::Stale) }
        if !id.is_some_and(|id| core.state.queue.iter().any(|q| &q.id == id)) { return Err(Error::InvalidPath) }
        Ok(())
    });
    match check {
        Ok(()) => {
            apply(core, command);
            let revision = super::state_view::field_revision(&core.state, "queue").ok();
            core.reply(client, serde_json::json!({"result":{"type":"applied", "revision":revision}}));
            true
        }
        Err(code) => { core.reply(client, serde_json::json!({"error":{"code":code}})); false },
    }
}

/// The actor is the only queue writer while this awaits its journal CAS. AtState is validated
/// before persistence and again by its normal application seam; admission/status changes do not
/// alter that queue revision. No accepted original is changed by an edit.
async fn journal_edit(s: &Session, files: &Files, command: Command, apply_edit: impl FnOnce(&mut Core, Command)) -> Option<Command> {
    let (mut command, at) = match command {
        Command::AtState { client, revision, command } => (*command, Some((client, revision))),
        command => (command, None),
    };
    let result = async {
        if matches!(command, Command::QueueEdit { .. } | Command::QueueRemove { .. } | Command::QueueMove { .. } | Command::QueueSteer { .. } | Command::QueueSendNow { .. }) && !s.core.lock().input_ready() { return Err(super::state_view::Error::Unreadable); }
        let Command::QueueEdit { id, text, attachments } = &command else { return Ok(None) };
        let (input, queued) = {
            let core = s.core.lock();
            if let Some((_, revision)) = &at
                && super::state_view::field_revision(&core.state, "queue").map_err(|_| super::state_view::Error::Unreadable)? != *revision { return Err(super::state_view::Error::Stale); }
            (core.input.clone(), core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|task| &task.queue)).find(|queued| &queued.id == id).cloned())
        };
        let Some(input) = input else { return Ok(None) };
        let Some(old_lease) = input.controller.lock().lease(id).cloned() else { return Ok(None) };
        // A registered response may already be in this turn's native tool input. Rewriting its
        // body would let proof of the old text consume a newer edit under the same immutable id.
        if old_lease.handoff.is_some() { return Err(super::state_view::Error::Stale); }
        let queued = queued.ok_or(super::state_view::Error::InvalidPath)?;
        let pending = input.inbox.pending(&s.id, id).await.map_err(|_| super::state_view::Error::Unreadable)?.ok_or(super::state_view::Error::Unreadable)?;
        let old_bytes = pending.body_bytes.ok_or(super::state_view::Error::Budget)?;
        let mut current = pending.current_command().ok_or(super::state_view::Error::Unreadable)?.clone();
        let Command::Send { text: words, attachments: current_attachments, .. } = &mut current else { return Err(super::state_view::Error::InvalidPath) };
        *words = text.clone();
        *current_attachments = attachments.clone().unwrap_or(queued.attachments);
        let current = prepare(files, current).await.map_err(|_| super::state_view::Error::Unreadable)?;
        let new_bytes = super::admission::command_bytes(&current).map_err(|_| super::state_view::Error::Budget)?;
        let target = old_lease.bytes.checked_sub(old_bytes).and_then(|base| base.checked_add(new_bytes)).ok_or(super::state_view::Error::Budget)?;
        let lease = {
            let mut controller = input.controller.lock();
            if target > old_lease.bytes && !controller.resize(id, target).map_err(|_| super::state_view::Error::Budget)? { return Err(super::state_view::Error::Budget); }
            let mut lease = controller.lease(id).cloned().ok_or(super::state_view::Error::Unreadable)?;
            // The journal records its planned current size, but shrink cannot release the old
            // queue body's authority until the owner has actually replaced that body.
            lease.bytes = target;
            lease
        };
        let materialized = match &current { Command::Send { attachments, .. } => attachments.clone(), _ => return Err(super::state_view::Error::InvalidPath) };
        if input.inbox.edit_pending(&s.id, id, lease, current).await.is_err() {
            if target > old_lease.bytes { let _ = input.controller.lock().resize(id, old_lease.bytes); }
            return Err(super::state_view::Error::Unreadable);
        }
        if let Command::QueueEdit { attachments, .. } = &mut command { *attachments = Some(materialized); }
        Ok(Some((input, old_lease.message, old_lease.bytes, target)))
    }.await;
    match result {
        Ok(None) => Some(match at { Some((client, revision)) => Command::AtState { client, revision, command: Box::new(command) }, None => command }),
        Ok(Some((input, id, before, after))) => {
            let mut core = s.core.lock();
            let applied = match at {
                Some((client, revision)) => at_state(&mut core, client, &revision, command, apply_edit),
                None if core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|task| &task.queue)).any(|item| item.id == id) => { apply_edit(&mut core, command); true }
                None => false,
            };
            if applied {
                let capacity = {
                    let mut controller = input.controller.lock();
                    match controller.applied_edit(&id, before, after) {
                        Ok(true) => { controller.advertised_ready(input.now_ns()); Some(controller.capacity()) }
                        Ok(false) => None,
                        Err(_) => { let _ = controller.unavailable(); Some(controller.capacity()) }
                    }
                };
                if let Some(capacity) = capacity { core.state.admission = Some(capacity.clone()); core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) }); core.touch_state(); }
            }
            None
        }
        Err(code) => {
            let mut core = s.core.lock();
            if let Some((client, _)) = at { core.reply(client, serde_json::json!({"error":{"code":code}})); }
            else { core.upsert("queue-edit-retained", None, super::model::Body::Notice { level: Level::Error, text: format!("Queue edit was not applied ({code:?}); the previous communication remains retained.") }); }
            core.touch_state();
            drop(core);
            s.input_changed();
            None
        }
    }
}

async fn register_handoff(s: &Session, client: String, revision: String, handoff: String, turn: Option<i64>, ids: Vec<String>, response_digest: String) {
    use super::state_view::Error;
    let result = async {
        if !crate::util::is_id(&handoff) || response_digest.len() != 64 || !response_digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) || turn.is_none() || ids.is_empty() { return Err(Error::InvalidPath); }
        let input = {
            let core = s.core.lock();
            if core.state.turn_started != turn || super::state_view::field_revision(&core.state, "queue")? != revision { return Err(Error::Stale); }
            let mut distinct = std::collections::BTreeSet::new();
            for id in &ids {
                if !distinct.insert(id) || !core.state.queue.iter().any(|queued| &queued.id == id && queued.attachments.is_empty()) { return Err(Error::InvalidPath); }
            }
            core.input.clone().ok_or(Error::Unreadable)?
        };
        let metadata = super::admission::Handoff { id: handoff, turn, digest: response_digest };
        let (leases, newly_registered) = {
            let mut controller = input.controller.lock();
            let newly_registered: Vec<_> = ids.iter().filter(|id| controller.lease(id).is_some_and(|lease| lease.handoff.is_none())).cloned().collect();
            if !controller.register_handoff(&ids, &metadata).map_err(|_| Error::InvalidPath)? { return Err(Error::Budget); }
            let leases: Vec<_> = ids.iter().filter_map(|id| controller.lease(id).cloned()).collect();
            (leases, newly_registered)
        };
        if input.inbox.register_handoff(&s.id, &leases).await.is_err() {
            input.controller.lock().withdraw_handoff(&newly_registered, &metadata);
            return Err(Error::Unreadable);
        }
        input.observe_physical();
        let capacity = { let mut controller = input.controller.lock(); controller.advertised_ready(input.now_ns()); controller.capacity() };
        { let mut core = s.core.lock(); core.state.admission = Some(capacity.clone()); core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) }); core.touch_state(); }
        Ok(super::state_view::field_revision(&s.core.lock().state, "queue").ok())
    }.await;
    let value = match result {
        Ok(revision) => serde_json::json!({"result":{"type":"registered","revision":revision}}),
        Err(code) => serde_json::json!({"error":{"code":code}}),
    };
    s.core.lock().reply(client, value);
}

#[cfg(test)]
mod state_command_tests {
    use super::*;

    fn queued() -> Core {
        let mut core = Core::new();
        core.session_id = "state-command".into();
        core.state.queue.push(super::super::model::QueueItem {
            id: "message".into(), text: "original".into(), at: 0,
            attachments: Vec::new(), overrides: None, reply_to: None,
        });
        core
    }

    #[test]
    fn a_paged_edit_is_checked_by_the_owner_before_the_real_adapter_changes_it() -> anyhow::Result<()> {
        let mut core = queued();
        let mut adapter = super::super::codex::Codex::new(None, None, None, false);
        let revision = super::super::state_view::field_revision(&core.state, "queue")?;
        core.state.queue.first_mut().ok_or_else(|| anyhow::anyhow!("no queue"))?.text = "changed elsewhere".into();
        at_state(&mut core, "stale-edit".into(), &revision,
            Command::QueueEdit { id: "message".into(), text: "stale replacement".into(), attachments: None },
            |core, command| adapter.command(core, command));
        assert_eq!(core.state.queue.first().map(|q| q.text.as_str()), Some("changed elsewhere"));
        assert!(core.take_out().iter().any(|u| matches!(u, Update::Reply { client, value }
            if client == "stale-edit" && value.pointer("/error/code").and_then(serde_json::Value::as_str) == Some("stale"))));

        let revision = super::super::state_view::field_revision(&core.state, "queue")?;
        core.state.status = Status::Running;
        at_state(&mut core, "current-edit".into(), &revision,
            Command::QueueEdit { id: "message".into(), text: "current replacement".into(), attachments: None },
            |core, command| adapter.command(core, command));
        assert_eq!(core.state.queue.first().map(|q| q.text.as_str()), Some("current replacement"));
        let current = super::super::state_view::field_revision(&core.state, "queue")?;
        assert!(core.take_out().iter().any(|u| matches!(u, Update::Reply { client, value }
            if client == "current-edit" && value.pointer("/result/revision").and_then(serde_json::Value::as_str) == Some(current.as_str()))));
        Ok(())
    }

    #[test]
    fn a_detail_reply_fits_the_cap_with_its_stamp_and_wire_envelope() -> anyhow::Result<()> {
        let mut core = queued();
        core.state.queue.first_mut().ok_or_else(|| anyhow::anyhow!("no queue"))?.text = "é\\\"\n".repeat(super::super::state_view::FRAME);
        let read = super::super::state_view::Read {
            revision: super::super::state_view::field_revision(&core.state, "queue")?,
            field: "queue".into(),
            path: vec![super::super::state_view::Step::Id { id: "message".into() }, super::super::state_view::Step::Key { key: "text".into() }],
            offset: 0,
        };
        read_state(&mut core, "viewer".into(), read);
        let reply = core.take_out().into_iter().find(|u| matches!(u, Update::Reply { client, .. } if client == "viewer"))
            .ok_or_else(|| anyhow::anyhow!("no page reply"))?;
        let mut json = serde_json::to_string(&reply)?;
        crate::wire::stamp::put(&mut json, Duration::MAX);
        let bytes = crate::proto::encode(&crate::proto::AgentMsg::Harness { session: core.session_id, json })?;
        assert!(bytes.len() <= super::super::state_view::FRAME);
        Ok(())
    }
}

/// The agent ended: what its harness ran ended with it, and so did what kiln took back over for it
/// (stopped with the rest). Its last state, what an ended agent shows, says so.
fn end_tasks(core: &mut Core) {
    core.end_harness_work();
    for t in core.state.tasks.iter_mut().filter(|t| t.live() && !t.id.starts_with(crate::reach::owned::PREFIX)) {
        t.status = "stopped".to_owned();
        t.ended.get_or_insert_with(Core::now);
    }
    // What it was sent and never finished, or that waited to go, doesn't go now.
    core.drop_unfinished(true);
    core.touch_state();
}

/// Whether a turn is under way once a session's status is `status`: one starts it, its end ends it,
/// and the harness ending or starting again leaves it as it was (a turn cut short stays open).
pub fn turn_open(status: Status, was: bool) -> bool {
    match status {
        Status::Running | Status::Waiting => true,
        Status::Idle => false,
        Status::Starting | Status::Exited | Status::Disconnected | Status::Crashed => was,
    }
}

/// The folder an agent starts in, as this machine knows it: `~` and `~/…` are the home directory
/// of the user kiln runs as (people type them; a process can't `chdir("~")`), nothing means home.
pub fn resolve_cwd(cwd: Option<&str>) -> String {
    let home = crate::os::home_dir();
    match cwd.map(str::trim).filter(|c| !c.is_empty()) {
        None | Some("~") => home.to_string_lossy().into_owned(),
        Some(c) => match c.strip_prefix("~/").or_else(|| c.strip_prefix("~\\")) {
            Some(rest) => home.join(rest).to_string_lossy().into_owned(),
            None => c.to_owned(),
        },
    }
}

/// Start a session; its updates go to `sink`, tagged with its id.
pub fn start(id: String, spec: Spec, sink: impl Into<Sink>, on_change: Arc<dyn Fn() + Send + Sync>, files: Files) -> anyhow::Result<Arc<Session>> {
    start_seeded(id, spec, sink, on_change, files, None)
}

/// Go on with a session this process's previous image handed over ([`Session::hand_over`]): its
/// timeline and state as they were, and its harness process, still running.
pub fn start_handed(id: String, spec: Spec, sink: impl Into<Sink>, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, h: Box<Handed>) -> anyhow::Result<Arc<Session>> {
    start_handed_input(id, spec, sink, on_change, files, h, None)
}

pub(super) fn start_handed_input(id: String, spec: Spec, sink: impl Into<Sink>, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, h: Box<Handed>, input: Option<super::admission::Input>) -> anyhow::Result<Arc<Session>> {
    use base64::Engine as _;
    let kind = Kind::get(&h.kind).ok_or_else(|| anyhow::anyhow!("unknown harness {:?}", h.kind))?;
    let h = *h;
    let mut core = Core::thaw(h.core);
    if let Some(input) = input {
        let _ = input.controller.lock().initial_epoch(core.state.epoch);
        core.input = Some(input);
    }
    let adapter = super::kinds::Adapter::thaw(h.adapter);
    core.input_legacy_flights = adapter.retained_input_ids();
    let adopt = Adopt { process: h.process, adapter, partial: base64::engine::general_purpose::STANDARD.decode(h.partial).unwrap_or_default() };
    begin(id, spec, kind, core, sink.into(), on_change, files, None, Some(adopt))
}

/// Start a session, seeded with what it had on another machine when it moved here.
pub fn start_seeded(id: String, spec: Spec, sink: impl Into<Sink>, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, seed: Option<Seed>) -> anyhow::Result<Arc<Session>> {
    start_seeded_input(id, spec, sink, on_change, files, seed, None)
}

pub(super) fn start_seeded_input(id: String, spec: Spec, sink: impl Into<Sink>, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, seed: Option<Seed>, input: Option<super::admission::Input>) -> anyhow::Result<Arc<Session>> {
    let kind = Kind::get(&spec.kind).ok_or_else(|| anyhow::anyhow!("unknown harness {:?}", spec.kind))?;
    let cwd = resolve_cwd(spec.cwd.as_deref());
    let mut core = Core::new();
    core.state.cwd.clone_from(&cwd);
    core.state.model = spec.model.clone().unwrap_or_default();
    core.state.mode = spec.mode.clone().unwrap_or_default();
    // What it starts at, until its harness says what it applied.
    core.state.effort = spec.effort.clone().unwrap_or_default();
    core.state.speed = spec.speed.clone().unwrap_or_default();
    core.state.harness_session.clone_from(&spec.resume);
    // Moved here: its timeline as it was, then the line saying so.
    let mut items = None;
    let restored = seed.as_ref().is_some_and(|sd| sd.restored);
    if let Some(sd) = seed.as_ref().filter(|_| restored) {
        // Restarted here: its timeline and state as the store kept them, and nothing said of it.
        core.restore(sd.events.clone(), sd.state.clone());
        // Attention plan 01a199e1b177752e84dad5dc990e6a15: an explicit restore
        // from kiln's copy must seed the provider too, not merely the visible timeline.
        items = sd.items.clone();
        core.state.model = spec.model.clone().unwrap_or_default();
        core.state.mode = spec.mode.clone().unwrap_or_default();
        core.harness = Some(kind.name.to_owned());
    } else if let Some(sd) = seed {
        let epoch = sd.start_epoch()?;
        core.adopt(sd.events, sd.state);
        // A new writer of its conversation: what the machine it left still says no longer counts.
        core.state.epoch = epoch;
        core.state.model = spec.model.clone().unwrap_or_default();
        core.state.mode = spec.mode.clone().unwrap_or_default();
        core.harness = Some(kind.name.to_owned());
        let folder = if core.state.cwd == sd.from_cwd { String::new() } else { format!(" (it works in {} here; it was in {})", core.state.cwd, sd.from_cwd) };
        let mut text = if sd.local {
            "Taken over by this machine's newer kiln runner, which replaces the older one — the conversation, its timeline and queue came along".to_owned()
        } else {
            format!("Moved here from {}{folder} — the conversation, its timeline and queue came along", sd.from)
        };
        // Interrupted to move: the turn goes on here, first thing.
        if sd.picks_up {
            text.push_str(", and the turn it was in the middle of goes on here");
            let ask = format!("This conversation just moved here from {}, which interrupted your last turn. Pick up where you left off.", sd.from);
            core.state.queue.insert(0, super::model::QueueItem { id: crate::util::new_id(), text: ask, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None });
        }
        if let Some(n) = &sd.note {
            text.push_str(". ");
            text.push_str(n);
        }
        core.upsert(&format!("harness-switch:moved-{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
        items = sd.items;
        core.state.arriving = sd.synced;
    }
    core.state.reach.clone_from(&spec.reach);
    if let Some(input) = input {
        let _ = input.controller.lock().initial_epoch(core.state.epoch);
        core.input = Some(input);
    }
    named_ahead(&mut core.meta, kind, spec.model.as_deref());
    begin(id, spec, kind, core, sink.into(), on_change, files, items, None)
}

/// Harness `kind`'s lists as this machine knows them, for a session's page to name its settings by
/// before the harness says anything (a new session may wait for room on its machine, then take
/// seconds to start; a switch starts the harness anew): its permission modes, its models (but an
/// ACP agent's), and the effort levels and speeds of the one it runs (`model`; none, its default),
/// as Mission control's composer offered them. What the harness says once it runs takes their place.
fn named_ahead(meta: &mut super::model::Meta, kind: &Kind, model: Option<&str>) {
    let models = super::kinds::models_of(kind.id);
    let runs = match model.filter(|m| !m.is_empty()) {
        Some(id) => models.iter().find(|m| m.id == id),
        None => models.iter().find(|m| m.default).or(models.first()),
    }
    .cloned();
    if meta.modes.is_empty() {
        meta.modes = kind.modes().0;
    }
    if meta.efforts.is_empty() {
        meta.efforts = match runs.as_ref().filter(|m| !m.efforts.is_empty()) {
            Some(m) => m.efforts.iter().map(|e| super::model::ControlOption { id: e.clone(), label: super::model::effort_label(e), description: String::new(), dangerous: false }).collect(),
            None => kind.efforts(),
        };
    }
    if meta.speeds.is_empty() {
        meta.speeds = runs.map(|m| m.speeds).unwrap_or_default();
    }
    // An ACP agent's own list says it can run them: it lists none before it's signed in.
    if meta.models.is_empty() && !matches!(kind.protocol, Protocol::Acp(_)) {
        meta.models = models;
    }
}

/// A session with this core, its task started (`adopt`: going on with a harness process the
/// previous image of this process handed over).
#[allow(clippy::too_many_arguments)]
fn begin(id: String, mut spec: Spec, kind: &'static Kind, mut core: Core, sink: Sink, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, items: Option<Vec<serde_json::Value>>, adopt: Option<Adopt>) -> anyhow::Result<Arc<Session>> {
    let now = crate::util::now_ms();
    core.session_id.clone_from(&id);
    // An agent's start's opening prompt is that agent's words: shown as theirs, not a person's.
    core.agent_opening = spec.parent.as_ref().map(|_| opening_prompt_id(&id));
    core.state.max_subagents = core.state.max_subagents.or(spec.max_subagents);
    // Its grant, as kiln records it (`State::launched`): its spec's, which every mode set by command since has moved.
    core.state.launched = Some(spec.launched_level());
    // It goes to work only with room on its machine (`super::limit`).
    core.room = Some(Arc::clone(&files.room));
    let cwd = core.state.cwd.clone();
    let info = Info {
        start_request: spec.start_request.clone(),
        recovery: RecoverySettings::of(&spec),
        deferred: Default::default(),
        id: id.clone(),
        kind: kind.id.to_owned(),
        kind_name: kind.name.to_owned(),
        target: String::new(),
        name: spec.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| kind.name.to_owned()),
        shell: spec.shell.clone(),
        cwd,
        tree: None,
        created_at: now,
        status: Status::Starting,
        title: String::new(),
        model: String::new(),
        mode: String::new(),
        harness_session: spec.resume.clone(),
        approvals: Vec::new(),
        queued: 0,
        admission: core.state.admission.clone(),
        queue: Vec::new(),
        queue_partial: false,
        queue_revision: None,
        queue_next: None,
        said: Vec::new(),
        tasks_running: 0,
        subagents: Vec::new(),
        cost_usd: 0.0,
        activity: None,
        last_activity: now,
        exit: None,
        goal: String::new(),
        objective: None,
        summary: String::new(),
        doing: None,
        epoch: 0,
        todos_done: 0,
        todos_total: 0,
        files_changed: 0,
        lines_added: 0,
        lines_removed: 0,
        context_pct: None,
        turn_started: None,
        limits: Vec::new(),
        account: None,
        plan: None,
        left_behind: 0,
        reach: spec.reach.clone(),
        pause: None,
        frozen: None,
        perms: None,
        room_wait: None,
        last_turn: None,
        keep_off: false,
        held: None,
        refused: None,
        move_on_limit: false,
        wait_at_limit: false,
        move_plan: Default::default(),
        pause_at: None,
        max_subagents: core.state.max_subagents,
        parent: spec.parent.clone(),
        plan_run: spec.plan_run.clone(),
        experiment: spec.experiment.clone(),
        helper: spec.helper.clone(),
        subagent: spec.subagent,
        variant_of: spec.variant_of.clone(),
        no_bypass: !spec.allow_bypass,
        launched: Some(spec.launched_level()),
        workspace: spec.workspace.clone(),
        isolation: spec.isolation.clone(),
        container: spec.container.clone(),
        agentenv: spec.agentenv.as_ref().map(crate::agentenvs::Brief::of),
        runs: None,
        starts: Vec::new(),
    };
    let (ctl, ctl_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
    // Its environment, out of its spec before anything can record it.
    let agentenv = spec.agentenv.take();
    let s = Arc::new(Session {
        node_controls: Default::default(),
        host: files.host.clone(), fencing: Default::default(), fence_error: Default::default(),
        id,
        spec: Mutex::new(spec),
        created_at: now,
        core: Mutex::new(core),
        info: Mutex::new(info),
        ctl,
        pid: Mutex::new(None),
        turn_open: std::sync::atomic::AtomicBool::new(false),
        ran: Mutex::new((None, Vec::new())),
        left: Mutex::new(Vec::new()),
        moving: Mutex::new(false),
        prompted: std::sync::atomic::AtomicBool::new(false),
        carried: Mutex::new(items.clone()),
        ended: std::sync::atomic::AtomicBool::new(false),
        ended_changed: crate::rt::Changed::new(),
        owned_reach: Mutex::new(std::collections::HashMap::new()),
        agentenv: Mutex::new(agentenv),
    });
    let run = Arc::clone(&s);
    // On the shard that owns it, where its lane runs and its frames are taken (runner-fan): its pipes are served there too
    // (`crate::proc::spawn_duplex_in_pool`, from this task).
    crate::rt::spawn_owner(super::host::owner_shard(&s.id), async move {
        let id = run.id.clone();
        if let Err(p) = std::panic::AssertUnwindSafe(Box::pin(drive(Arc::clone(&run), kind, ctl_rx, sink.clone(), on_change, files, items, adopt))).catch_unwind().await {
            tracing::error!(session = %id, panic = %crate::sup::panic_message(p.as_ref()), "agent session task panicked");
        }
        // Gone, however it ended (it said `Closed`, went on elsewhere or panicked): the last it hands on.
        sink.gone(&id).await;
        // Then ended, all of it handed on: what waits for its end (`close_wait`) goes on.
        run.ended.store(true, Ordering::Release);
        run.ended_changed.notify();
    });
    Ok(s)
}

/// A message for the agent (what a session's inbox takes once, CP-T3.2), not a command to kiln.
pub fn is_message(c: &Command) -> bool {
    matches!(c, Command::Send { .. } | Command::SkillRun { .. })
}

/// Most of what's waiting in a session's channel a move looks at.
const GATHER_MAX: usize = 100_000;

/// A move begins: the session takes no messages from now on, and those it was sent and hasn't taken
/// (still in its channel, or carried while its harness was down) join the end of its queue, in the
/// order they came, to go with it (one for a subagent, its subagent's). Everything else in its
/// channel is held back, for if it stays.
fn gather(s: &Session, ctl_rx: &crate::memory::queue::Receiver<Ctl>, carry: &mut Vec<Command>) -> Vec<Ctl> {
    let mut held = Vec::new();
    let mut waiting = Vec::new();
    {
        let mut moving = s.moving.lock();
        *moving = true;
        // Under the lock no message goes in, so this ends; bounded besides.
        for _ in 0..GATHER_MAX {
            match ctl_rx.try_recv() {
                Ok(Ctl::Cmd(c)) if is_message(&c) => waiting.push(*c),
                Ok(other) => held.push(other),
                Err(_) => break,
            }
        }
    }
    let (carried, rest): (Vec<Command>, Vec<Command>) = std::mem::take(carry).into_iter().partition(is_message);
    *carry = rest;
    let mut core = s.core.lock();
    let before = core.state.queue.len();
    for c in carried.into_iter().chain(waiting) {
        let task = match &c {
            Command::Send { task, .. } => task.clone(),
            _ => None,
        };
        let Some(m) = queued(c) else { continue };
        match task {
            // One for a subagent waits in its queue, which goes with the session, or (one that takes
            // none now) is shown not sent there: never in the agent's own (CP-T3.2, the nineteenth
            // adversarial check's).
            Some(task) if core.state.tasks.iter().any(|t| t.id == task && t.takes.contains(&super::model::SendMode::Queue)) => {
                super::subagent::hold(&mut core, &task, super::model::QueueItem { overrides: None, ..m });
            }
            Some(task) => super::subagent::refuse(&mut core, &task, &m, "it takes no message from kiln now."),
            None => core.state.queue.push(m),
        }
    }
    if core.state.queue.len() != before {
        core.touch_state();
    }
    held
}

/// `c` is `/logout` to Antigravity, which its adapter refuses and never sends (agy-t3code A30).
fn agy_logout(kind: &Kind, c: &Command) -> bool {
    let logout = match c {
        Command::Send { text, attachments, .. } => kiln_ci::agy::account::is_logout(text, attachments.len()),
        Command::SkillRun { name, args, .. } => args.as_deref().is_none_or(|a| a.trim().is_empty()) && kiln_ci::agy::account::is_logout(&format!("/{}", name.trim().trim_start_matches('/')), 0),
        _ => false,
    };
    logout && kind.id == "antigravity"
}

/// A message as it waits in a session's queue.
fn queued(c: Command) -> Option<super::model::QueueItem> {
    let at = Core::now();
    match c {
        Command::Send { id, text, attachments, overrides, reply_to, .. } => Some(super::model::QueueItem { id, text, at, attachments, overrides, reply_to }),
        Command::SkillRun { name, args, id, .. } => {
            let text = match args.filter(|a| !a.trim().is_empty()) {
                Some(a) => format!("/{name} {a}"),
                None => format!("/{name}"),
            };
            Some(super::model::QueueItem { id: id.unwrap_or_else(crate::util::new_id), text, at, attachments: Vec::new(), overrides: None, reply_to: None })
        }
        _ => None,
    }
}

/// The session goes on at `epoch` (epochs only rise): its state says so, sent with its next flush.
async fn progress_promotion(s: &Session, files: &Files) {
    let Some(host) = files.host.as_ref().and_then(std::sync::Weak::upgrade) else { return };
    // Prepare retained originals, or finish partial row/epoch alignment, before
    // flushing callbacks. Ownership stays fenced until their journal effects commit.
    if let Err(error) = host.reconcile_legacy_owner(s).await {
        let mut core = s.core.lock();
        if matches!(error, super::inbox::PromotionError::Invalid { .. } | super::inbox::PromotionError::Stale) && let Some(input) = &core.input { let _ = input.controller.lock().unavailable(); }
        core.upsert("legacy-promotion-held", None, Body::Notice { level: Level::Warn, text: format!("Legacy ownership remains held: {error}") });
        core.touch_state();
        return;
    }
    // A callback already parsed before the owner event commits under its original lease epoch.
    let _ = flush_input(s).await;
    {
        let mut core = s.core.lock();
        if !core.input_stages.is_empty() || !core.input_retained.is_empty() || !core.input_receipts.is_empty() {
            core.upsert("legacy-promotion-held", None, Body::Notice { level: Level::Warn, text: "Legacy ownership remains held until its existing input effects commit. The original work is retained.".into() });
            core.touch_state();
            return;
        }
    }
    if let Err(error) = host.progress_legacy_promotion(s).await {
        let mut core = s.core.lock();
        if matches!(error, super::inbox::PromotionError::Invalid { .. } | super::inbox::PromotionError::Stale) && let Some(input) = &core.input { let _ = input.controller.lock().unavailable(); }
        core.upsert("legacy-promotion-held", None, Body::Notice { level: Level::Warn, text: format!("Legacy ownership remains held: {error}") });
        core.touch_state();
    }
}

async fn raise_epoch(s: &Session, files: &Files, epoch: u64) {
    if s.epoch() >= epoch { return; }
    let Some(input) = s.core.lock().input.clone() else { return };
    if input.inbox.promotion(&s.id).await.ok().flatten().is_some_and(|p| p.to_epoch == epoch) { progress_promotion(s, files).await; }
    else { let mut core = s.core.lock(); let _ = input.controller.lock().unavailable(); core.upsert("legacy-promotion-held", None, Body::Notice { level: Level::Warn, text: "The certified epoch has no matching durable promotion intent; existing work remains retained.".into() }); core.touch_state(); }
}

/// Background work a step asked for.
struct Jobs {
    previews: Vec<super::core::PreviewJob>,
    changes: Vec<super::core::ChangeJob>,
}

fn legacy_effect_waiting_for_original(s: &Session, input: &super::admission::Input, message: &str) -> bool {
    let core = s.core.lock();
    let controller = input.controller.lock();
    let Some((from, _)) = controller.promoting_epochs() else { return false };
    core.state.epoch == from && controller.capacity().epoch == from && controller.lease(message).is_none_or(|lease| lease.epoch == from && lease.token.is_none())
        && (core.input_legacy_flights.iter().any(|flight| flight.id == message)
            || core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|task| &task.queue)).any(|item| item.id == message))
}

async fn legacy_effects_waiting_for_epoch(s: &Session, input: &super::admission::Input, messages: &[String], refusal: &super::inbox::Refusal) -> bool {
    let super::inbox::Refusal::StaleEpoch { session, sent, current } = refusal else { return false };
    if session != &s.id || !messages.iter().all(|message| legacy_effect_waiting_for_original(s, input, message)) || input.controller.lock().promoting_epochs() != Some((*sent, *current)) { return false; }
    matches!(input.inbox.promotion(&s.id).await, Ok(Some(promotion)) if promotion.phase == super::inbox::PromotionPhase::Rebinding && (promotion.from_epoch, promotion.to_epoch) == (*sent, *current))
}

/// Hand out what the core produced: updates to the sink, lines to the process.
async fn flush_input(s: &Session) -> bool {
    let (input, stages, retained, replay, receipts) = {
        let mut core = s.core.lock();
        (core.input.clone(), std::mem::take(&mut core.input_stages), std::mem::take(&mut core.input_retained), std::mem::take(&mut core.input_replay), std::mem::take(&mut core.input_receipts))
    };
    let Some(input) = input else {
        let mut core = s.core.lock();
        core.input_stages.extend(stages);
        core.input_retained.extend(retained);
        core.input_receipts.extend(receipts);
        core.input_replay = replay;
        return core.input_legacy_flights.is_empty();
    };
    if matches!(replay, super::admission::Replay::ProviderReady) {
        let capacity = {
            let mut controller = input.controller.lock();
            if controller.provider_ready().is_err() { let _ = controller.unavailable(); }
            controller.advertised_ready(input.now_ns());
            controller.capacity()
        };
        let mut core = s.core.lock();
        core.state.admission = Some(capacity.clone());
        core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) });
        core.touch_state();
    }
    let mut write_ready = input.controller.lock().writes_ready();
    let mut flight = Vec::new();
    for message in stages {
        let epoch = input.controller.lock().lease(&message).map(|l| l.epoch);
        let Some(epoch) = epoch else {
            if legacy_effect_waiting_for_original(s, &input, &message) { s.core.lock().input_stages.push(message); write_ready = false; }
            continue;
        };
        let staged = input.inbox.stage_pending(&s.id, &message, epoch, super::admission::Stage::ProviderFlight).await;
        if !matches!(&staged, Ok(true)) {
            let deferred = match &staged {
                Ok(false) => legacy_effect_waiting_for_original(s, &input, &message),
                Err(error) => legacy_effects_waiting_for_epoch(s, &input, std::slice::from_ref(&message), error).await,
                _ => false,
            };
            s.core.lock().input_stages.push(message);
            if !deferred { let _ = input.controller.lock().unavailable(); }
            write_ready = false;
        } else {
            flight.push(message);
        }
    }
    if !flight.is_empty() {
        let epoch = s.epoch();
        if let Err(e) = input.inbox.confirm_provider_write(&s.id, epoch).await {
            tracing::warn!(session=%s.id, epoch, error=%e, "provider input remains held until its journal commits");
            s.core.lock().input_stages.extend(flight);
            write_ready = false;
        }
    }
    for message in retained {
        let lease = input.controller.lock().lease(&message).cloned();
        let Some(lease) = lease else { s.core.lock().input_retained.push(message); continue };
        let staged = input.inbox.stage_pending(&s.id, &message, lease.epoch, super::admission::Stage::Carried).await;
        if !matches!(&staged, Ok(true)) {
            let deferred = match &staged {
                Ok(false) => legacy_effect_waiting_for_original(s, &input, &message),
                Err(error) => legacy_effects_waiting_for_epoch(s, &input, std::slice::from_ref(&message), error).await,
                _ => false,
            };
            s.core.lock().input_retained.push(message);
            if !deferred { let _ = input.controller.lock().unavailable(); }
            write_ready = false;
            continue;
        }
        let capacity = { let mut controller = input.controller.lock(); let _ = controller.stage(&message, super::admission::Stage::Carried); controller.capacity() };
        if let Some(token) = lease.token { s.core.lock().out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token, epoch: lease.epoch, cause: super::admission::WaitCause::ConsumptionUnknown, capacity }) }); }
    }
    if matches!(replay, super::admission::Replay::ProviderReady) && write_ready {
        let mut after = None;
        loop {
            let next = input.inbox.pending_next(&s.id, after).await;
            let Ok(Some((key, pending))) = next else { break };
            after = Some(key);
            if pending.disposition.is_some() || pending.lease.stage != super::admission::Stage::Carried || !input.controller.lock().lease(&pending.lease.message).is_some_and(|lease| lease.stage == super::admission::Stage::Carried) { continue; }
            let queued = { let core = s.core.lock(); core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|task| &task.queue)).any(|item| item.id == pending.lease.message) };
            if let Some(command) = pending.current_command() && !queued && s.command(command.clone()) { let _ = input.controller.lock().stage(&pending.lease.message, super::admission::Stage::InCtl); }
        }
    }
    for receipt in receipts {
        let deferred = {
            let core = s.core.lock();
            let controller = input.controller.lock();
            receipt.messages.iter().filter(|message| controller.lease(message).is_none() && core.input_legacy_flights.iter().any(|flight| &flight.id == *message)).cloned().collect::<Vec<_>>()
        };
        let (messages, epoch) = {
            let c = input.controller.lock();
            let messages: Vec<_> = receipt.messages.iter().filter(|message| c.lease(message).is_some()).cloned().collect();
            let epoch = messages.first().and_then(|message| c.lease(message)).map(|lease| lease.epoch);
            (messages, epoch)
        };
        let Some(epoch) = epoch else {
            if !deferred.is_empty() { s.core.lock().input_receipts.push(receipt); write_ready = false; }
            continue;
        };
        let pending = input.inbox.dispose_pending_batch(&s.id, &messages, epoch, &receipt.disposition).await;
        match pending {
            Ok(pending) => {
                if !deferred.is_empty() {
                    s.core.lock().input_receipts.push(super::admission::Receipt { messages: deferred, ..receipt.clone() });
                    write_ready = false;
                }
                let capacity = {
                    let mut c = input.controller.lock();
                    if pending.iter().all(|p| p.disposition == receipt.disposition) {
                        let ids: Vec<_> = pending.iter().map(|p| p.lease.message.as_str()).collect();
                        if c.finish_batch(&ids, receipt.disposition.clone(), receipt.at_ns, receipt.continuously_available).is_err() { let _ = c.unavailable(); }
                    } else {
                        for p in &pending {
                            if c.finish(&p.lease.message, p.disposition.clone(), receipt.at_ns, false).is_err() { let _ = c.unavailable(); }
                        }
                    }
                    c.advertised_ready(input.now_ns());
                    c.capacity()
                };
                input.observe_physical();
                let mut core = s.core.lock();
                core.state.admission = Some(capacity.clone());
                // The durable terminal row is the witness now; retaining this fallback ID
                // would turn a repeated native callback into an unresolvable missing lease.
                core.input_legacy_flights.retain(|flight| !pending.iter().any(|entry| entry.lease.message == flight.id));
                for pending in pending {
                    let Some(token) = pending.lease.token else { continue };
                    let event = match pending.disposition {
                        super::admission::Disposition::Consumed { boundary } => super::admission::FlowEvent::Consumed { token, epoch, boundary, capacity: capacity.clone() },
                        disposition => super::admission::FlowEvent::Disposed { token, epoch, disposition, capacity: capacity.clone() },
                    };
                    core.out.push(Update::MailFlow { event: Box::new(event) });
                }
                core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) });
                core.touch_state();
            }
            Err(super::inbox::CompletionError::MissingOriginal { message }) if legacy_effect_waiting_for_original(s, &input, &message) => {
                write_ready = false;
                s.core.lock().input_receipts.push(receipt);
            }
            Err(super::inbox::CompletionError::Refused(error)) if legacy_effects_waiting_for_epoch(s, &input, &receipt.messages, &error).await => {
                write_ready = false;
                s.core.lock().input_receipts.push(receipt);
            }
            Err(_) => {
                write_ready = false;
                let (tokens, capacity) = { let mut c = input.controller.lock(); let _ = c.unavailable(); (messages.iter().filter_map(|message| c.lease(message).and_then(|l| l.token)).collect::<Vec<_>>(), c.capacity()) };
                let mut core = s.core.lock();
                core.state.admission = Some(capacity.clone());
                core.touch_state();
                core.input_receipts.push(receipt);
                for token in tokens {
                    core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token, epoch, cause: super::admission::WaitCause::SourceUnavailable, capacity: capacity.clone() }) });
                }
            }
        }
    }
    write_ready
}

/// Splices base64-encoded bytes of on-disk images into stdin JSON lines right before writing to
/// the harness process. Blocking: runs on the blocking pool so disk I/O and encoding never stall a
/// `hyper-rt` shard and multi-MB base64 never lives in `State` or `Update::State`.
fn expand_writes(mut writes: Vec<String>, images: Vec<super::core::PendingImage>) -> Vec<String> {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut by_line: std::collections::BTreeMap<usize, Vec<super::core::PendingImage>> = std::collections::BTreeMap::new();
    for img in images {
        by_line.entry(img.write_idx).or_default().push(img);
    }
    for (idx, imgs) in by_line {
        let Some(slot) = writes.get_mut(idx) else { continue };
        let Ok(mut val) = serde_json::from_str::<serde_json::Value>(slot) else { continue };
        for img in imgs {
            let encoded = std::fs::metadata(&img.path)
                .ok()
                .filter(|m| m.len() > 0 && m.len() <= super::host::ATTACHMENT_MAX)
                .and_then(|_| std::fs::read(&img.path).ok())
                .filter(|b| !b.is_empty() && u64::try_from(b.len()).is_ok_and(|n| n <= super::host::ATTACHMENT_MAX))
                .map(|b| b64.encode(b));
            match encoded {
                Some(data) => {
                    if let Some(target) = val.pointer_mut(&img.pointer) {
                        *target = serde_json::Value::String(data);
                    }
                }
                None => {
                    tracing::warn!(path = %img.path, "could not read attached image for harness; substituting text note");
                    let block_ptr = img.pointer.strip_suffix("/source/data").or_else(|| img.pointer.strip_suffix("/data"));
                    if let Some(block) = block_ptr.and_then(|p| val.pointer_mut(p)) {
                        *block = serde_json::json!({"type": "text", "text": "(attached image could not be read from disk)"});
                    }
                }
            }
        }
        if let Ok(line) = serde_json::to_string(&val) {
            *slot = line;
        }
    }
    writes
}

async fn flush(s: &Session, sink: &Sink, stdin: Option<&crate::memory::queue::Sender<Vec<u8>>>) -> Jobs {
    let write_ready = flush_input(s).await;
    let (updates, writes, write_images, previews, changes) = {
        let mut core = s.core.lock();
        let u = core.take_out();
        let (writes, write_images) = core.take_writes_with_images();
        let (writes, write_images) = if write_ready {
            (writes, write_images)
        } else {
            let mut held = Vec::new();
            let mut held_images = Vec::new();
            let mut control = Vec::new();
            let mut control_images = Vec::new();
            let mut held_map = std::collections::HashMap::new();
            let mut ctrl_map = std::collections::HashMap::new();
            for (idx, wire) in writes.into_iter().enumerate() {
                if super::admission::native_input(&wire) {
                    held_map.insert(idx, held.len());
                    held.push(wire);
                } else {
                    ctrl_map.insert(idx, control.len());
                    control.push(wire);
                }
            }
            for mut img in write_images {
                if let Some(&new_idx) = held_map.get(&img.write_idx) {
                    img.write_idx = new_idx;
                    held_images.push(img);
                } else if let Some(&new_idx) = ctrl_map.get(&img.write_idx) {
                    img.write_idx = new_idx;
                    control_images.push(img);
                }
            }
            core.writes = held;
            core.restore_write_images(held_images);
            (control, control_images)
        };
        (u, writes, write_images, std::mem::take(&mut core.previews), core.take_change_jobs())
    };
    if let Some(stdin) = stdin {
        // W20-R01: bridge the current scoped skills at actual delivery, after queueing/holds.
        // The blocking pool reads files; adapters and the runtime shard do no filesystem work.
        let protocol = Kind::get(&s.info.lock().kind).map(|kind| kind.protocol);
        let writes = if let Some(protocol) = protocol.filter(|p| crate::skills::bridge::needed(*p, &writes)) {
            let folder = crate::skills::place::root().join("sessions").join(&s.id);
            let pending = writes.clone();
            let (native, bridge, refresh, told) = {
                let mut core = s.core.lock();
                let told = std::mem::take(&mut core.skill_told).then(|| core.skill_system.clone());
                (core.installed_skill_roots, Arc::clone(&core.skill_bridge), std::mem::take(&mut core.skill_refresh), told)
            };
            let was_told = told.is_some();
            match crate::rt::blocking(move || {
                let mut bridge = bridge.lock();
                if let Some(standing) = told {
                    bridge.told(standing);
                }
                refresh.apply(&mut bridge);
                let delivered = bridge.deliver(&folder, protocol, native, pending);
                let advertised = bridge.advertised();
                (delivered, advertised)
            }).await {
                Ok((delivered, advertised)) => { s.core.lock().skills_delivered(delivered.projections, advertised); delivered.writes }
                Err(_) => { let mut core = s.core.lock(); core.skill_refresh = core.skill_refresh.merge(refresh); core.skill_told |= was_told; writes }
            }
        } else { writes };
        let writes = if write_images.is_empty() {
            writes
        } else {
            crate::rt::blocking(move || expand_writes(writes, write_images)).await.unwrap_or_default()
        };
        for w in writes {
            let mut line = w.into_bytes();
            line.push(b'\n');
            let _ = stdin.send(line).await;
        }
    }
    if !updates.is_empty() {
        let now = crate::util::now_ms();
        s.info.lock().last_activity = now;
        // Its harness wrote: the recorder looks at its record's files once the store has these (consts-audit B3).
        crate::convo::record::active(now);
    }
    for u in updates {
        if sink.send_for(s, u).await.is_err() {
            break;
        }
    }
    Jobs { previews, changes }
}

/// The next chunk from one of the harness's pipes. One already closed never answers again: a
/// closed channel is always ready, so it would be chosen first on every turn of the loop, which
/// would spin without ever yielding (starving every task on its thread, the one that reaps the
/// harness among them) and never see the other pipe close or the process exit.
pub(super) async fn pipe(rx: &crate::memory::queue::Receiver<Vec<u8>>, open: bool) -> Option<Vec<u8>> {
    if open { rx.recv().await.ok() } else { std::future::pending().await }
}

enum Ev {
    InputBudget,
    PromotionJournal,
    Change((String, super::diff::Found)),
    Out(Option<Vec<u8>>),
    Err(Option<Vec<u8>>),
    Ctl(Option<Ctl>),
    Preview(Option<(String, Vec<super::model::FileDiff>)>),
    Exit(Option<i32>),
    Fx(Option<Done>),
    /// The agent-control link its harness is driven over was made, or never will be.
    Linked(Option<kiln_seams::sandbox::Link>),
    Tick,
    /// Headroom has room for work it held (docs/headroom.md).
    Room,
    /// Antigravity's account signs in or out, which stops its processes (agy-t3code A26, A30).
    AccountStop,
    /// Its models or its limits went with it, and the account as it is then (agy-t3code A29, A30).
    AccountGone(kiln_ci::agy::account::Gone, kiln_ci::agy::account::Seen),
}

/// Resolve the epoch in the actor's own turn, after any earlier handover or fence.
fn owned_event(s: &Session, ev: Ev) -> Option<(Ev, Option<futures::channel::oneshot::Sender<bool>>)> {
    if let Ev::Ctl(Some(Ctl::OwnedControl { manager, epoch, command, reply })) = ev {
        if reply.is_canceled() || s.is_moving() || s.epoch() != epoch || !manager.upgrade().is_some_and(|m| m.owned_epoch(&s.id) == Some(epoch)) {
            let _ = reply.send(false);
            return None;
        }
        return Some((Ev::Ctl(Some(Ctl::Cmd(command))), Some(reply)));
    }
    Some((ev, None))
}

/// The agent-control link a boundary's run is driven over (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
/// step 17), awaited once: said once it's made; never, for a process of the machine's.
fn link_made(held: Option<Arc<crate::sandbox::held::Held>>) -> futures::future::Fuse<futures::future::BoxFuture<'static, Option<kiln_seams::sandbox::Link>>> {
    async move {
        match held {
            Some(h) => h.linked().await,
            None => std::future::pending().await,
        }
    }
    .boxed()
    .fuse()
}

async fn input_budget(s: &Session) {
    let input = s.core.lock().input.clone();
    match input {
        Some(input) => input.physical_changed().await,
        None => std::future::pending::<()>().await,
    }
}

fn promotion_pending(s: &Session) -> bool {
    let input = s.core.lock().input.clone();
    input.is_some_and(|input| { let controller = input.controller.lock(); controller.promoting() })
}

async fn promotion_journal(s: &Session) {
    let input = s.core.lock().input.clone();
    match input { Some(input) => input.promotion_journal_changed(&s.id).await, None => std::future::pending().await }
}

fn publish_input_budget(s: &Session) -> bool {
    let mut core = s.core.lock();
    let Some(input) = core.input.clone() else { return false };
    let Some(improved) = input.take_budget_change() else { return false };
    let capacity = { let mut c = input.controller.lock(); if c.budget_changed(improved).is_err() { let _ = c.unavailable(); } c.advertised_ready(input.now_ns()); c.capacity() };
    core.state.admission = Some(capacity.clone());
    core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) });
    core.touch_state();
    improved
}

/// What of a session's pause is kept on disk (`host::Saved`): a change is written there.
type PauseMarks = (Option<(i64, Option<i64>, bool, bool)>, Option<u8>, bool);

fn pause_marks(st: &State) -> PauseMarks {
    (st.pause.as_ref().map(|p| (p.since, p.until, p.auto, p.checkpoint.is_some())), st.pause_at, st.manual_resume)
}

/// What an effect carried out off the event loop came back with.
enum Done {
    /// A run (or a fetch) ended.
    Run { job: String, code: Option<i32>, output: String },
    /// The answer for one client.
    Reply { client: String, value: serde_json::Value },
}

/// Longest a run of the harness's CLI may take.
pub(crate) const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a session waits for its run's exit once its run was told to end, before it reads as ended: a process's ends
/// as it's killed; a container's only once the container, its engine volume and its export are let go
/// (`sandbox::container`), which an engine may take seconds over (Docker Desktop: w-k90-containers' r49, its container
/// still listed after the session read ended), and a session must never read ended while its container is still there
/// (docs/agentic.md W9).
pub(super) fn ended_within(container: bool) -> Duration {
    if container { Duration::from_secs(60) } else { Duration::from_secs(5) }
}

/// Its harness's process, unspawned: Antigravity's from its profile made ready (agy-t3code A1-A9), its
/// run folder kept in `run_dir` to end with it; any other kind's as its kind starts it.
fn launched(kind: &Kind, spec: &Spec, session: &str, agy: Option<anyhow::Result<super::agy_launch::Ready>>, run_dir: &mut Option<super::agy_launch::RunDir>) -> anyhow::Result<std::process::Command> {
    let Some(ready) = agy else { return kind.launch(spec, session) };
    let (process, dir) = ready?.process();
    *run_dir = Some(dir);
    Ok(process)
}

/// agy's session closes before its process does (agy-t3code A34): `session/close` goes where it may, and its answer is
/// waited for, agy's output read meanwhile, for the 10 s that request has (A61).
async fn close_agy(s: &Arc<Session>, sink: &Sink, adapter: &mut super::kinds::Adapter, p: &crate::proc::Duplex, buf: &mut Vec<u8>, scanned: &mut usize) {
    if !adapter.teardown(&mut s.core.lock()) {
        return;
    }
    let _ = flush(s, sink, Some(&p.stdin)).await;
    let within = kiln_ci::agy::wire::timeout_secs("session/close", false).map_or(Duration::ZERO, Duration::from_secs);
    let by = Instant::now() + within;
    while adapter.closing() {
        let Ok(Ok(chunk)) = crate::rt::timeout(by.saturating_duration_since(Instant::now()), p.stdout.recv()).await else { return };
        buf.extend_from_slice(&chunk);
        let mut core = s.core.lock();
        for line in whole_lines(buf, scanned) {
            adapter.line(&mut core, &String::from_utf8_lossy(&line));
        }
    }
}

/// The conversation so far in words, for a session of its own Antigravity starts where the one it had can't be opened
/// again or go on (agy-t3code A33, A40), as a switch carries it in; none with nothing said yet.
fn said_so_far(core: &Core, kind: &Kind) -> Option<Vec<serde_json::Value>> {
    use super::handoff;
    let mut conv = timeline(core.events(), &core.state.todos, &core.state.queue);
    let dropped = handoff::fit(&mut conv, handoff::WORDS_BUDGET);
    if conv.entries.is_empty() && conv.summary.is_none() {
        return None;
    }
    let note = handoff::note(kind.name, &core.state.model, kind.name, &conv.todos, dropped, true);
    Some(vec![serde_json::json!({"type": super::moving::CONTEXT, "text": handoff::as_words(conv, &note, usize::MAX)})])
}

/// A forced stop's wait between SIGTERM and SIGKILL: kiln's 2 s, agy's 1 s (agy-t3code A59).
fn forced_grace(kind: &Kind) -> Duration {
    if kind.id == "antigravity" { kiln_ci::agy::launch::FORCE_KILL_AFTER } else { Duration::from_secs(2) }
}

/// A stop that can't wait: SIGTERM, then SIGKILL 2 s on; agy's own, with its 1 s (agy-t3code A59, W7).
async fn force_stop(p: &mut crate::proc::Duplex, agy: bool) {
    if agy {
        super::agy_launch::stop(p, kiln_ci::agy::launch::Stop::Forced, ended_within(false)).await;
    } else {
        p.terminate(Duration::from_secs(2));
    }
}
/// Most of a run's output handed back.
const RUN_OUTPUT_MAX: usize = 32 * 1024;
/// Largest file a read hands back.
const READ_MAX: u64 = 512 * 1024;
/// How often the adapter gets a tick while the process runs.
const TICK: Duration = Duration::from_secs(5);

/// The slowest start that got ready (its launch to its status first leaving `Starting`: its session
/// open, its first answer) of each harness kind on this machine, as this process saw them: the
/// harness's own start time, which paces its starts again ([`again`]). Learned, never chosen (R03,
/// the person, 2026-11-13); none for a kind none of whose starts has got ready here yet, its cold
/// start, which [`again`] types.
static READY_SLOWEST: std::sync::LazyLock<Mutex<std::collections::HashMap<&'static str, Duration>>> = std::sync::LazyLock::new(Default::default);

/// The slowest start of harness `kind` that got ready on this machine, none before its first.
fn ready_slowest(kind: &str) -> Option<Duration> {
    READY_SLOWEST.lock().get(kind).copied()
}

/// A start of harness `kind` got ready after `took`: its slowest is at least that.
fn ready_took(kind: &'static str, took: Duration) {
    let mut slowest = READY_SLOWEST.lock();
    let was = slowest.entry(kind).or_insert(took);
    *was = (*was).max(took);
}

/// What kiln's restart rule reads of a harness's run that ended, nobody ending the agent: the
/// evidence it decides by (docs/agents.md, "An agent lives until it's ended").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Ran {
    /// Its process started at all.
    launched: bool,
    /// It got ready: its status left `Starting` (its session open, its first answer).
    ready: bool,
    /// kiln started it again by itself after its run before ended (not a person's restart or
    /// message).
    again: bool,
    /// That start again was to pick up a turn its end cut short.
    picking_up: bool,
    /// It ended part-way through a turn.
    cut: bool,
    /// A turn of its ended in this run.
    turned: bool,
}

impl Ran {
    /// Its status is `status` now: the first that is neither `Starting` nor an end makes it ready,
    /// and its start's time (`took`; none for a run taken over, which isn't a start) its kind's
    /// record here.
    fn saw(&mut self, status: Status, kind: &'static str, took: Option<Duration>) {
        if !self.ready && matches!(status, Status::Idle | Status::Running | Status::Waiting) {
            self.ready = true;
            if let Some(took) = took {
                ready_took(kind, took);
            }
        }
    }
}

/// The turn its harness's end cut short, first in its queue, to be picked up as it starts again.
fn queue_pick_up(core: &mut Core) {
    if core.state.queue.first().is_some_and(|q| q.text == PICK_UP) {
        return;
    }
    let now = Core::now();
    core.state.queue.insert(0, super::model::QueueItem { id: format!("{}again-{now}", super::core::KEEP_ID), text: PICK_UP.to_owned(), at: now, attachments: Vec::new(), overrides: None, reply_to: None });
}

/// What kiln does once a harness's run ended ([`again`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Again {
    /// It starts again after this wait.
    After(Duration),
    /// It waits for a person (a restart or a message), for this reason.
    Halt(Halt),
}

/// Why kiln stopped starting a harness again by itself: each a lack of progress its record shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    /// Its process never started (its program is missing): the start's own error says why.
    NeverLaunched,
    /// kiln started it again after it ended, and that start ended before it was ready too.
    NeverReady,
    /// kiln started it again to pick up a turn its end cut short, and it ended part-way through a
    /// turn again, no turn ending in between.
    CutAgain,
}

/// kiln's per-run restart rule (R03: every per-run decision comes from the harness's own record).
/// A run that got ready made progress, however soon it ended, and so did one a person asked for; a
/// start again of kiln's own that ends before ready, or that ends part-way through the turn it
/// picked up with no turn ended, made none and halts immediately (`Again::Halt`). The wait before
/// a start again is the slowest start of its kind that got ready here (`slowest`), so starts never
/// come faster than the harness can get ready; with none yet (cold start), there is no wait.
///
/// When `again()` returns `Again::After(wait)`, the session loop additionally applies the opt-out
/// `[agent] auto_recover` setting and the bounded sliding-window [`RecoveryBreaker`]
/// (`RECOVERY_MAX_ATTEMPTS = 3` automatic recoveries per `RECOVERY_WINDOW = 10m`, automatically
/// resetting after `RECOVERY_HEALTHY_RESET = 2m` of healthy uptime or any manual
/// `Restart`/`Reset`/`ForceStop`/message) as a safety backstop against chronic rapid crash loops
/// where a harness repeatedly gets ready and immediately dies.
fn again(ran: Ran, slowest: Option<Duration>) -> Again {
    if !ran.launched {
        Again::Halt(Halt::NeverLaunched)
    } else if ran.again && !ran.ready {
        Again::Halt(Halt::NeverReady)
    } else if ran.again && ran.picking_up && ran.cut && !ran.turned {
        Again::Halt(Halt::CutAgain)
    } else {
        Again::After(slowest.unwrap_or(Duration::ZERO))
    }
}

/// Sliding-window duration for automatic crash recovery (`RecoveryBreaker`): 10 minutes.
pub(crate) const RECOVERY_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Maximum automatic recovery attempts within [`RECOVERY_WINDOW`] before tripping the breaker.
pub(crate) const RECOVERY_MAX_ATTEMPTS: usize = 3;
/// Healthy uptime required to reset [`RecoveryBreaker`] automatically: 2 minutes.
pub(crate) const RECOVERY_HEALTHY_RESET: Duration = Duration::from_secs(2 * 60);

static AUTO_RECOVER_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Process-wide `[agent] auto_recover` toggle synchronized from `Config::auto_recover()`.
pub(crate) fn set_auto_recover_enabled(enabled: bool) {
    AUTO_RECOVER_ENABLED.store(enabled, std::sync::atomic::Ordering::Release);
}

/// Whether automatic harness recovery on unexpected exit is currently enabled.
pub(crate) fn auto_recover_enabled() -> bool {
    AUTO_RECOVER_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryDecision {
    Allow { attempt: usize, max: usize },
    Tripped { newly_tripped: bool, attempts: usize },
}

#[derive(Debug, Clone, Default)]
struct BreakerEntry {
    attempts: std::collections::VecDeque<Instant>,
    healthy_since: Option<Instant>,
    tripped: bool,
    last_reason: Option<String>,
}

/// Bounded sliding-window crash-loop circuit breaker shared by `session.rs` (`Ev::Exit`) and
/// `registry.rs` (`auto_recover_loop`): max 3 attempts per 10 minutes, reset on manual Restart
/// or after 2 minutes of healthy uptime.
#[derive(Debug, Clone, Default)]
pub(crate) struct RecoveryBreaker {
    entries: std::collections::HashMap<String, BreakerEntry>,
}

impl RecoveryBreaker {
    /// Record that session `id` is healthy at `now`; once healthy for at least
    /// [`RECOVERY_HEALTHY_RESET`] (2 min), removes `id` from `entries` so prior attempts,
    /// tripped state, and tracking memory are completely cleared.
    pub(crate) fn note_healthy(&mut self, id: &str, now: Instant) {
        let should_remove = {
            let Some(entry) = self.entries.get_mut(id) else {
                return;
            };
            let since = *entry.healthy_since.get_or_insert(now);
            now.saturating_duration_since(since) >= RECOVERY_HEALTHY_RESET
        };
        if should_remove {
            self.entries.remove(id);
        }
    }

    /// Clear `healthy_since` for `id` on any non-healthy state transition (crash, exit, halt,
    /// disconnect, pause/freeze) so dead or paused downtime never counts toward
    /// [`RECOVERY_HEALTHY_RESET`].
    pub(crate) fn note_unhealthy(&mut self, id: &str) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.healthy_since = None;
        }
    }

    /// Record the last recovery failure reason for `id` so a breaker trip notice can explain why.
    pub(crate) fn note_failure(&mut self, id: &str, reason: String) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.last_reason = Some(reason);
        }
    }

    /// The last recorded recovery failure reason for `id`, if any.
    pub(crate) fn last_reason(&self, id: &str) -> Option<&str> {
        self.entries.get(id).and_then(|e| e.last_reason.as_deref())
    }

    /// Record an automatic recovery attempt for `id` at `now`, returning whether it is allowed
    /// or the sliding-window breaker has tripped.
    pub(crate) fn try_attempt(&mut self, id: &str, now: Instant) -> RecoveryDecision {
        let entry = self.entries.entry(id.to_owned()).or_default();
        if let Some(since) = entry.healthy_since.take()
            && now.saturating_duration_since(since) >= RECOVERY_HEALTHY_RESET
        {
            entry.attempts.clear();
            entry.tripped = false;
            entry.last_reason = None;
        }
        while let Some(&front) = entry.attempts.front() {
            if now.saturating_duration_since(front) >= RECOVERY_WINDOW {
                entry.attempts.pop_front();
            } else {
                break;
            }
        }
        if entry.attempts.len() < RECOVERY_MAX_ATTEMPTS {
            entry.tripped = false;
        }
        if entry.attempts.len() >= RECOVERY_MAX_ATTEMPTS {
            let newly_tripped = !entry.tripped;
            entry.tripped = true;
            return RecoveryDecision::Tripped { newly_tripped, attempts: entry.attempts.len() };
        }
        entry.attempts.push_back(now);
        RecoveryDecision::Allow { attempt: entry.attempts.len(), max: RECOVERY_MAX_ATTEMPTS }
    }

    /// Reset the breaker for `id` (called on manual Restart / ForceStop / Reset or session close).
    pub(crate) fn reset(&mut self, id: &str) {
        self.entries.remove(id);
    }

    /// True if `id`'s breaker is currently tripped at `now`.
    #[cfg(test)]
    pub(crate) fn is_tripped(&self, id: &str, now: Instant) -> bool {
        self.entries.get(id).is_some_and(|e| {
            e.tripped
                && e.attempts.iter().filter(|&&t| now.saturating_duration_since(t) < RECOVERY_WINDOW).count() >= RECOVERY_MAX_ATTEMPTS
        })
    }

    /// True if `id` currently has tracked crash-loop history.
    pub(crate) fn is_tracked(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }
}

/// The words that say kiln stopped starting a harness again after its end ([`halt_words`]): its end is final until a
/// person restarts it or sends it a message, so a waiter reading kiln's word on it waits no longer.
pub const STOPPED_STARTING: &str = "so kiln stopped starting it again";

/// Why kiln stopped starting a harness again, in words, `how` how its process ended and
/// `slowest` the slowest start of its kind that got ready here.
fn halt_words(halt: Halt, how: &str, slowest: Option<Duration>) -> Option<String> {
    let record = match slowest {
        Some(d) => format!("its kind's slowest start that got ready on this machine took {} ms", d.as_millis()),
        None => "none of its kind's starts on this machine has got ready yet".to_owned(),
    };
    match halt {
        Halt::NeverLaunched => None,
        Halt::NeverReady => Some(format!("Its process ended before it was ready ({how}) after kiln started it again, {STOPPED_STARTING}: a start that never gets ready makes no progress ({record}). Send a message or restart it.")),
        Halt::CutAgain => Some(format!("Its process ended ({how}) part-way through the turn kiln started it again to pick up, no turn ending in between, {STOPPED_STARTING}: that turn makes no progress. Send a message or restart it.")),
    }
}
/// What an agent is told when its process ended part-way through a turn and started again.
const PICK_UP: &str = "Your process ended part-way through your last turn, and kiln started it again: your conversation is as it was. Pick up where you left off.";

/// How a harness's process ended, in words: its exit code, and the signal one past 128 stands for.
fn ended_how(code: Option<i32>) -> String {
    let signal = |n: i32| match n {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        9 => "SIGKILL".to_owned(),
        15 => "SIGTERM".to_owned(),
        n => format!("signal {n}"),
    };
    match code {
        None => "a signal ended it".to_owned(),
        Some(c) if (129..160).contains(&c) => format!("exit {c}: {} from outside it", signal(c - 128)),
        Some(c) => format!("exit {c}"),
    }
}

/// Completes when headroom has room for this session's held work: only while it holds some (so
/// sessions with nothing waiting don't wake for it).
async fn held_room(core: &Mutex<Core>) {
    // Listening before looking: room given between the look and the wait isn't missed.
    let room = crate::headroom::room();
    let (queued, held, granted) = {
        let c = core.lock();
        let queued = !c.state.queue.is_empty();
        (queued, crate::headroom::held(&c.session_id), queued && crate::headroom::take_grant(&c.session_id))
    };
    if queued && granted {
        // Let in (perhaps before this looked): its queue goes now, once.
    } else if queued && held {
        room.await;
        let c = core.lock();
        if !c.state.queue.is_empty() {
            crate::headroom::take_grant(&c.session_id);
        }
    } else {
        futures::future::pending::<()>().await;
    }
}
/// How long a take-over waits for the session it takes over to end.
const TAKEOVER_WAIT: Duration = Duration::from_secs(15);
/// How long a session taken over from outside kiln has to quit before it is killed.
const TAKEOVER_QUIT: Duration = Duration::from_secs(10);

/// Most of a task's output returned at once, and the tail returned without an offset.
const TASK_READ_MAX: u64 = 256 * 1024;
const TASK_TAIL: u64 = 64 * 1024;

/// Codex's child messages and tool results are kept with the parent's events, not in Claude's
/// task files or the terminal byte buffer. Project only this child's output; neither its
/// assignment nor a parent's, sibling's or descendant's messages belong in this view.
/// History reads can replace earlier items, so byte offsets cannot safely append snapshots.
pub(super) fn codex_task_output(core: &Core, task: &Task) -> serde_json::Value {
    use super::core::TaskOutput;
    use super::model::{Body, OUTPUT_MAX, clip_middle};
    use serde_json::json;

    let mut output = TaskOutput::default();
    let mut summary_seen = false;
    let mut truncated = false;
    let mut add = |text: &str| {
        if !text.trim().is_empty() {
            if output.total > 0 {
                output.append(b"\n\n");
            }
            output.append(text.as_bytes());
        }
    };
    if let Some(parent) = task.tool_id.as_deref() {
        let prefix = format!("child:{}:", task.id);
        // A batch spawn may give siblings the same parent tool; the child thread is also
        // part of every Codex event id, so that cannot mix their output.
        for event in core.events().filter(|e| e.parent.as_deref() == Some(parent) && e.id.starts_with(&prefix)) {
            match &event.body {
                Body::Assistant { text, .. } => {
                    summary_seen |= task.summary.as_deref().is_some_and(|s| s == text || s == clip_middle(text, OUTPUT_MAX).0);
                    add(text);
                }
                Body::Tool(tool) => {
                    if let Some(text) = tool.output.as_deref().filter(|s| !s.trim().is_empty()) {
                        add(&format!("{}\n{text}", tool.title));
                        truncated |= tool.truncated;
                    }
                }
                Body::Notice { text, .. } => add(text),
                _ => {}
            }
        }
    }
    // Completed children can outlive the bounded timeline, or report a result before their
    // history is available. Keep that result readable without inventing a transcript.
    if !summary_seen && let Some(summary) = task.summary.as_deref() {
        add(summary);
    }
    if output.total == 0 && !task.live() {
        return json!({"error": "No readable output has been received from this Codex subagent.", "live": false});
    }
    let (bytes, offset, skipped) = output.since(output.total.saturating_sub(TASK_TAIL));
    json!({"data": String::from_utf8_lossy(&bytes), "offset": offset, "live": task.live(),
        "truncated": truncated || skipped || output.total > TASK_TAIL, "reset": true, "pending": output.total == 0})
}

/// Where Claude Code streams a task's output while it lives: `<tmp>/<cwd as a name>/<session>/
/// tasks/<task>.output`, `<tmp>` being `CLAUDE_CODE_TMPDIR` or the system's `claude-<uid>`.
fn claude_task_file(env: &[(String, String)], cwd: &str, session: Option<&str>, task: &str) -> Option<String> {
    let session = session.filter(|s| !s.is_empty() && !s.contains(['/', '\\']))?;
    if task.is_empty() || task.contains(['/', '\\', '.']) {
        return None;
    }
    let root = env
        .iter()
        .rev()
        .find(|(k, _)| k == "CLAUDE_CODE_TMPDIR")
        .map(|(_, v)| std::path::PathBuf::from(v))
        .or_else(|| std::env::var_os("CLAUDE_CODE_TMPDIR").map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("claude-{}", crate::os::uid())));
    let dir: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    Some(root.join(dir).join(session).join("tasks").join(format!("{task}.output")).to_string_lossy().into_owned())
}

/// A file's bytes after `since` (its tail without one, the start again when it shrank below
/// `since`), at most `TASK_READ_MAX`: (text, the offset after them, whether older bytes were
/// skipped). None when it cannot be read. Blocking.
fn read_tail(p: &std::path::Path, since: Option<u64>) -> Option<(String, u64, bool)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    let want = match since {
        Some(s) if s <= len => s,
        Some(_) => 0,
        None => len.saturating_sub(TASK_TAIL),
    };
    let start = want.max(len.saturating_sub(TASK_READ_MAX));
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf).ok()?;
    Some((String::from_utf8_lossy(&buf).into_owned(), start + buf.len() as u64, start > want || (since.is_none() && start > 0)))
}

/// The whole lines `buf` holds now, taken out of it in order, each however long: a harness's line
/// is one whole word of its protocol, never cut or dropped. (Until 2026-11-13 a line past 32 MiB was
/// thrown away: a resumed Codex thread's `thread/turns/list` answer was, so its request stayed
/// pending, the session never took its queue again, and the rest of that line was read as a line of
/// its own.) `scanned`: how much of `buf` is known to hold no newline, so a long line that comes in
/// pieces is searched once, not once a piece.
pub(super) fn whole_lines(buf: &mut Vec<u8>, scanned: &mut usize) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let (mut taken, mut at) = (0usize, (*scanned).min(buf.len()));
    while let Some(nl) = buf.get(at..).and_then(|rest| rest.iter().position(|b| *b == b'\n')) {
        let end = at.saturating_add(nl).saturating_add(1);
        lines.push(buf.get(taken..end).map(<[u8]>::to_vec).unwrap_or_default());
        (taken, at) = (end, end);
    }
    buf.drain(..taken.min(buf.len()));
    *scanned = buf.len();
    lines
}

async fn end_fenced_group(group: &crate::os::contain::Group) -> anyhow::Result<()> {
    // Finish this session's cleanup before another provider can reuse its containment group.
    let group = group.clone();
    crate::rt::blocking(move || {
        group.kill();
        anyhow::ensure!(
            !group.pids().into_iter().any(|pid| crate::os::proc::started_at(pid).is_some()),
            "the old provider still has live containment group members"
        );
        group.remove();
        Ok::<(),anyhow::Error>(())
    }).await?
}

async fn retry_provider_fence(s: &Session, ctl: &crate::memory::queue::Receiver<Ctl>, error: anyhow::Error) -> bool {
    if let Some(report) = s.fence_error.lock().take() { let _ = report.send(format!("{error:#}")); }
    // Retain the original handle, discard provider work and wait for the next explicit attempt.
    loop {
        match ctl.recv().await {
            Ok(Ctl::LetGo | Ctl::Close | Ctl::Archive) => return true,
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
}

/// An ending agent's group of processes, after `after` (its harness's time to stop): whatever is
/// still in it ended at once, then the group removed.
#[allow(clippy::disallowed_methods)] // (e) a picked grace before it acts
fn end_group(g: crate::os::contain::Group, after: Duration) {
    crate::rt::spawn(async move {
        crate::rt::sleep(after).await;
        let _ = crate::rt::blocking(move || {
            g.kill();
            for _ in 0..20 {
                if g.pids().is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            g.remove();
        })
        .await;
    });
}

/// The processes under `root`, newest first: (pid, command line). Blocking.
fn descendants(root: u32) -> Vec<(u32, Vec<String>)> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always).without_tasks());
    let mut kids: std::collections::HashMap<Pid, Vec<Pid>> = std::collections::HashMap::new();
    for (pid, p) in sys.processes() {
        if let Some(parent) = p.parent() {
            kids.entry(parent).or_default().push(*pid);
        }
    }
    let mut out: Vec<(u64, u32, Vec<String>)> = Vec::new();
    let mut todo = vec![Pid::from_u32(root)];
    let mut seen = std::collections::HashSet::new();
    while let Some(p) = todo.pop() {
        for c in kids.get(&p).into_iter().flatten() {
            if seen.insert(*c) {
                todo.push(*c);
                if let Some(proc_) = sys.process(*c) {
                    out.push((proc_.start_time(), c.as_u32(), proc_.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect()));
                }
            }
        }
    }
    out.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    out.into_iter().map(|(_, pid, cmd)| (pid, cmd)).collect()
}

/// Stop the newest process under `root` that runs `command` (its command line, or the last
/// argument of a `shell -c` one), with what it started: whether one was found. Blocking.
fn kill_command(root: u32, command: &str) -> bool {
    let want = command.trim();
    if want.is_empty() {
        return false;
    }
    let all = descendants(root);
    let found = all.iter().find(|(_, cmd)| cmd.join(" ") == want || cmd.last().is_some_and(|a| a.trim() == want));
    let Some((pid, _)) = found else { return false };
    let mut pids: Vec<u32> = vec![*pid];
    pids.extend(descendants(*pid).into_iter().map(|(p, _)| p));
    crate::os::stop_processes(&pids, Some(root), Duration::from_secs(2));
    true
}

/// Wait (up to `wait`) for `pid` to be gone: whether it is.
#[allow(clippy::disallowed_methods)] // (e) polls a child process's state; its exit (pidfd, waitpid on the reactor) would tell
async fn gone(pid: u32, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    while crate::os::pid_alive(pid) {
        if Instant::now() >= end {
            return false;
        }
        crate::rt::sleep(Duration::from_millis(200)).await;
    }
    true
}

/// A take-over waits for the process it takes over to end (its terminal is being closed, or with
/// `takeover_stop` kiln ends it): an error to show when it has not, `None` once it is gone (and
/// the spec forgets it).
async fn takeover_ready(s: &Session, sink: &Sink, wait: Duration) -> Option<String> {
    let (pid, stop, kind) = {
        let sp = s.spec.lock();
        (sp.takeover_pid?, sp.takeover_stop, sp.kind.clone())
    };
    // Only the harness it was found as: never whatever has since been given its pid.
    let stop = stop && crate::aisessions::runs(pid, &kind);
    // Said in the session's state, not its timeline (which its history fills once it is free).
    let waiting = stop || crate::os::pid_alive(pid);
    if waiting {
        {
            let mut core = s.core.lock();
            core.state.doing = Some(if stop {
                format!("Ending the session it takes over (process {pid})")
            } else {
                format!("Waiting for the session it takes over (process {pid}) to end")
            });
            core.touch_state();
        }
        flush(s, sink, None).await;
    }
    // Asked to quit first (it keeps its conversation); killed, with what it started, if it won't.
    if stop && !(crate::aisessions::end(pid, false) && gone(pid, TAKEOVER_QUIT).await) {
        crate::aisessions::end(pid, true);
    }
    let free = gone(pid, wait).await;
    if waiting {
        let mut core = s.core.lock();
        core.state.doing = None;
        core.touch_state();
    }
    if free {
        let mut sp = s.spec.lock();
        sp.takeover_pid = None;
        sp.takeover_stop = false;
        return None;
    }
    Some(format!("The session found running as process {pid} has not ended, so kiln did not start a second one beside it. Quit it, then restart this agent."))
}

impl Done {
    fn apply(self, adapter: &mut super::kinds::Adapter, core: &mut Core) {
        match self {
            Self::Run { job, code, output } => adapter.run_done(core, &job, code, &output),
            Self::Reply { client, value } => core.reply(client, value),
        }
    }
}

/// Carry out what the adapter asked for. A branch starts another session; runs, reads and fetches
/// go off the event loop and come back on `done`. A restart is the caller's: its point (the
/// harness's own resume point, if any) is returned.
/// What a session's effects ask of the loop that runs its harness.
#[derive(Default)]
struct Asked {
    /// Start it again, going back to the event named, if any.
    restart: Option<Option<String>>,
    /// Stop its process: by force, or as a close does (agy-t3code A59).
    stop: Option<bool>,
}

fn effects(s: &Arc<Session>, kind: &'static Kind, files: &Files, done: &crate::memory::queue::Sender<Done>, boundary: Option<&Arc<crate::sandbox::held::Held>>) -> Asked {
    let effects = std::mem::take(&mut s.core.lock().effects);
    let mut asked = Asked::default();
    let host_ref = files.host.as_ref().and_then(std::sync::Weak::upgrade);
    let homes_root = host_ref.as_ref().and_then(|h| h.homes().map(std::path::Path::to_path_buf));
    for e in effects {
        match e {
            super::core::Effect::Branch { resume, resume_at } => {
                let mut b = s.resume_spec();
                b.resume = Some(resume);
                b.resume_at = resume_at;
                b.fork = true;
                let name = format!("{} (branch)", s.info().name);
                b.name = Some(name.clone());
                let started = (files.spawn)(b);
                super::goback::branched(&mut s.core.lock(), &name, started);
            }
            super::core::Effect::Restart { resume_at } => asked.restart = Some(resume_at),
            super::core::Effect::Stop { force } => asked.stop = Some(asked.stop.unwrap_or(false) || force),
            super::core::Effect::AgyFiles { job, work } => {
                let tx = done.clone();
                let dir = files.dir.clone();
                crate::rt::spawn(async move {
                    let output = crate::rt::blocking(move || work.run(&dir)).await.unwrap_or_else(|e| serde_json::json!({"error": {"code": -32603, "message": format!("{e:#}")}}).to_string());
                    let _ = tx.send(Done::Run { job, code: Some(0), output }).await;
                });
            }
            // The go-back a harness without one gets from kiln (`harness::goback`): the store's
            // timeline truncates, its transcript seeds a branch, the workspace's checkpoint
            // (a hidden ref) restores its files.
            super::core::Effect::GoBack { op, event } => {
                match op {
                    super::core::GoBackOp::Fork | super::core::GoBackOp::Branch => {
                        let mut b = s.resume_spec();
                        // No native resume: the branch is seeded with the conversation in words.
                        b.resume = None;
                        b.resume_at = None;
                        b.fork = false;
                        let name = format!("{} (branch)", s.info().name);
                        b.name = Some(name.clone());
                        b.prompt = Some(super::goback::branch_prompt(&s.core.lock(), if op == super::core::GoBackOp::Branch { Some(event.as_str()) } else { None }));
                        let started = (files.spawn)(b);
                        super::goback::branched(&mut s.core.lock(), &name, started);
                    }
                    _ => {
                        let unmounted_slates = crate::workspace::is_unmounted(s.spec.lock().workspace.as_ref());
                        let mut core = s.core.lock();
                        let (at, words) = match core.get(&event) {
                            Some(e) => (e.at, match &e.body { super::model::Body::User { text, .. } => super::model::clip_middle(text.trim(), 80).0, _ => String::new() }),
                            None => continue,
                        };
                        let cwd = core.state.cwd.clone();
                        // The workspace goes back to the checkpoint the prompt's own moment made.
                        // P1-6: never run host-repo git checkout when the session works in an
                        // unmounted Slates volume (would clobber the user's host repository).
                        let did = if unmounted_slates {
                            "file checkpoints aren't supported on an unmounted Slates workspace volume".to_owned()
                        } else if cwd.is_empty() {
                            "the folder isn't known".to_owned()
                        } else {
                            super::goback::restore_files(&cwd, &s.id, at)
                        };
                        if op == super::core::GoBackOp::RewindFiles {
                            super::goback::notice(&mut core, super::model::Level::Info, format!("Restored files to \"{words}\": {did}."));
                        } else {
                            // The process can't come back at the point natively: it starts over
                            // and the truncated conversation is said to it (the store keeps the
                            // record of what went).
                            core.truncate_from(&event);
                            let transcript = super::goback::seed_prompt(&core, None);
                            let keep: std::collections::HashSet<String> = core.events().map(|e| e.id.clone()).collect();
                            core.state.delivery.retain(|k, _| keep.contains(k));
                            core.state.harness_session = None;
                            s.spec.lock().resume = None;
                            core.state.queue.insert(0, super::model::QueueItem { id: crate::util::new_id(), text: format!("The conversation was rewound here. What it is now:\n\n{transcript}\n\nGo on from the last message."), at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None });
                            super::goback::notice(&mut core, super::model::Level::Info, format!("Rewound to \"{words}\": {did}. The agent starts again with the conversation up to here."));
                            asked.restart = Some(None);
                        }
                        core.touch_state();
                    }
                }
            }
            super::core::Effect::AllowBypass => s.spec.lock().allow_bypass = true,
            super::core::Effect::Run { job, args } => {
                let mut spec = s.spec.lock().clone();
                // Its harness's own CLI runs as its harness does: with its environment.
                spec.agentenv = s.agentenv.lock().clone();
                let tx = done.clone();
                // In a microVM: execute the harness CLI inside the live microVM via Hex `exec_member`
                // when a live boundary + runtime exist; otherwise answer from the image's own record
                // (`in_microvm_alone`), never running the host's CLI.
                if let Some(isolation) = &spec.isolation {
                    let vm_id = boundary.and_then(|b| b.id());
                    let vms = host_ref.as_ref().and_then(|h| h.microvm());
                    let cwd = s.core.lock().state.cwd.clone();
                    let fallback_kind = spec.kind.clone();
                    let fallback_image = isolation.image.clone();
                    let prog = kind.program.to_owned();
                    crate::rt::spawn(async move {
                        let (code, output) = if let (Some(vm), Some(vms)) = (vm_id, vms) {
                            let guest_cwd = crate::sandbox::isolated::guest_path(&cwd).ok();
                            let mut full = Vec::with_capacity(args.len().saturating_add(1));
                            full.push(prog);
                            full.extend(args.iter().cloned());
                            match vms.exec(&vm, full, guest_cwd, RUN_TIMEOUT, RUN_OUTPUT_MAX).await {
                                Ok((c, out)) => (c, super::model::clip_middle(out.trim(), RUN_OUTPUT_MAX).0),
                                Err(_) => in_microvm_alone(&fallback_kind, fallback_image.as_deref(), &args),
                            }
                        } else {
                            in_microvm_alone(&fallback_kind, fallback_image.as_deref(), &args)
                        };
                        let _ = tx.send(Done::Run { job, code, output }).await;
                    });
                    continue;
                }
                let cwd = s.core.lock().state.cwd.clone();
                if !cwd.is_empty() {
                    spec.cwd = Some(cwd);
                }
                crate::rt::spawn(async move {
                    let (code, output) = match kind.cli(&spec, &args) {
                        Err(e) => (None, format!("{e:#}")),
                        Ok(cmd) => match crate::proc::output(cmd, RUN_TIMEOUT).await {
                            Ok(o) => {
                                let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                                let err = String::from_utf8_lossy(&o.stderr);
                                if !err.trim().is_empty() {
                                    if !text.is_empty() && !text.ends_with('\n') {
                                        text.push('\n');
                                    }
                                    text.push_str(&err);
                                }
                                (o.status.code(), super::model::clip_middle(text.trim(), RUN_OUTPUT_MAX).0)
                            }
                            Err(e) => (None, format!("{e:#}")),
                        },
                    };
                    let _ = tx.send(Done::Run { job, code, output }).await;
                });
            }
            super::core::Effect::TranscriptTail { job, config, session, bytes } => {
                let tx = done.clone();
                crate::rt::spawn(async move {
                    let lines = crate::rt::blocking(move || super::transcript::tail(std::path::Path::new(&config), &session, bytes)).await.ok().flatten();
                    let (code, output) = match lines {
                        Some(l) => (Some(0), l.join("\n")),
                        None => (Some(1), String::new()),
                    };
                    let _ = tx.send(Done::Run { job, code, output }).await;
                });
            }
            super::core::Effect::Read { client, paths } => {
                let tx = done.clone();
                let spec = s.spec.lock().clone();
                let seen = crate::sandbox::isolated::Seen::of(&spec);
                let workspace = spec.workspace.clone();
                let homes = homes_root.clone();
                crate::rt::spawn(async move {
                    let value = crate::rt::blocking(move || {
                        let resolved: Vec<String> = paths
                            .into_iter()
                            .map(|p| {
                                let host_p = seen.as_ref().map_or(p.clone(), |s| s.host_of(&p));
                                if host_p != p {
                                    return host_p;
                                }
                                if let (Some(root), Some(person)) = (homes.as_deref(), spec.isolation.as_ref().and_then(|i| i.person.as_deref()))
                                    && let Ok(Some(at)) = super::isolated::home::kept_at(root, person, &spec.kind, &p)
                                    && at.exists()
                                {
                                    return at.to_string_lossy().into_owned();
                                }
                                p
                            })
                            .collect();
                        if let Some(w) = workspace.as_ref().filter(|w| w.made.as_ref().is_some_and(|m| m.mount.is_empty() && !m.volume.is_empty())) {
                            for p in &resolved {
                                if std::path::Path::new(p).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() == Some("md")
                                    && let Some(Ok(content)) = super::diff::read_in_workspace(Some(w), p)
                                {
                                    return serde_json::json!({ "content": content, "path": p });
                                }
                            }
                        }
                        read_first(&resolved)
                    })
                    .await
                    .unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}")}));
                    let _ = tx.send(Done::Reply { client, value }).await;
                });
            }
            super::core::Effect::Own { client, ask } => {
                let tx = done.clone();
                let workspace = s.spec.lock().workspace.clone();
                crate::rt::spawn(async move {
                    let value = crate::rt::blocking(move || super::diff::own_edits(&ask, |abs| super::diff::read_in_workspace(workspace.as_ref(), abs))).await.unwrap_or_else(|e| serde_json::json!({"error": format!("{e:#}")}));
                    let _ = tx.send(Done::Reply { client, value }).await;
                });
            }
            super::core::Effect::Fetch { job, url } => {
                let tx = done.clone();
                let isolated = s.spec.lock().isolation.is_some();
                let vm_id = boundary.and_then(|b| b.id());
                let vms = host_ref.as_ref().and_then(|h| h.microvm());
                crate::rt::spawn(async move {
                    // P0-3: enforce loopback allowlist BEFORE any fetch (host or microVM) so
                    // non-loopback / file:// URLs are always refused.
                    let Some((host, port, target)) = loopback_target(&url) else {
                        let _ = tx.send(Done::Run { job, code: None, output: "Only an http://localhost or http://127.0.0.1 address can be completed on the agent's machine.".to_owned() }).await;
                        return;
                    };
                    if isolated {
                        // P0-3: isolated microVM sessions NEVER fall through to host loopback!
                        let (code, output) = match (vm_id, vms) {
                            (Some(vm), Some(vms)) => {
                                let canonical = if host == "::1" { format!("http://[::1]:{port}{target}") } else { format!("http://{host}:{port}{target}") };
                                let script = "if command -v curl >/dev/null 2>&1; then curl -fsS -- \"$1\"; elif command -v wget >/dev/null 2>&1; then wget -qO- -- \"$1\"; else exit 127; fi";
                                match vms.exec(&vm, vec!["sh".into(), "-c".into(), script.into(), "kiln-fetch".into(), canonical], None, RUN_TIMEOUT, RUN_OUTPUT_MAX).await {
                                    Ok((Some(0), body)) => (Some(0), body),
                                    Ok((code, body)) => (code, if body.trim().is_empty() { format!("Could not reach {host}:{port} inside the agent's microVM") } else { body }),
                                    Err(e) => (None, format!("Could not reach {host}:{port} inside the agent's microVM: {e:#}")),
                                }
                            }
                            _ => (None, "The agent's microVM is not running.".to_owned()),
                        };
                        let _ = tx.send(Done::Run { job, code, output }).await;
                        return;
                    }
                    let (code, output) = crate::rt::blocking(move || fetch_loopback(&url)).await.unwrap_or_else(|e| (None, format!("{e:#}")));
                    let _ = tx.send(Done::Run { job, code, output }).await;
                });
            }
            super::core::Effect::Checkpoint { at } => {
                let unmounted_slates = crate::workspace::is_unmounted(s.spec.lock().workspace.as_ref());
                let cwd = s.core.lock().state.cwd.clone();
                let id = s.id.clone();
                let tx = done.clone();
                crate::rt::spawn(async move {
                    // P1-6: never snapshot the user's host repository for an unmounted Slates workspace.
                    let made = if unmounted_slates || cwd.is_empty() { None } else { crate::rt::blocking(move || super::pause::snapshot(&cwd, &id, at)).await.ok().flatten() };
                    let (code, output) = match made {
                        Some((git_ref, commit)) => (Some(0), format!("{git_ref} {commit}")),
                        None => (Some(1), String::new()),
                    };
                    let _ = tx.send(Done::Run { job: format!("{}{at}", super::pause::CHECKPOINT_JOB), code, output }).await;
                });
            }
            super::core::Effect::Kill { job, command } => {
                let tx = done.clone();
                let root = *s.pid.lock();
                let isolated = s.spec.lock().isolation.is_some();
                let vm_id = boundary.and_then(|b| b.id());
                let vms = host_ref.as_ref().and_then(|h| h.microvm());
                crate::rt::spawn(async move {
                    let killed = match root {
                        Some(root) => crate::rt::blocking(move || kill_command(root, &command)).await.unwrap_or(false),
                        None if isolated => match (vm_id, vms) {
                            (Some(vm), Some(vms)) => {
                                // P1-9: match exact process cmdline via /proc/[0-9]*/cmdline without
                                // `pkill -f` (no regex injection, no self-kill, never kills PID 1 or harness).
                                let script = concat!(
                                    "want=$1; [ -n \"$want\" ] || exit 1; hit=0; ",
                                    "for d in /proc/[0-9]*; do ",
                                    "  pid=${d#/proc/}; ",
                                    "  [ \"$pid\" = \"1\" ] || [ \"$pid\" = \"$$\" ] || [ \"$pid\" = \"$PPID\" ] && continue; ",
                                    "  [ -r \"$d/stat\" ] && [ -r \"$d/cmdline\" ] || continue; ",
                                    "  ppid=$(awk '{sub(/^.*\\) /,\"\"); print $2}' \"$d/stat\" 2>/dev/null); ",
                                    "  [ \"$ppid\" = \"$$\" ] && continue; ",
                                    "  full=$(tr '\\0' ' ' < \"$d/cmdline\" 2>/dev/null); full=${full% }; ",
                                    "  last=$(tr '\\0' '\\n' < \"$d/cmdline\" 2>/dev/null | tail -n 1); ",
                                    "  if [ \"$full\" = \"$want\" ] || [ \"$last\" = \"$want\" ]; then ",
                                    "    kill -TERM \"$pid\" 2>/dev/null && hit=1; ",
                                    "  fi; ",
                                    "done; [ \"$hit\" = \"1\" ]"
                                );
                                matches!(vms.exec(&vm, vec!["sh".into(), "-c".into(), script.into(), "kiln-kill".into(), command], None, Duration::from_secs(5), 4096).await, Ok((Some(0), _)))
                            }
                            _ => false,
                        },
                        None => false,
                    };
                    let (code, output) = if killed { (Some(0), String::new()) } else { (None, "it is not running any more".to_owned()) };
                    let _ = tx.send(Done::Run { job, code, output }).await;
                });
            }
            super::core::Effect::AgyLimits { method, fresh } => {
                let tx = done.clone();
                let (non_local, profile_dir) = {
                    let spec = s.spec.lock();
                    let non_local = spec.isolation.is_some() || spec.container.is_some();
                    let dir = if spec.isolation.is_some() && spec.container.is_none() {
                        homes_root.as_deref().and_then(|root| super::isolated::home::host_env_for(root, &spec)).and_then(|env| {
                            let state = env.iter().rev().find(|(k, _)| k == "XDG_STATE_HOME").map(|(_, v)| v.clone())?;
                            Some(kiln_ci::agy::Profile::of(kiln_ci::agy::Os::Linux, &format!("{state}/kiln"), kiln_ci::agy::ACCOUNT).dir)
                        })
                    } else {
                        None
                    };
                    (non_local, dir)
                };
                if non_local && profile_dir.is_none() {
                    let output = serde_json::to_string(&kiln_ci::agy::quota::Limits::failed(crate::util::now_ms())).unwrap_or_default();
                    crate::rt::spawn(async move {
                        let _ = tx.send(Done::Run { job: super::agy_quota::JOB.to_owned(), code: Some(0), output }).await;
                    });
                } else {
                    crate::rt::spawn(async move {
                        let (job, output) = super::agy_quota::answer_in(profile_dir.as_deref(), &method, fresh).await;
                        let _ = tx.send(Done::Run { job, code: Some(0), output }).await;
                    });
                }
            }
        }
    }
    asked
}

/// What a session of harness `kind` isolated in a microVM booting `image` (none: kiln's own for its harness) is
/// answered for its CLI's run with `args` ([`super::core::Effect::Run`]): never a run on this host, where nothing of its
/// harness runs. Its version (`--version`) is its image's own record where its image is kiln's for its harness, the
/// version its pin installs (`.kiln/images/harness-<kind>/pin.json`); anything else (its models, an MCP server added or
/// removed, a sign-in's callback) fails, saying why, as a run that failed does: its CLI runs in its microVM alone.
fn in_microvm_alone(kind: &str, image: Option<&str>, args: &[String]) -> (Option<i32>, String) {
    let own = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == kind);
    let its_own = image.is_none_or(|i| own.is_some_and(|b| i == b.name));
    if its_own && args == ["--version"] {
        let pinned = own.and_then(|b| serde_json::from_str::<serde_json::Value>(b.pin).ok()).and_then(|pin| pin.get("version").and_then(serde_json::Value::as_str).map(str::to_owned));
        if let Some(version) = pinned {
            return (Some(0), version);
        }
    }
    (None, format!("{kind}'s CLI isn't run on this host for a session isolated in a microVM: it runs in its microVM alone ({})", args.join(" ")))
}

/// A path with `*` components, matched against the directories there (the most recently changed
/// first); a path without them, as it is.
fn expand(path: &str) -> Vec<String> {
    let p = std::path::Path::new(path);
    let mut out: Vec<std::path::PathBuf> = vec![std::path::PathBuf::new()];
    for part in p.components() {
        if part.as_os_str() == "*" {
            let mut next = Vec::new();
            for base in &out {
                let Ok(entries) = std::fs::read_dir(base) else { continue };
                let mut dirs: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path()))
                    .collect();
                dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
                next.extend(dirs.into_iter().take(64).map(|(_, d)| d));
            }
            out = next;
        } else {
            for o in &mut out {
                o.push(part);
            }
        }
    }
    out.into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

/// The first of these Markdown files (skills, commands) that can be read: `{"content", "path"}`,
/// else `{"error"}`. `*` stands for any directory (see `expand`). Blocking.
fn read_first(paths: &[String]) -> serde_json::Value {
    for p in paths.iter().flat_map(|p| expand(p)) {
        let p = &p;
        let path = std::path::Path::new(p);
        if !path.is_absolute() || path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() != Some("md") {
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else { continue };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > READ_MAX {
            return serde_json::json!({"error": format!("{p} is too large to show here"), "path": p});
        }
        if let Ok(bytes) = std::fs::read(path) {
            return serde_json::json!({"content": String::from_utf8_lossy(&bytes), "path": p});
        }
    }
    serde_json::json!({"error": "The file is not on this machine (any more)."})
}

/// GET a URL on this machine's loopback (a sign-in callback a harness waits for): the HTTP status
/// and the start of the answer, or None and why it failed. Nothing but loopback is fetched.
/// Blocking.
fn fetch_loopback(url: &str) -> (Option<i32>, String) {
    use std::io::{Read as _, Write as _};
    let Some((host, port, target)) = loopback_target(url) else {
        return (None, "Only an http://localhost or http://127.0.0.1 address can be completed on the agent's machine.".to_owned());
    };
    let addrs: Vec<std::net::SocketAddr> = match host.as_str() {
        "::1" => vec![std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))],
        "127.0.0.1" => vec![std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port))],
        _ => vec![std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)), std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))],
    };
    let mut last = String::from("nothing is listening there");
    for addr in addrs {
        let mut conn = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(c) => c,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let _ = conn.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
        let host_header = if host == "::1" { format!("[::1]:{port}") } else { format!("{host}:{port}") };
        let req = format!("GET {target} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: kiln\r\nAccept: */*\r\nConnection: close\r\n\r\n");
        if let Err(e) = conn.write_all(req.as_bytes()) {
            last = e.to_string();
            continue;
        }
        let mut answer = Vec::new();
        let _ = conn.take(64 * 1024).read_to_end(&mut answer);
        let text = String::from_utf8_lossy(&answer);
        let code = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse::<i32>().ok());
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        return (code, super::model::clip_middle(body.trim(), 2000).0);
    }
    (None, format!("Could not reach {host}:{port} on the agent's machine: {last}"))
}

/// (host, port, request target) of an http URL on loopback; None for anything else.
fn loopback_target(url: &str) -> Option<(String, u16, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, target) = rest.split_at(split);
    let target = target.split('#').next().unwrap_or("");
    let target = match target {
        "" => "/".to_owned(),
        t if t.starts_with('?') => format!("/{t}"),
        t => t.to_owned(),
    };
    if !target.bytes().all(|b| b.is_ascii_graphic()) || authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (h, p) = v6.split_once(']')?;
            (h.to_owned(), p.strip_prefix(':').map_or(Some(80), |p| p.parse().ok())?)
        }
        None => match authority.split_once(':') {
            Some((h, p)) => (h.to_owned(), p.parse().ok()?),
            None => (authority.to_owned(), 80),
        },
    };
    let host = host.to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1").then_some((host, port, target))
}

/// A switch to another harness, waiting for the turn under way to end.
struct Switch {
    to: &'static Kind,
    model: String,
}

/// Nothing is under way: no turn, nothing waiting for a person.
/// Between turns: idle, nothing waiting on a person, no turn under way.
pub(super) fn settled(s: &Session) -> bool {
    settled_core(&s.core.lock())
}

fn settled_core(core: &Core) -> bool {
    core.state.status == Status::Idle && core.state.approvals.is_empty() && core.state.turn_started.is_none()
}

/// Nothing under way for a switch to another harness to wait for: settled, or its harness still
/// starting with no turn begun (one that can't sign in never gets further, and the switch is the
/// way out of it).
fn switch_now(core: &Core) -> bool {
    matches!(core.state.status, Status::Idle | Status::Starting) && core.state.approvals.is_empty() && core.state.turn_started.is_none()
}

/// A person chose a model of harness `to`: the session goes on in it once nothing is under way
/// (kiln's queue waits for it meanwhile). None: it can't (said in the timeline).
fn wanted(s: &Session, from: &'static Kind, to: &str, model: String, swaps: bool) -> Option<Switch> {
    let target = Kind::get(to).filter(|k| k.switchable() && from.switchable());
    // Its spec before its core: never the one lock inside the other.
    let (allow_bypass, isolated) = {
        let spec = s.spec.lock();
        (spec.allow_bypass, spec.isolation.is_some())
    };
    // In a microVM, its harness is its image's, swapped there for the other's (kiln plan 01a1dd2e…, P6c.5): where its
    // microVMs swap one in place, never in a new microVM; none installed on the machine is asked for.
    let installed = isolated || target.is_some_and(Kind::available);
    let mut core = s.core.lock();
    if isolated && !swaps {
        core.upsert(&format!("switch-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: crate::sandbox::isolated::NO_SWITCH.to_owned() });
        return None;
    }
    let Some(target) = target else {
        core.upsert(&format!("switch-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: format!("A conversation can't be carried from {} to {to}.", from.name) });
        return None;
    };
    if !installed {
        core.upsert(&format!("switch-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: format!("{} is not installed on this machine.", target.name) });
        return None;
    }
    core.hold = true;
    // What it will run with there, shown while the switch waits.
    let (mode, effort, modes, efforts) = carried_choices(from, target, &core.state.mode, &core.state.effort, allow_bypass, &model);
    core.state.switching = Some(super::model::Switching { kind: target.id.to_owned(), model: model.clone(), mode, effort, modes, efforts });
    core.touch_state();
    if !switch_now(&core) && !matches!(core.state.status, Status::Exited) {
        let text = format!("Switching to {} when this turn ends — the conversation carries over", in_harness(target, &model));
        core.upsert("switch-pending", None, super::model::Body::Notice { level: Level::Info, text });
    }
    Some(Switch { to: target, model })
}

/// `spec` as its session goes on in harness `to` in its microVM (kiln plan 01a1dd2e…, P6c.5): `to`'s own image, kiln's
/// Agentfile for it, the one it started from being its first harness's.
fn switched_spec(spec: &Spec, to: &Kind) -> Spec {
    let mut target = spec.clone();
    to.id.clone_into(&mut target.kind);
    if let Some(i) = target.isolation.as_mut() {
        i.image = None;
    }
    target
}

/// Whether this machine's microVMs swap a harness for another in place (`Holds::swaps`: kiln plan 01a1dd2e…, P6c.5).
fn swaps_here(files: &Files) -> bool {
    files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.microvm()).is_some_and(|v| v.sandbox.holds().swaps)
}

/// A model's name as its harness lists it, else its id.
fn model_label(kind: &Kind, model: &str) -> String {
    super::kinds::models_of(kind.id).into_iter().find(|m| m.id == model && !m.label.is_empty()).map_or_else(|| model.to_owned(), |m| m.label)
}

/// A model in its harness, in words: "GPT-6.1-Sol (Codex)"; none chosen, "Gemini CLI (its
/// default model)".
fn in_harness(kind: &Kind, model: &str) -> String {
    if model.is_empty() { format!("{} (its default model)", kind.name) } else { format!("{} ({})", model_label(kind, model), kind.name) }
}

/// Most of a conversation carried to another harness (bytes, about): what fits a smaller model's
/// context window with room to work (≈ 160k tokens). Larger ones lose their long tool outputs'
/// middles first, then their oldest messages.
const CARRY_MAX: usize = 640 * 1024;

/// A conversation as the harness it goes on in keeps its own (`carried`).
enum Record {
    /// Claude Code: a new session's id, and its transcript's records.
    Claude { session: String, records: Vec<serde_json::Value> },
    /// Codex: a new thread's history.
    Codex(Vec<serde_json::Value>),
    /// An ACP agent or Antigravity: the conversation in words, which its new session is given
    /// with the first message it gets (`handoff::as_words`).
    Words(String),
    /// Nothing to carry: it never said anything (or a harness that takes nothing).
    Nothing,
}

/// A conversation carried from one harness to another (`carried`).
struct Carried {
    record: Record,
    /// Its permission mode and effort there: the same latitude (never more), the nearest effort.
    mode: Option<String>,
    effort: Option<String>,
    /// Older messages left out to fit.
    dropped: usize,
    /// There was nothing to carry.
    empty: bool,
}

/// The conversation so far, carried from harness `from` to `to`: read from `from`'s own record of
/// session `session` where kiln reads one (Claude Code's, Codex's), else `timeline` (kiln's, for
/// an ACP agent or Antigravity: [`timeline_of`]), fitted, and put the way `to` keeps its own (in
/// words, for one whose own record kiln doesn't write), with a note telling the model so (and
/// `more`, after it); its permission mode and effort carried over. `cwd`: where it goes on (a
/// Claude Code transcript names it); `model`: the one it goes on with (empty: the harness's
/// default). Err: `from`'s record couldn't be read.
#[allow(clippy::too_many_arguments)]
async fn carried(from: &'static Kind, to: &'static Kind, env: &[(String, String)], session: Option<String>, timeline: Option<super::handoff::Conversation>, cwd: &str, old_model: &str, mode: &str, effort: &str, allow_bypass: bool, model: &str, more: Option<&str>) -> Result<Carried, String> {
    carried_in(from, to, env, session, timeline, cwd, old_model, mode, effort, allow_bypass, model, more, false).await
}

/// [`carried`], for a session in a microVM where `isolated`: its harness's own record is its microVM's, so kiln carries
/// its own timeline, into a harness's own record where it takes one over its protocol (Codex's thread items), else in
/// words with the next message (Claude Code's transcript is written nowhere on the machine for it; kiln plan
/// 01a1dd2e…, P6c.5).
#[allow(clippy::too_many_arguments, reason = "carried's own, and whether its session is in a microVM")]
async fn carried_in(from: &'static Kind, to: &'static Kind, env: &[(String, String)], session: Option<String>, timeline: Option<super::handoff::Conversation>, cwd: &str, old_model: &str, mode: &str, effort: &str, allow_bypass: bool, model: &str, more: Option<&str>, isolated: bool) -> Result<Carried, String> {
    use super::handoff;
    // What the model saw: from the harness's own record (no session yet: nothing to carry), or
    // for one whose record kiln doesn't read, kiln's timeline (a microVM's harness's too).
    let read = match (from.own_record() && !isolated, session) {
        (false, _) => Some(timeline.unwrap_or_default()),
        (true, None) => Some(handoff::Conversation::default()),
        (true, Some(id)) => {
            let env = env.to_vec();
            crate::rt::blocking(move || match from.protocol {
                Protocol::ClaudeStreamJson => handoff::read_claude(&env, &id),
                Protocol::CodexAppServer => handoff::read_codex(&env, &id),
                Protocol::Acp(_) | Protocol::PiRpc | Protocol::Terminal => None,
            })
            .await
            .ok()
            .flatten()
        }
    };
    let Some(mut conv) = read else { return Err(format!("kiln could not read {}'s record of this conversation", from.name)) };
    // In words it all goes with one message: less of it. A microVM's Claude Code takes it so.
    let words = !to.own_record() || (isolated && to.protocol == Protocol::ClaudeStreamJson);
    let dropped = handoff::fit(&mut conv, if words { handoff::WORDS_BUDGET } else { CARRY_MAX });
    let empty = conv.entries.is_empty() && conv.summary.is_none();
    let (mode, effort) = carried_settings(from, to, mode, effort, allow_bypass, model);
    let mut note = handoff::note(from.name, old_model, to.name, &conv.todos, dropped, words);
    if let Some(more) = more {
        note.push(' ');
        note.push_str(more);
    }
    let record = match to.protocol {
        _ if empty => Record::Nothing,
        Protocol::ClaudeStreamJson if isolated => Record::Words(handoff::as_words(conv, &note, usize::MAX)),
        Protocol::ClaudeStreamJson => {
            let id = uuid::Uuid::now_v7().to_string();
            let records = handoff::to_claude(&conv, Some(&format!("<system-reminder>\n{note}\n</system-reminder>")), &id, cwd, if old_model.is_empty() { "unknown" } else { old_model });
            Record::Claude { session: id, records }
        }
        Protocol::CodexAppServer => Record::Codex(handoff::to_codex(&conv, Some(&format!("<kiln_handoff>\n{note}\n</kiln_handoff>")))),
        // Fitted already (fitting it again would count what it left out anew).
        Protocol::Acp(_) | Protocol::PiRpc => Record::Words(handoff::as_words(conv, &note, usize::MAX)),
        Protocol::Terminal => Record::Nothing,
    };
    Ok(Carried { record, mode, effort, dropped, empty })
}

/// The conversation as kiln's timeline keeps it, with the plan as it stands: what is carried out
/// of a harness whose own record kiln doesn't read (`carried`). None for one whose record it does.
fn timeline_of<'a>(from: &Kind, events: impl IntoIterator<Item = &'a super::model::Event>, todos: &[super::model::Todo], queue: &[super::model::QueueItem]) -> Option<super::handoff::Conversation> {
    if from.own_record() {
        return None;
    }
    Some(timeline(events, todos, queue))
}

/// The conversation as kiln's timeline keeps it, with the plan as it stands, whatever its harness.
fn timeline<'a>(events: impl IntoIterator<Item = &'a super::model::Event>, todos: &[super::model::Todo], queue: &[super::model::QueueItem]) -> super::handoff::Conversation {
    let mut c = super::handoff::from_events(handed_events(events, queue));
    c.todos = todos.to_vec();
    c
}

/// CP-T3.2: shown queued input still travels in the durable queue, and must not also become
/// past conversation in the next harness. The displayed timeline itself stays whole.
fn handed_events<'a>(events: impl IntoIterator<Item = &'a super::model::Event>, queue: &[super::model::QueueItem]) -> Vec<&'a super::model::Event> {
    let queued: std::collections::HashSet<&str> = queue.iter().map(|q| q.id.as_str()).collect();
    events.into_iter().filter(|e| match &e.body {
        super::model::Body::User { client_id, .. } => !queued.contains(e.id.as_str()) && !client_id.as_deref().is_some_and(|id| queued.contains(id)),
        _ => true,
    }).collect()
}

/// The permission mode and effort a session goes on with in harness `to`, carried from `from`: the
/// same latitude (never more; a mode that asks nothing only where `allow_bypass`) and the nearest
/// effort `model` takes there. With `to`'s choices of each, for a page to say them by their names.
fn carried_settings(from: &Kind, to: &Kind, mode: &str, effort: &str, allow_bypass: bool, model: &str) -> (Option<String>, Option<String>) {
    let (mode, effort, _, _) = carried_choices(from, to, mode, effort, allow_bypass, model);
    (mode, effort)
}

fn carried_choices(from: &Kind, to: &Kind, mode: &str, effort: &str, allow_bypass: bool, model: &str) -> (Option<String>, Option<String>, Vec<super::model::ModeOption>, Vec<super::model::ControlOption>) {
    use super::handoff;
    // An ACP agent that says its modes only once started: kiln's own, which every one takes.
    let named = match to.modes().0 {
        m if m.is_empty() && matches!(to.protocol, Protocol::Acp(_)) => super::acp::kiln_modes(),
        m => m,
    };
    let modes: Vec<super::model::ModeOption> = named.into_iter().filter(|m| !m.dangerous || allow_bypass).collect();
    let offered: Vec<String> = modes.iter().map(|m| m.id.clone()).collect();
    let mode = handoff::mode_for(from.id, mode, to.id, &offered);
    let efforts: Vec<super::model::ControlOption> = super::kinds::models_of(to.id)
        .into_iter()
        .find(|m| m.id == model)
        .map(|m| m.efforts)
        .filter(|e| !e.is_empty())
        .map(|levels| levels.iter().map(|e| super::model::ControlOption { id: e.clone(), label: super::model::effort_label(e), description: String::new(), dangerous: false }).collect())
        .unwrap_or_else(|| to.efforts());
    let levels: Vec<String> = efforts.iter().map(|e| e.id.clone()).collect();
    (mode, handoff::effort_for(effort, &levels), modes, efforts)
}

/// The session's state for the harness it goes on in (`session`: its conversation's id there):
/// the model, mode and effort it runs with; what was the old harness's own (its servers, skills,
/// account, plan and limits, its to-dos, what it was doing) goes with it.
fn for_harness(st: &mut super::model::State, session: Option<String>, model: &str, mode: Option<String>, effort: Option<String>) {
    st.harness_session = session;
    model.clone_into(&mut st.model);
    st.mode = mode.unwrap_or_default();
    st.effort = effort.unwrap_or_default();
    // A speed is its harness's own (Claude Code's fast mode isn't one of Codex's tiers).
    st.speed.clear();
    st.speed_blocked = None;
    st.speed_cooldown = false;
    st.mcp.clear();
    st.skills.clear();
    st.plugins.clear();
    st.inventory = Default::default();
    st.harness_status.clear();
    st.limits.clear();
    st.account = None;
    st.plan = None;
    st.control_values.clear();
    st.objective = None;
    st.usage.context_tokens = None;
    st.usage.context_window = None;
    st.exit = None;
    st.activity = None;
    st.doing = None;
    // Its to-dos too: the new harness has them in its note ("The plan as it stands") and keeps
    // a list of its own, so keep-going never holds it to one only the old harness could change.
    st.todos.clear();
}

/// A paused session moving to another machine goes on there: the pause (for this machine's
/// account) stays behind, and so do that account's limits. True when the pause had cut a turn
/// off, which goes on there first.
fn picks_up_there(st: &mut super::model::State) -> bool {
    let Some(p) = st.pause.take() else { return false };
    st.limits.clear();
    st.stop_waived.clear();
    p.cut.is_some()
}

/// Go on in harness `sw.to` (the one the session ran in, `from`, has ended): the conversation so
/// far read from `from`'s own record (or kiln's timeline, for a harness whose record kiln doesn't
/// read) and written the way `sw.to` keeps its own (in words, for one that takes it so), the
/// permission mode and effort carried over. The session's id, timeline, changeset and queue
/// stay. Returns the harness to start and, for one that takes it once started (Codex, and in
/// words an ACP agent or Antigravity), the conversation; None: it couldn't be carried (said in
/// the timeline), and the session stays in `from`.
async fn carry_over(s: &Arc<Session>, from: &'static Kind, sw: Switch, left: usize, sink: &Sink) -> Option<(&'static Kind, Option<Vec<serde_json::Value>>)> {
    use super::handoff;
    let to = sw.to;
    let (env, allow_bypass, isolated) = {
        let sp = s.spec.lock();
        (sp.env.clone(), sp.allow_bypass, sp.isolation.is_some())
    };
    // In a microVM, its harness's own record is its microVM's: kiln carries its own timeline (kiln plan 01a1dd2e…, P6c.5).
    let (cwd, session, old_model, mode, effort, timeline) = {
        let core = s.core.lock();
        let st = &core.state;
        let timeline = if isolated { Some(timeline(core.events(), &st.todos, &st.queue)) } else { timeline_of(from, core.events(), &st.todos, &st.queue) };
        (st.cwd.clone(), if isolated { None } else { st.harness_session.clone() }, st.model.clone(), st.mode.clone(), st.effort.clone(), timeline)
    };
    let fail = |s: &Arc<Session>, text: String| {
        let mut core = s.core.lock();
        core.hold = false;
        core.state.switching = None;
        core.touch_state();
        core.upsert(&format!("switch-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text });
        if let Some(e) = core.get_mut("switch-pending") {
            e.body = super::model::Body::Notice { level: Level::Info, text: "Switch cancelled".to_owned() };
        }
    };
    let c = match carried_in(from, to, &env, session, timeline, &cwd, &old_model, &mode, &effort, allow_bypass, &sw.model, None, isolated).await {
        Ok(c) => c,
        Err(e) => {
            fail(s, format!("{e}, so it goes on in {}.", from.name));
            return None;
        }
    };
    let (dropped, empty, mode, effort) = (c.dropped, c.empty, c.mode, c.effort);
    let (resume, seed) = match c.record {
        Record::Claude { session: id, records } => {
            let (env, cwd, sid) = (env.clone(), cwd.clone(), id.clone());
            match crate::rt::blocking(move || handoff::write_claude(&env, &cwd, &sid, &records)).await {
                Ok(Ok(_)) => (Some(id), None),
                Ok(Err(e)) | Err(e) => {
                    fail(s, format!("kiln could not write the conversation for {}: {e:#}", to.name));
                    return None;
                }
            }
        }
        Record::Codex(items) => (None, Some(items)),
        // Given with the first message it gets, as a move carries it (`moving::CONTEXT`).
        Record::Words(text) => (None, Some(vec![serde_json::json!({"type": super::moving::CONTEXT, "text": text})])),
        Record::Nothing => (None, None),
    };
    {
        let mut sp = s.spec.lock();
        sp.kind = to.id.to_owned();
        // In a microVM, its image is the new harness's own from now on (kiln plan 01a1dd2e…, P6c.5).
        if let Some(i) = sp.isolation.as_mut() {
            i.image = None;
        }
        // None chosen: the harness's own default.
        sp.model = Some(sw.model.clone()).filter(|m| !m.is_empty());
        sp.mode.clone_from(&mode);
        sp.effort.clone_from(&effort);
        sp.speed = None;
        sp.resume.clone_from(&resume);
        sp.resume_at = None;
        sp.fork = false;
        sp.prompt = None;
        // A program of its own was the old harness's.
        sp.program = None;
        sp.takeover_pid = None;
        sp.takeover_stop = false;
    }
    {
        let mut core = s.core.lock();
        let st = &mut core.state;
        for_harness(st, resume, &sw.model, mode, effort);
        st.status = Status::Starting;
        core.meta = super::model::Meta::default();
        named_ahead(&mut core.meta, to, Some(&sw.model));
        core.hold = false;
        core.state.switching = None;
        // A pause for the old harness's limit ends: the new one runs on its own account. The turn
        // the limit cut off goes on first.
        let unpaused = core.state.pause.take();
        if unpaused.as_ref().is_some_and(|p| p.cut.is_some()) {
            core.state.queue.insert(0, super::model::QueueItem { id: format!("{}{}", super::pause::KILN_ID, crate::util::new_id()), text: super::pause::CONTINUE_ELSEWHERE.to_owned(), at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None });
        }
        let mut text = format!("Now {}", in_harness(to, &sw.model));
        if !empty {
            text.push_str(if to.own_record() { " — the conversation carried over" } else { " — the conversation carried over, in words with the next message" });
        }
        if unpaused.is_some() {
            text.push_str(&format!("; the pause for {}'s usage limit ended", from.name));
        }
        if dropped > 0 {
            text.push_str(&format!(" ({dropped} older messages left out to fit)"));
        }
        if left > 0 {
            text.push_str(&format!("; the {left} task(s) {} left running were stopped", from.name));
        }
        // `harness-switch:` marks it for viewers: a line between the turns of one harness and the next.
        core.upsert(&format!("harness-switch:{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
        core.touch_meta();
        core.touch_state();
    }
    {
        let mut info = s.info.lock();
        if info.name == from.name {
            to.name.clone_into(&mut info.name);
        }
        to.id.clone_into(&mut info.kind);
        to.name.clone_into(&mut info.kind_name);
    }
    // Everyone sees it as the harness it is now.
    for u in s.snapshot() {
        let _ = sink.send_for(s, u).await;
    }
    tracing::info!(session = %s.id, from = from.id, to = to.id, model = %sw.model, dropped, "agent session switched harness");
    Some((to, seed))
}

/// Target isolation state staged by the server immediately before moving an isolated session.
struct MoveIsolation {
    claim: Option<crate::reach::place::Claim>,
    agentfile: Option<String>,
    build_secrets: Vec<crate::secrets::mine::BuildSecret>,
    egress_ceiling: Vec<String>,
}

/// A move to another runner, waiting for the turn under way to end.
struct Move {
    to: String,
    cwd: String,
    note: Option<String>,
    /// The turn under way was interrupted to move now: it is picked up over there.
    picks_up: bool,
    /// It goes on there in this harness (its conversation carried over), with this model.
    kind: Option<&'static Kind>,
    model: Option<String>,
    /// To this machine's newer runner process, which takes this one's place (`super::handing`).
    local: bool,
    /// With `local`: that process reads a native package (`Command::MoveTo::native`).
    native: bool,
    /// Its workspace volume goes with it, by Slates' own move (`Command::MoveTo::slates`, K4).
    slates: Option<crate::workspace::slates_move::VolumeMove>,
    /// Server-prepared target placement claim, Agentfile, build secrets, and egress ceiling for an
    /// isolated session move.
    isolation: Option<MoveIsolation>,
}

/// A move asked for: kiln's queue waits (what is queued goes along), and the timeline says so.
/// `now`: the turn under way isn't waited for (the caller interrupts it). `unstarted`: no turn is
/// under way, only messages its harness never started, which nothing ends (`Adapter::unstarted_only`):
/// there's no turn to wait for (the caller asks the harness what it holds, and they leave the
/// session).
#[allow(clippy::too_many_arguments)]
fn move_wanted(s: &Session, to: String, cwd: String, note: Option<String>, now: bool, unstarted: bool, kind: Option<&'static Kind>, model: Option<String>, local: bool, native: bool, slates: Option<crate::workspace::slates_move::VolumeMove>, isolation: Option<MoveIsolation>) -> Option<Move> {
    let mut core = s.core.lock();
    core.hold = true;
    let busy = !unstarted && !(core.state.status == Status::Idle && core.state.approvals.is_empty()) && !matches!(core.state.status, Status::Exited);
    let picks_up = now && busy;
    let into = kind.map(|k| format!(", to go on in {}", k.name)).unwrap_or_default();
    let text = if local {
        if busy { "This machine's newer kiln runner takes this agent over when this turn ends".to_owned() } else { "This machine's newer kiln runner takes this agent over…".to_owned() }
    } else if picks_up {
        format!("Moving to {to}{into} now: this turn stops here and goes on there")
    } else if busy {
        format!("Moving to {to}{into} when this turn ends")
    } else {
        format!("Moving to {to}{into}…")
    };
    move_noted(&mut core, MoveNote::Asked, Level::Info, text);
    core.touch_state();
    Some(Move { to, cwd, note, picks_up: picks_up && !local, kind: kind.filter(|_| !local), model, local, native: native && local, slates: slates.filter(|_| !local), isolation: isolation.filter(|_| !local) })
}

/// A person pauses it, or resumes it (`Command::Pause` without a task), or why it can't be, said in its conversation.
/// On its machine's host its processes are held stopped by its machine's pacer (`crate::headroom::pause`), now or as
/// soon as it has any. In a microVM, whose guest runs no process of this machine's for the pacer to hold, its boundary
/// pauses its run (`Held::pause`, kiln plan 01a1dd2e…, P5.5c, through Hex's P5.5b) while one runs (`run`); with none,
/// there's nothing to pause, and a resume lets go of its pause. Refused, it goes on as it was, never said paused.
async fn pause_session(s: &Session, on: bool, run: Option<Arc<crate::sandbox::held::Held>>) {
    let microvm = s.spec.lock().isolation.is_some();
    let held = match run {
        Some(run) if microvm => run.pause(on).await.map_err(|why| format!("its microVM didn't take it ({why})")),
        None if microvm && on => Err("nothing of it runs in its microVM now".to_owned()),
        None if microvm => Ok(()),
        _ => crate::headroom::pause(&s.id, on),
    };
    let mut core = s.core.lock();
    match held {
        Ok(()) => {
            core.state.frozen = on.then(Core::now);
            core.touch_state();
        }
        Err(why) => {
            let what = if on { "paused" } else { "resumed" };
            core.upsert(&format!("pause-refused-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: format!("Not {what}: {why}.") });
        }
    }
}

/// A person's branch of it, or of one of its harness's own subagents (`Command::Branch`): a new
/// session on this machine (`goback::branch_spec`), or why not, said in its conversation.
fn branch(s: &Session, files: &Files, words: &str, top: bool, task: Option<&str>) {
    let own = s.resume_spec();
    let core = s.core.lock();
    let can_fork = core.meta.features.iter().any(|f| f == "resume");
    let task = match task {
        None => None,
        Some(t) => match core.state.tasks.iter().find(|x| x.subagent() && (x.id == t || x.tool_id.as_deref() == Some(t))) {
            Some(x) => Some((x.id.clone(), super::goback::thread_words(&core, x.tool_id.as_deref().unwrap_or(""), x.prompt.as_deref()))),
            None => {
                drop(core);
                s.core.lock().upsert(&format!("branch-refused-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: "Not branched: it has no such subagent.".to_owned() });
                return;
            }
        },
    };
    let conversation = if task.is_none() && !(can_fork && own.resume.is_some()) { super::goback::branch_prompt(&core, None) } else { String::new() };
    drop(core);
    let from = super::goback::BranchFrom { id: &s.id, own, can_fork, conversation, task: task.as_ref().map(|(t, w)| (t.as_str(), w.clone())) };
    let spec = super::goback::branch_spec(from, words, top);
    let name = spec.name.clone().unwrap_or_default();
    let started = (files.spawn)(spec);
    super::goback::branched(&mut s.core.lock(), &name, started);
}

/// How a move is getting on before it starts (its repository being copied there).
fn moving_note(s: &Session, text: &str) {
    move_noted(&mut s.core.lock(), MoveNote::Latest, Level::Info, text.to_owned());
}

/// The notices of a session's moves: each move asked keeps one of its own on its timeline (`move-pending-<n>`, n
/// counting the moves asked from 1), its progress and how it ended said there, so a refusal of each stays and a reader
/// of the timeline counts them (w-fed-move's finding 3, kiln goal 91: one notice for every move had each refusal
/// overwrite the last). The latest is the move under way. This machine's alone: none goes along with a move.
const MOVE_NOTE: &str = "move-pending";

/// Whether event `id` is one of a session's move notices ([`MOVE_NOTE`]), the one before each move kept its own among them.
fn is_move_note(id: &str) -> bool {
    id == MOVE_NOTE || id.strip_prefix(MOVE_NOTE).and_then(|n| n.strip_prefix('-')).is_some_and(|n| n.parse::<u64>().is_ok())
}

/// Which move a notice says something of: a move just asked, which takes a notice of its own, or the latest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveNote {
    Asked,
    Latest,
}

/// `text` said at `level` in the notice of the move `which` names ([`MOVE_NOTE`]): the latest move's where none was asked yet.
fn move_noted(core: &mut Core, which: MoveNote, level: Level, text: String) {
    let asked = core.events().filter(|e| is_move_note(&e.id)).count();
    let n = match which {
        MoveNote::Asked => asked.saturating_add(1),
        MoveNote::Latest => asked.max(1),
    };
    core.upsert(&format!("{MOVE_NOTE}-{n}"), None, super::model::Body::Notice { level, text });
}

/// How many of a session's moves its timeline says were refused: each its own notice, said as a warning.
fn refused_moves(core: &Core) -> usize {
    core.events().filter(|e| is_move_note(&e.id) && matches!(e.body, Body::Notice { level: Level::Warn, .. })).count()
}

/// A move that couldn't be, said in the notice of the move `which` names, with its count among the session's refused
/// moves: the session goes on here.
fn refuse_move(core: &mut Core, which: MoveNote, to: &str, local: bool, why: &str) {
    let latest_refused = which == MoveNote::Latest && core.events().rfind(|e| is_move_note(&e.id)).is_some_and(|e| matches!(e.body, Body::Notice { level: Level::Warn, .. }));
    let count = refused_moves(core).saturating_add(usize::from(!latest_refused));
    let text = if local {
        format!("This machine's newer kiln runner couldn't take this agent over: {why} — it goes on here (refused move {count})")
    } else {
        format!("Couldn't move to {to}: {why} — it goes on here (refused move {count})")
    };
    move_noted(core, which, Level::Warn, text);
}

/// How long a session leaving may take to get its folder's last changes into the sync log.
const FILES_OUT_FOR: Duration = Duration::from_secs(600);
/// How often a session leaving, or arriving, asks how its folder's copy stands.
const FILES_EVERY: Duration = Duration::from_millis(250);

/// Where a leaving session's synced folder stood once its last changes were in the log: the index
/// the machine it goes to takes the log to before it goes on there, its copy's folder here, and
/// the repo's name.
struct Synced {
    mark: crate::sync::runner::Mark,
    folder: String,
    name: String,
}

/// Before a session leaves: its folder's last changes into its repo's sync log (looked at now,
/// sent, their contents on the server, the log having brought them back), then where the copy
/// stands, for the machine it goes to to take the log that far before it goes on there. None: its
/// folder isn't a synced copy here. An error, and it doesn't leave: it would leave work behind.
#[allow(clippy::disallowed_methods)] // (e) a session's files flushed every FILES_EVERY; their writes could tell
async fn files_out(s: &Session, cwd: &str, to: &str) -> Result<Option<Synced>, String> {
    let Some(sync) = crate::sync::runner::global() else { return Ok(None) };
    let folder = std::path::Path::new(cwd);
    let started = Instant::now();
    let mut said = String::new();
    loop {
        let Some(looked) = sync.look_now(folder).await else { return Ok(None) };
        let st = sync.standing(folder).await.unwrap_or_default();
        if let Some(mark) = crate::sync::runner::left_at(&looked, &st) {
            left_behind(cwd, &st).await?;
            return Ok(Some(Synced { mark, folder: st.folder, name: st.name }));
        }
        let why = match (&st.error, st.connected) {
            (Some(e), _) => format!(" ({e})"),
            (None, false) => " (this machine isn't connected to kiln)".to_owned(),
            (None, true) => String::new(),
        };
        if started.elapsed() > FILES_OUT_FOR {
            return Err(format!("its folder's last changes didn't reach kiln in {} minutes{why}, so they'd be left behind", FILES_OUT_FOR.as_secs() / 60));
        }
        let now = match st.unsent + looked.proposed {
            0 => format!("Moving to {to}: its folder's last changes are being checked{why}"),
            n => format!("Moving to {to}: sending its folder's last changes ({n} to go){why}"),
        };
        if now != said {
            moving_note(s, &now);
            said = now;
        }
        crate::rt::sleep(FILES_EVERY).await;
    }
}

/// What a session's repository carries besides its synced files.
#[derive(Default)]
struct GitOut {
    git: Option<super::gitstate::GitState>,
    ignored: Option<super::carry::Carried>,
    worktree: Option<super::worktree::Worktree>,
}

/// Before a session leaves: its repository besides its files, less what the machine it goes to
/// has: its branches, stash and what's staged ([`super::gitstate`]), and the files git ignores
/// ([`super::carry`]); or, working in a worktree inside the synced repository, that worktree
/// ([`super::worktree`]). `copy`: the synced folder it's in; `there`: its folder over there. An
/// error, and it doesn't leave: something would be left behind.
async fn git_out(s: &Session, cwd: &str, copy: &str, to: &str, there: &str) -> Result<GitOut, String> {
    let (c, k) = (cwd.to_owned(), copy.to_owned());
    let (root, nested) = crate::rt::blocking(move || {
        let here = std::path::Path::new(&c);
        (super::gitstate::root_of(here), super::worktree::nested(here, std::path::Path::new(&k)))
    })
    .await
    .map_err(|e| format!("{e:#}"))?;
    let Some(root) = root else { return Ok(GitOut::default()) };
    moving_note(s, &format!("Moving to {to}: its repository's branches, stash, what's staged and what git ignores"));
    // Its copy over there answers for what it has: the folder it goes on in, or, for a worktree
    // that isn't there yet, the repository it's made in.
    let ask = match &nested {
        Some(super::worktree::Nested::Worktree { .. }) => {
            let depth = std::path::Path::new(cwd).strip_prefix(copy).map_or(0, |r| r.components().count());
            let mut p = std::path::PathBuf::from(there);
            for _ in 0..depth {
                p.pop();
            }
            p.to_string_lossy().into_owned()
        }
        _ => there.to_owned(),
    };
    let theirs = match their_tips(to, &ask).await {
        Some(t) => t,
        // Not told: what was pushed, it likely has.
        None => {
            let r = root.clone();
            crate::rt::blocking(move || super::gitstate::pushed(&r)).await.unwrap_or_default()
        }
    };
    let c = cwd.to_owned();
    crate::rt::blocking(move || -> Result<GitOut, String> {
        match nested {
            Some(super::worktree::Nested::Worktree { root: w, rel }) => {
                let git = super::gitstate::capture(&w, &theirs)?;
                let mut wt = super::worktree::capture(&w, &rel)?;
                wt.sub = std::path::Path::new(&c).strip_prefix(&w).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                Ok(GitOut { git: Some(git), ignored: None, worktree: Some(wt) })
            }
            Some(super::worktree::Nested::Own(p)) => Err(format!("its folder is in {}, a repository of its own inside the synced one (or a submodule), whose files sync doesn't carry: commit and push its work, and it moves", p.display())),
            None => Ok(GitOut { git: Some(super::gitstate::capture(&root, &theirs)?), ignored: Some(super::carry::ignored(&root)?), worktree: None }),
        }
    })
    .await
    .map_err(|e| format!("{e:#}"))?
}

/// What the copy of the folder on machine `to` (at `there`) has at the tips of its refs, as it
/// says over reach. None when it can't be asked.
async fn their_tips(to: &str, there: &str) -> Option<Vec<String>> {
    use crate::reach::wire::{RunSpec, Say, Stream};
    let reach = crate::reach::node::global()?;
    reach.connect(to).await.ok()?;
    let spec = RunSpec {
        command: "git for-each-ref --format='%(objectname)' && git rev-parse -q --verify HEAD; true".into(),
        cwd: Some(there.to_owned()),
        timeout_ms: Some(30_000),
        ..RunSpec::default()
    };
    // What the run says, on a lock-free queue (`reach::node::Says`; goal 5, plan 01a1a59c2aae).
    let (tx, rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
    reach.run(to, spec, tx).await.ok()?;
    let mut out = Vec::new();
    let until = Instant::now() + Duration::from_secs(40);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match crate::rt::timeout(left, rx.recv()).await {
            Ok(Ok(Say::Output { stream: Stream::Out, data, .. })) => out.extend(data),
            Ok(Ok(Say::Exit { code: Some(0), .. })) => break,
            Ok(Ok(Say::Exit { .. })) | Ok(Err(_)) | Err(_) => return None,
            Ok(Ok(_)) => {}
        }
    }
    let tips: Vec<String> = String::from_utf8_lossy(&out).lines().map(str::trim).filter(|l| l.len() >= 40 && l.chars().all(|c| c.is_ascii_hexdigit())).map(str::to_owned).collect();
    Some(tips)
}

/// A moved session's repository put as it was on the machine it left, once its files are in:
/// what [`super::gitstate::restore`] did, in its timeline.
async fn git_in(s: &Session, sink: &Sink, files: &Files) {
    let path = super::moving::moved_git(&files.dir);
    let Ok(bytes) = std::fs::read(&path) else { return };
    let cwd = s.core.lock().state.cwd.clone();
    // The synced folder a worktree goes in: the copy its folder here is in.
    let copy = match crate::sync::runner::global() {
        Some(sync) => sync.standing(std::path::Path::new(&cwd)).await.map(|st| st.folder),
        None => None,
    };
    let said = crate::rt::blocking(move || -> Vec<String> {
        let Ok(kept) = serde_json::from_slice::<super::moving::MovedGit>(&bytes) else { return vec!["Its repository's state from the machine it left couldn't be read".into()] };
        if let Some(w) = &kept.worktree {
            let copy = copy.map(std::path::PathBuf::from).or_else(|| {
                // Without sync's word: its folder less the worktree's place in the repository.
                let up = std::path::Path::new(&w.rel).components().count() + std::path::Path::new(&w.sub).components().count();
                std::path::Path::new(&cwd).ancestors().nth(up).map(std::path::Path::to_path_buf)
            });
            let Some(copy) = copy else { return vec![format!("Its worktree couldn't be made here: no copy of its repository holds {cwd}")] };
            if let Err(e) = super::gitstate::fetch(&copy, &kept.state, &kept.from) {
                return vec![format!("Its worktree couldn't be made here ({e}); it stays on {}", kept.from)];
            }
            return match super::worktree::place(&copy, w, &kept.from) {
                Ok((at, mut said)) => {
                    said.extend(super::gitstate::restore_at(&copy, &at, &kept.state, &kept.from));
                    said
                }
                Err(e) => vec![format!("Its worktree couldn't be made here ({e}); it stays on {}", kept.from)],
            };
        }
        match super::gitstate::root_of(std::path::Path::new(&cwd)) {
            Some(root) => {
                let mut said = super::gitstate::restore(&root, &kept.state, &kept.from);
                if let Some(ig) = &kept.ignored {
                    said.extend(super::carry::place(&root, ig, &kept.from));
                }
                said
            }
            None => vec![format!("Its folder here, {cwd}, isn't a git repository, so its branches, stash and the files git ignores stay on {}", kept.from)],
        }
    })
    .await
    .unwrap_or_default();
    {
        let mut core = s.core.lock();
        for (i, text) in said.into_iter().enumerate() {
            let level = if i == 0 { Level::Info } else { Level::Warn };
            core.upsert(&format!("move-git-{}-{i}", Core::now()), None, super::model::Body::Notice { level, text });
        }
    }
    let _ = std::fs::remove_file(&path);
    flush(s, sink, None).await;
}

/// What of a session's folder sync doesn't carry, and would be left behind: then it doesn't move.
/// A repository of its own nested inside the synced one, or a submodule (sync carries the outer
/// one's files, never a nested repository's; a worktree of the same repository moves with the
/// session, [`super::worktree`]), and files too big for sync.
async fn left_behind(cwd: &str, st: &crate::sync::runner::Standing) -> Result<(), String> {
    let (c, copy) = (cwd.to_owned(), st.folder.clone());
    let nested = crate::rt::blocking(move || super::worktree::nested(std::path::Path::new(&c), std::path::Path::new(&copy))).await.ok().flatten();
    if let Some(super::worktree::Nested::Own(inner)) = nested {
        return Err(format!(
            "its folder is in {}, a repository of its own inside {} (or a submodule): sync carries {}'s files and not its, so its work would be left behind. Commit and push it, and it moves",
            inner.display(),
            st.folder,
            st.folder
        ));
    }
    let here = std::path::Path::new(cwd);
    let big: Vec<&String> = st.skipped.iter().filter(|p| std::path::Path::new(&st.folder).join(p).starts_with(here)).collect();
    if !big.is_empty() {
        let names: Vec<&str> = big.iter().take(5).map(|p| p.as_str()).collect();
        return Err(format!(
            "{} {} too big for sync to carry ({}{}), so {} be left behind: move {} out of the repository, or have git ignore {}, and it moves",
            big.len(),
            if big.len() == 1 { "file is" } else { "files are" },
            names.join(", "),
            if big.len() > 5 { ", …" } else { "" },
            if big.len() == 1 { "it would" } else { "they would" },
            if big.len() == 1 { "it" } else { "them" },
            if big.len() == 1 { "it" } else { "them" },
        ));
    }
    Ok(())
}

/// How waiting for a moved session's files ended.
#[derive(Debug, PartialEq, Eq)]
enum Arrived {
    /// They're here (or can't be waited for): it goes on.
    GoOn,
    /// It was closed meanwhile, archived (`archived`), or (`let_go`) went on elsewhere.
    End { let_go: bool, archived: bool },
}

/// A session that moved here goes on once its folder has taken its repo's sync log as far as the
/// machine it left had it: it never starts on files older than the ones it left. Messages sent
/// meanwhile wait in `carry`; closing it ends the wait.
#[allow(clippy::disallowed_methods)] // (e) a session's files looked at every second; their writes could tell
async fn files_in(s: &Session, sink: &Sink, mark: &crate::sync::runner::Mark, ctl_rx: &crate::memory::queue::Receiver<Ctl>, carry: &mut Vec<Command>, pending_move_isolation: &mut Option<MoveIsolation>, files: &Files) -> Arrived {
    let note = |text: String, level: Level| s.core.lock().upsert("move-files", None, super::model::Body::Notice { level, text });
    let Some(sync) = crate::sync::runner::global() else {
        note("This machine doesn't sync folders, so its folder here may not have its last changes".into(), Level::Warn);
        return Arrived::GoOn;
    };
    let cwd = s.core.lock().state.cwd.clone();
    let folder = std::path::Path::new(&cwd);
    let started = Instant::now();
    let mut said = String::new();
    loop {
        let now = match sync.standing(folder).await {
            Some(st) if crate::sync::runner::arrived(&st, mark) => {
                let waited = started.elapsed();
                note(format!("Its folder's last changes are here (in {}s); it goes on", waited.as_secs()), Level::Info);
                crate::metrics::sync().move_files_wait.observe(waited.as_secs_f64());
                tracing::Span::current().record("repo", st.name.as_str());
                // The server knows this machine as the one it arrived on.
                tell_move(crate::sync::wire::MoveNews {
                    repo: st.repo.clone(),
                    index: mark.index,
                    session: s.id.clone(),
                    phase: "arrived".into(),
                    waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                    ..crate::sync::wire::MoveNews::default()
                });
                flush(s, sink, None).await;
                return Arrived::GoOn;
            }
            Some(st) if st.repo != mark.repo => {
                note(format!("Its folder here, {cwd}, is a copy of another repository, so it goes on without waiting for its files"), Level::Warn);
                flush(s, sink, None).await;
                return Arrived::GoOn;
            }
            Some(st) => {
                let why = st.error.as_ref().map(|e| format!(" ({e})")).unwrap_or_default();
                format!("Waiting for its folder's last changes to arrive: {} to take, {} files coming{why}. It goes on once they're here", st.behind.max(1), st.waiting)
            }
            None => "Waiting for its folder's last changes to arrive: this machine's copy of it isn't syncing yet. It goes on once they're here".to_owned(),
        };
        if now != said {
            note(now.clone(), Level::Info);
            flush(s, sink, None).await;
            said = now;
        }
        let tick = crate::rt::sleep(Duration::from_secs(1)).fuse();
        let msg = ctl_rx.recv().fuse();
        futures::pin_mut!(tick, msg);
        futures::select_biased! {
            () = input_budget(s).fuse() => { if publish_input_budget(s) && promotion_pending(s) { progress_promotion(s, files).await; } flush(s,sink,None).await; },
            () = promotion_journal(s).fuse() => { progress_promotion(s, files).await; flush(s,sink,None).await; },
            m = msg => match m {
                Ok(Ctl::Cmd(c)) => match *c {
                    Command::Moving { text } => moving_note(s, &text),
                    Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                        *pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                    }
                    c @ (Command::Send { .. } | Command::SkillRun { .. }) => match prepare(files, c).await { Ok(command) => carry.push(command), Err(error) => preparation_failed(s, error).await },
                    c => carry.push(c),
                },
                // No process to hand over: the next image starts it from its record.
                Ok(Ctl::HandOver(reply)) => {
                    let _ = reply.send(Ok(None));
                }
                Ok(Ctl::LetGo) => return Arrived::End { let_go: true, archived: false },
                Ok(Ctl::Archive) => return Arrived::End { let_go: false, archived: true },
                Ok(Ctl::Close) | Err(_) => return Arrived::End { let_go: false, archived: false },
                // What it carries goes once it's on, asking for room then.
                Ok(Ctl::Room) => {}
                Ok(Ctl::OwnedChanged) => {flush(s,sink,None).await;}
                Ok(Ctl::Promotion) => { progress_promotion(s, files).await; flush(s,sink,None).await; }
                Ok(Ctl::OwnedControl { reply, .. }) => { let _ = reply.send(false); }
                Ok(Ctl::ArchiveQuiet(reply)) => {let _=reply.send(false);}
                Ok(Ctl::Epoch(e)) => raise_epoch(s, files, e).await,
                // No harness of its runs here to hold a call.
                Ok(Ctl::Hook(_, reply)) => {
                    let _ = reply.send(serde_json::json!({}));
                }
            },
            () = tick => {}
        }
    }
}

/// Waits for the server's direct `Command::MoveIsolation` delivery of a kept Agentfile and its build
/// secrets on the target runner of an isolated move (P0-1), so build secrets never travel through the
/// source runner. Returns `Arrived::GoOn` once delivered or timed out, or `Arrived::End` if closed.
async fn wait_move_isolation(
    s: &Session,
    sink: &Sink,
    ctl_rx: &crate::memory::queue::Receiver<Ctl>,
    carry: &mut Vec<Command>,
    pending_move_isolation: &mut Option<MoveIsolation>,
    files: &Files,
) -> Arrived {
    let deadline = Instant::now() + crate::hub::COMMAND_WITHIN;
    loop {
        if pending_move_isolation.as_ref().is_some_and(|m| m.claim.is_none()) {
            return Arrived::GoOn;
        }
        if Instant::now() >= deadline {
            return Arrived::GoOn;
        }
        let timeout = crate::rt::sleep_until(deadline).fuse();
        let msg = ctl_rx.recv().fuse();
        futures::pin_mut!(timeout, msg);
        futures::select_biased! {
            m = msg => match m {
                Ok(Ctl::Cmd(c)) => match *c {
                    Command::Moving { text } => moving_note(s, &text),
                    Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                        *pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                        if pending_move_isolation.as_ref().is_some_and(|m| m.claim.is_none()) {
                            return Arrived::GoOn;
                        }
                    }
                    c @ (Command::Send { .. } | Command::SkillRun { .. }) => match prepare(files, c).await { Ok(command) => carry.push(command), Err(error) => preparation_failed(s, error).await },
                    c => carry.push(c),
                },
                Ok(Ctl::HandOver(reply)) => { let _ = reply.send(Ok(None)); }
                Ok(Ctl::LetGo) => return Arrived::End { let_go: true, archived: false },
                Ok(Ctl::Archive) => return Arrived::End { let_go: false, archived: true },
                Ok(Ctl::Close) | Err(_) => return Arrived::End { let_go: false, archived: false },
                Ok(Ctl::Room) => {}
                Ok(Ctl::OwnedChanged) => { flush(s, sink, None).await; }
                Ok(Ctl::Promotion) => { progress_promotion(s, files).await; flush(s, sink, None).await; }
                Ok(Ctl::OwnedControl { reply, .. }) => { let _ = reply.send(false); }
                Ok(Ctl::ArchiveQuiet(reply)) => { let _ = reply.send(false); }
                Ok(Ctl::Epoch(e)) => raise_epoch(s, files, e).await,
                Ok(Ctl::Hook(_, reply)) => { let _ = reply.send(serde_json::json!({})); }
            },
            () = timeout => return Arrived::GoOn,
        }
    }
}

/// A move that couldn't be: the session goes on here, and the timeline says why.
fn move_failed(s: &Session, mv: &Move, why: &str) {
    let mut core = s.core.lock();
    core.hold = false;
    core.touch_state();
    refuse_move(&mut core, MoveNote::Latest, &mv.to, mv.local, why);
}

/// Hand the session to this machine's newer runner process (its turn is over, its harness down),
/// which takes this one's place: its timeline, state and queue, by way of the server. Same disk,
/// same home: its folder and its harness's own record stay where they are, and it resumes from
/// them there under the same harness session, as it would after a restart. A harness whose own
/// record kiln doesn't keep (ACP agents, Antigravity) may not load it again: its conversation
/// goes in words, as a move carries it. Ok once that process has taken it over. Its inbox's ids go
/// with it and its inbox here is fenced first, as for a move (`ids`, `fence`; CP-T3.2): the newer
/// process keeps an inbox of its own. With no word of how it went, it waits here and asks again
/// until it's known, as a move does.
#[allow(clippy::disallowed_methods)] // (e) its hand-over's settle sleeps, passed to hand_to_newer_by
async fn hand_to_newer(s: &Arc<Session>, kind: &'static Kind, mv: &Move, ids: &CarriedIds, fence: &FenceFor, settle: &SettleFor) -> Result<(), String> {
    let id = s.id.clone();
    let send = |bytes: Vec<u8>| {
        let id = id.clone();
        async move { super::handing::send(&id, &bytes).await }
    };
    let handed = hand_to_newer_by(s, kind, mv, ids, fence, settle, send, crate::rt::sleep).await;
    super::handing::done(&s.id);
    handed
}

/// [`hand_to_newer`], each try's package sent by `send` (`super::handing::send`), the time
/// between tries waited by `wait`.
#[allow(clippy::too_many_arguments)]
async fn hand_to_newer_by<F, Fut, W, WFut>(s: &Arc<Session>, kind: &'static Kind, mv: &Move, ids: &CarriedIds, fence: &FenceFor, settle: &SettleFor, send: F, wait: W) -> Result<(), String>
where
    F: Fn(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<(), super::handing::NotHanded>>,
    W: Fn(Duration) -> WFut,
    WFut: std::future::Future<Output = ()>,
{
    use super::handing::NotHanded;
    use super::moving::Carry;
    // Its inbox here fenced first, so it takes nothing more: a copy of it this process goes on with
    // takes nothing the newer one may have taken (CP-T3.2). Then the ids of the messages it took,
    // read once what its lane holds is done (a message its inbox took before the fence, and it then
    // refused, is taken back by then), and only then what it holds, copied. So no id goes without
    // its message, which a retry would find taken there and never deliver, and nothing it holds
    // stays behind (the hand-over review's point 2).
    fence(s.id.clone(), true).await.map_err(|e| format!("its inbox couldn't be fenced, so it stays here: {e}"))?;
    // The ids go with it (it takes none while it's handed over): the newer process's inbox would
    // take one sent again as new. Never without them: it stays here.
    let kept = match ids(s.id.clone()).await {
        Ok(kept) => kept,
        Err(e) => return Err(unfenced(s, fence, format!("its inbox couldn't be read, so it stays here: {e}")).await),
    };
    let spec = s.resume_spec();
    let (resume, program) = (spec.resume.clone(), spec.program.clone());
    let (events, state, cwd) = {
        let core = s.core.lock();
        // The note that it was about to go is this process's alone.
        (core.events().filter(|e| !is_move_note(&e.id)).cloned().collect::<Vec<_>>(), core.state.clone(), core.state.cwd.clone())
    };
    let carry = match kind.protocol {
        super::kinds::Protocol::Acp(_) => {
            let history: Vec<_> = handed_events(&events, &state.queue).into_iter().cloned().collect();
            let words = super::moving::words(&history, "This conversation went on in this machine's newer kiln runner, which took the older one's place.");
            // The newer process reads a native package, and the harness has a conversation of its own
            // here: it goes on in it, natively (an ACP agent keeps the words for one that turns out
            // not to load sessions). Else (an older build, a rollback) in words, as before.
            match (resume.clone().filter(|r| !r.trim().is_empty()), words) {
                (Some(own), Carry::Words { text }) if mv.native => Carry::Native { session: own, words: matches!(kind.protocol, super::kinds::Protocol::Acp(_)).then_some(text) },
                (_, words) => words,
            }
        }
        _ => Carry::Nothing,
    };
    let mut pkg = super::moving::pack(&s.id, spec, &cwd, &mv.to, &cwd, carry, events, state);
    // Signed for as it goes, by its identity at the epoch it leaves (docs/ci.md W27-R08).
    pkg.hand_on = crate::runner::custody::hand_on(&s.id, pkg.state.epoch, &pkg.events, "taken over by this machine's newer runner process");
    // Its harness's own record is here already: it goes on from it, nothing started anew.
    if matches!(pkg.carry, Carry::Nothing) {
        pkg.spec.resume = resume;
    }
    pkg.spec.program = program;
    pkg.handover = true;
    // The same try each time it's sent again: the machine decides it once.
    let attempt = crate::util::new_id();
    pkg.attempt = Some(attempt.clone());
    (pkg.inbox, pkg.inbox_digests) = super::host::split_kept(kept);
    let bytes = match serde_json::to_vec(&pkg) {
        Ok(bytes) => bytes,
        Err(e) => return Err(unfenced(s, fence, e.to_string()).await),
    };
    // How it went, until it's known (CP-T3.2, the eighteenth and nineteenth adversarial checks'):
    // the machine decides each try once, whichever of its processes comes first (`settle`), so the
    // server's word, which may be an earlier try's come late, says only when to look. Taken over,
    // it lets go; refused (or, before any try went without a word, not passed on), it takes the try
    // back unless a newer process took it first, and goes on here. With no word, or the server's
    // own after a try that went without one, it looks: while it isn't decided, the newer process
    // may run it now, so it waits (its harness down, its queue held, its inbox fenced) and its
    // package goes again. Where the machine's record isn't kept, the word alone says, as before.
    let mut pause = UNKNOWN_FIRST;
    let mut unknown = false;
    let handed = loop {
        let word = send(bytes.clone()).await;
        let take_back = match &word {
            Ok(()) => break Ok(()),
            Err(NotHanded::Refused(_)) => true,
            Err(NotHanded::NotPassed(_)) => !unknown,
            Err(NotHanded::Unknown(_)) => false,
        };
        let why = word.err().map(|e| e.to_string()).unwrap_or_default();
        let why = match settle(attempt.clone(), s.id.clone(), take_back).await {
            Ok(Some(super::host::Decided::Taken)) => break Ok(()),
            Ok(Some(super::host::Decided::Refused)) => break Err(why),
            Ok(None) if take_back => break Err(why),
            Ok(None) => why,
            Err(e) => format!("{why}; how it went can't be read here now: {e}"),
        };
        unknown = true;
        tracing::warn!(target: "kiln.sends", event = "handover_unknown", session = %s.id, error = %why, "a session's hand-over to this machine's newer runner process isn't known to have gone or not: it takes no messages here, and runs nothing, until it is; asking again");
        moving_note(s, &format!("Handing over to this machine's newer kiln runner: how it went isn't known yet ({why}), so it may run there now. It takes no messages here until it's known; asking again"));
        wait(pause).await;
        pause = (pause * 2).min(UNKNOWN_MOST);
    };
    // Refused for sure: it goes on here, taking messages again.
    if handed.is_err()
        && let Err(e) = fence(s.id.clone(), false).await
    {
        tracing::warn!(target: "kiln.sends", event = "unfence_failed", session = %s.id, error = %e, "a session whose hand-over failed couldn't take messages again: its inbox stays fenced until it's handed over");
    }
    handed
}

/// A move whose answer never came asks the runner it went to again after this, then twice as long
/// each time, up to [`UNKNOWN_MOST`].
const UNKNOWN_FIRST: Duration = Duration::from_secs(5);
const UNKNOWN_MOST: Duration = Duration::from_secs(60);

/// Session `s`'s inbox, fenced as it began to go, takes messages again: nothing of it went, and it
/// goes on here. `why` it didn't go, as it's said.
async fn unfenced(s: &Session, fence: &FenceFor, why: String) -> String {
    if let Err(e) = fence(s.id.clone(), false).await {
        tracing::warn!(target: "kiln.sends", event = "unfence_failed", session = %s.id, error = %e, "a session that couldn't go couldn't take messages again: its inbox stays fenced until it goes");
    }
    why
}

/// Hand the session to runner `mv.to` (its turn is over, its harness down): its record, timeline
/// and queue, over reach. Ok once that runner has taken it over and runs it. One that may have taken
/// it (all of it went, and no answer came) is asked again until it says: meanwhile the session
/// takes nothing here.
#[allow(clippy::disallowed_methods)] // (e) a hand-over's measured pause
async fn hand_over(s: &Arc<Session>, kind: &'static Kind, mv: &Move, files: &Files) -> Result<(), String> {
    use super::moving::Carry;
    let (ids, fence, settle) = (&files.carried, &files.fence, &files.settle);
    if mv.local {
        // Its process is a terminal's: it stays with the process it runs in until it ends.
        if matches!(kind.protocol, super::kinds::Protocol::Terminal) {
            return Err("an agent in a terminal stays where it runs until it ends".into());
        }
        return hand_to_newer(s, kind, mv, ids, fence, settle).await;
    }
    let reach = crate::reach::node::global().ok_or_else(|| "this runner can't reach other runners (an older one?)".to_owned())?;
    let me = reach.name().to_owned();
    let mut spec = s.resume_spec();
    // Apply server-prepared target placement claim and egress ceiling to the outgoing spec without
    // touching the source session's own claim (freed on Host::release). Kept Agentfile text and
    // build secrets are never carried through the source runner (P0-1): the server delivers them
    // directly to the target runner upon `Update::Open`.
    if let Some(mi) = &mv.isolation {
        spec.claim = mi.claim.clone();
        if !mi.egress_ceiling.is_empty() {
            spec.egress_ceiling = mi.egress_ceiling.clone();
        }
    } else if spec.isolation.is_some() {
        spec.claim = None;
    }
    if spec.isolation.is_some()
        && (mv.kind.is_some() || spec.isolation.as_ref().and_then(|i| i.image.as_deref()).is_some_and(|img| img.starts_with(crate::sandbox::isolated::KEPT)))
    {
        spec.agentfile = None;
        spec.build_secrets.clear();
    }
    // Its workspace volume goes first, by Slates' own move to the node of the runner it goes to (K4,
    // `workspace::slates_move`): its harness is down, so nothing of it holds the volume. Refused, it stays here, its
    // workspace mounted again, the refusal said by kind.
    if let Some(vm) = &mv.slates {
        let made = spec.workspace.as_ref().and_then(|w| w.made.clone()).ok_or_else(|| "it has no workspace volume to move".to_owned())?;
        moving_note(s, &format!("Moving to {}: its workspace volume moves there first, by Slates' own move", mv.to));
        crate::workspace::slates_move::move_out(&made, vm).await.map_err(|refused| refused.reported())?;
        moving_note(s, &format!("Moving to {}: its workspace volume is there; handing over the conversation", mv.to));
    }
    // Going on there in another harness: its timeline says so (there too, as it travels with it).
    if let Some(to) = mv.kind {
        if !(kind.switchable() && to.switchable()) {
            return Err(format!("a conversation can't be carried from {} to {}", kind.name, to.name));
        }
        let model = mv.model.as_deref().filter(|m| !m.is_empty()).map_or_else(|| "its default model".to_owned(), |m| model_label(to, m));
        let text = format!("Going on in {} ({model}) on {} — the conversation carries over", to.name, mv.to);
        s.core.lock().upsert(&format!("harness-switch:move-{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
    }
    let (events, mut state, from_cwd, session) = {
        let core = s.core.lock();
        // The note that it was about to move is this machine's alone.
        (core.events().filter(|e| !is_move_note(&e.id)).cloned().collect::<Vec<_>>(), core.state.clone(), core.state.cwd.clone(), core.state.harness_session.clone())
    };
    let mut note = format!("This conversation moved from {me} (where it worked in {from_cwd}) to {} (it works in {} now).", mv.to, mv.cwd);
    if let Some(n) = &mv.note {
        note.push(' ');
        note.push_str(n);
    }
    let homes_root = files.host.as_ref().and_then(|h| h.upgrade()).and_then(|h| h.homes().map(std::path::Path::to_path_buf));
    let (carry, home) = match mv.kind {
        // Its record, and what its harness keeps for it in its home besides (`homes`).
        None => {
            let env = if spec.isolation.is_some() && !spec.env.iter().any(|(k, _)| k == "CLAUDE_CONFIG_DIR" || k == "HOME") {
                homes_root.as_deref().and_then(|root| super::isolated::home::host_env_for(root, &spec)).unwrap_or_else(|| spec.env.clone())
            } else {
                spec.env.clone()
            };
            // In a microVM of its own, what its harness keeps is in its person's volume here.
            let dirs = super::homes::Dirs::of_in(&spec, homes_root.as_deref());
            let timeline: Vec<_> = handed_events(&events, &state.queue).into_iter().cloned().collect();
            let harness_cwd = if spec.isolation.is_some() {
                crate::sandbox::isolated::guest_path(&from_cwd).unwrap_or_else(|_| from_cwd.clone())
            } else {
                from_cwd.clone()
            };
            let host_cwd = from_cwd.clone();
            let objective = state.objective.clone();
            crate::rt::blocking(move || {
                let carry = super::moving::record(&kind.protocol, &env, session.as_deref(), &timeline, &note)?;
                let home = dirs.map(|d| super::homes::pack_for(kind.id, &d, session.as_deref(), &host_cwd, &harness_cwd, super::moving::transcript_of(&carry), objective.as_ref()));
                Ok::<_, String>((carry, home))
            })
            .await
            .map_err(|e| format!("{e:#}"))??
        }
        // The other harness's own record of it (or the conversation in words), as a switch
        // writes one (`carried`).
        Some(to) => {
            let model = mv.model.clone().unwrap_or_default();
            let env = if spec.isolation.is_some() && !spec.env.iter().any(|(k, _)| k == "CLAUDE_CONFIG_DIR" || k == "HOME") {
                homes_root.as_deref().and_then(|root| super::isolated::home::host_env_for(root, &spec)).unwrap_or_else(|| spec.env.clone())
            } else {
                spec.env.clone()
            };
            let timeline = timeline_of(kind, &events, &state.todos, &state.queue);
            let c = carried(kind, to, &env, session, timeline, &mv.cwd, &state.model, &state.mode, &state.effort, spec.allow_bypass, &model, Some(&note)).await?;
            let (carry, there) = match c.record {
                Record::Claude { session, records } => (Carry::ClaudeLines { session: session.clone(), lines: records.iter().map(serde_json::Value::to_string).collect() }, Some(session)),
                Record::Codex(items) => (Carry::Seed { items }, None),
                Record::Words(text) => (Carry::Words { text }, None),
                Record::Nothing => (Carry::Nothing, None),
            };
            to.id.clone_into(&mut spec.kind);
            if let Some(iso) = spec.isolation.as_mut() {
                iso.image = None;
            }
            spec.model = mv.model.clone().filter(|m| !m.is_empty());
            spec.mode.clone_from(&c.mode);
            spec.effort.clone_from(&c.effort);
            spec.speed = None;
            // A program of its own was the old harness's.
            spec.program = None;
            for_harness(&mut state, there, &model, c.mode, c.effort);
            // What the old harness keeps in its home is its own: the other one doesn't read it.
            (carry, None)
        }
    };
    // Its folder's last changes go first, so it goes on there from them; then its repository's
    // state besides its files (only a synced folder's: there's a repository there to take it).
    // When a Slates volume moved directly, skip host sync/git packing.
    let (synced, out) = if mv.slates.is_some() {
        (None, GitOut::default())
    } else {
        let barrier = tracing::info_span!(target: "kiln.sync", "move.barrier", repo = tracing::field::Empty, machine = %mv.to, result = tracing::field::Empty);
        let started = Instant::now();
        let synced = files_out(s, &from_cwd, &mv.to).instrument(barrier.clone()).await;
        let waited = started.elapsed();
        barrier.record("result", if synced.is_ok() { "ok" } else { "failed" });
        if let Ok(Some(x)) = &synced {
            barrier.record("repo", x.name.as_str());
            tracing::Span::current().record("repo", x.name.as_str());
            crate::metrics::sync().move_barrier.observe(waited.as_secs_f64());
        }
        drop(barrier);
        // How this machine's part went, for the repo's activity on the server.
        let news = |repo: &str, index: u64, phase: &str, error: Option<&str>| crate::sync::wire::MoveNews {
            repo: repo.to_owned(),
            index,
            session: s.id.clone(),
            from: me.clone(),
            to: mv.to.clone(),
            phase: phase.to_owned(),
            waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
            error: error.map(str::to_owned),
        };
        let synced = match synced {
            Ok(x) => x,
            Err(why) => {
                if let Some(st) = standing(&from_cwd).await {
                    tell_move(news(&st.repo, st.reached, "failed", Some(&why)));
                }
                return Err(why);
            }
        };
        // Said now, before the machine it goes to says it went on there.
        if let Some(x) = &synced {
            tell_move(news(&x.mark.repo, x.mark.index, "left", None));
        }
        let out = match &synced {
            Some(x) => git_out(s, &from_cwd, &x.folder, &mv.to, &mv.cwd).await,
            None => Ok(GitOut::default()),
        };
        let out = match out {
            Ok(o) => o,
            Err(why) => {
                if let Some(x) = &synced {
                    tell_move(news(&x.mark.repo, x.mark.index, "failed", Some(&why)));
                }
                return Err(why);
            }
        };
        (synced, out)
    };
    let carried = carried_bytes(&out, home.as_ref());
    // Paused for a limit: it goes on there, where it moved for room, the cut-off turn first.
    let cut = picks_up_there(&mut state);
    let mut pkg = super::moving::pack(&s.id, spec, &mv.cwd, &me, &from_cwd, carry, events, state);
    // Signed for as it goes, by its identity at the epoch it leaves (docs/ci.md W27-R08).
    pkg.hand_on = crate::runner::custody::hand_on(&s.id, pkg.state.epoch, &pkg.events, "moved to another machine");
    if let Some(home) = home {
        pkg = pkg.with_home(home);
    }
    pkg.picks_up = mv.picks_up || cut;
    pkg.synced = synced.as_ref().map(|x| x.mark.clone());
    pkg.git = out.git;
    pkg.ignored = out.ignored;
    pkg.worktree = out.worktree;
    // Its inbox here fenced before its conversation goes: a copy of it this host goes on with
    // after a crash takes nothing for it (it may have gone on there), and is moved again
    // (CP-T3.2). Fenced before the ids of the messages it took are read, once what its lane holds
    // is done, so no id goes without its message (the hand-over review's point 2). What it holds
    // was copied above, after it stopped taking messages: none reached it since.
    fence(s.id.clone(), true).await.map_err(|e| format!("its inbox couldn't be fenced, so it stays here: {e}"))?;
    // The ids of the messages it took go with it (it takes none while it moves).
    // Never without them: a message sent again where it went would be taken there as new. It
    // stays here, and the move can be tried again.
    let kept = match ids(s.id.clone()).await {
        Ok(kept) => kept,
        Err(e) => return Err(unfenced(s, fence, format!("its inbox couldn't be read, so it stays here: {e}")).await),
    };
    (pkg.inbox, pkg.inbox_digests) = super::host::split_kept(kept);
    let raft_move = s.core.lock().input.as_ref().map(|i| i.inbox.session_authority()).transpose().map_err(|e| e.to_string())?.flatten();
    if let Some(manager) = &raft_move {
        match pkg.stage_move(manager, &mv.to, false) {
            Ok(source) if source == manager.identity().0 => {}
            Ok(_) => return Err("only the committed owner can move this session".into()),
            Err(why) => {
                let (authority, id, epoch) = (manager.clone(), s.id.clone(), pkg.state.epoch);
                let retained = crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || authority.propose_sync(&id, epoch, Vec::new())).await.is_ok_and(|r| r.is_ok());
                return Err(if retained { unfenced(s, fence, why).await } else { why });
            }
        }
    }
    let bytes = match pkg.move_bytes() {
        Ok(bytes) => bytes,
        Err(e) => return Err(unfenced(s, fence, e.to_string()).await),
    };
    moving_note(s, &format!("Moving to {}: handing over the conversation ({} KB)", mv.to, bytes.len() / 1024));
    let mut handed = reach.adopt(&mv.to, &bytes, false).await;
    // All of it went and no answer came: it may run there now. Going on here, it could take a
    // message it takes there too, so it doesn't: its inbox stays fenced, and it asks that runner
    // again until it says (it runs it: moved; it takes it now: moved; it refuses it: it stays).
    let mut pause = UNKNOWN_FIRST;
    while raft_move.is_none() && let Err(crate::reach::node::NotAdopted::Unknown(why)) = &handed {
        tracing::warn!(target: "kiln.sends", event = "move_unknown", session = %s.id, to = %mv.to, error = %why, "a session's move got no answer: it takes no messages here until the runner it went to says whether it took it over");
        moving_note(s, &format!("Moving to {}: no answer came ({why}), so it may run there now. It takes no messages here until {} says; asking again", mv.to, mv.to));
        crate::rt::sleep(pause).await;
        pause = (pause * 2).min(UNKNOWN_MOST);
        handed = reach.adopt(&mv.to, &bytes, true).await;
    }
    let can_reopen = if handed.is_err() && let Some(manager) = raft_move.clone() {
        let (id, epoch) = (s.id.clone(), pkg.state.epoch);
        crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || manager.propose_sync(&id, epoch, Vec::new())).await.is_ok_and(|result| result.is_ok())
    } else { handed.is_err() };
    if can_reopen
        && let Err(e) = fence(s.id.clone(), false).await
    {
        tracing::warn!(target: "kiln.sends", event = "unfence_failed", session = %s.id, error = %e, "a session whose move failed couldn't take messages again: its inbox stays fenced until it's moved");
    }
    let handed = handed.map_err(|e| e.to_string());
    if handed.is_ok() && let (Some(manager), Some(stage)) = (raft_move, pkg.raft_move) {
        let (id, destination, epoch) = (s.id.clone(), mv.to.clone(), pkg.state.epoch);
        // The destination has fsynced the native package. It activates it only upon applying
        // the elected owner's claim. An ambiguous transfer leaves this source fenced.
        let decision = async {
            manager.begin_move(&id, &destination, epoch, &stage.digest).await?;
            manager.wait_moved(&id, &destination, epoch, &stage.digest).await
        }.await;
        if let Err(error) = decision {
            let why = error.to_string();
            let retained = crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || manager.cancel_move(&id, epoch, &destination, stage.digest)).await.is_ok_and(|r| r.is_ok());
            return Err(if retained { unfenced(s, fence, why).await } else { why });
        }
    }
    if let (Some(x), Err(e)) = (&synced, &handed) {
        tell_move(crate::sync::wire::MoveNews {
            repo: x.mark.repo.clone(),
            index: x.mark.index,
            session: s.id.clone(),
            from: me.clone(),
            to: mv.to.clone(),
            phase: "failed".to_owned(),
            waited_ms: 0,
            error: Some(e.clone()),
        });
    }
    if handed.is_ok() {
        for (what, n) in carried {
            if n > 0 {
                crate::metrics::sync().move_carried_bytes.add(&[what], n);
            }
        }
    }
    handed
}

/// How the synced copy a folder is in stands, if this machine syncs one.
async fn standing(cwd: &str) -> Option<crate::sync::runner::Standing> {
    crate::sync::runner::global()?.standing(std::path::Path::new(cwd)).await
}

/// Tells the server how this machine's part of a move went, for the repo's activity.
fn tell_move(news: crate::sync::wire::MoveNews) {
    if let Some(sync) = crate::sync::runner::global() {
        sync.tell(crate::sync::wire::Msg::Move(news));
    }
}

/// What a leaving session carries besides its synced files, in bytes: what the machine it goes to
/// lacks of its git history, the files git ignores, its worktree, and what its harness keeps for
/// it in its home.
fn carried_bytes(out: &GitOut, home: Option<&super::homes::Home>) -> [(&'static str, u64); 4] {
    // Base64, as the package carries them: three bytes in four.
    let b64 = |s: &str| u64::try_from(s.len() / 4 * 3).unwrap_or(u64::MAX);
    let files = |c: &super::carry::Carried| c.files.iter().map(|f| b64(&f.data)).sum::<u64>();
    [
        ("git", out.git.as_ref().and_then(|g| g.bundle.as_deref()).map_or(0, b64)),
        ("ignored", out.ignored.as_ref().map_or(0, files)),
        ("worktree", out.worktree.as_ref().map_or(0, |w| files(&w.changed).saturating_add(files(&w.ignored)))),
        ("home", home.map_or(0, super::homes::Home::size)),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SnapshotOutcome {
    Ready,
    Fenced,
}

/// Announces the session's initial snapshot. When `Update::Open` founds a brand-new Raft group,
/// `agent::journal_session_update` already coalesced initial `Meta`, `State`, and `Changes` into
/// the single founding `Row::Session` commit, so those updates (plus a no-op `Reset { from: None }`)
/// are forwarded directly to the transport sink without 4 redundant serial Raft commits & custody
/// records.
async fn send_snapshot_updates(sink: &Sink, s: &Session, stored: bool, updates: Vec<Update>) -> SnapshotOutcome {
    let mut founded_coalesced = false;
    for u in updates {
        if stored && matches!(u, Update::Reset { .. } | Update::Events { .. }) {
            continue;
        }
        if matches!(u, Update::Open { .. }) {
            match sink.send_for_outcome(s, u).await {
                Ok(SendForOutcome::Fenced) => return SnapshotOutcome::Fenced,
                Ok(SendForOutcome::Founded) => founded_coalesced = true,
                Ok(SendForOutcome::Sent) | Err(_) => {}
            }
            continue;
        }
        if founded_coalesced && matches!(u, Update::Meta { .. } | Update::State { .. } | Update::Changes { .. } | Update::Reset { from: None }) {
            let _ = sink.send_direct(s, u).await;
            continue;
        }
        if matches!(sink.send_for_outcome(s, u).await, Ok(SendForOutcome::Fenced)) {
            return SnapshotOutcome::Fenced;
        }
    }
    if s.fencing.load(std::sync::atomic::Ordering::Acquire) {
        SnapshotOutcome::Fenced
    } else {
        SnapshotOutcome::Ready
    }
}

/// Upper bound on stdout bytes buffered from an overlapped read-only child while Raft founding
/// is still in flight; once reached, stdout polling pauses until founding commits so a noisy CLI
/// cannot grow memory unboundedly.
const PRE_PARTIAL_MAX: usize = 4 * 1024 * 1024;

struct EarlyAdapterStart {
    meta: super::model::Meta,
    mode: String,
    inventory: super::model::Inventory,
    control_values: std::collections::BTreeMap<String, serde_json::Value>,
    harness_status: Vec<super::model::StatusItem>,
    effects: Vec<super::core::Effect>,
    writes: Vec<String>,
    write_images: Vec<super::core::PendingImage>,
}

struct Prelaunched {
    spec: Spec,
    adapter: super::kinds::Adapter,
    spawned: anyhow::Result<crate::proc::Duplex>,
    partial: Vec<u8>,
    stderr_tail: Vec<u8>,
    out_open: bool,
    err_open: bool,
    early_start: Option<EarlyAdapterStart>,
    user_vars: Vec<(String, String)>,
    run_dir: Option<super::agy_launch::RunDir>,
    launching: Instant,
}

/// Fences and reaps an unprompted child process via `p.stop_fenced().await` (waiting on the exact
/// owned process handle / job object / reaper) plus containment group teardown and run-dir cleanup
/// whenever startup is fenced or aborted before committed Raft ownership is established.
async fn kill_unprompted_child(session_id: &str, spawned: anyhow::Result<crate::proc::Duplex>, run_dir: Option<super::agy_launch::RunDir>) {
    if let Ok(mut p) = spawned {
        p.stdin.close();
        p.stdout.close();
        p.stderr.close();
        if let Some(held) = p.boundary() {
            held.kill();
            held.wait_ended().await;
        } else if let Err(e) = p.stop_fenced().await {
            tracing::warn!(session = %session_id, error = %format!("{e:#}"), "fencing unprompted child process failed");
        }
        drop(p);
    }
    if let Some(g) = crate::os::contain::Group::existing(session_id) {
        let _ = end_fenced_group(&g).await;
    }
    if let Some(dir) = run_dir {
        dir.remove().await;
    }
}

/// Spawns a local duplex child in the blocking pool guarded by a shared cancellation flag. If the
/// caller cancels/fences before or during `spawn_duplex_in_pool` (or drops the receiver before
/// delivery), the owner task immediately fences and reaps the child via `kill_unprompted_child` so
/// zero orphan or split-brain processes can survive across Linux, macOS, and Windows.
async fn spawn_duplex_cancellable(
    session_id: String,
    cmd: std::process::Command,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<crate::proc::Duplex> {
    let (tx, rx) = futures::channel::oneshot::channel();
    let flag = Arc::clone(&cancelled);
    let task = async move {
        if flag.load(std::sync::atomic::Ordering::Acquire) {
            let _ = tx.send(Err(anyhow::anyhow!("session launch cancelled before spawn")));
            return;
        }
        let spawned = crate::proc::spawn_duplex_in_pool(cmd, crate::os::contain::Group::of(&session_id)).await;
        if flag.load(std::sync::atomic::Ordering::Acquire) {
            kill_unprompted_child(&session_id, spawned, None).await;
            return;
        }
        if let Err(unsent) = tx.send(spawned) {
            kill_unprompted_child(&session_id, unsent, None).await;
        }
    };
    if let Some(home) = crate::rt::shard_index() {
        crate::rt::spawn_owner(home, task);
    } else {
        crate::rt::spawn(task);
    }
    match rx.await {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!("session launch cancelled")),
    }
}

/// Replies negatively to any buffered control waiters when a session ends or fences before
/// reaching the main loop so callers never hang waiting on dropped oneshots.
fn cancel_deferred_ctls(ctls: impl IntoIterator<Item = Ctl>) {
    for ctl in ctls {
        match ctl {
            Ctl::OwnedControl { reply, .. } | Ctl::ArchiveQuiet(reply) => {
                let _ = reply.send(false);
            }
            Ctl::HandOver(reply) => {
                let _ = reply.send(Ok(None));
            }
            Ctl::Hook(_, reply) => {
                let _ = reply.send(serde_json::json!({}));
            }
            _ => {}
        }
    }
}

/// On spawn failure (when the session stays alive to restart), answers and drops only ephemeral /
/// oneshot control waiters (`OwnedControl`, `ArchiveQuiet`, `HandOver`, `Hook`, etc.) while
/// retaining `Ctl::Cmd` entries in exact arrival order (matching `carry` retention across restarts).
fn retain_cmd_deferred_ctls(deferred_ctl: &mut std::collections::VecDeque<Ctl>) {
    let mut kept = std::collections::VecDeque::new();
    for ctl in deferred_ctl.drain(..) {
        match ctl {
            Ctl::Cmd(_) => kept.push_back(ctl),
            other => cancel_deferred_ctls(std::iter::once(other)),
        }
    }
    *deferred_ctl = kept;
}

/// On spawn failure (`Err(e)`), every id in `staged_queue_ids` is already durably present in
/// `core.state.queue` (which becomes the single source of truth while the harness is down).
/// Strip staged top-level `Command::Send { id, task: None, .. }` copies from BOTH `carry` and
/// `deferred_ctl` and clear `staged_queue_ids` so subsequent `Ctl::Room`, `QueueRemove`, and
/// `QueueEdit` in the down loop never duplicate, resurrect, or stale-overwrite them, while
/// keeping non-staged commands (`SetMode`, `PauseAt`, `SkillRun`, subagent `Send`, etc.) intact.
fn unstage_queued_sends_on_spawn_err(
    carry: &mut Vec<Command>,
    deferred_ctl: &mut std::collections::VecDeque<Ctl>,
    staged_queue_ids: &mut std::collections::HashSet<String>,
) {
    if !staged_queue_ids.is_empty() {
        carry.retain(|cmd| !matches!(cmd, Command::Send { id, task: None, .. } if staged_queue_ids.contains(id)));
        deferred_ctl.retain(|ctl| {
            !matches!(ctl, Ctl::Cmd(boxed) if matches!(&**boxed, Command::Send { id, task: None, .. } if staged_queue_ids.contains(id)))
        });
        staged_queue_ids.clear();
    }
}

/// On `Command::Reset`, strips pending user messages (`Send` / `SkillRun`) from `deferred_ctl`
/// and clears `staged_queue_ids` so cancelled messages are never resurrected after reset while
/// non-message driver controls remain intact in arrival order.
fn strip_messages_from_deferred_ctls(
    deferred_ctl: &mut std::collections::VecDeque<Ctl>,
    staged_queue_ids: &mut std::collections::HashSet<String>,
) {
    let mut kept = std::collections::VecDeque::new();
    for ctl in deferred_ctl.drain(..) {
        match ctl {
            Ctl::Cmd(c) if is_message(&c) => {}
            Ctl::OwnedControl { command, reply, .. } if is_message(&command) => {
                let _ = reply.send(false);
            }
            other => kept.push_back(other),
        }
    }
    *deferred_ctl = kept;
    staged_queue_ids.clear();
}

/// Sends ONLY read-only adapter initialization control frames (e.g. Claude/Codex/ACP `initialize`,
/// Pi `get_state`) to a freshly spawned process before Raft founding commits. Runs `adapter.start`
/// against a detached scratch `Core` so `s.core` is NEVER mutated before `SnapshotOutcome::Ready`
/// (eliminating races with `journal_session_update` and leaving `s.core` spotless if fenced).
async fn start_adapter_early(s: &Session, adapter: &mut super::kinds::Adapter, stdin: &crate::memory::queue::Sender<Vec<u8>>) -> EarlyAdapterStart {
    let mut scratch = Core::new();
    {
        let core = s.core.lock();
        scratch.session_id.clone_from(&core.session_id);
        scratch.harness.clone_from(&core.harness);
        scratch.meta = core.meta.clone();
        scratch.state = core.state.clone();
    }
    adapter.start(&mut scratch);
    let (writes, write_images) = scratch.take_writes_with_images();
    let mut held = Vec::new();
    let mut held_images = Vec::new();
    let mut control = Vec::new();
    let mut held_map = std::collections::HashMap::new();
    for (idx, wire) in writes.into_iter().enumerate() {
        if super::admission::native_input(&wire) {
            held_map.insert(idx, held.len());
            held.push(wire);
        } else {
            control.push(wire);
        }
    }
    for mut img in write_images {
        if let Some(&new_idx) = held_map.get(&img.write_idx) {
            img.write_idx = new_idx;
            held_images.push(img);
        }
    }
    for w in control {
        let mut line = w.into_bytes();
        line.push(b'\n');
        let _ = stdin.send(line).await;
    }
    EarlyAdapterStart {
        meta: scratch.meta,
        mode: scratch.state.mode,
        inventory: scratch.state.inventory,
        control_values: scratch.state.control_values,
        harness_status: scratch.state.harness_status,
        effects: scratch.effects,
        writes: held,
        write_images: held_images,
    }
}

/// Merges the detached [`EarlyAdapterStart`] state into `core` once Raft founding has committed
/// (`SnapshotOutcome::Ready`), preserving metadata, controls, initial `harness_status` (Codex),
/// startup `effects` (e.g. Pi `--version`), and any held writes + images identically to a direct
/// `adapter.start(&mut core)`.
fn apply_early_adapter_start(core: &mut Core, early: EarlyAdapterStart) {
    core.meta = early.meta;
    core.touch_meta();
    core.state.mode = early.mode;
    core.state.inventory = early.inventory;
    core.state.control_values = early.control_values;
    if !early.harness_status.is_empty() {
        core.state.harness_status = early.harness_status;
    }
    core.effects.extend(early.effects);
    let (mut existing_writes, mut combined) = core.take_writes_with_images();
    let base_idx = existing_writes.len();
    existing_writes.extend(early.writes);
    core.writes = existing_writes;
    if !early.write_images.is_empty() {
        combined.extend(early.write_images.into_iter().map(|mut img| {
            img.write_idx = img.write_idx.saturating_add(base_idx);
            img
        }));
    }
    if !combined.is_empty() {
        core.restore_write_images(combined);
    }
    core.touch_state();
}

/// Whether a brand-new local host session can safely overlap its strictly read-only CLI spawn and
/// `initialize` handshake concurrently with Raft founding (`open_leader_with_seed`), with zero
/// pre-founding disk or `s.core` side effects.
fn can_overlap_readonly_launch(s: &Session, kind: &Kind, handed: bool, frozen: bool, carried: &Option<Vec<serde_json::Value>>) -> bool {
    if handed || frozen || carried.is_some() || kind.id == "antigravity" {
        return false;
    }
    {
        let mut core = s.core.lock();
        if core.state.arriving.is_some()
            || !core.has_room()
            || !core.state.overrides.components.is_empty()
            || core.events().next().is_some()
        {
            return false;
        }
    }
    let sp = s.spec.lock();
    sp.takeover_pid.is_none()
        && sp.isolation.is_none()
        && sp.container.is_none()
        && sp.workspace.as_ref().is_none_or(|w| w.kind != "volume")
}

/// Strictly side-effect-free local host harness launch (`agentenv::refresh`, `launched`,
/// `spawn_duplex_cancellable`). Never mutates `s.core`, `~/.gemini/config`, or component files
/// before `SnapshotOutcome::Ready`, and emits zero prompts or turns.
async fn launch_local_host_readonly(
    s: &Session,
    kind: &'static Kind,
    files: &Files,
    mut spec: Spec,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) -> (Spec, super::kinds::Adapter, anyhow::Result<crate::proc::Duplex>, Vec<(String, String)>, Option<super::agy_launch::RunDir>, Instant) {
    spec.agentenv = s.agentenv.lock().clone();
    spec.dirs = super::overrides::dirs(&s.core.lock().state.overrides);
    let launching = Instant::now();
    let host_homes = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.homes().map(std::path::Path::to_path_buf));
    let mut adapter = kind.adapter_in(&spec, host_homes.as_deref());
    let servers = super::kinds::acp_servers(&spec, &s.id);
    adapter.offer_mcp(servers);
    if cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return (spec, adapter, Err(anyhow::anyhow!("session launch cancelled")), Vec::new(), None, launching);
    }
    let user = super::agentenv::refresh().await;
    if cancelled.load(std::sync::atomic::Ordering::Acquire) {
        return (spec, adapter, Err(anyhow::anyhow!("session launch cancelled")), user.vars, None, launching);
    }
    let mut run_dir = None;
    let spawned = match launched(kind, &spec, &s.id, None, &mut run_dir) {
        Ok(mut p) => {
            p.env(super::survivors::MARK, &s.id);
            let (sign, kiln) = (crate::runner::identity::enabled(), crate::runner::identity::kiln_git());
            if sign || !kiln.is_empty() {
                match crate::gitsign::installed() {
                    Ok(program) => {
                        let had = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
                        for (k, v) in crate::gitsign::git_env(&program, sign.then_some(crate::gitsign::AGENT_KEY), &kiln, had) {
                            p.env(k, v);
                        }
                    }
                    Err(e) => tracing::warn!(session = %s.id, error = %format!("{e:#}"), "its git won't sign or push as the agent"),
                }
            }
            crate::os::onto_work_cpus(&mut p);
            spawn_duplex_cancellable(s.id.clone(), p, cancelled).await
        }
        Err(e) => Err(e),
    };
    (spec, adapter, spawned, user.vars, run_dir, launching)
}

fn update_staged_send(
    carry: &mut [Command],
    deferred_ctl: &mut std::collections::VecDeque<Ctl>,
    id: &str,
    text: &str,
    attachments: Option<&Vec<super::model::Attachment>>,
) {
    for cmd in carry.iter_mut() {
        if let Command::Send { id: cid, text: ctext, attachments: catts, task: None, .. } = cmd
            && cid == id
        {
            ctext.clear();
            ctext.push_str(text);
            if let Some(a) = attachments {
                catts.clone_from(a);
            }
        }
    }
    for ctl in deferred_ctl.iter_mut() {
        if let Ctl::Cmd(boxed) = ctl
            && let Command::Send { id: cid, text: ctext, attachments: catts, task: None, .. } = &mut **boxed
            && cid == id
        {
            ctext.clear();
            ctext.push_str(text);
            if let Some(a) = attachments {
                catts.clone_from(a);
            }
        }
    }
}

fn remove_staged_send(carry: &mut Vec<Command>, deferred_ctl: &mut std::collections::VecDeque<Ctl>, id: &str) {
    carry.retain(|cmd| !matches!(cmd, Command::Send { id: cid, task: None, .. } if cid == id));
    deferred_ctl.retain(|ctl| {
        !matches!(ctl, Ctl::Cmd(boxed) if matches!(&**boxed, Command::Send { id: cid, task: None, .. } if cid == id))
    });
}

/// Drains a control message arriving during `Status::Starting` (once Raft founding is committed):
/// stages `Command::Send { task: None, .. }` immediately into `core.state.queue` so accepted
/// messages appear as `queued` while the harness CLI finishes booting, preserves inbox leasing /
/// edits / cancellations durably, and routes ALL driver-level commands (`PauseAt`, `SetMode`,
/// `Reset`, `ForceStop`, `Agentenv`, `OwnedControl`, etc.) into `deferred_ctl` so the main loop
/// dispatches them in exact arrival order through the full driver command handler.
#[allow(clippy::too_many_arguments)]
async fn stage_starting_ctl(
    s: &Session,
    sink: &Sink,
    files: &Files,
    ctl: Option<Ctl>,
    carry: &mut Vec<Command>,
    deferred_ctl: &mut std::collections::VecDeque<Ctl>,
    staged_queue_ids: &mut std::collections::HashSet<String>,
    pending_move_isolation: &mut Option<MoveIsolation>,
) -> Option<Arrived> {
    match ctl {
        Some(Ctl::Cmd(c)) => match *c {
            Command::StateRead { client, read } => {
                read_state(&mut s.core.lock(), client, read);
                flush(s, sink, None).await;
            }
            Command::Moving { text } => {
                moving_note(s, &text);
                flush(s, sink, None).await;
            }
            Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                *pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
            }
            c @ Command::Send { .. } => match prepare(files, c).await {
                Ok(prepared) => {
                    if let Command::Send { id, text, attachments, overrides, reply_to, task: None, .. } = &prepared {
                        let mut core = s.core.lock();
                        if staged_queue_ids.contains(id) || core.state.queue.iter().any(|q| q.id == *id) {
                            return None;
                        }
                        core.state.queue.push(super::model::QueueItem {
                            id: id.clone(),
                            text: text.clone(),
                            at: Core::now(),
                            attachments: attachments.clone(),
                            overrides: overrides.clone(),
                            reply_to: reply_to.clone(),
                        });
                        core.touch_state();
                        staged_queue_ids.insert(id.clone());
                    }
                    if deferred_ctl.is_empty() {
                        carry.push(prepared);
                    } else {
                        // Preserve exact arrival order behind earlier driver-level commands (e.g.,
                        // `SetMode`, `PauseAt`, `Reset`) while still showing the message as `queued`.
                        deferred_ctl.push_back(Ctl::Cmd(Box::new(prepared)));
                    }
                    flush(s, sink, None).await;
                }
                Err(error) => {
                    preparation_failed(s, error).await;
                    flush(s, sink, None).await;
                }
            },
            c @ Command::SkillRun { .. } => match prepare(files, c).await {
                Ok(cmd) => {
                    if deferred_ctl.is_empty() {
                        carry.push(cmd);
                    } else {
                        deferred_ctl.push_back(Ctl::Cmd(Box::new(cmd)));
                    }
                }
                Err(error) => {
                    preparation_failed(s, error).await;
                    flush(s, sink, None).await;
                }
            },
            c @ Command::QueueEdit { .. } => {
                let edit_id = match &c {
                    Command::QueueEdit { id, .. } => id.clone(),
                    _ => String::new(),
                };
                if !staged_queue_ids.contains(&edit_id) {
                    deferred_ctl.push_back(Ctl::Cmd(Box::new(c)));
                    return None;
                }
                // Run full `journal_edit` first so inbox-backed messages resize leases, materialize
                // attachments, and persist `edit_pending` durably before mutating queue/carry.
                let mut applied_staged = false;
                let remaining = journal_edit(s, files, c, |core, cmd| {
                    if let Command::QueueEdit { id, text, attachments } = cmd {
                        if let Some(q) = core.state.queue.iter_mut().find(|q| q.id == id) {
                            q.text.clone_from(&text);
                            if let Some(a) = &attachments {
                                q.attachments.clone_from(a);
                            }
                            core.touch_state();
                        }
                        update_staged_send(carry, deferred_ctl, &id, &text, attachments.as_ref());
                        applied_staged = true;
                    }
                })
                .await;
                if let Some(cmd) = remaining {
                    match prepare(files, cmd).await {
                        Ok(Command::QueueEdit { id, text, attachments }) => {
                            {
                                let mut core = s.core.lock();
                                if let Some(q) = core.state.queue.iter_mut().find(|q| q.id == id) {
                                    q.text.clone_from(&text);
                                    if let Some(a) = &attachments {
                                        q.attachments.clone_from(a);
                                    }
                                    core.touch_state();
                                }
                            }
                            update_staged_send(carry, deferred_ctl, &id, &text, attachments.as_ref());
                            flush(s, sink, None).await;
                        }
                        Ok(other) => deferred_ctl.push_back(Ctl::Cmd(Box::new(other))),
                        Err(error) => {
                            preparation_failed(s, error).await;
                            flush(s, sink, None).await;
                        }
                    }
                } else if applied_staged {
                    flush(s, sink, None).await;
                }
            }
            Command::QueueRemove { id } => {
                if !staged_queue_ids.contains(&id) {
                    // Never drop or mutate pre-existing queued items before durable inbox disposal;
                    // let the main loop run the full `journal_edit` + adapter cancellation path.
                    deferred_ctl.push_back(Ctl::Cmd(Box::new(Command::QueueRemove { id })));
                    return None;
                }
                let input_blocked = {
                    let core = s.core.lock();
                    core.input.is_some() && !core.input_ready()
                };
                if input_blocked {
                    deferred_ctl.push_back(Ctl::Cmd(Box::new(Command::QueueRemove { id })));
                    return None;
                }
                staged_queue_ids.remove(&id);
                {
                    let mut core = s.core.lock();
                    let before = core.state.queue.len();
                    core.state.queue.retain(|q| q.id != id);
                    core.input_cancelled(&id, super::admission::CancelReason::User);
                    if core.state.queue.len() != before {
                        core.touch_state();
                    }
                }
                remove_staged_send(carry, deferred_ctl, &id);
                flush(s, sink, None).await;
            }
            Command::QueueMove { id, index } => {
                let all_staged = staged_queue_ids.contains(&id)
                    && deferred_ctl.is_empty()
                    && s.core.lock().state.queue.iter().all(|q| staged_queue_ids.contains(&q.id));
                if !all_staged {
                    deferred_ctl.push_back(Ctl::Cmd(Box::new(Command::QueueMove { id, index })));
                    return None;
                }
                let mut moved = false;
                let order: Vec<String> = {
                    let mut core = s.core.lock();
                    if let Some(pos) = core.state.queue.iter().position(|q| q.id == id) {
                        let item = core.state.queue.remove(pos);
                        let dst = index.min(core.state.queue.len());
                        core.state.queue.insert(dst, item);
                        core.touch_state();
                        moved = true;
                    }
                    core.state.queue.iter().map(|q| q.id.clone()).collect()
                };
                if moved {
                    let send_positions: Vec<usize> = carry
                        .iter()
                        .enumerate()
                        .filter_map(|(i, cmd)| matches!(cmd, Command::Send { id: cid, task: None, .. } if staged_queue_ids.contains(cid)).then_some(i))
                        .collect();
                    let mut staged_cmds: Vec<(String, Command)> = Vec::with_capacity(send_positions.len());
                    for &pos in send_positions.iter().rev() {
                        let cmd = carry.remove(pos);
                        let cid = match &cmd {
                            Command::Send { id, .. } => id.clone(),
                            _ => String::new(),
                        };
                        staged_cmds.push((cid, cmd));
                    }
                    staged_cmds.sort_by_key(|(cid, _)| order.iter().position(|o| o == cid).unwrap_or(usize::MAX));
                    for (pos, (_, cmd)) in send_positions.into_iter().zip(staged_cmds) {
                        let dst = pos.min(carry.len());
                        carry.insert(dst, cmd);
                    }
                    flush(s, sink, None).await;
                } else {
                    deferred_ctl.push_back(Ctl::Cmd(Box::new(Command::QueueMove { id, index })));
                }
            }
            // All driver-level commands (`PauseAt`, `AutoResume`, `SetMode`, `SetModel`, `Reset`,
            // `ForceStop`, `Restart`, `Agentenv`, `Override`, `Pause`, `Perms`, `MaxSubagents`,
            // `MoveOnLimit`, `LimitHold`, `Branch`, `Resume`, `OwnEdits`, `RemoveTask`, `Snapshot`,
            // `Control`, `MoveTo`, `AtState`, `MailHandoff`, etc.) replay in order through the full
            // main-loop dispatcher once the process starts.
            other => deferred_ctl.push_back(Ctl::Cmd(Box::new(other))),
        },
        Some(Ctl::HandOver(reply)) => {
            let _ = reply.send(Ok(None));
        }
        Some(Ctl::LetGo) => return Some(Arrived::End { let_go: true, archived: false }),
        Some(Ctl::Archive) => return Some(Arrived::End { let_go: false, archived: true }),
        Some(Ctl::Close) | None => return Some(Arrived::End { let_go: false, archived: false }),
        Some(Ctl::Room) => {}
        Some(Ctl::OwnedChanged) => {
            flush(s, sink, None).await;
        }
        Some(Ctl::Promotion) => {
            progress_promotion(s, files).await;
            flush(s, sink, None).await;
        }
        Some(Ctl::OwnedControl { manager, epoch, command, reply }) => {
            if reply.is_canceled() || s.epoch() != epoch {
                let _ = reply.send(false);
            } else {
                // Buffer valid-epoch `OwnedControl` while `Starting` instead of spuriously
                // returning `StaleEpoch`; `owned_event` re-validates on main-loop replay.
                deferred_ctl.push_back(Ctl::OwnedControl { manager, epoch, command, reply });
            }
        }
        Some(Ctl::ArchiveQuiet(reply)) => {
            let _ = reply.send(false);
        }
        Some(Ctl::Epoch(e)) => raise_epoch(s, files, e).await,
        Some(Ctl::Hook(_, reply)) => {
            let _ = reply.send(serde_json::json!({}));
        }
    }
    None
}

/// The session's life: start the process, pump it, and after it exits wait to be restarted.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // (e) a session's next due time; a picked 1.5 s look
async fn drive(s: Arc<Session>, kind: &'static Kind, ctl_rx: crate::memory::queue::Receiver<Ctl>, sink: Sink, on_change: Arc<dyn Fn() + Send + Sync>, files: Files, carried: Option<Vec<serde_json::Value>>, adopt: Option<Adopt>) {
    // The harness it runs in (a switch changes it); what it says is marked as its.
    let mut kind = kind;
    s.core.lock().harness = Some(kind.name.to_owned());
    // Its previews' and its effects' results, each back from the task that made it: lock-free queues,
    // unbounded as the channels they were (goal 5, plan 01a1a59c2aae), each as many as the session asked.
    let (pv_tx, pv_rx) = crate::memory::queue::unbounded::<(String, Vec<super::model::FileDiff>)>(&crate::memory::owners::CHANNELS);
    let mut changes = futures::stream::FuturesUnordered::new();
    let (fx_tx, fx_rx) = crate::memory::queue::unbounded::<Done>(&crate::memory::owners::CHANNELS);
    // Going on with the process the previous image of this process ran: its timeline came with it.
    let mut adopt = adopt;
    let handed = adopt.is_some();
    if handed {
        s.prompted.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // A new session (nothing in its timeline yet): the commit its folder has checked out as it
    // begins, the commits after it its own (the Changes tab's Commits). One that came back (a
    // restart, a move) has it, or is from before kiln kept it.
    let new = {
        let core = s.core.lock();
        (core.events().next().is_none() && core.state.started_head.is_none()).then(|| core.state.cwd.clone())
    };
    if let Some(cwd) = new.filter(|_| !handed)
        && let Some(head) = crate::workspace::git::head(std::path::Path::new(&cwd)).await
    {
        let mut core = s.core.lock();
        core.state.started_head = Some(head);
        core.touch_state();
    }
    // Taking over a session: its transcript is read once it has ended (checked again before each
    // start while it has not).
    if !handed {
        let _ = takeover_ready(&s, &sink, TAKEOVER_WAIT).await;
    }
    // A resumed Claude Code session starts from its transcript (its history), not empty.
    if kind.protocol == super::kinds::Protocol::ClaudeStreamJson && !handed {
        let (resume, env, upto) = {
            let sp = s.spec.lock();
            (sp.resume.clone(), sp.env.clone(), sp.resume_at.clone())
        };
        let empty = s.core.lock().events().next().is_none();
        if let Some(r) = resume.filter(|_| empty) {
            let session = r.clone();
            match crate::rt::blocking(move || super::transcript::history(&env, &r)).await {
                Ok(Some(lines)) => {
                    let mut core = s.core.lock();
                    super::transcript::load_upto(&mut core, &lines, upto.as_deref());
                    tracing::info!(id = %s.id, %session, events = core.events().count(), "agent session history loaded from its transcript");
                }
                _ => tracing::info!(id = %s.id, %session, "no transcript found for the resumed agent session"),
            }
        }
    }
    // Paused by a person before this runner started (its pacer's guard started its processes again
    // as the last runner ended): held again on the host immediately, or in its microVM once launched.
    let frozen = s.core.lock().state.frozen.is_some();
    let frozen_isolated = frozen && s.spec.lock().isolation.is_some();
    if frozen && !frozen_isolated && let Err(why) = crate::headroom::pause(&s.id, true) {
        let mut core = s.core.lock();
        core.state.frozen = None;
        core.touch_state();
        core.upsert(&format!("pause-refused-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: format!("No longer paused: {why}.") });
    }
    // A message that arrived while the process was down, sent once it is back.
    let mut carry: Vec<Command> = Vec::new();
    // Driver-level commands and `Ctl::OwnedControl` buffered during `Status::Starting` so the
    // main loop replays them in exact arrival order through the full command dispatcher.
    let mut deferred_ctl: std::collections::VecDeque<Ctl> = std::collections::VecDeque::new();
    // IDs staged into `core.state.queue` while `Status::Starting` so accepted messages immediately
    // appear as `queued` while the CLI boots; cleared per-item right as each staged `Send` is
    // handed to the adapter so zero duplicates occur.
    let mut staged_queue_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Server-prepared isolation state for an outgoing move (or direct server delivery on arrival);
    // declared before `files_in` so MoveIsolation is never dropped into `carry` (P0-1).
    let mut pending_move_isolation: Option<MoveIsolation> = None;
    // Read-only local host launch overlapped concurrently with Raft founding (`open_leader_with_seed`).
    let mut prelaunched: Option<Prelaunched> = None;
    // Announce it, whole, before anything else: whoever mirrors it starts from all of it. One
    // that started again from the conversation store announces all but its timeline: the store
    // has that, and the server's copy gets what it lacks as the session's stream starts.
    let stored = std::mem::take(&mut s.core.lock().stored);
    let initial_snapshot = s.snapshot();
    if can_overlap_readonly_launch(&s, kind, handed, frozen, &carried) {
        let early_spec = s.spec.lock().clone();
        let launch_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut founding_fut = Box::pin(send_snapshot_updates(&sink, &s, stored, initial_snapshot)).fuse();
        let mut launch_fut = Box::pin(launch_local_host_readonly(&s, kind, &files, early_spec, Arc::clone(&launch_cancel))).fuse();
        let mut founding_done: Option<SnapshotOutcome> = None;
        let mut early_done: Option<Prelaunched> = None;
        let mut pre_found_ctl: Vec<Option<Ctl>> = Vec::new();
        let mut early_end: Option<Arrived> = None;
        loop {
            if founding_done.is_some() && early_done.is_some() {
                break;
            }
            if founding_done == Some(SnapshotOutcome::Fenced) || early_end.is_some() {
                break;
            }
            enum BootEv {
                Founded(SnapshotOutcome),
                Launched(Box<(Spec, super::kinds::Adapter, anyhow::Result<crate::proc::Duplex>, Vec<(String, String)>, Option<super::agy_launch::RunDir>, Instant)>),
                Out(Option<Vec<u8>>),
                Err(Option<Vec<u8>>),
                Ctl(Option<Ctl>),
            }
            let ev = match early_done.as_mut() {
                Some(pre) if pre.spawned.is_ok() && ((pre.out_open && pre.partial.len() < PRE_PARTIAL_MAX) || pre.err_open) => {
                    let read_out = pre.out_open && pre.partial.len() < PRE_PARTIAL_MAX;
                    let read_err = pre.err_open;
                    let (stdout_ref, stderr_ref) = match pre.spawned.as_ref().ok() {
                        Some(p) => (Some(&p.stdout), Some(&p.stderr)),
                        None => (None, None),
                    };
                    let out_fut = async {
                        match stdout_ref {
                            Some(rx) if read_out => pipe(rx, true).await,
                            _ => futures::future::pending().await,
                        }
                    }
                    .fuse();
                    let err_fut = async {
                        match stderr_ref {
                            Some(rx) if read_err => pipe(rx, true).await,
                            _ => futures::future::pending().await,
                        }
                    }
                    .fuse();
                    futures::pin_mut!(out_fut, err_fut);
                    futures::select_biased! {
                        outcome = &mut founding_fut => BootEv::Founded(outcome),
                        chunk = out_fut => BootEv::Out(chunk),
                        chunk = err_fut => BootEv::Err(chunk),
                        ctl = ctl_rx.recv().fuse() => BootEv::Ctl(ctl.ok()),
                    }
                }
                _ => {
                    futures::select_biased! {
                        outcome = &mut founding_fut => BootEv::Founded(outcome),
                        launched = &mut launch_fut => BootEv::Launched(Box::new(launched)),
                        ctl = ctl_rx.recv().fuse() => BootEv::Ctl(ctl.ok()),
                    }
                }
            };
            match ev {
                BootEv::Founded(outcome) => {
                    founding_done = Some(outcome);
                    if outcome == SnapshotOutcome::Ready {
                        for ctl in pre_found_ctl.drain(..) {
                            if let Some(end) = Box::pin(stage_starting_ctl(&s, &sink, &files, ctl, &mut carry, &mut deferred_ctl, &mut staged_queue_ids, &mut pending_move_isolation)).await {
                                early_end = Some(end);
                                break;
                            }
                        }
                    }
                }
                BootEv::Launched(boxed) => {
                    let (spec, mut adapter, mut spawned, user_vars, run_dir, launching) = *boxed;
                    // Strictly read-only `initialize` control handshake before founding commits:
                    // runs on a detached scratch Core (zero mutation to `s.core`) and never sends
                    // prompts/turns/native_input before `SnapshotOutcome::Ready`.
                    let early_start = if founding_done.is_none()
                        && let Ok(p) = &mut spawned
                    {
                        Some(Box::pin(start_adapter_early(&s, &mut adapter, &p.stdin)).await)
                    } else {
                        None
                    };
                    let ok = spawned.is_ok();
                    early_done = Some(Prelaunched {
                        spec,
                        adapter,
                        spawned,
                        partial: Vec::new(),
                        stderr_tail: Vec::new(),
                        out_open: ok,
                        err_open: ok,
                        early_start,
                        user_vars,
                        run_dir,
                        launching,
                    });
                }
                BootEv::Out(Some(chunk)) => {
                    if let Some(pre) = early_done.as_mut() {
                        let room = PRE_PARTIAL_MAX.saturating_sub(pre.partial.len());
                        let take = chunk.len().min(room);
                        if let Some(slice) = chunk.get(..take) {
                            pre.partial.extend_from_slice(slice);
                        }
                    }
                }
                BootEv::Out(None) => {
                    if let Some(pre) = early_done.as_mut() {
                        pre.out_open = false;
                    }
                }
                BootEv::Err(Some(chunk)) => {
                    if let Some(pre) = early_done.as_mut() {
                        pre.stderr_tail.extend_from_slice(&chunk);
                        let excess = pre.stderr_tail.len().saturating_sub(8192);
                        pre.stderr_tail.drain(..excess);
                    }
                }
                BootEv::Err(None) => {
                    if let Some(pre) = early_done.as_mut() {
                        pre.err_open = false;
                    }
                }
                BootEv::Ctl(ctl) => {
                    if founding_done == Some(SnapshotOutcome::Ready) {
                        if let Some(end) = Box::pin(stage_starting_ctl(&s, &sink, &files, ctl, &mut carry, &mut deferred_ctl, &mut staged_queue_ids, &mut pending_move_isolation)).await {
                            early_end = Some(end);
                        }
                    } else {
                        match ctl {
                            None => early_end = Some(Arrived::End { let_go: false, archived: false }),
                            Some(Ctl::LetGo) => early_end = Some(Arrived::End { let_go: true, archived: false }),
                            Some(Ctl::Archive) => early_end = Some(Arrived::End { let_go: false, archived: true }),
                            Some(Ctl::Close) => early_end = Some(Arrived::End { let_go: false, archived: false }),
                            other => pre_found_ctl.push(other),
                        }
                    }
                }
            }
        }
        if let Some(Arrived::End { let_go, archived }) = early_end {
            launch_cancel.store(true, std::sync::atomic::Ordering::Release);
            if let Some(pre) = early_done.take() {
                if !let_go || pre.spawned.is_ok() || pre.run_dir.is_some() {
                    Box::pin(kill_unprompted_child(&s.id, pre.spawned, pre.run_dir)).await;
                }
            } else if !futures::future::FusedFuture::is_terminated(&launch_fut) {
                let (_, _, spawned, _, run_dir, _) = (&mut launch_fut).await;
                if !let_go || spawned.is_ok() || run_dir.is_some() {
                    Box::pin(kill_unprompted_child(&s.id, spawned, run_dir)).await;
                }
            }
            cancel_deferred_ctls(pre_found_ctl.into_iter().flatten());
            cancel_deferred_ctls(deferred_ctl.drain(..));
            if let_go {
                (files.release)(&s.id);
            } else if archived {
                let _ = sink.send_for(&s, Update::Archived).await;
            } else {
                let _ = sink.send_for(&s, Update::Closed).await;
            }
            on_change();
            return;
        }
        if founding_done != Some(SnapshotOutcome::Ready) || s.fencing.load(std::sync::atomic::Ordering::Acquire) {
            launch_cancel.store(true, std::sync::atomic::Ordering::Release);
            if let Some(pre) = early_done.take() {
                Box::pin(kill_unprompted_child(&s.id, pre.spawned, pre.run_dir)).await;
            } else if !futures::future::FusedFuture::is_terminated(&launch_fut) {
                let (_, _, spawned, _, run_dir, _) = (&mut launch_fut).await;
                Box::pin(kill_unprompted_child(&s.id, spawned, run_dir)).await;
            }
            cancel_deferred_ctls(pre_found_ctl.into_iter().flatten());
            cancel_deferred_ctls(deferred_ctl.drain(..));
            (files.release)(&s.id);
            on_change();
            return;
        }
        // Founding committed cleanly: now run the deferred post-founding side effects
        // (`unset_machine_vars`, component directory prune) that we kept strictly off the pre-founding path.
        if let Some(pre) = early_done.as_ref()
            && let Some(env) = &pre.spec.agentenv
        {
            unset_machine_vars(&s, env, &pre.user_vars);
        }
        let prune_dir = files.dir.clone();
        let _ = crate::rt::blocking(move || super::components::prune(&prune_dir, None)).await;
        prelaunched = early_done;
    } else if Box::pin(send_snapshot_updates(&sink, &s, stored, initial_snapshot)).await == SnapshotOutcome::Fenced {
        (files.release)(&s.id);
        on_change();
        return;
    }
    let mut first = !handed;
    // Its process ending never ends it: when it starts again by itself, whether its next start is
    // kiln's own start again (its wait was over, nobody asking: `ours`), and whether that start
    // picks up a turn its end cut short (`picks_up`): [`again`]'s evidence.
    let mut again_at: Option<Instant>;
    let mut ours = false;
    let mut picks_up = false;
    // A sign-in of its account's stopped it with something waiting to go to it: it starts again once that is over.
    let mut account_wait: bool;
    // Skill runs sent while there was no room on its machine for it to go to work: run once there
    // is (a message waits in its queue instead; `super::limit`).
    let mut for_room: Vec<Command> = Vec::new();
    // What its machine was last told of how it stands for its agent limit, and whether anything
    // waits to go to its harness.
    let mut stood: Option<(Work, bool)> = None;
    // Down, it was asked to start and `Core::has_room` held it: a person restarted it or sent it
    // work, or its wait after its process ended was over. It starts once there's room (`Ctl::Room`,
    // `Ctl::OwnedChanged`). What only waits in its queue (the pick-up of a turn its end cut short)
    // asks nothing, so its wait is never cut short.
    let mut start_asked = false;
    // Moved here: on once its folder's last changes are (after a restart too: its state says so).
    let arriving = s.core.lock().state.arriving.clone();
    if let Some(mark) = arriving {
        let span = tracing::info_span!(target: "kiln.sync", "move.files", repo = tracing::field::Empty, session = %s.id, result = tracing::field::Empty);
        let arrived = Box::pin(files_in(&s, &sink, &mark, &ctl_rx, &mut carry, &mut pending_move_isolation, &files)).instrument(span.clone()).await;
        span.record("result", if arrived == Arrived::GoOn { "ok" } else { "ended" });
        drop(span);
        if let Arrived::End { let_go, archived } = arrived {
            if let_go {
                (files.release)(&s.id);
            } else if archived {
                let _ = sink.send_for(&s, Update::Archived).await;
            } else {
                let _ = sink.send_for(&s, Update::Closed).await;
            }
            on_change();
            return;
        }
        {
            let mut core = s.core.lock();
            core.state.arriving = None;
            core.touch_state();
        }
        // Its files in: its repository as it was there.
        git_in(&s, &sink, &files).await;
    }
    // P0-1: an isolated session with a kept custom Agentfile (`agentfile:<id>`) that arrived from a
    // peer runner has its Agentfile text and build secrets delivered directly from the server upon
    // `Update::Open` (never routed through the source runner). Wait for that delivery before launch.
    let needs_kept_agentfile = !handed && {
        let sp = s.spec.lock();
        sp.isolation.as_ref().and_then(|i| i.image.as_deref()).is_some_and(|img| img.starts_with(crate::sandbox::isolated::KEPT)) && sp.agentfile.is_none()
    };
    if needs_kept_agentfile {
        let arrived = Box::pin(wait_move_isolation(&s, &sink, &ctl_rx, &mut carry, &mut pending_move_isolation, &files)).await;
        if let Arrived::End { let_go, archived } = arrived {
            if let_go {
                (files.release)(&s.id);
            } else if archived {
                let _ = sink.send_for(&s, Update::Archived).await;
            } else {
                let _ = sink.send_for(&s, Update::Closed).await;
            }
            on_change();
            return;
        }
        if pending_move_isolation.as_ref().is_some_and(|m| m.claim.is_none())
            && let Some(mi) = pending_move_isolation.take()
        {
            let mut sp = s.spec.lock();
            if mi.agentfile.is_some() {
                sp.agentfile = mi.agentfile;
            }
            if !mi.build_secrets.is_empty() {
                sp.build_secrets = mi.build_secrets;
            }
            if !mi.egress_ceiling.is_empty() {
                sp.egress_ceiling = mi.egress_ceiling;
            }
        }
    }
    // A rewind: the harness starts again, continuing its session from this point.
    let mut rewind_to: Option<Option<String>> = None;
    // A switch to another harness, waiting for the turn under way to end; and the conversation
    // carried over, for a harness that takes it once started (Codex), until it has.
    let mut switching: Option<Switch> = None;
    // A microVM session's harness, handed on whole as it switches harness: swapped for the next in its microVM there
    // (kiln plan 01a1dd2e…, P6c.5), never stopped here.
    let mut swap_from: Option<crate::proc::Duplex> = None;
    // A session that moved here with a new thread's history starts with it.
    let mut seed: Option<Vec<serde_json::Value>> = carried;
    // Antigravity's next process loads its session rather than resuming it (agy-t3code A33), or starts one of its own,
    // given the conversation so far (A33, A40), which that start alone is given.
    let mut reloads = false;
    let mut fresh = false;
    let mut fresh_seed = false;
    // A move to another runner, waiting for the turn under way to end.
    let mut moving: Option<Move> = None;
    // A setting its harness takes when it starts (where its commands run) changed: it starts
    // again once nothing is under way.
    let mut reloading = false;
    // Its harness starts again with a component swapped in at its path, swapped for itself in its microVM (kiln plan
    // 01a1dd2e…, P6c.3); at once where `swap_now`, its turn under way cut short.
    let mut in_place = false;
    let mut swap_now = false;
    // Its harness ran here, a process of its own: one that never did has no group of processes
    // here to end when it lets go.
    let mut ran_here = false;
    // Tasks the harness left running that a switch stopped.
    let mut left = 0usize;
    // Antigravity's account as it last looked (agy-t3code A29, A30).
    let mut account_seen = super::agy_account::seen();
    // The models it last listed (the machine keeps the list for its "new agent" and switches): not
    // those kiln named ahead of its harness (`named_ahead`), which are the machine's list already.
    let mut models_seen = s.core.lock().meta.models.clone();
    // The secrets its microVM's build is given (P4.7), taken out of the session as it starts: held
    // here for its launches' builds alone, so no copy of the session (a move, a hand-over, a resume)
    // carries them.
    let build_secrets = std::mem::take(&mut s.spec.lock().build_secrets);
    let mut recovery_breaker = RecoveryBreaker::default();
    loop {
        // The harness it ran in is down: on in the other one.
        // Its turn is over: on to the other runner (or, if that can't be, on here).
        if let Some(mv) = moving.take() {
            // From here on it takes no messages (they go where it goes); those it was sent and
            // hasn't taken go with it in its queue, and the rest it was told waits for the move.
            let held = gather(&s, &ctl_rx, &mut carry);
            let span = tracing::info_span!(target: "kiln.sync", "move", repo = tracing::field::Empty, machine = %mv.to, session = %s.id, result = tracing::field::Empty);
            let handed = Box::pin(hand_over(&s, kind, &mv, &files)).instrument(span.clone()).await;
            let result = if handed.is_ok() { "ok" } else { "failed" };
            span.record("result", result);
            drop(span);
            crate::metrics::sync().moves.inc(&[result]);
            match handed {
                Ok(()) => {
                    tracing::info!(session = %s.id, to = %mv.to, "agent session moved");
                    cancel_deferred_ctls(deferred_ctl.drain(..));
                    (files.release)(&s.id);
                    return;
                }
                Err(why) => {
                    tracing::warn!(session = %s.id, to = %mv.to, %why, "agent session could not move");
                    // It stays: it takes messages again, and what it was told meanwhile, in order.
                    *s.moving.lock() = false;
                    for c in held {
                        let _ = s.ctl.try_send(c);
                    }
                    move_failed(&s, &mv, &why);
                    flush(&s, &sink, None).await;
                    on_change();
                }
            }
            first = false;
        }
        // Started again for a setting (where its commands run): what waited in kiln's queue goes
        // to the new process.
        if std::mem::take(&mut reloading) {
            s.core.lock().hold = false;
            first = false;
        }
        if let Some(sw) = switching.take() {
            if let Some((to, carried)) = Box::pin(carry_over(&s, kind, sw, std::mem::take(&mut left), &sink)).await {
                kind = to;
                seed = carried;
                *s.carried.lock() = seed.clone();
                models_seen = s.core.lock().meta.models.clone();
            }
            first = false;
            on_change();
        }
        s.core.lock().harness = Some(kind.name.to_owned());
        let (spec, mut adapter, spawned, partial, initial_stderr_tail, initial_out_open, initial_err_open, early_start, adopted, mut run_dir, launching, anew) = if let Some(pre) = prelaunched.take() {
            (pre.spec, pre.adapter, pre.spawned, pre.partial, pre.stderr_tail, pre.out_open, pre.err_open, pre.early_start, false, pre.run_dir, pre.launching, false)
        } else {
            let mut spec = if first { s.spec.lock().clone() } else { s.resume_spec() };
            // Its environment, for this start alone: this copy of its spec goes nowhere else.
            spec.agentenv = s.agentenv.lock().clone();
            if let Some(at) = rewind_to.take() {
                spec.resume_at = at;
            }
            // The folders a person gave it while it ran (`super::overrides`): its harness takes them as it starts.
            spec.dirs = super::overrides::dirs(&s.core.lock().state.overrides);
            // A start that takes a carried conversation is the harness's new session, not an old one, and so is
            // Antigravity's of its own (agy-t3code A33, A40).
            let anew = std::mem::take(&mut fresh) && kind.id == "antigravity";
            if seed.is_some() || anew {
                spec.resume = None;
            }
            // Its start, timed from before its launch (a microVM's boot is part of it) to its getting
            // ready (`READY_SLOWEST`).
            let launching = Instant::now();
            // The process the previous image handed over, still running; else a new one.
            // Antigravity's run folder (agy-t3code A6): its process's own, deleted once that process ends here.
            match adopt.take() {
                Some(a) => match crate::proc::adopt_duplex(a.process) {
                    Ok(p) => {
                        lay_components(&s, &files, kind, &mut spec).await;
                        tracing::info!(session = %s.id, pid = p.pid, "agent session went on with its process across the upgrade");
                        (spec, a.adapter, Ok(p), a.partial, Vec::new(), true, true, None, true, None, launching, anew)
                    }
                    Err(e) => {
                        // Its process can't be reached: stopped, and started again (its conversation
                        // goes on), so two of it never run.
                        tracing::warn!(session = %s.id, error = %format!("{e:#}"), "couldn't take over the agent's process after the upgrade: it starts again");
                        crate::proc::terminate_tree(i32::try_from(a.process.pid).unwrap_or(0), forced_grace(kind)).await;
                        // What its adapter held for it goes to the new one.
                        let mut gone = a.adapter;
                        gone.let_go(&mut s.core.lock());
                        continue;
                    }
                },
                None => {
                    let reloads_now = std::mem::take(&mut reloads);
                    let swap_in = swap_from.take();
                    let launch_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let launch_cancel_inner = Arc::clone(&launch_cancel);
                    let mut launch_fut = Box::pin(async {
                        // The components a person swapped in: laid in its microVM, or its harness run from where kiln installed it.
                        lay_components(&s, &files, kind, &mut spec).await;
                        let host_homes = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.homes().map(std::path::Path::to_path_buf));
                        let mut adapter = kind.adapter_in(&spec, host_homes.as_deref());
                        let mut servers = super::kinds::acp_servers(&spec, &s.id);
                        // In a microVM, kiln's MCP only where its microVMs carry its lane (Shards D254): its bridge is there.
                        if spec.isolation.is_some() && files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.microvm()).is_none_or(|v| v.mcp().is_err()) {
                            servers.clear();
                        }
                        // In a container, none: kiln's MCP is reached through this machine's runner's socket, which no container
                        // reaches (docs/agentic.md W9).
                        if spec.container.is_some() {
                            servers.clear();
                        }
                        adapter.offer_mcp(servers);
                        if reloads_now {
                            adapter.reload();
                        }
                        // Where Antigravity's own records are, its files this machine's (agy-t3code A39, A40, A67), and kiln's
                        // skills as they are now, for its system prompt (A31).
                        if kind.id == "antigravity" {
                            if spec.container.is_none() {
                                let prof = if spec.isolation.is_some() {
                                    host_homes.as_deref().and_then(|root| super::isolated::home::host_env_for(root, &spec)).and_then(|env| {
                                        let state = env.iter().rev().find(|(k, _)| k == "XDG_STATE_HOME").map(|(_, v)| v.clone())?;
                                        Some(kiln_ci::agy::Profile::of(kiln_ci::agy::Os::Linux, &format!("{state}/kiln"), kiln_ci::agy::ACCOUNT).dir)
                                    })
                                } else {
                                    Some(super::agy_launch::profile().dir)
                                };
                                if let Some(dir) = prof {
                                    adapter.offer_profile(Some(dir));
                                }
                            }
                            let bridge = Arc::clone(&s.core.lock().skill_bridge);
                            let folder = crate::skills::place::root().join("sessions").join(&s.id);
                            if let Ok((text, standing)) = crate::rt::blocking(move || bridge.lock().standing(&folder)).await {
                                adapter.offer_system_prompt(Some(text), Some(standing));
                            }
                        }
                        if let Some(items) = &seed {
                            adapter.seed(items.clone());
                        }
                        let blocked = if spec.takeover_pid.is_some() { takeover_ready(&s, &sink, Duration::from_secs(3)).await } else { None };
                        let isolated = spec.isolation.is_some();
                        // It runs with its user's environment as it is now (its PATH, and an API key it signs
                        // in by: `kinds::set_env`), its login shell's among it (asked, unless what it said is
                        // kept until one of its startup files changes); and its environment's `machine`
                        // variables are read from it, in a microVM too. One its user hasn't is said.
                        if blocked.is_none() && (!isolated || spec.agentenv.is_some()) {
                            let user = super::agentenv::refresh().await;
                            if let Some(env) = &spec.agentenv {
                                unset_machine_vars(&s, env, &user.vars);
                            }
                        }
                        // Its workspace readied before anything of its harness reads its folder, by the one path every start
                        // takes (`workspace::prepare`): mounted again where it says (one that moved here with it waits for its new
                        // owner to answer, K4), or made anew where its volume is gone, which its session keeps from then on.
                        let blocked = if blocked.is_none() && launch_cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                            Some("session launch cancelled".to_owned())
                        } else {
                            blocked
                        };
                        let blocked = match blocked {
                            None => {
                                let volume = |spec: &Spec| spec.workspace.as_ref().and_then(|w| w.made.as_ref()).map(|m| m.volume.clone());
                                let was = volume(&spec);
                                match crate::workspace::prepare(&mut spec, &s.id).await {
                                    Ok(()) => {
                                        if volume(&spec) != was {
                                            {
                                                let mut kept = s.spec.lock();
                                                kept.workspace.clone_from(&spec.workspace);
                                                kept.cwd.clone_from(&spec.cwd);
                                            }
                                            {
                                                let mut info = s.info.lock();
                                                info.workspace.clone_from(&spec.workspace);
                                                if let Some(cwd) = &spec.cwd {
                                                    info.cwd.clone_from(cwd);
                                                }
                                            }
                                            on_change();
                                        }
                                        None
                                    }
                                    Err(e) => Some(format!("its workspace: {e:#}")),
                                }
                            }
                            other => other,
                        };
                        let blocked = if blocked.is_none() && launch_cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                            Some("session launch cancelled".to_owned())
                        } else {
                            blocked
                        };
                        // What it needs before it starts (kiln's MCP server in Antigravity's own config).
                        if blocked.is_none() && !isolated && spec.container.is_none() {
                            kind.prepare(&spec).await;
                        }
                        let blocked = if blocked.is_none() && launch_cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                            Some("session launch cancelled".to_owned())
                        } else {
                            blocked
                        };
                        // Antigravity on this machine: found, its private profile made ready and its BROWSER helper checked, with a
                        // run folder of its own (agy-t3code A1-A9).
                        let mut agy = if blocked.is_none() && !isolated && spec.container.is_none() && kind.id == "antigravity" { Some(super::agy_launch::ready(&spec).await) } else { None };
                        let blocked = if blocked.is_none() && launch_cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                            Some("session launch cancelled".to_owned())
                        } else {
                            blocked
                        };
                        let mut run_dir = if blocked.is_some() { agy.take().and_then(Result::ok).map(|r| r.process().1) } else { None };
                        let spawned = match blocked {
                            Some(why) => Err(anyhow::anyhow!(why)),
                            // Isolated: its harness is a member of its image in a microVM of its own, through
                            // the machine's microVMs (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17), and
                            // never a process here; a machine without them refuses it.
                            None if isolated => {
                                let host = files.host.as_ref().and_then(std::sync::Weak::upgrade);
                                match host.as_ref().and_then(|h| h.microvm()) {
                                    Some(vms) => crate::sandbox::isolated::launch(kind, &spec, &s.id, vms.as_ref(), host.as_ref().and_then(|h| h.homes()), host.clone(), &build_secrets, swap_in).await,
                                    None => Err(anyhow::anyhow!("{}", crate::sandbox::NO_MICROVM)),
                                }
                            }
                            // In a container of its own on its workspace's volume, through the machine's container engine
                            // (docs/agentic.md W9), its harness the image's, never a process here.
                            None if spec.container.is_some() => {
                                let image = spec.container.as_ref().map(|c| c.image.clone()).unwrap_or_default();
                                crate::sandbox::container::launch(kind, &spec, &image).await
                            }
                            // In the session's group of processes where the machine has them, and marked as
                            // its, and so is everything it starts (`survivors`).
                            None => match launched(kind, &spec, &s.id, agy, &mut run_dir) {
                                Ok(mut p) => {
                                    p.env(super::survivors::MARK, &s.id);
                                    // Its git signs as the agent, through this runner (W27-R03), where the
                                    // server issues identities, and pushes to kiln as the agent where the
                                    // server gives it a credential of its own; the person's own
                                    // configuration, key and credential never.
                                    let (sign, kiln) = (crate::runner::identity::enabled(), crate::runner::identity::kiln_git());
                                    if sign || !kiln.is_empty() {
                                        match crate::gitsign::installed() {
                                            Ok(program) => {
                                                let had = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
                                                for (k, v) in crate::gitsign::git_env(&program, sign.then_some(crate::gitsign::AGENT_KEY), &kiln, had) {
                                                    p.env(k, v);
                                                }
                                            }
                                            Err(e) => tracing::warn!(session = %s.id, error = %format!("{e:#}"), "its git won't sign or push as the agent"),
                                        }
                                    }
                                    // Off the cores of a server beside it, and so is everything it starts
                                    // (docs/priority.md, "Legs and agents keep off the server's cores").
                                    crate::os::onto_work_cpus(&mut p);
                                    spawn_duplex_cancellable(s.id.clone(), p, Arc::clone(&launch_cancel_inner)).await
                                }
                                Err(e) => Err(e),
                            },
                        };
                        if launch_cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                            if spawned.is_ok() || run_dir.is_some() {
                                kill_unprompted_child(&s.id, spawned, run_dir).await;
                            }
                            return (spec, adapter, Err(anyhow::anyhow!("session launch cancelled")), None);
                        }
                        (spec, adapter, spawned, run_dir)
                    })
                    .fuse();
                    // Drain `ctl_rx` while launching so accepted messages appear as `queued`
                    // immediately instead of sitting invisible until the CLI finishes booting.
                    let (spec, adapter, spawned, run_dir) = loop {
                        futures::select_biased! {
                            done = &mut launch_fut => break done,
                            ctl = ctl_rx.recv().fuse() => {
                                if let Some(Arrived::End { let_go, archived }) = Box::pin(stage_starting_ctl(&s, &sink, &files, ctl.ok(), &mut carry, &mut deferred_ctl, &mut staged_queue_ids, &mut pending_move_isolation)).await {
                                    launch_cancel.store(true, std::sync::atomic::Ordering::Release);
                                    if !futures::future::FusedFuture::is_terminated(&launch_fut) {
                                        let (_, _, spawned, run_dir) = (&mut launch_fut).await;
                                        if !let_go || spawned.is_ok() || run_dir.is_some() {
                                            Box::pin(kill_unprompted_child(&s.id, spawned, run_dir)).await;
                                        }
                                    }
                                    cancel_deferred_ctls(deferred_ctl.drain(..));
                                    if let_go {
                                        (files.release)(&s.id);
                                    } else if archived {
                                        let _ = sink.send_for(&s, Update::Archived).await;
                                    } else {
                                        let _ = sink.send_for(&s, Update::Closed).await;
                                    }
                                    on_change();
                                    return;
                                }
                            }
                        }
                    };
                    (spec, adapter, spawned, Vec::new(), Vec::new(), true, true, None, false, run_dir, launching, anew)
                }
            }
        };
        again_at = None;
        account_wait = false;
        let mut account_stop = false;
        // What kiln's restart rule reads of this run ([`Ran`]): one taken over across an upgrade
        // isn't a start, so it times none.
        let mut ran = Ran { launched: spawned.is_ok(), again: std::mem::take(&mut ours), picking_up: std::mem::take(&mut picks_up), ..Ran::default() };
        let mut code = None;
        let mut error = None;
        match spawned {
            Err(e) => {
                error = Some(format!("{e:#}"));
                retain_cmd_deferred_ctls(&mut deferred_ctl);
                unstage_queued_sends_on_spawn_err(&mut carry, &mut deferred_ctl, &mut staged_queue_ids);
                if let Some(dir) = run_dir.take() {
                    dir.remove().await;
                }
                // Its next start is as this one was to be (agy-t3code A33, A40).
                reloads = adapter.reloads();
                fresh = anew;
            }
            Ok(mut p) => {
                // Its process here; none for a harness its boundary holds (a microVM's member).
                let host_pid = p.host_pid();
                *s.pid.lock() = host_pid;
                crate::headroom::mark_subagent(&s.id, spec.subagent);
                crate::headroom::set_harness_pid(&s.id, host_pid);
                s.began(&p);
                // What a person changed of it while it ran before, given again (a restart, a resume, a restore).
                reapply_overrides(&s, p.boundary()).await;
                // Where its harness keeps its conversations, as its launch laid them out: in each record of
                // where it ran.
                let kept_in = p.boundary().and_then(|h| h.kept_in().map(str::to_owned));
                keep_ran_in(&s, &files, kept_in.as_deref()).await;
                ran_here = true;
                if adopted {
                    let mut core = s.core.lock();
                    // An older image may have left what the harness before a switch ran looking live.
                    core.settle_foreign();
                    adapter.upgraded(&mut core);
                    for c in carry.drain(..) {
                        if let Command::Send { id, task: None, .. } = &c
                            && staged_queue_ids.remove(id)
                        {
                            core.state.queue.retain(|q| q.id != *id);
                            core.touch_state();
                        }
                        match c {
                            Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                                pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                            }
                            c @ Command::MoveTo { .. } => {
                                let _ = s.ctl.try_send(Ctl::Cmd(Box::new(c)));
                            }
                            c => adapter.command(&mut core, c),
                        }
                    }
                    drop(core);
                    if kind.protocol != super::kinds::Protocol::CodexAppServer {
                        read_unread_children(&s);
                    }
                } else {
                    let mut core = s.core.lock();
                    core.state.exit = None;
                    core.set_status(Status::Starting);
                    core.touch_state();
                    if let Some(early) = early_start {
                        apply_early_adapter_start(&mut core, early);
                    } else {
                        adapter.start(&mut core);
                    }
                    let managed = s.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.inbox().cloned()).is_some_and(|i| !matches!(i.session_authority(), Ok(None)));
                    if !s.prompted.swap(true, std::sync::atomic::Ordering::Relaxed) && !managed && let Some(prompt) = spec.prompt.clone().filter(|p| !p.trim().is_empty()) {
                        // Its id is the session's own (CP-T3.2): made once, the same if it's ever made again.
                        let id = opening_prompt_id(&s.id);
                        adapter.command(&mut core, Command::Send { id, text: prompt, mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None });
                    }
                    for c in carry.drain(..) {
                        if let Command::Send { id, task: None, .. } = &c
                            && staged_queue_ids.remove(id)
                        {
                            core.state.queue.retain(|q| q.id != *id);
                            core.touch_state();
                        }
                        match c {
                            Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                                pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                            }
                            c @ Command::MoveTo { .. } => {
                                let _ = s.ctl.try_send(Ctl::Cmd(Box::new(c)));
                            }
                            c => adapter.command(&mut core, c),
                        }
                    }
                    drop(core);
                    if kind.protocol != super::kinds::Protocol::CodexAppServer {
                        read_unread_children(&s);
                    }
                }
                on_change();
                let mut jobs = flush(&s, &sink, Some(&p.stdin)).await;
                let mut buf: Vec<u8> = partial;
                // How much of `buf` is known to hold no newline ([`whole_lines`]).
                let mut scanned = 0usize;
                if !buf.is_empty() && !adopted {
                    {
                        let mut core = s.core.lock();
                        for line in whole_lines(&mut buf, &mut scanned) {
                            adapter.line(&mut core, &String::from_utf8_lossy(&line));
                        }
                        if super::pause::stop_mid_turn(&mut core) {
                            adapter.command(&mut core, Command::Interrupt);
                        }
                    }
                    let mut more = flush(&s, &sink, Some(&p.stdin)).await;
                    jobs.previews.append(&mut more.previews);
                    jobs.changes.append(&mut more.changes);
                }
                let mut stderr_tail: Vec<u8> = initial_stderr_tail;
                let mut out_open = initial_out_open;
                let mut err_open = initial_err_open;
                let mut last_session = s.core.lock().state.harness_session.clone();
                let mut last_queue = 0usize;
                let mut last_pause = pause_marks(&s.core.lock().state);
                let mut next_tick = Instant::now() + TICK;
                // It is being ended for a switch (it is idle).
                let mut ending = false;
                // Stopped by force (`Command::ForceStop`): it starts again now, whatever is under way.
                let mut forcing = false;
                // Reset (`Command::Reset`): stopped by force, and once its harness is down what it had pending ends
                // (`reset_session`), who asked and their words said in its timeline.
                let mut resetting: Option<(Option<String>, Option<String>)> = None;
                // Where this machine keeps what's an agent's own: whose each file it changes is.
                let roots = std::sync::Arc::new(super::whose::Roots::of(&spec));
                // The agent-control link it's driven over, said once it's made.
                let mut linking = link_made(p.boundary());
                // Its run's boundary as its end records it (P7.1's measures): kept apart from `p`, which a switch in
                // its microVM hands on to the next harness's launch (P6c.5), and read again as a resume replaces `p`.
                let mut boundary = p.boundary();
                // Restore-frozen in a microVM: pause the freshly launched microVM via `Held::pause`.
                if s.core.lock().state.frozen.is_some()
                    && let Some(held) = &boundary
                    && let Err(why) = held.pause(true).await
                {
                    let mut core = s.core.lock();
                    core.state.frozen = None;
                    core.touch_state();
                    core.upsert(&format!("pause-refused-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text: format!("No longer paused: {why}.") });
                }
                // agy as a process of this machine's or inside a microVM (agy-t3code A59, W7).
                let agy_group = if kind.id == "antigravity" { p.host_pid() } else { None };
                let agy_active = kind.id == "antigravity" && (agy_group.is_some() || boundary.is_some());
                // Its place among its account's processes, and what it says of the account (agy-t3code A26, A29, A30).
                let account = agy_active.then(|| run_dir.as_ref().and_then(super::agy_launch::RunDir::running).unwrap_or_else(super::agy_account::Running::adopted));
                let mut heard = super::agy_account::Heard::of(account.as_ref());
                loop {
                    for job in jobs.previews.drain(..) {
                        let tx = pv_tx.clone();
                        crate::rt::spawn(async move {
                            let id = job.approval.clone();
                            let diffs = crate::rt::blocking(move || super::claude::preview(&job.tool, &job.input, &job.cwd, job.seen.as_ref())).await.unwrap_or_default();
                            let _ = tx.send((id, diffs)).await;
                        });
                    }
                    for job in jobs.changes.drain(..) {
                        // Placed among its folder's repository's working trees (a worktree it went into),
                        // and said whose it is: this project's, the person's or an agent's own.
                        let (home, folders) = {
                            let mut core = s.core.lock();
                            core.start_change(&job.abs);
                            let cwd = core.state.cwd.clone();
                            core.note_folder(&cwd);
                            (cwd, core.folders().to_vec())
                        };
                        let roots = roots.clone();
                        let workspace = s.spec.lock().workspace.clone();
                        changes.push(async move {
                            let abs = job.abs.clone();
                            let change = crate::rt::blocking(move || super::diff::placed_change(&job, &home, &folders, &roots, workspace.as_ref())).await.unwrap_or_default();
                            (abs, change)
                        });
                    }
                    // Antigravity's turn has limits of its own between ticks (agy-t3code A37-A41).
                    let wake = adapter.due().map_or(next_tick, |at| next_tick.min(Instant::now() + Duration::from_millis(u64::try_from(at.saturating_sub(Core::now())).unwrap_or(0))));
                    let ev = if let Some(c) = deferred_ctl.pop_front() {
                        if let Ctl::Cmd(boxed) = &c
                            && let Command::Send { id, task: None, .. } = &**boxed
                            && staged_queue_ids.remove(id)
                        {
                            let mut core = s.core.lock();
                            core.state.queue.retain(|q| q.id != *id);
                            core.touch_state();
                        }
                        Ev::Ctl(Some(c))
                    } else {
                        futures::select_biased! {
                            c = ctl_rx.recv().fuse() => Ev::Ctl(c.ok()),
                            () = input_budget(&s).fuse() => Ev::InputBudget,
                            () = promotion_journal(&s).fuse() => Ev::PromotionJournal,
                            c = changes.select_next_some() => Ev::Change(c),
                            o = pipe(&p.stdout, out_open).fuse() => Ev::Out(o),
                            e = pipe(&p.stderr, err_open).fuse() => Ev::Err(e),
                            d = pv_rx.recv().fuse() => Ev::Preview(d.ok()),
                            f = fx_rx.recv().fuse() => Ev::Fx(f.ok()),
                            x = (&mut p.exit).fuse() => Ev::Exit(x.ok().flatten()),
                            l = linking => Ev::Linked(l),
                            _ = crate::rt::sleep_until(wake).fuse() => Ev::Tick,
                            () = held_room(&s.core).fuse() => Ev::Room,
                            () = super::agy_account::stopped(account.as_ref().filter(|_| !account_stop)).fuse() => Ev::AccountStop,
                            (gone, now) = super::agy_account::gone(account.is_some(), account_seen).fuse() => Ev::AccountGone(gone, now),
                        }
                    };
                    let Some((ev, control)) = owned_event(&s, ev) else { continue };
                    match ev {
                        Ev::Ctl(Some(Ctl::OwnedControl { reply, .. })) => { let _ = reply.send(false); }
                        Ev::Out(Some(chunk)) => {
                            buf.extend_from_slice(&chunk);
                            let mut core = s.core.lock();
                            for line in whole_lines(&mut buf, &mut scanned) {
                                adapter.line(&mut core, &String::from_utf8_lossy(&line));
                            }
                            // At its stop point in the middle of a turn: it stops at its next step.
                            if super::pause::stop_mid_turn(&mut core) {
                                adapter.command(&mut core, Command::Interrupt);
                            }
                        }
                        Ev::Out(None) => {
                            out_open = false;
                            if !err_open {
                                // Both pipes closed: the exit status follows.
                                code = (&mut p.exit).await.ok().flatten();
                                break;
                            }
                        }
                        Ev::Err(Some(chunk)) => {
                            stderr_tail.extend_from_slice(&chunk);
                            let excess = stderr_tail.len().saturating_sub(8192);
                            stderr_tail.drain(..excess);
                            // agy's sign-in asked for outside a sign-in (agy-t3code A10).
                            adapter.stderr(&mut s.core.lock(), &String::from_utf8_lossy(&chunk));
                        }
                        Ev::Err(None) => {
                            err_open = false;
                            if !out_open {
                                code = (&mut p.exit).await.ok().flatten();
                                break;
                            }
                        }
                        Ev::Ctl(Some(Ctl::Cmd(c))) => {
                            let prepared = journal_edit(&s, &files, *c, |core, command| adapter.command(core, command)).await;
                            match prepared {
                            None => {},
                            Some(command) => match command {
                            Command::StateRead { client, read } => read_state(&mut s.core.lock(), client, read),
                            Command::MailHandoff { client, revision, handoff, turn, ids, response_digest } => register_handoff(&s, client, revision, handoff, turn, ids, response_digest).await,
                            Command::AtState { client, revision, command } => {
                                at_state(&mut s.core.lock(), client, &revision, *command, |core, command| adapter.command(core, command));
                            }
                            Command::Restart => {
                                recovery_breaker.reset(&s.id);
                                if s.core.lock().state.status == Status::Exited {
                                    rewind_to = Some(None);
                                }
                            }
                            // Its environment replaced: its harness takes it as it starts, so it starts again
                            // (the conversation goes on) once nothing is under way, unless told to wait.
                            Command::Agentenv { agentenv, restart } => {
                                let words = agentenv_words(agentenv.as_ref());
                                *s.agentenv.lock() = agentenv;
                                let mut core = s.core.lock();
                                let text = if restart {
                                    let when = if settled_core(&core) { "now" } else { "once this turn ends" };
                                    core.hold = true;
                                    reloading = true;
                                    format!("{words} — {} starts again with it {when}; the conversation goes on", kind.name)
                                } else {
                                    format!("{words} — {} takes it when it next starts", kind.name)
                                };
                                core.upsert(&format!("agentenv:{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                                drop(core);
                                on_change();
                            }
                            Command::ForceStop => {
                                recovery_breaker.reset(&s.id);
                                // You ended the turn: a restart before it's back doesn't take it up again.
                                s.turn_open.store(false, std::sync::atomic::Ordering::Relaxed);
                                let text = format!("Stopped by force: {} starts again, the conversation going on; what it was running stopped with it", kind.name);
                                s.core.lock().upsert(&format!("force-stop:{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                                forcing = true;
                            }
                            // Reset (docs/agents.md, "Reset"): what it runs ends with its harness, now, and what it had
                            // pending once that's down; it starts again at once, the turn under way not taken up again.
                            Command::Reset { by, why } => {
                                recovery_breaker.reset(&s.id);
                                s.turn_open.store(false, std::sync::atomic::Ordering::Relaxed);
                                s.stop_owned_reach(None);
                                stop_left(&s, None).await;
                                resetting = Some((by, why));
                                forcing = true;
                            }
                            Command::Snapshot => {
                                for u in s.snapshot() {
                                    let _ = sink.send_for(&s, u).await;
                                }
                            }
                            // What one who changed its files did alone: the session keeps that, whatever its harness.
                            Command::OwnEdits { client, by } => s.core.lock().ask_own(client, &by),
                            // A subagent of its harness's that ended, removed: the session's own, whatever its harness.
                            Command::RemoveTask { task } => {
                                if s.core.lock().remove_task(&task) {
                                    on_change();
                                }
                            }
                            Command::Control { id, value } if id == "rename" => {
                                if let Some(c) = name_session(&s, value.as_ref()) {
                                    adapter.command(&mut s.core.lock(), c);
                                }
                                on_change();
                            }
                            // Where its commands run: its harness takes that when it starts, so it
                            // starts again (the conversation goes on) once nothing is under way.
                            Command::Control { id, value } if id == "reach" => {
                                if set_reach(&s, value.as_ref()) {
                                    let mut core = s.core.lock();
                                    let when = if settled_core(&core) { "now" } else { "once this turn ends" };
                                    let text = format!("{} — {} starts again with that {when}; the conversation goes on", reach_words(core.state.reach.as_deref()), kind.name);
                                    core.upsert(&format!("harness-switch:reach-{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                                    core.hold = true;
                                    drop(core);
                                    reloading = true;
                                }
                                on_change();
                            }
                            Command::SetModel { model, kind: Some(to) } if to != kind.id => {
                                if let Some(sw) = wanted(&s, kind, &to, model, swaps_here(&files)) {
                                    switching = Some(sw);
                                }
                            }
                            Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                                pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                            }
                            Command::MoveTo { to, cwd, note, now, kind: into, model, local, native, slates } => {
                                // No turn under way, only what its harness never started: nothing
                                // would end the wait (Slates, 2026-11-20: 2.5 minutes, until its
                                // person's message stopped it).
                                let unstarted = adapter.unstarted_only(&s.core.lock());
                                let iso = if local { None } else { pending_move_isolation.take() };
                                if let Some(mv) = move_wanted(&s, to, cwd, note, now, unstarted, into.as_deref().and_then(Kind::get).filter(|k| k.id != kind.id), model, local, native, slates, iso) {
                                    // Not waiting for the turn: it stops here, and goes on there.
                                    // Or none is under way: asked what it holds, its harness
                                    // answers, and what it never started leaves the session.
                                    if mv.picks_up || unstarted {
                                        adapter.command(&mut s.core.lock(), Command::Interrupt);
                                    }
                                    moving = Some(mv);
                                }
                            }
                            Command::Moving { text } => moving_note(&s, &text),
                            // What it left running that kiln took back over: kiln stops it.
                            Command::StopTask { task } if task.starts_with(crate::reach::owned::PREFIX) => {
                                s.stop_owned_reach(Some(&task));
                            }
                            Command::StopTask { task } if task.starts_with(super::survivors::LEFT) => {
                                stop_left(&s, Some(&task)).await;
                                on_change();
                            }
                            Command::StopTasks => {
                                s.stop_owned_reach(None);
                                stop_left(&s, None).await;
                                adapter.command(&mut s.core.lock(), Command::StopTasks);
                                on_change();
                            }
                            // A pause (`harness::pause`): ended by a person, its timer set, its stop
                            // point set, or one started because another session on the account
                            // reached the limit.
                            Command::Resume => {
                                let mut core = s.core.lock();
                                // Going on regardless: the stop point leaves the windows past it be.
                                super::pause::waive_stop_point(&mut core);
                                if let Some(p) = super::pause::release(&mut core, "Resumed by you.") {
                                    adapter.go_on(&mut core, p);
                                }
                                drop(core);
                                on_change();
                            }
                            Command::AutoResume { on } => {
                                let mut core = s.core.lock();
                                core.state.manual_resume = !on;
                                if let Some(p) = core.state.pause.as_mut() {
                                    p.auto = on;
                                }
                                core.touch_state();
                                drop(core);
                                on_change();
                            }
                            Command::PauseAt { percent } => {
                                let mut core = s.core.lock();
                                core.state.pause_at = percent.filter(|p| (1..=100).contains(p));
                                core.touch_state();
                                drop(core);
                                on_change();
                            }
                            // A person's pause of the whole of it: its processes, or its microVM, held where they are.
                            Command::Pause { on, task: None } => {
                                pause_session(&s, on, p.boundary()).await;
                                on_change();
                            }
                            // A person's branch: a new session beside it, or of its own.
                            Command::Branch { words, top, task } => {
                                branch(&s, &files, &words, top, task.as_deref());
                                on_change();
                            }
                            // What a person lets the whole of it do (the server narrowed it to its parent's).
                            Command::Perms { perms, task: None } => {
                                let mut core = s.core.lock();
                                core.state.perms = perms;
                                core.touch_state();
                                adapter.perms_changed(&mut core);
                                drop(core);
                                on_change();
                            }
                            // A live override, in place (`super::overrides`): a harness that takes its folders only as
                            // it starts starts again with them, the conversation going on, once nothing is under way.
                            // A component swapped in at its harness's path: it starts again with it (in a microVM, swapped
                            // for itself there), once nothing is under way, or at once where forced.
                            Command::Override { change } => {
                                let force = change.forced();
                                let again = take_override(&s, change, p.boundary(), Some(&mut adapter), kind, &files).await;
                                if again != Restarts::No {
                                    let mut core = s.core.lock();
                                    let when = if force || settled_core(&core) { "now" } else { "once this turn ends" };
                                    let text = match again {
                                        Restarts::Folders => format!("{} takes its folders as it starts: it starts again with them {when}; the conversation goes on", kind.name),
                                        _ => format!("{} starts again with its component {when}; the conversation goes on", kind.name),
                                    };
                                    core.upsert(&format!("harness-switch:dirs-{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                                    core.hold = true;
                                    drop(core);
                                    reloading = true;
                                    in_place |= again == Restarts::InPlace;
                                    match again {
                                        Restarts::InPlace if force => swap_now = true,
                                        Restarts::Component if force => forcing = true,
                                        _ => {}
                                    }
                                }
                                on_change();
                            }
                            Command::MaxSubagents { count } => {
                                let mut core = s.core.lock();
                                core.state.max_subagents = count.filter(|n| *n >= 1);
                                core.touch_state();
                                drop(core);
                                on_change();
                            }
                            Command::MoveOnLimit { on, to, kind, model } => {
                                let mut core = s.core.lock();
                                core.state.move_on_limit = on;
                                // Off is a choice to wait: going on is every conversation's own otherwise.
                                core.state.wait_at_limit = !on;
                                core.state.move_plan = if on { super::model::MovePlan { to, kind, model } } else { super::model::MovePlan::default() };
                                core.touch_state();
                                drop(core);
                                on_change();
                            }
                            Command::LimitHold { window, until, said, account, .. } => {
                                let mut core = s.core.lock();
                                super::pause::account_hold(&mut core, super::pause::Hit { window, until, said }, account);
                                drop(core);
                                on_change();
                            }
                            c => {
                                granted_by(&s, kind, &c);
                                // A model of its own harness: no switch after all.
                                if matches!(c, Command::SetModel { .. }) && switching.take().is_some() {
                                    let mut core = s.core.lock();
                                    core.hold = false;
                                    core.state.switching = None;
                                    core.touch_state();
                                    if let Some(e) = core.get_mut("switch-pending") {
                                        e.body = super::model::Body::Notice { level: Level::Info, text: "Switch cancelled".to_owned() };
                                    }
                                }
                                let c = match prepare(&files, c).await { Ok(command) => command, Err(error) => { preparation_failed(&s, error).await; continue; } };
                                let control = control_set(&c);
                                let granted = {
                                    let mut core = s.core.lock();
                                    // No room on its machine for it to go to work: a skill run waits
                                    // for room (`super::limit`).
                                    if matches!(c, Command::SkillRun { .. }) && !core.has_room() {
                                        for_room.push(c);
                                        None
                                    }
                                    // Paused (or at its stop point), or no room on its machine for it
                                    // to go to work: a message waits in the queue.
                                    else if let Some(c) = super::pause::let_through(&mut core, c) {
                                        adapter.command(&mut core, c);
                                        // A permission control a person set is their grant, as it stands once taken.
                                        control.and_then(|(id, value)| control_grant(kind, &core, &id, value.as_ref()))
                                    } else {
                                        None
                                    }
                                };
                                if let Some(level) = granted {
                                    record_grant(&s, level);
                                }
                            }
                        }
                        }
                        },
                        // There may be room on its machine now, or its input may take writes again
                        // (`Session::input_changed`: its journal read back, its fence lifted, its
                        // promotion done), each of which `Core::has_room` holds work for: the skill
                        // runs that waited go, then its queue, if it may go to work now (kiln plan
                        // 01a1cd8e862e7169a074db3d5fa33f3d step 35: a resumed agent's opening prompt,
                        // held while its input restored, stayed queued).
                        Ev::Ctl(Some(Ctl::Room | Ctl::OwnedChanged)) => {
                            let mut core = s.core.lock();
                            if !for_room.is_empty() && core.has_room() {
                                for c in for_room.drain(..) {
                                    adapter.command(&mut core, c);
                                }
                            }
                            adapter.room(&mut core);
                        }
                        Ev::Ctl(Some(Ctl::Promotion)) => progress_promotion(&s, &files).await,
                        Ev::InputBudget => { if publish_input_budget(&s) && promotion_pending(&s) { progress_promotion(&s, &files).await; } },
                        Ev::PromotionJournal => progress_promotion(&s, &files).await,
                        Ev::Ctl(Some(Ctl::ArchiveQuiet(reply))) => {let _=reply.send(s.archive_quiet_now(!carry.is_empty() || !deferred_ctl.is_empty() || !for_room.is_empty() || moving.is_some() || switching.is_some() || reloading));},
                        Ev::Ctl(Some(Ctl::Epoch(e))) => raise_epoch(&s, &files, e).await,
                        // Its harness's hook asks before a tool call: the adapter answers, at once or
                        // once a person lets the call go.
                        Ev::Ctl(Some(Ctl::Hook(input, reply))) => adapter.hook(&mut s.core.lock(), input, reply),
                        Ev::Ctl(Some(Ctl::HandOver(reply))) => {
                            // This image of the process ends next (an in-place upgrade): the next
                            // one goes on with this very process. What it has said so far is taken
                            // in here, and nothing more is read, so nothing it says is lost.
                            let _ = flush(&s, &sink, Some(&p.stdin)).await;
                            let unresolved = { let core = s.core.lock(); !core.input_stages.is_empty() || !core.input_retained.is_empty() || !core.input_receipts.is_empty() };
                            if unresolved {
                                let _ = reply.send(Err("source input journal effects are not committed; the current owner is retained".into()));
                                continue;
                            }
                            // A switch, move or setting waiting for the turn to end is this image's
                            // alone: such a session starts again in the next one instead.
                            let waiting = switching.is_some() || moving.is_some() || reloading;
                            let detached = if waiting { None } else { p.detach().await };
                            let Some(process) = detached else {
                                // It can't be handed over: stopped, so the next image starts it again
                                // (its conversation goes on) without two of it running.
                                force_stop(&mut p, agy_group.is_some()).await;
                                let within = ended_within(s.spec.lock().container.is_some());
                                let _ = crate::rt::timeout(within, &mut p.exit).await;
                                *s.pid.lock() = None;
                                keep_ran_in(&s, &files, kept_in.as_deref()).await;
                                s.ended_run(None, p.boundary());
                                // What its adapter held goes with its record, in its queue.
                                adapter.let_go(&mut s.core.lock());
                                cancel_deferred_ctls(deferred_ctl.drain(..));
                                let _ = reply.send(Ok(None));
                                return;
                            };
                            while let Ok(Some(chunk)) = crate::rt::timeout(Duration::from_secs(1), p.stdout.recv()).await.map(Result::ok) {
                                buf.extend_from_slice(&chunk);
                            }
                            {
                                let mut core = s.core.lock();
                                while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                                    let line: Vec<u8> = buf.drain(..=nl).collect();
                                    adapter.line(&mut core, &String::from_utf8_lossy(&line));
                                }
                            }
                            let _ = flush_input(&s).await;
                            let unresolved = { let core = s.core.lock(); !core.input_stages.is_empty() || !core.input_retained.is_empty() || !core.input_receipts.is_empty() };
                            if unresolved {
                                let _ = reply.send(Err("trailing native input effects could not commit; the current owner is retained".into()));
                                match crate::proc::adopt_duplex(process) {
                                    Ok(resumed) => { p = resumed; boundary = p.boundary(); out_open = true; err_open = true; continue; }
                                    Err(error) => {
                                        crate::proc::terminate_tree(i32::try_from(process.pid).unwrap_or(0), forced_grace(kind)).await;
                                        let mut core = s.core.lock();
                                        adapter.let_go(&mut core);
                                        core.upsert("input-handover-retained", None, super::model::Body::Notice { level: Level::Error, text: format!("Source handover was refused; accepted communications remain retained. The provider must restart: {error:#}") });
                                        ending = true;
                                        break;
                                    }
                                }
                            }
                            let (updates, core) = { let mut core = s.core.lock(); (core.take_out(), core.freeze()) };
                            for u in updates {
                                let _ = sink.send_for(&s, u).await;
                            }
                            *s.pid.lock() = None;
                            use base64::Engine as _;
                            let partial = base64::engine::general_purpose::STANDARD.encode(&buf);
                            cancel_deferred_ctls(deferred_ctl.drain(..));
                            let _ = reply.send(Ok(Some(Box::new(Handed { kind: kind.id.to_owned(), process, core, adapter: adapter.freeze(), partial }))));
                            return;
                        }
                        Ev::Ctl(ctl @ (Some(Ctl::Close | Ctl::Archive | Ctl::LetGo) | None)) => {
                            let fenced = s.fencing.load(Ordering::Acquire);
                            s.stop_owned_reach(None);
                            if !fenced {
                                close_agy(&s, &sink, &mut adapter, &p, &mut buf, &mut scanned).await;
                            }
                            // Ending the agent ends what it left running: stopped through the
                            // harness first, then whatever is still under it (shells and
                            // terminals that left its process group included), then the harness.
                            // Letting go of it (it went on elsewhere) ends what ran here alike.
                            if !fenced && s.core.lock().state.tasks.iter().any(super::model::Task::live) {
                                adapter.command(&mut s.core.lock(), Command::StopTasks);
                                let _ = flush(&s, &sink, Some(&p.stdin)).await;
                                crate::rt::sleep(Duration::from_millis(1500)).await;
                            }
                            // Its process here; a microVM's member has none, and nothing of it runs here.
                            let root = p.host_pid();
                            let left = std::mem::take(&mut *s.left.lock());
                            let group = crate::os::contain::Group::existing(&s.id);
                            let members = group.clone();
                            let _ = crate::rt::blocking(move || {
                                // Everything in its group where it has one (what left its tree
                                // too), else what's under it now.
                                let pids: Vec<u32> = match (&members, root) {
                                    (Some(g), _) => g.pids().into_iter().filter(|p| Some(*p) != root).collect(),
                                    (None, Some(root)) => descendants(root).into_iter().map(|(pid, _)| pid).collect(),
                                    (None, None) => Vec::new(),
                                };
                                let grace = if fenced { Duration::ZERO } else { Duration::from_secs(2) };
                                crate::os::stop_processes(&pids, root, grace);
                                for r in &left {
                                    super::survivors::stop_tree(r);
                                }
                            })
                            .await;
                            if fenced {
                                // A queued stop request is not proof of process exit. Close the output
                                // pumps first: a boundary reports exit behind its final output.
                                p.stdout.close();
                                p.stderr.close();
                                if let Some(held) = p.boundary() {
                                    held.kill();
                                    held.wait_ended().await;
                                } else {
                                    while let Err(e) = p.stop_fenced().await {
                                        if !retry_provider_fence(&s, &ctl_rx, e).await {
                                            cancel_deferred_ctls(deferred_ctl.drain(..));
                                            return;
                                        }
                                    }
                                }
                            } else if agy_group.is_some() {
                                // agy's close: SIGTERM to its group, then its exit, with no SIGKILL (agy-t3code A59).
                                super::agy_launch::stop(&mut p, kiln_ci::agy::launch::Stop::Close, ended_within(true)).await;
                            } else {
                                p.terminate(Duration::from_secs(3));
                                if s.spec.lock().container.is_some() {
                                    let _ = crate::rt::timeout(ended_within(true), &mut p.exit).await;
                                }
                            }
                            *s.pid.lock() = None;
                            keep_ran_in(&s, &files, kept_in.as_deref()).await;
                            s.ended_run(None, p.boundary());
                            if let Some(dir) = run_dir.take() {
                                dir.remove().await;
                            }
                            if let Some(g) = group {
                                if fenced {
                                    while let Err(e) = end_fenced_group(&g).await {
                                        if !retry_provider_fence(&s, &ctl_rx, e).await {
                                            cancel_deferred_ctls(deferred_ctl.drain(..));
                                            return;
                                        }
                                    }
                                } else { end_group(g, Duration::from_millis(3500)); }
                            }
                            cancel_deferred_ctls(deferred_ctl.drain(..));
                            if matches!(ctl, Some(Ctl::LetGo)) {
                                tracing::info!(session = %s.id, "agent session went on on another machine; this one lets go of it");
                                (files.release)(&s.id);
                            } else if matches!(ctl, Some(Ctl::Archive)) {
                                let _ = flush(&s, &sink, None).await;
                                let _ = sink.send_for(&s, Update::Archived).await;
                            } else {
                                // Its last state, what an ended agent shows, says all of it stopped
                                // (the harness's own word on it was never read).
                                {
                                    let mut core = s.core.lock();
                                    adapter.exited(&mut core, None, None);
                                    end_tasks(&mut core);
                                }
                                let _ = flush(&s, &sink, None).await;
                                let _ = sink.send_for(&s, Update::Closed).await;
                            }
                            on_change();
                            return;
                        }
                        Ev::Preview(Some((id, diffs))) => {
                            let mut core = s.core.lock();
                            if let Some(a) = core.state.approvals.iter_mut().find(|a| a.id == id) {
                                a.diffs = diffs;
                                core.touch_state();
                            }
                        }
                        Ev::Preview(None) => {}
                        Ev::Change((abs, found)) => {
                            s.core.lock().found(&abs, found);
                            while let Some(Some((abs, found))) = changes.next().now_or_never() {
                                s.core.lock().found(&abs, found);
                            }
                        }
                        Ev::Fx(Some(d)) => d.apply(&mut adapter, &mut s.core.lock()),
                        Ev::Fx(None) => {}
                        Ev::Linked(Some(link)) => s.linked(link.into()),
                        Ev::Linked(None) => {}
                        Ev::Tick => {}
                        Ev::Room => {
                            let mut core = s.core.lock();
                            adapter.drain(&mut core);
                        }
                        // Closed as agy's sessions are, its exit then taken as any other.
                        Ev::AccountStop => {
                            account_stop = true;
                            s.core.lock().effects.push(super::core::Effect::Stop { force: false });
                        }
                        Ev::AccountGone(gone, now) => {
                            account_seen = now;
                            adapter.account_gone(&mut s.core.lock(), gone);
                            if gone.models {
                                models_seen.clear();
                            }
                        }
                        Ev::Exit(c) => {
                            code = c;
                            // Read what is left on stdout (the last lines often explain the exit).
                            while let Ok(Some(chunk)) = crate::rt::timeout(Duration::from_millis(300), p.stdout.recv()).await.map(Result::ok) {
                                buf.extend_from_slice(&chunk);
                            }
                            {
                                let mut core = s.core.lock();
                                while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                                    let line: Vec<u8> = buf.drain(..=nl).collect();
                                    adapter.line(&mut core, &String::from_utf8_lossy(&line));
                                }
                                // Its last lines may say it got ready.
                                ran.saw(core.state.status, kind.id, (!adopted).then(|| launching.elapsed()));
                            }
                            break;
                        }
                    }
                    // Polls the harness only answers when asked: every few seconds, however busy. And Antigravity's
                    // limits as they come.
                    let polls = Instant::now() >= next_tick;
                    if polls {
                        next_tick = Instant::now() + TICK;
                    }
                    if polls || adapter.due().is_some_and(|at| at <= Core::now()) {
                        let mut core = s.core.lock();
                        adapter.tick(&mut core);
                        // A step that ended without a word after it (limits that grew meanwhile).
                        if super::pause::stop_mid_turn(&mut core) {
                            adapter.command(&mut core, Command::Interrupt);
                        }
                    }
                    if forcing {
                        // Terminate stuck child processes immediately BEFORE flushing stdout/stdin
                        // so a blocked stdin pipe or slow sink never delays ForceStop / Reset.
                        force_stop(&mut p, agy_group.is_some()).await;
                        let within = ended_within(s.spec.lock().container.is_some());
                        let _ = crate::rt::timeout(within, &mut p.exit).await;
                        let _ = flush(&s, &sink, None).await;
                        ending = true;
                        break;
                    }
                    jobs = flush(&s, &sink, Some(&p.stdin)).await;
                    if let Some(reply) = control { let _ = reply.send(true); }
                    let listed = {
                        let core = s.core.lock();
                        (core.meta.models != models_seen).then(|| core.meta.models.clone())
                    };
                    // Antigravity's are its account's while that is signed in (agy-t3code A29).
                    if let Some(m) = listed.filter(|_| account.is_none() || super::agy_account::lists_models()) {
                        super::kinds::note_models(kind.id, &m);
                        models_seen = m;
                    }
                    let asked = effects(&s, kind, &files, &fx_tx, boundary.as_ref());
                    if let Some(at) = asked.restart {
                        rewind_to = Some(at);
                    }
                    if let Some(force) = asked.stop {
                        // Its exit is taken as any other: it comes back through its pipes.
                        if force || agy_group.is_none() {
                            force_stop(&mut p, agy_group.is_some()).await;
                        } else {
                            super::agy_launch::stop(&mut p, kiln_ci::agy::launch::Stop::Close, ended_within(true)).await;
                        }
                    }
                    if rewind_to.is_some() {
                        if agy_group.is_some() {
                            // agy starts again closed, not forced (agy-t3code A59; ADAPTER:7819-7826).
                            super::agy_launch::stop(&mut p, kiln_ci::agy::launch::Stop::Close, ended_within(true)).await;
                        } else {
                            force_stop(&mut p, false).await;
                        }
                        let within = ended_within(s.spec.lock().container.is_some());
                        let _ = crate::rt::timeout(within, &mut p.exit).await;
                        break;
                    }
                    // A switch, now that nothing is under way: the harness ends by itself once its
                    // input closes (its record of the conversation complete), else it is stopped.
                    let go = {
                        let core = s.core.lock();
                        (switching.is_some() && switch_now(&core)) || ((moving.is_some() || reloading) && (settled_core(&core) || swap_now))
                    };
                    if go {
                        left = s.core.lock().state.tasks.iter().filter(|t| t.left_running()).count();
                        swap_now = false;
                        // A component at its harness's path in a microVM: its member swapped for itself there with it,
                        // as it starts (`Launch::components`), never stopped here.
                        if std::mem::take(&mut in_place) && switching.is_none() && s.spec.lock().isolation.is_some() && p.boundary().is_some() {
                            swap_from = Some(p);
                            ending = true;
                            break;
                        }
                        // A switch in a microVM: its member is swapped for the next harness's there, as it starts, once
                        // the next one's image is in the machine's store (built there now where it isn't).
                        if let Some(to) = switching.as_ref().map(|sw| sw.to).filter(|_| s.spec.lock().isolation.is_some() && p.boundary().is_some()) {
                            let vms = files.host.as_ref().and_then(std::sync::Weak::upgrade).and_then(|h| h.microvm());
                            let ready = match vms {
                                Some(vms) => {
                                    let target = switched_spec(&s.spec.lock(), to);
                                    crate::sandbox::isolated::ready_to_swap(to, &target, vms.as_ref(), &build_secrets).await
                                }
                                None => Err("its machine holds no microVMs now".to_owned()),
                            };
                            match ready {
                                Ok(()) => {
                                    swap_from = Some(p);
                                    ending = true;
                                    break;
                                }
                                Err(why) => {
                                    switching = None;
                                    let mut core = s.core.lock();
                                    core.hold = false;
                                    core.state.switching = None;
                                    core.touch_state();
                                    let text = format!("It can't switch to {} in its microVM: {why}. It goes on in {}.", to.name, kind.name);
                                    core.upsert(&format!("switch-{}", Core::now()), None, super::model::Body::Notice { level: Level::Warn, text });
                                    drop(core);
                                    on_change();
                                    continue;
                                }
                            }
                        }
                        // agy's session closes as it goes on elsewhere, not where it starts again (agy-t3code A34).
                        if switching.is_some() || moving.is_some() {
                            close_agy(&s, &sink, &mut adapter, &p, &mut buf, &mut scanned).await;
                        }
                        if agy_group.is_some() {
                            super::agy_launch::stop(&mut p, kiln_ci::agy::launch::Stop::Close, ended_within(true)).await;
                            ending = true;
                            break;
                        }
                        p.stdin.close();
                        if crate::rt::timeout(Duration::from_secs(5), &mut p.exit).await.is_err() {
                            force_stop(&mut p, false).await;
                            let within = ended_within(s.spec.lock().container.is_some());
                            let _ = crate::rt::timeout(within, &mut p.exit).await;
                        }
                        ending = true;
                        break;
                    }
                    if adapter.seeded() && s.carried.lock().take().is_some() {
                        seed = None;
                        on_change();
                    }
                    let (session, queue, pause, paused_or_frozen, status, stands, unwaited) = {
                        let mut core = s.core.lock();
                        let work = Work::in_state(&core.state);
                        // What waits to go to its harness, which goes once there's room (not
                        // while it's paused, or held for a switch).
                        let waits = (adapter.waits(&core) || !for_room.is_empty()) && core.state.pause.is_none() && !core.hold;
                        // It waits for room no longer: it's at work, or nothing waits to go.
                        let unwaited = (work == Work::Yes || !waits) && core.state.room_wait.take().is_some();
                        if unwaited {
                            core.touch_state();
                        }
                        let paused_or_frozen = core.state.pause.is_some() || core.state.frozen.is_some();
                        (core.state.harness_session.clone(), core.state.queue.len(), pause_marks(&core.state), paused_or_frozen, core.state.status, (work, waits), unwaited)
                    };
                    // Its machine keeps who's at work and who waits for room (`super::limit`), told
                    // again once it waits no longer, so no place in line is left behind.
                    if stood != Some(stands) || unwaited {
                        stood = Some(stands);
                        (files.work)(stands.0, stands.1);
                    }
                    let was = s.turn_open.load(std::sync::atomic::Ordering::Relaxed);
                    let open = turn_open(status, was);
                    // Ready: its session open, its first answer.
                    let was_ready = ran.ready;
                    ran.saw(status, kind.id, (!adopted).then(|| launching.elapsed()));
                    if !paused_or_frozen && ((!was_ready && ran.ready) || (ran.ready && matches!(status, Status::Idle | Status::Running))) {
                        recovery_breaker.note_healthy(&s.id, Instant::now());
                    } else if paused_or_frozen || matches!(status, Status::Exited | Status::Crashed | Status::Disconnected) {
                        recovery_breaker.note_unhealthy(&s.id);
                    }
                    if account.is_some() {
                        heard.look(ran.ready, s.core.lock().state.exit.as_ref().and_then(|x| x.error.as_deref()));
                    }
                    ran.turned |= was && !open;
                    s.turn_open.store(open, std::sync::atomic::Ordering::Relaxed);
                    if session != last_session || queue != last_queue || pause != last_pause || open != was {
                        last_session = session;
                        last_queue = queue;
                        last_pause = pause;
                        on_change();
                    }
                }
                // Its run folder goes with it (agy-t3code A6). What it left running stays, as every harness's does:
                // kiln signals agy's group only where it stops agy itself (A59).
                if let Some(dir) = run_dir.take() {
                    dir.remove().await;
                }
                // Its last words on its account, before its end takes their place (agy-t3code A29).
                if account.is_some() {
                    heard.look(ran.ready, s.core.lock().state.exit.as_ref().and_then(|x| x.error.as_deref()));
                }
                drop(account);
                *s.pid.lock() = None;
                keep_ran_in(&s, &files, kept_in.as_deref()).await;
                s.ended_run(code, boundary);
                // A conversation carried in that it took is in its own session now, which it
                // starts again on (Antigravity starts again for a new mode, model or effort); one
                // it hasn't taken yet is given to it again.
                if adapter.seeded() {
                    seed = None;
                    if s.carried.lock().take().is_some() { on_change(); }
                }
                // Antigravity's next start (agy-t3code A33, A40). A session of its own that never opened leaves it the one
                // it had, which its next start tries again.
                reloads = adapter.reloads();
                if std::mem::take(&mut fresh_seed) && !adapter.opened() {
                    seed = None;
                    if s.carried.lock().take().is_some() { on_change(); }
                }
                if adapter.fresh() {
                    fresh = true;
                    if seed.is_none() {
                        seed = said_so_far(&s.core.lock(), kind);
                        fresh_seed = seed.is_some();
                        *s.carried.lock() = seed.clone();
                    }
                }
                if rewind_to.is_some() {
                    adapter.let_go(&mut s.core.lock());
                    first = false;
                    continue;
                }
                if ending {
                    {
                        let mut core = s.core.lock();
                        adapter.exited(&mut core, None, None);
                    }
                    // Reset: its harness is down, and what its adapter held is back in kiln's queue, so now what it
                    // had pending ends; and with it a move, a switch or a setting's start again that waited.
                    if let Some((by, why)) = resetting.take() {
                        reset_session(&s, by.as_deref(), why.as_deref(), kind.name).await;
                        moving = None;
                        pending_move_isolation = None;
                        switching = None;
                        reloading = false;
                        swap_now = false;
                        in_place = false;
                        carry.retain(|c| !is_message(c));
                        for_room.retain(|c| !is_message(c));
                        strip_messages_from_deferred_ctls(&mut deferred_ctl, &mut staged_queue_ids);
                        flush(&s, &sink, None).await;
                        on_change();
                    }
                    first = false;
                    continue;
                }
                let tail = String::from_utf8_lossy(&stderr_tail).trim().to_owned();
                if !tail.is_empty() && code != Some(0) {
                    error = Some(super::model::clip_middle(&tail, 2000).0);
                }
            }
        }
        {
            let mut core = s.core.lock();
            adapter.exited(&mut core, code, error.clone());
        }
        flush(&s, &sink, None).await;
        on_change();
        first = false;
        if adapter.seeded() {
            seed = None;
            if s.carried.lock().take().is_some() { on_change(); }
        }
        // A switch, a move or a setting waiting for the turn: the turn is over (it ended with the
        // harness).
        if switching.is_some() || moving.is_some() || reloading {
            continue;
        }
        // Its process ending never ends the agent, however it ended (a signal from outside it, a
        // crash, an end of its own): an agent lives until a person, or the agent that started it,
        // ends it (docs/agents.md, "An agent lives until it's ended"). It starts again by itself,
        // its conversation resumed and the turn the end cut short picked up first, once there's
        // room on its machine for it, as kiln's restart rule ([`again`]) reads its record: after
        // the slowest start of its kind that got ready here (none before the first). A harness
        // that never started, or whose start again of kiln's own got no further (ended before it
        // was ready, or part-way through the turn it picked up with no turn ended) won't start: it
        // waits for a person (a restart or a message), saying why.
        ran.cut = s.turn_open.load(std::sync::atomic::Ordering::Relaxed);
        let slowest = ready_slowest(kind.id);
        // Antigravity's process kiln ended itself (agy-t3code A22-A25, A38, A41, A60): the turn it was on is over, and it
        // starts again for what waits for it or for its next message; where its start failed, for a person alone.
        let rests = adapter.rests();
        if let Some(rest) = rests {
            s.turn_open.store(false, std::sync::atomic::Ordering::Relaxed);
            let core = s.core.lock();
            if rest == super::acp::Rest::Message && !core.state.queue.is_empty() && core.state.pause.is_none() && !core.hold {
                again_at = Some(Instant::now());
            }
        }
        match rests.is_none().then(|| again(ran, slowest)) {
            // Its account's sign-in or sign-out stopped it, or kept it from starting: no end of its own. What waits to
            // go to it (the turn that was cut first) goes once a sign-in is over; with nothing waiting, and after a
            // sign-out, it starts at its next message, as t3code's sessions do (agy-t3code A26, A30).
            _ if account_stop || (kind.id == "antigravity" && error.as_deref() == Some(kiln_ci::agy::account::IN_PROGRESS)) => {
                recovery_breaker.note_unhealthy(&s.id);
                picks_up = ran.cut;
                {
                    let mut core = s.core.lock();
                    if ran.cut {
                        queue_pick_up(&mut core);
                    }
                    let waits = !carry.is_empty() || (!core.state.queue.is_empty() && core.state.pause.is_none() && !core.hold);
                    account_wait = waits && super::agy_account::goes_on();
                    let then = if account_wait { "this one goes on once that is over" } else { "this one starts again with its next message" };
                    core.upsert(&format!("account-stop:{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text: format!("Antigravity is signing in or out on this machine, which stops its agents there: {then}.") });
                    core.touch_state();
                }
                flush(&s, &sink, None).await;
                on_change();
            }
            None => {
                recovery_breaker.note_unhealthy(&s.id);
            }
            Some(Again::After(wait)) => {
                let paused_or_frozen = {
                    let core = s.core.lock();
                    core.state.frozen.is_some() || core.state.pause.is_some()
                };
                let auto_recover = s
                    .host
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .map_or_else(auto_recover_enabled, |h| h.auto_recover_enabled());
                if paused_or_frozen {
                    recovery_breaker.note_unhealthy(&s.id);
                } else if !auto_recover {
                    recovery_breaker.note_unhealthy(&s.id);
                    {
                        let mut core = s.core.lock();
                        let now = Core::now();
                        let why = format!("Its process ended ({}), {STOPPED_STARTING}: automatic recovery is disabled ([agent] auto_recover = false). Click Restart (or run `agents.restart`) to resume it manually.", ended_how(code));
                        if let Some(x) = core.state.exit.as_mut() {
                            x.error = Some(match x.error.take() {
                                Some(said) => format!("{why}\n\n{said}"),
                                None => why.clone(),
                            });
                        }
                        core.upsert(&format!("harness-autorecover-off:{now}"), None, super::model::Body::Notice { level: Level::Warn, text: why });
                        core.touch_state();
                    }
                    flush(&s, &sink, None).await;
                    on_change();
                } else {
                    let now_inst = Instant::now();
                    match recovery_breaker.try_attempt(&s.id, now_inst) {
                        RecoveryDecision::Allow { attempt, max } => {
                            again_at = now_inst.checked_add(wait);
                            picks_up = ran.cut;
                            {
                                let mut core = s.core.lock();
                                let now = Core::now();
                                if let Some(x) = core.state.exit.as_mut() {
                                    x.again_at = Some(now.saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX)));
                                }
                                let then = if ran.cut { ", and picks up the turn it was on" } else { "" };
                                core.upsert(
                                    &format!("harness-again:{now}"),
                                    None,
                                    super::model::Body::Notice {
                                        level: Level::Warn,
                                        text: format!("Its process ended ({}). kiln starts it again (auto-recovery attempt {attempt}/{max}){then}: its conversation goes on.", ended_how(code)),
                                    },
                                );
                                if ran.cut {
                                    queue_pick_up(&mut core);
                                }
                                core.touch_state();
                            }
                            flush(&s, &sink, None).await;
                            on_change();
                        }
                        RecoveryDecision::Tripped { newly_tripped, attempts } => {
                            {
                                let mut core = s.core.lock();
                                let now = Core::now();
                                let why = format!("Its process ended ({}) {attempts} times within 10 minutes, {STOPPED_STARTING}: kiln paused automatic recovery to prevent a crash loop. Click Restart (or run `agents.restart`) to resume it manually.", ended_how(code));
                                if let Some(x) = core.state.exit.as_mut() {
                                    x.error = Some(match x.error.take() {
                                        Some(said) => format!("{why}\n\n{said}"),
                                        None => why.clone(),
                                    });
                                }
                                if newly_tripped {
                                    core.upsert(&format!("harness-breaker:{now}"), None, super::model::Body::Notice { level: Level::Error, text: why });
                                }
                                core.touch_state();
                            }
                            flush(&s, &sink, None).await;
                            on_change();
                        }
                    }
                }
            }
            Some(Again::Halt(halt)) => {
                recovery_breaker.note_unhealthy(&s.id);
                if let Some(why) = halt_words(halt, &ended_how(code), slowest) {
                    {
                        let mut core = s.core.lock();
                        // Why kiln stopped first, then what the harness said as it ended.
                        if let Some(x) = core.state.exit.as_mut() {
                            x.error = Some(match x.error.take() {
                                Some(said) => format!("{why}\n\n{said}"),
                                None => why,
                            });
                        }
                        core.touch_state();
                    }
                    flush(&s, &sink, None).await;
                    on_change();
                }
            }
        }
        // Skill runs that waited for room go with its next start.
        carry.append(&mut for_room);
        // Down: a restart, or a message (which restarts it and is then delivered), brings it back
        // once there's room on its machine for it to go to work. Other commands still get answers
        // (a skill's file, an MCP server added with the CLI).
        loop {
            // Its machine knows it isn't at work, and whether it waits for room to start again.
            let (queued, unwaited) = {
                let mut core = s.core.lock();
                let queued = !core.state.queue.is_empty() && core.state.pause.is_none() && !core.hold;
                // Nothing waits to start it again: it waits for room no longer.
                let unwaited = !(start_asked || !carry.is_empty() || queued) && core.state.room_wait.take().is_some();
                if unwaited {
                    core.touch_state();
                }
                (queued, unwaited)
            };
            let stands = (Work::No, start_asked || !carry.is_empty() || queued);
            if stood != Some(stands) || unwaited {
                stood = Some(stands);
                (files.work)(stands.0, stands.1);
            }
            if unwaited {
                flush(&s, &sink, None).await;
            }
            // Its process ended without anyone ending it: it starts again when its wait is over.
            let (due, account) = (again_at, account_wait);
            let on_account = kind.id == "antigravity" && spec.container.is_none();
            let mut woke = false;
            let wake = async move {
                match due {
                    Some(at) => crate::rt::sleep(at.saturating_duration_since(Instant::now())).await,
                    None if account => super::agy_account::reopened().await,
                    None => futures::future::pending::<()>().await,
                }
            };
            let ev = if let Some(c) = deferred_ctl.pop_front() {
                if let Ctl::Cmd(boxed) = &c
                    && let Command::Send { id, task: None, .. } = &**boxed
                    && staged_queue_ids.remove(id)
                {
                    let mut core = s.core.lock();
                    core.state.queue.retain(|q| q.id != *id);
                    core.touch_state();
                }
                Ev::Ctl(Some(c))
            } else {
                futures::select_biased! {
                    c = ctl_rx.recv().fuse() => Ev::Ctl(c.ok()),
                    () = input_budget(&s).fuse() => Ev::InputBudget,
                            () = promotion_journal(&s).fuse() => Ev::PromotionJournal,
                    f = fx_rx.recv().fuse() => Ev::Fx(f.ok()),
                    (gone, now) = super::agy_account::gone(on_account, account_seen).fuse() => Ev::AccountGone(gone, now),
                    () = wake.fuse() => {
                        again_at = None;
                        account_wait = false;
                        woke = true;
                        Ev::Ctl(Some(Ctl::Cmd(Box::new(Command::Restart))))
                    }
                }
            };
            // A start asked for: kiln's own, its wait over, or a person's (a restart, a message),
            // which the restart rule reads apart ([`Ran::again`]).
            let Some((ev, mut control)) = owned_event(&s, ev) else { continue };
            if let Ev::Ctl(Some(Ctl::Cmd(c))) = &ev && matches!(**c, Command::Restart | Command::Reset { .. } | Command::Send { task: None, .. } | Command::SkillRun { .. }) {
                ours = woke;
                if !woke {
                    // Explicit manual Restart / Reset / user message clears any tripped crash-loop breaker.
                    recovery_breaker.reset(&s.id);
                }
            }
            match ev {
                Ev::Ctl(Some(Ctl::Cmd(c))) => {
                            let prepared = journal_edit(&s, &files, *c, |core, command| adapter.command(core, command)).await;
                            match prepared {
                    None => {},
                    Some(command) => match command {
                    Command::StateRead { client, read } => read_state(&mut s.core.lock(), client, read),
                            Command::MailHandoff { client, revision, handoff, turn, ids, response_digest } => register_handoff(&s, client, revision, handoff, turn, ids, response_digest).await,
                    Command::AtState { client, revision, command } => {
                        at_state(&mut s.core.lock(), client, &revision, *command, |core, command| adapter.command(core, command));
                    }
                    Command::Restart => {
                        if s.core.lock().has_room() {
                            if let Some(reply) = control.take() { let _ = reply.send(true); }
                            break;
                        }
                        start_asked = true;
                    }
                    // Reset (docs/agents.md, "Reset") while its harness is down: what it had pending ends now, and its
                    // harness starts again fresh, now where there's room, else once there is.
                    Command::Reset { by, why } => {
                        s.turn_open.store(false, std::sync::atomic::Ordering::Relaxed);
                        s.stop_owned_reach(None);
                        stop_left(&s, None).await;
                        reset_session(&s, by.as_deref(), why.as_deref(), kind.name).await;
                        moving = None;
                        pending_move_isolation = None;
                        switching = None;
                        reloading = false;
                        swap_now = false;
                        in_place = false;
                        carry.retain(|c| !is_message(c));
                        for_room.retain(|c| !is_message(c));
                        strip_messages_from_deferred_ctls(&mut deferred_ctl, &mut staged_queue_ids);
                        flush(&s, &sink, None).await;
                        on_change();
                        if s.core.lock().has_room() {
                            break;
                        }
                        start_asked = true;
                    }
                    // Its environment replaced while its harness is down: it starts with it, now where
                    // asked to (as a restart), else at its next start.
                    Command::Agentenv { agentenv, restart } => {
                        let text = format!("{} — {} starts with it {}", agentenv_words(agentenv.as_ref()), kind.name, if restart { "now" } else { "when it next starts" });
                        *s.agentenv.lock() = agentenv;
                        s.core.lock().upsert(&format!("agentenv:{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                        on_change();
                        if restart {
                            if s.core.lock().has_room() {
                                break;
                            }
                            start_asked = true;
                        }
                    }
                    Command::Snapshot => {
                        for u in s.snapshot() {
                            let _ = sink.send_for(&s, u).await;
                        }
                    }
                    Command::OwnEdits { client, by } => s.core.lock().ask_own(client, &by),
                    Command::RemoveTask { task } => {
                        if s.core.lock().remove_task(&task) {
                            on_change();
                        }
                    }
                    // Another harness's model: the session goes on in it, now.
                    Command::SetModel { model, kind: Some(to) } if to != kind.id => {
                        if let Some(sw) = wanted(&s, kind, &to, model, swaps_here(&files)) {
                            switching = Some(sw);
                            break;
                        }
                    }
                    Command::MoveIsolation { claim, agentfile, build_secrets, egress_ceiling } => {
                        pending_move_isolation = Some(MoveIsolation { claim, agentfile, build_secrets, egress_ceiling });
                    }
                    // Another runner: it goes there, now.
                    Command::MoveTo { to, cwd, note, now, kind: into, model, local, native, slates } => {
                        let iso = if local { None } else { pending_move_isolation.take() };
                        if let Some(mv) = move_wanted(&s, to, cwd, note, now, false, into.as_deref().and_then(Kind::get).filter(|k| k.id != kind.id), model, local, native, slates, iso) {
                            moving = Some(mv);
                            break;
                        }
                    }
                    Command::Moving { text } => moving_note(&s, &text),
                    Command::StopTask { task } if task.starts_with(crate::reach::owned::PREFIX) => {
                        s.stop_owned_reach(Some(&task));
                    }
                    Command::StopTask { task } if task.starts_with(super::survivors::LEFT) => {
                        stop_left(&s, Some(&task)).await;
                        on_change();
                    }
                    Command::StopTasks => {
                        s.stop_owned_reach(None);
                        stop_left(&s, None).await;
                        on_change();
                    }
                    // For a subagent: it ended with its harness, so it isn't started again for it.
                    c @ Command::Send { task: Some(_), .. } => {
                        adapter.command(&mut s.core.lock(), c);
                        on_change();
                    }
                    // `/logout` to Antigravity starts no agy: its adapter refuses it (agy-t3code A30).
                    c @ (Command::Send { .. } | Command::SkillRun { .. }) if agy_logout(kind, &c) => {
                        adapter.command(&mut s.core.lock(), c);
                        on_change();
                    }
                    c @ (Command::Send { .. } | Command::SkillRun { .. }) => {
                        let c = match prepare(&files, c).await { Ok(command) => command, Err(error) => { preparation_failed(&s, error).await; continue; } };
                        let mut core = s.core.lock();
                        // What waits in its queue goes first (held for its harness when that
                        // ended, CP-T3.2): one to go in turn waits behind it, and the harness,
                        // started again, takes them in order.
                        if matches!(&c, Command::Send { mode: super::model::SendMode::Queue, task: None, .. }) && !core.state.queue.is_empty() {
                            if let Some(m) = self::queued(c) {
                                core.state.queue.push(m);
                                core.touch_state();
                            }
                            let room = core.has_room();
                            drop(core);
                            on_change();
                            if room {
                                break;
                            }
                            start_asked = true;
                        } else if core.has_room() {
                            drop(core);
                            carry.push(c);
                            break;
                        } else {
                            // No room on its machine for it to go to work: a message waits in its
                            // queue till there is (a skill run with what goes with its next start).
                            match c {
                                Command::Send { id, text, attachments, overrides, reply_to, .. } => {
                                    core.state.queue.push(super::model::QueueItem { id, text, at: Core::now(), attachments, overrides, reply_to });
                                    core.touch_state();
                                }
                                c => carry.push(c),
                            }
                            drop(core);
                            start_asked = true;
                            on_change();
                        }
                    }
                    // Where its commands run, while it isn't running: from its next start.
                    Command::Control { id, value } if id == "reach" => {
                        if set_reach(&s, value.as_ref()) {
                            let mut core = s.core.lock();
                            let text = format!("{} from its next start", reach_words(core.state.reach.as_deref()));
                            core.upsert(&format!("harness-switch:reach-{}", Core::now()), None, super::model::Body::Notice { level: Level::Info, text });
                        }
                        on_change();
                    }
                    // Named while it isn't running: kiln's name now, the harness's when it next runs.
                    Command::Control { id, value } if id == "rename" => {
                        if let Some(c) = name_session(&s, value.as_ref()) {
                            carry.push(c);
                        }
                        on_change();
                    }
                    // Its threshold, set while it isn't running (a person's, or kiln's for a
                    // program's worker): kept, and it holds from its next start.
                    Command::PauseAt { percent } => {
                        let mut core = s.core.lock();
                        core.state.pause_at = percent.filter(|p| (1..=100).contains(p));
                        core.touch_state();
                        drop(core);
                        on_change();
                    }
                    // Paused while it isn't running: its processes are held as soon as it has any (none of a microVM's).
                    Command::Pause { on, task: None } => {
                        pause_session(&s, on, None).await;
                        on_change();
                    }
                    // Branched while it isn't running: from its conversation as it was.
                    Command::Branch { words, top, task } => {
                        branch(&s, &files, &words, top, task.as_deref());
                        on_change();
                    }
                    // Its perms, set while it isn't running: they hold from its next start.
                    Command::Perms { perms, task: None } => {
                        let mut core = s.core.lock();
                        core.state.perms = perms;
                        core.touch_state();
                        drop(core);
                        on_change();
                    }
                    // A live override while it isn't running: in its record now, given its harness and its microVM as
                    // its harness next starts.
                    Command::Override { change } => {
                        let _ = take_override(&s, change, None, None, kind, &files).await;
                        on_change();
                    }
                    c => {
                        granted_by(&s, kind, &c);
                        let control = control_set(&c);
                        let granted = {
                            let mut core = s.core.lock();
                            adapter.command(&mut core, c);
                            control.and_then(|(id, value)| control_grant(kind, &core, &id, value.as_ref()))
                        };
                        if let Some(level) = granted {
                            record_grant(&s, level);
                        }
                    }
                },
                }
                },
                // No process to hand over: the next image starts it from its record.
                Ev::Ctl(Some(Ctl::HandOver(reply))) => {
                    let _ = reply.send(Ok(None));
                }
                // No harness of its runs now to hold a call.
                Ev::Ctl(Some(Ctl::Hook(_, reply))) => {
                    let _ = reply.send(serde_json::json!({}));
                }
                // There may be room on its machine now, or its input may take writes again
                // (`Session::input_changed`), each of which `Core::has_room` holds a start for: it
                // starts again if it was asked to, the first message in its queue first (kiln plan
                // 01a1cd8e862e7169a074db3d5fa33f3d step 35: a restart asked while its input
                // restored stayed held). Nobody asked, its wait (`again_at`) starts it, never this.
                Ev::Ctl(Some(Ctl::Room | Ctl::OwnedChanged)) => {
                    let mut core = s.core.lock();
                    if start_asked && core.has_room() {
                        let queued = !core.state.queue.is_empty() && core.state.pause.is_none() && !core.hold;
                        if carry.is_empty() && queued {
                            let q = core.state.queue.remove(0);
                            core.touch_state();
                            carry.push(Command::Send { id: q.id, text: q.text, mode: super::model::SendMode::Queue, attachments: q.attachments, overrides: q.overrides, reply_to: q.reply_to, task: None });
                        }
                        break;
                    }
                }
                Ev::Ctl(Some(Ctl::Promotion)) => progress_promotion(&s, &files).await,
                Ev::InputBudget => { if publish_input_budget(&s) && promotion_pending(&s) { progress_promotion(&s, &files).await; } },
                        Ev::PromotionJournal => progress_promotion(&s, &files).await,
                Ev::Ctl(Some(Ctl::ArchiveQuiet(reply))) => {let _=reply.send(s.archive_quiet_now(start_asked || !carry.is_empty() || !deferred_ctl.is_empty() || !for_room.is_empty() || moving.is_some() || switching.is_some() || reloading));},
                Ev::Ctl(Some(Ctl::Epoch(e))) => raise_epoch(&s, &files, e).await,
                Ev::Ctl(ctl @ (Some(Ctl::Close | Ctl::Archive | Ctl::LetGo) | None)) => {
                    s.stop_owned_reach(None);
                    // Ending the agent ends what it left running that kiln took back over, and the
                    // rest of its group of processes, which then goes.
                    let left = std::mem::take(&mut *s.left.lock());
                    if !left.is_empty() {
                        let _ = crate::rt::blocking(move || left.iter().for_each(super::survivors::stop_tree)).await;
                    }
                    // Gone on elsewhere without its harness ever running here (it couldn't start),
                    // it has no group here: one under its id is the machine's it went on to, when
                    // both kiln processes share a cgroup (a test's server and its runners), its
                    // harness starting there, and isn't ended from here.
                    if let Some(g) = crate::os::contain::Group::existing(&s.id).filter(|_| ran_here || !matches!(ctl, Some(Ctl::LetGo))) {
                        if s.fencing.load(Ordering::Acquire) {
                            while let Err(e) = end_fenced_group(&g).await {
                                if !retry_provider_fence(&s, &ctl_rx, e).await {
                                    cancel_deferred_ctls(deferred_ctl.drain(..));
                                    return;
                                }
                            }
                        } else { end_group(g, Duration::ZERO); }
                    }
                    cancel_deferred_ctls(deferred_ctl.drain(..));
                    if matches!(ctl, Some(Ctl::LetGo)) {
                        tracing::info!(session = %s.id, "agent session went on on another machine; this one lets go of it");
                        (files.release)(&s.id);
                    } else if matches!(ctl, Some(Ctl::Archive)) {
                        let _ = flush(&s, &sink, None).await;
                        let _ = sink.send_for(&s, Update::Archived).await;
                    } else {
                        end_tasks(&mut s.core.lock());
                        let _ = flush(&s, &sink, None).await;
                        let _ = sink.send_for(&s, Update::Closed).await;
                    }
                    on_change();
                    return;
                }
                Ev::Fx(Some(d)) => d.apply(&mut adapter, &mut s.core.lock()),
                Ev::AccountGone(gone, now) => {
                    account_seen = now;
                    adapter.account_gone(&mut s.core.lock(), gone);
                    if gone.models {
                        models_seen.clear();
                    }
                }
                _ => {}
            }
            flush(&s, &sink, None).await;
            if let Some(reply) = control { let _ = reply.send(true); }
            if let Some(at) = effects(&s, kind, &files, &fx_tx, None).restart {
                rewind_to = Some(at);
                break;
            }
        }
        start_asked = false;
    }
}

#[cfg(test)]
mod in_microvm_alone_tests {
    use super::in_microvm_alone;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    /// kiln goal 3cd82843 (r734): an isolated session's CLI runs are answered without a process on the host. Its
    /// version is its own image's pin where it boots kiln's image for its harness; its models, a person's own image's
    /// version, and an MCP change are refused in words. Running `kind.cli` for them, as before, ran the host's binary.
    #[test]
    fn s35_an_isolated_sessions_cli_runs_nothing_on_the_host() -> anyhow::Result<()> {
        let pinned = |kind: &str| -> anyhow::Result<String> {
            let b = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == kind).ok_or_else(|| anyhow::anyhow!("no builtin for {kind}"))?;
            let pin: serde_json::Value = serde_json::from_str(b.pin)?;
            pin.get("version").and_then(serde_json::Value::as_str).map(str::to_owned).ok_or_else(|| anyhow::anyhow!("{kind}'s pin names no version"))
        };
        let builtin = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == "antigravity").ok_or_else(|| anyhow::anyhow!("no antigravity builtin"))?;
        for image in [None, Some(builtin.name)] {
            assert_eq!(in_microvm_alone("antigravity", image, &words(&["--version"])), (Some(0), pinned("antigravity")?), "{image:?}");
        }
        assert_eq!(in_microvm_alone("pi", None, &words(&["--version"])), (Some(0), pinned("pi")?));
        for (kind, image, args) in [("antigravity", None, words(&["models"])), ("antigravity", Some("agentfile:01a1e8bd98d977e2bcf0300c8a63e142"), words(&["--version"])), ("claude", None, words(&["mcp", "add", "x", "--", "y"]))] {
            let (code, said) = in_microvm_alone(kind, image, &args);
            assert_eq!(code, None, "{kind} {args:?}");
            assert!(said.contains("isn't run on this host") && said.contains(kind), "{said}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::util::Must as _;

    /// W9 (w-k90-containers' r49: a session read ended while its container was still listed). Do: compare how long a
    /// container session waits for its run's exit with what its container's release may take at most (its engine
    /// volume's removal tried `VOLUME_RM_TRIES` times, `VOLUME_RM_PAUSE_LIVE` apart, beside the container's own removal).
    /// Expect the wait the longer by a margin, and a process's wait as before.
    #[test]
    fn w9_a_container_session_waits_out_its_containers_release_before_it_reads_ended() {
        let release = crate::workspace::container::VOLUME_RM_PAUSE_LIVE * crate::workspace::container::VOLUME_RM_TRIES;
        assert!(ended_within(true) >= release * 4 + Duration::from_secs(20), "{:?} vs {release:?}", ended_within(true));
        assert_eq!(ended_within(false), Duration::from_secs(5));
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17 (goal 65's finding): what a microVM's run keeps
    /// beside its person's volume names the Agentfile its conversation ran in, at its version, and its
    /// image; nothing for a run of the machine's, before its harness said the conversation's id, or for
    /// no person.
    #[test]
    fn s17_a_microvm_run_keeps_the_agentfile_and_image_its_conversation_ran_in() -> anyhow::Result<()> {
        use super::{Isolation, Runs, Spec, ran_in_of};
        use crate::harness::isolated::home::RanIn;
        let run = Runs::Microvm { vm: None, image: "agentfile-0123@sha256:00".into(), host_pid: None, control: None, reach: None, granted: None };
        let isolated = |image: Option<&str>, person: Option<&str>| Isolation { image: image.map(str::to_owned), person: person.map(str::to_owned), ..Isolation::microvm() };
        let own = Spec { kind: "claude".into(), isolation: Some(isolated(Some("agentfile:0123"), Some("user:u1"))), agentfile: Some("FROM x\n".into()), ..Spec::default() };
        let ran = |agentfile: &str, digest: String| RanIn { conversation: "c-1".into(), agentfile: agentfile.into(), digest, image: "agentfile-0123@sha256:00".into(), kept_in: None };
        assert_eq!(ran_in_of(&own, Some(&run), Some("c-1"), None), Some(("user:u1".to_owned(), ran("agentfile:0123", crate::util::sha256_hex(b"FROM x\n")))));
        // Where its launch laid its harness's conversations out, kept with it.
        let kept = ran_in_of(&own, Some(&run), Some("c-1"), Some("/data/claude")).map(|(_, r)| r.kept_in);
        assert_eq!(kept, Some(Some("/data/claude".to_owned())));
        let claude = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == "claude").ok_or_else(|| anyhow::anyhow!("no claude"))?;
        let kilns = Spec { kind: "claude".into(), isolation: Some(isolated(None, Some("owner"))), ..Spec::default() };
        assert_eq!(ran_in_of(&kilns, Some(&run), Some("c-1"), None), Some(("owner".to_owned(), ran("harness-claude", crate::util::sha256_hex(claude.text.as_bytes())))));
        assert_eq!(ran_in_of(&own, Some(&Runs::Host { pid: 1 }), Some("c-1"), None), None, "a run of the machine's");
        assert_eq!(ran_in_of(&own, Some(&run), None, None), None, "no conversation said yet");
        assert_eq!(ran_in_of(&own, Some(&run), Some(""), None), None);
        let nobodys = Spec { isolation: Some(isolated(Some("agentfile:0123"), None)), ..own.clone() };
        assert_eq!(ran_in_of(&nobodys, Some(&run), Some("c-1"), None), None, "no person");
        Ok(())
    }

    /// Step 17 part 6: a microVM's run kept whole for want of knowing what its session uses says so,
    /// and why; one narrowed, one whose image serves one use, and a process of the machine's say
    /// nothing.
    #[test]
    fn s17_a_run_kept_whole_by_a_fallback_says_so() {
        use crate::sandbox::narrow::{Reach, Whole};
        let run = |reach| super::Runs::Microvm { vm: None, image: "i@sha256:00".into(), host_pid: None, control: None, reach: Some(Box::new(reach)), granted: None };
        let said = super::whole_notice(&run(Reach::Whole { why: Whole::NoHome })).unwrap_or_default();
        assert!(said.contains("isn't narrowed") && said.contains("keeps no home"), "{said}");
        let unread = super::whole_notice(&run(Reach::Whole { why: Whole::Unread { file: "/home/h/x.json".into(), error: "denied".into() } })).unwrap_or_default();
        assert!(unread.contains("/home/h/x.json couldn't be read: denied"), "{unread}");
        assert_eq!(super::whole_notice(&run(Reach::Whole { why: Whole::OneUse })), None);
        assert_eq!(super::whole_notice(&run(Reach::Whole { why: Whole::PersonsOwn })), None);
        assert_eq!(super::whole_notice(&run(Reach::Narrowed { uses: vec!["anthropic".into()], hosts: vec!["api.anthropic.com:443".into()] })), None);
        assert_eq!(super::whole_notice(&super::Runs::Host { pid: 1 }), None);
    }

    /// 2026-11-13: a harness line is taken whole however long, in pieces as it comes, and what
    /// follows it is its own line, not the tail of one dropped (resumed Codex sessions held their
    /// queue forever when a 32 MiB+ `thread/turns/list` answer was thrown away).
    #[test]
    fn a_harness_line_past_any_size_is_taken_whole_and_the_next_stays_its_own() {
        let (mut buf, mut scanned) = (Vec::new(), 0usize);
        let long = vec![b'x'; (32 << 20) + 5];
        for piece in long.chunks(1 << 16) {
            buf.extend_from_slice(piece);
            assert!(super::whole_lines(&mut buf, &mut scanned).is_empty(), "no newline yet: nothing taken, nothing dropped");
            assert_eq!(scanned, buf.len());
        }
        buf.extend_from_slice(b"\n{\"id\":2}\n{\"id\"");
        let lines = super::whole_lines(&mut buf, &mut scanned);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines.first().map(Vec::len), Some(long.len() + 1), "the long line, whole, with its newline");
        assert_eq!(lines.get(1).map(Vec::as_slice), Some(&b"{\"id\":2}\n"[..]));
        assert_eq!(buf, b"{\"id\"", "a partial line waits for the rest");
        buf.extend_from_slice(b":3}\n");
        assert_eq!(super::whole_lines(&mut buf, &mut scanned), vec![b"{\"id\":3}\n".to_vec()]);
        assert!(buf.is_empty());
    }

    #[test]
    fn deferred_bodies_retain_the_complete_compact_queue_index() -> anyhow::Result<()> {
        let state = State {
            status: Status::Running,
            queue: (0..600).map(|i| super::super::model::QueueItem {
                id: format!("queued-{i}"), text: "payload".repeat(400), at: i,
                attachments: Vec::new(), overrides: None, reply_to: None,
            }).collect(),
            ..State::default()
        };
        let view = super::super::state_view::view(&state, super::super::state_view::FRAME)?;
        let projected: State = serde_json::from_value(view.into_state()?)?;
        assert!(projected.queue.is_empty());
        let mut info = Info::default();
        info.apply(&projected);
        assert_eq!(info.queued, state.queue.len());
        assert_eq!(info.queue.len(), state.queue.len());
        assert!(!info.queue_partial);
        for (actual, original) in info.queue.iter().zip(&state.queue) {
            assert_eq!(actual, &super::super::queued::Queued::of(&original.id, &original.text));
        }
        assert!(serde_json::to_value(&info)?.get("queue").is_none(), "the compact local index is not a wire body");
        Ok(())
    }

    #[test]
    fn the_local_queue_index_is_bounded_and_marks_its_unseen_suffix() -> anyhow::Result<()> {
        let state = State { queue: (0..128).map(|i| super::super::model::QueueItem {
            id: format!("{i}-{}", "x".repeat(8192)), text: "small".into(), at: i,
            attachments: Vec::new(), overrides: None, reply_to: None,
        }).collect(), ..State::default() };
        let expected = super::super::state_view::queue_index(&state.queue, 0, super::super::state_view::FRAME)?;
        assert!(serde_json::to_vec(&expected)?.len() <= super::super::state_view::FRAME);
        let mut info = Info::default();
        info.apply(&state);
        assert!(info.queue_partial);
        assert_eq!(info.queue.len(), expected.entries.len());
        assert!(info.queue.len() < state.queue.len());
        assert_eq!(info.queue_next, expected.next);
        Ok(())
    }

    #[test]
    fn a_partial_index_revision_wakes_waiters_even_when_its_count_is_unchanged() {
        let before = Info { queued: 10, queue_partial: true, queue_revision: Some("first".into()), ..Info::default() };
        let after = Info { queue_revision: Some("second".into()), ..before.clone() };
        assert!(after.differs(&before));
        let before = Info { queue_partial: false, ..before };
        let after = Info { queue_partial: false, ..after };
        assert!(!after.differs(&before), "ordinary complete-index notification rules are unchanged");
    }

    /// A session that runs nothing, and the receiving end of its channel (what its task would read).
    fn idle(id: &str) -> (Session, crate::memory::queue::Receiver<Ctl>) {
        let (ctl, rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let s = Session {
            node_controls: Default::default(),
            host: None, fencing: Default::default(), fence_error: Default::default(),
            id: id.into(),
            spec: Mutex::new(Spec::default()),
            created_at: 0,
            core: Mutex::new(Core::new()),
            info: Mutex::new(Info::default()),
            ctl,
            pid: Mutex::new(None),
            turn_open: std::sync::atomic::AtomicBool::new(false),
            ran: Mutex::new((None, Vec::new())),
            left: Mutex::new(Vec::new()),
            moving: Mutex::new(false),
            prompted: std::sync::atomic::AtomicBool::new(false),
            carried: Mutex::new(None),
            ended: std::sync::atomic::AtomicBool::new(false),
            ended_changed: crate::rt::Changed::new(),
            owned_reach: Mutex::new(std::collections::HashMap::new()),
            agentenv: Mutex::new(None),
        };
        (s, rx)
    }

    fn attachment_files(dir: std::path::PathBuf) -> Files {
        Files { host: None, dir, take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}), carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })), settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}) }
    }

    #[test]
    fn partial_legacy_rebinding_retains_completion_until_epochs_match_and_retires_its_flight() -> anyhow::Result<()> {
        use super::super::{admission::{Consumption, FlightProtocol, Input, Lease, LegacyFlight, PhysicalBudget, Stage}, inbox::{Inbox, Limits as InboxLimits, Pending, PromotionPhase, promotion::RebindStep}};
        crate::rt::block_on(async {
            for prior_unavailable in [false, true] {
                let directory = tempfile::tempdir()?;
                let records = crate::records::open(&directory.path().join("records.db"))?;
                let inbox = Arc::new(Inbox::new(records, InboxLimits::default()));
                let (session, _control) = idle("partial-legacy-effect");
                inbox.open(&session.id, 0).await?;
                let pool = PhysicalBudget::new(super::super::state_view::FRAME);
                let input = Input::new(0, pool.clone(), inbox.clone());
                let ids = ["0123456789abcdef0123456789abcde0a", "0123456789abcdef0123456789abcde0b"];
                let [first, second] = ids;
                let bytes = size_of::<LegacyFlight>() + first.len();
                for id in ids {
                    let lease = Lease { message: id.into(), peer: String::new(), epoch: 0, bytes, stage: Stage::ProviderFlight, token: None, handoff: None };
                    input.controller.lock().restore(lease.clone()).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    inbox.adopt_pending(&session.id, Pending::opaque(lease, Vec::new()), 1).await?;
                }
                input.controller.lock().begin_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                if prior_unavailable { input.controller.lock().unavailable().map_err(|error| anyhow::anyhow!("{error:?}"))?; }
                {
                    let mut core = session.core.lock();
                    core.input = Some(input.clone());
                    core.input_legacy_flights = ids.iter().map(|id| LegacyFlight { id: (*id).into(), protocol: FlightProtocol::Claude, request: None }).collect();
                }
                let frozen = session.core.lock().freeze();
                let (_, events) = frozen.handover_source();
                let proof = crate::runner::custody::LegacyProof::of(&session.id, 0, events, None).map_err(anyhow::Error::msg)?;
                inbox.prepare_promotion(&session.id, 0, 1, proof, &pool, Some(&input)).await?;
                inbox.advance_promotion(&session.id, 1, PromotionPhase::AwaitingCertificate, &pool, Some(&input)).await?;
                inbox.advance_promotion(&session.id, 1, PromotionPhase::Rebinding, &pool, Some(&input)).await?;
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await?, RebindStep::Row);
                pool.resize(pool.counts().0);
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await, Err(super::super::inbox::PromotionError::ResourceHeld));
                assert_eq!(inbox.pending(&session.id, first).await?.must()?.lease.epoch, 1);
                assert_eq!(input.controller.lock().capacity().epoch, 0);
                // An exact native callback arrived between the real partial commit and its
                // external budget wake. It is a component input, not a model-work claim.
                session.core.lock().input_consumed(first, Consumption::ProviderCompleted);
                assert!(!flush_input(&session).await);
                assert_eq!(session.core.lock().input_receipts.len(), 1);
                assert!(inbox.pending(&session.id, first).await?.must()?.disposition.is_none(), "the epoch guard must not be weakened");
                assert_eq!(pool.counts().0, bytes * 2);
                pool.resize(super::super::state_view::FRAME);
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await?, RebindStep::Row);
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await?, RebindStep::Complete);
                {
                    let mut core = session.core.lock();
                    input.controller.lock().rebind_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    core.state.epoch = 1;
                }
                assert!(!flush_input(&session).await, "the owner must stay Promoting until the receipt commits");
                assert!(session.core.lock().input_receipts.is_empty());
                assert!(inbox.pending(&session.id, first).await?.must()?.disposition.is_some());
                assert_eq!(inbox.promotion(&session.id).await?.must()?.phase, PromotionPhase::Rebinding);
                assert!(input.controller.lock().lease(second).is_some());
                assert_eq!(pool.counts().0, bytes);
                inbox.advance_promotion(&session.id, 1, PromotionPhase::Active, &pool, Some(&input)).await?;
                inbox.retire_promotion(&session.id, 1, &pool, Some(&input)).await?;
                {
                    let mut controller = input.controller.lock();
                    controller.complete_legacy_reconciliation().map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    controller.activate_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    if prior_unavailable { assert_eq!(controller.capacity().target, 0, "genuine Unavailable remains held"); }
                    else { assert!(controller.capacity().target > 0, "a callback during partial rebinding poisoned readiness"); }
                }
                session.core.lock().input_consumed(first, Consumption::ProviderCompleted);
                let _ = flush_input(&session).await;
                assert!(session.core.lock().input_receipts.is_empty(), "a committed legacy callback must not defer forever after its lease is gone");
                assert!(session.core.lock().input_legacy_flights.iter().any(|flight| flight.id == second));
                assert_eq!(input.controller.lock().capacity().admitted, 1, "a duplicate callback cannot release the other original");
            }
            Ok(())
        })
    }

    #[test]
    fn early_legacy_effect_waits_for_its_original_without_poisoning_readiness() -> anyhow::Result<()> {
        use super::super::{admission::{Consumption, FlightProtocol, Input, Lease, LegacyFlight, PhysicalBudget, Stage}, inbox::{Inbox, Limits as InboxLimits, Pending, PromotionPhase}};
        crate::rt::block_on(async {
            for effect in ["stage", "retained", "receipt"] {
                for prior_unavailable in [false, true] {
                    let directory = tempfile::tempdir()?;
                    let records = crate::records::open(&directory.path().join("records.db"))?;
                    let inbox = Arc::new(Inbox::new(records, InboxLimits::default()));
                    let (session, _control) = idle("early-legacy-effect");
                    inbox.open(&session.id, 0).await?;
                    let pool = PhysicalBudget::new(super::super::state_view::FRAME);
                    let input = Input::new(0, pool.clone(), inbox.clone());
                    let id = "0123456789abcdef0123456789abcdef";
                    let lease = Lease { message: id.into(), peer: String::new(), epoch: 0, bytes: size_of::<LegacyFlight>() + id.len(), stage: Stage::ProviderFlight, token: None, handoff: None };
                    input.controller.lock().restore(lease.clone()).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    input.controller.lock().begin_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    if prior_unavailable { input.controller.lock().unavailable().map_err(|error| anyhow::anyhow!("{error:?}"))?; }
                    {
                        let mut core = session.core.lock();
                        core.input = Some(input.clone());
                        core.input_legacy_flights.push(LegacyFlight { id: id.into(), protocol: FlightProtocol::Claude, request: None });
                        match effect {
                            "stage" => core.input_stages.push(id.into()),
                            "retained" => core.input_retained.push(id.into()),
                            _ => core.input_consumed(id, Consumption::ProviderCompleted),
                        }
                    }
                    let frozen = session.core.lock().freeze();
                    let (_, events) = frozen.handover_source();
                    let proof = crate::runner::custody::LegacyProof::of(&session.id, 0, events, None).map_err(anyhow::Error::msg)?;
                    inbox.prepare_promotion(&session.id, 0, 1, proof, &pool, Some(&input)).await?;
                    inbox.advance_promotion(&session.id, 1, PromotionPhase::AwaitingCertificate, &pool, Some(&input)).await?;
                    assert!(!flush_input(&session).await);
                    assert!(inbox.pending(&session.id, id).await?.is_none());
                    {
                        let core = session.core.lock();
                        let deferred = match effect { "stage" => core.input_stages.len(), "retained" => core.input_retained.len(), _ => core.input_receipts.len() };
                        assert_eq!(deferred, 1, "the exact early {effect} must remain retryable");
                    }
                    assert_eq!((input.controller.lock().capacity().epoch, pool.counts().0), (0, lease.bytes));
                    // This is the component's exact source-journal boundary, not a fabricated
                    // provider response or certificate. The native upgrade fixture proves those.
                    inbox.adopt_pending(&session.id, Pending::opaque(lease.clone(), Vec::new()), 1).await?;
                    assert!(!flush_input(&session).await, "Promoting still withholds new prompt writes");
                    {
                        let core = session.core.lock();
                        assert!(core.input_stages.is_empty() && core.input_retained.is_empty() && core.input_receipts.is_empty());
                    }
                    let row = inbox.pending(&session.id, id).await?.must()?;
                    assert_eq!((row.lease.message.as_str(), row.lease.epoch, row.lease.token), (id, 0, None));
                    assert_eq!(row.disposition.is_some(), effect == "receipt");
                    {
                        let mut controller = input.controller.lock();
                        controller.rebind_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                        controller.complete_legacy_reconciliation().map_err(|error| anyhow::anyhow!("{error:?}"))?;
                        controller.activate_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                        let capacity = controller.capacity();
                        assert_eq!(capacity.admitted, usize::from(effect != "receipt"));
                        assert_eq!(capacity.bytes, if effect == "receipt" { 0 } else { lease.bytes });
                        if prior_unavailable { assert_eq!(capacity.target, 0, "genuine prior Unavailable must not be cleared"); }
                        else { assert!(capacity.target > 0, "early {effect} missing its legacy row poisoned later successful reconciliation"); }
                    }
                }
            }
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn legacy_promotion_does_not_advance_past_uncommitted_input_effects() -> anyhow::Result<()> {
        use super::super::{admission::{command_bytes, Input, Lease, PhysicalBudget, Stage}, host::{Host, Limits as HostLimits}, inbox::{Inbox, Limits as InboxLimits}};
        use kiln_seams::{clock::SimClock, records::{Consistency, Records as _, SimRecords}};
        crate::rt::block_on(async {
            for pending_effect in [true, false] {
                let directory = tempfile::tempdir()?;
                let (session, _control) = idle(if pending_effect { "legacy-effect-held" } else { "legacy-effect-clear" });
                let records = Arc::new(SimRecords::new());
                let inbox = Arc::new(Inbox::new(records.clone(), InboxLimits::default()));
                let (sink, _updates) = async_channel::unbounded();
                let host = Host::with_records(sink, Some(directory.path().join("sessions.json")), HostLimits::default(), Arc::new(SimClock::new()), Some(records.clone()));
                host.set_input_budget(super::super::state_view::FRAME);
                inbox.open(&session.id, 0).await?;
                let frozen = session.core.lock().freeze();
                let (source_epoch, events) = frozen.handover_source();
                let proof = crate::runner::custody::LegacyProof::of(&session.id, source_epoch, events, None).map_err(anyhow::Error::msg)?;
                host.prepare_legacy_promotion(&session.id, 0, 1, proof).await?;
                let before = records.get("inbox-heads", session.id.as_bytes(), Consistency::Linearizable).await?.ok_or_else(|| anyhow::anyhow!("promotion head missing"))?;
                let pool = PhysicalBudget::new(super::super::state_view::FRAME);
                let input = Input::new(0, pool, Arc::clone(&inbox));
                let original = message("uncommitted-native-input", "retained original");
                let bytes = command_bytes(&original).map_err(|error| anyhow::anyhow!("fixture input weight: {error:?}"))?;
                if pending_effect {
                    input.controller.lock().restore(Lease { message: "uncommitted-native-input".into(), peer: "legacy-peer".into(), epoch: 0, bytes, stage: Stage::InCtl, token: None, handoff: None }).map_err(|error| anyhow::anyhow!("fixture lease: {error:?}"))?;
                    let mut core = session.core.lock();
                    core.input = Some(input.clone());
                    core.input_stages.push("uncommitted-native-input".into());
                } else {
                    input.controller.lock().begin_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("fixture promotion: {error:?}"))?;
                    session.core.lock().input = Some(input.clone());
                }
                let mut files = attachment_files(directory.path().join("files"));
                files.host = Some(Arc::downgrade(&host));
                assert!(!flush_input(&session).await, "both an uncommitted effect and a deliberately gated Promoting owner withhold writes");
                if pending_effect {
                    assert!(inbox.pending(&session.id, "uncommitted-native-input").await?.is_none(), "the real journal cannot commit this stage callback without its pending row");
                    assert_eq!(session.core.lock().input_stages, ["uncommitted-native-input"]);
                }
                progress_promotion(&session, &files).await;
                {
                    let controller = input.controller.lock();
                    assert_eq!(controller.capacity().epoch, 0);
                    assert_eq!(session.epoch(), 0);
                    if pending_effect {
                        assert!(!controller.promoting(), "ownership cannot enter Promoting ahead of an earlier uncommitted native effect");
                        assert!(controller.lease("uncommitted-native-input").is_some_and(|lease| lease.epoch == 0 && lease.bytes == bytes && lease.stage == Stage::InCtl));
                        let core = session.core.lock();
                        assert_eq!(core.input_stages, ["uncommitted-native-input"], "the original callback remains retryable");
                        assert!(core.events().any(|event| event.id == "legacy-promotion-held" && matches!(&event.body, Body::Notice { level: Level::Warn, .. })), "the person can see why ownership is held");
                    } else {
                        assert!(controller.promoting());
                        let core = session.core.lock();
                        assert!(core.input_stages.is_empty() && core.input_retained.is_empty() && core.input_receipts.is_empty());
                        assert!(core.out.iter().any(|update| matches!(update, Update::MailFlow { event } if matches!(event.as_ref(), super::super::admission::FlowEvent::Capacity { .. }))), "no unresolved effects: the deliberately gated owner must still execute its promotion step");
                        assert!(!core.events().any(|event| event.id == "legacy-promotion-held"));
                    }
                }
                let after = records.get("inbox-heads", session.id.as_bytes(), Consistency::Linearizable).await?.ok_or_else(|| anyhow::anyhow!("promotion head disappeared"))?;
                assert_eq!((after.rev, after.value), (before.rev, before.value), "neither case has authority to advance the persisted head epoch yet");
            }
            Ok(())
        })
    }

    #[test]
    fn attachment_materialization_is_all_or_error_and_never_clobbers_completed_input() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("incoming-original");
        let destination = dir.path().join("materialized");
        std::fs::write(&source, b"original attachment")?;
        immutable_attachment(&destination, Some(&source), &[])?;
        immutable_attachment(&destination, Some(&source), &[])?;
        anyhow::ensure!(std::fs::read(&source)? == b"original attachment", "materialization cannot spend/move durable incoming bytes");
        anyhow::ensure!(immutable_attachment(&destination, None, b"different retry").is_err());
        anyhow::ensure!(std::fs::read(&destination)? == b"original attachment");
        let good = super::super::model::Attachment { name: "first.txt".into(), mime: "text/plain".into(), data_base64: "Zmlyc3Q=".into(), file_id: None, path: None };
        let missing = super::super::model::Attachment { name: "missing.txt".into(), mime: "text/plain".into(), data_base64: String::new(), file_id: Some("missing-upload".into()), path: None };
        anyhow::ensure!(store_attachments(&attachment_files(dir.path().join("files")), "message", vec![good, missing]).is_err(), "a missing attachment cannot become a partial prompt");
        Ok(())
    }

    #[test]
    fn accepted_queue_edit_reserves_growth_and_journals_before_adapter_mutation() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            use super::super::{admission::{command_bytes, Input, Lease, PhysicalBudget, Stage}, inbox::{Inbox, Limits, Pending}, mail::Token};
            let dir = tempfile::tempdir()?;
            let files = attachment_files(dir.path().join("files"));
            let (s, _rx) = idle("edit-owner");
            let original = message("edit-message", "old");
            let bytes = command_bytes(&original).map_err(|error| anyhow::anyhow!("fixture weight: {error:?}"))?;
            let pool = PhysicalBudget::new(bytes);
            let inbox = Arc::new(Inbox::new(Arc::new(kiln_seams::records::SimRecords::new()), Limits::default()));
            let input = Input::new(0, Arc::clone(&pool), Arc::clone(&inbox));
            let lease = Lease { message: "edit-message".into(), peer: "peer".into(), epoch: 0, bytes, stage: Stage::Queued, token: Some(Token { revision: 1, generation: 1 }), handoff: None };
            input.controller.lock().restore(lease.clone()).map_err(|error| anyhow::anyhow!("fixture lease: {error:?}"))?;
            inbox.accept_pending(&s.id, "edit-message", &super::super::inbox::digest("old", &[]), Some(0), 1, &Pending::new(lease, original)).await?;
            { let mut core = s.core.lock(); core.input = Some(input); core.state.queue.push(super::super::model::QueueItem { id: "edit-message".into(), text: "old".into(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None }); }
            let edit = || Command::QueueEdit { id: "edit-message".into(), text: "larger replacement".into(), attachments: None };
            anyhow::ensure!(journal_edit(&s, &files, edit(), |_, _| {}).await.is_none(), "growth beyond shared physical authority must retain the old body");
            anyhow::ensure!(inbox.pending(&s.id, "edit-message").await?.is_some_and(|pending| pending.current.is_none()));
            pool.resize(bytes.checked_add(1024).ok_or_else(|| anyhow::anyhow!("fixture bound overflow"))?);
            let mut adapter = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("fixture kind missing"))?.adapter(&Spec::default());
            anyhow::ensure!(journal_edit(&s, &files, edit(), |core, command| {
                assert!(core.state.queue.first().is_some_and(|queued| queued.text == "old"), "persistence must precede owner application");
                adapter.command(core, command);
            }).await.is_none());
            let saved = inbox.pending(&s.id, "edit-message").await?.ok_or_else(|| anyhow::anyhow!("fixture journal missing"))?;
            anyhow::ensure!(matches!(saved.current_command(), Some(Command::Send { text, .. }) if text == "larger replacement"));
            anyhow::ensure!(s.core.lock().state.queue.first().is_some_and(|queued| queued.text == "larger replacement"), "the owner applies the durable edit once");
            Ok(())
        })
    }

    #[test]
    fn accepted_queue_shrink_grants_retry_credit_only_after_cas_and_actual_owner_apply() -> anyhow::Result<()> {
        use kiln_seams::records::{self, Records};
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Conflicting { inner: records::SimRecords, conflict: AtomicBool, pool: Arc<super::super::admission::PhysicalBudget>, before: usize }
        impl Records for Conflicting {
            fn get<'a>(&'a self, family: &'a str, key: &'a [u8], at: records::Consistency) -> futures::future::BoxFuture<'a, Result<Option<records::Row>, records::Refusal>> { self.inner.get(family, key, at) }
            fn scan<'a>(&'a self, family: &'a str, scan: records::Scan) -> futures::future::BoxFuture<'a, Result<records::Page, records::Refusal>> { self.inner.scan(family, scan) }
            fn commit<'a>(&'a self, tx: records::Tx) -> futures::future::BoxFuture<'a, Result<records::Rev, records::Refusal>> {
                if self.conflict.swap(false, Ordering::SeqCst) {
                    assert_eq!(self.pool.counts().0, self.before, "a proposed shrink cannot release authority before its journal CAS");
                    return Box::pin(async { Err(records::Refusal::Conflict { family: "inbox-pending".into(), key: b"edit-owner/edit-message".to_vec(), at: Some(2) }) });
                }
                self.inner.commit(tx)
            }
            fn changes<'a>(&'a self, family: &'a str, after: records::Rev, limit: usize) -> futures::future::BoxFuture<'a, Result<records::Changes, records::Refusal>> { self.inner.changes(family, after, limit) }
            fn wait<'a>(&'a self, family: &'a str, after: records::Rev) -> futures::future::BoxFuture<'a, Result<records::Rev, records::Refusal>> { self.inner.wait(family, after) }
            fn head(&self) -> futures::future::BoxFuture<'_, Result<records::Rev, records::Refusal>> { self.inner.head() }
        }
        crate::rt::block_on(async {
            use super::super::{admission::{command_bytes, Input, Lease, PhysicalBudget, Stage}, inbox::{Inbox, Limits, Pending}};
            let dir = tempfile::tempdir()?;
            let files = attachment_files(dir.path().join("files"));
            let (s, _rx) = idle("edit-owner");
            let words = "original accepted communication with retained history".repeat(8);
            let original = message("edit-message", &words);
            let bytes = command_bytes(&original).map_err(|error| anyhow::anyhow!("fixture size: {error:?}"))?;
            let pool = PhysicalBudget::new(bytes);
            let records = Arc::new(Conflicting { inner: records::SimRecords::new(), conflict: AtomicBool::new(false), pool: Arc::clone(&pool), before: bytes });
            let inbox = Arc::new(Inbox::new(records.clone(), Limits::default()));
            let input = Input::new(0, Arc::clone(&pool), Arc::clone(&inbox));
            let lease = Lease { message: "edit-message".into(), peer: "peer".into(), epoch: 0, bytes, stage: Stage::Queued, token: None, handoff: None };
            input.controller.lock().restore(lease.clone()).map_err(|error| anyhow::anyhow!("fixture restore: {error:?}"))?;
            inbox.accept_pending(&s.id, "edit-message", &super::super::inbox::digest(&words, &[]), Some(0), 1, &Pending::new(lease, original)).await?;
            { let mut core = s.core.lock(); core.input = Some(input.clone()); core.state.queue.push(super::super::model::QueueItem { id: "edit-message".into(), text: words.clone(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None }); }
            let before = input.controller.lock().capacity().retry_permission();
            let edit = || Command::QueueEdit { id: "edit-message".into(), text: "short".into(), attachments: None };
            let mut adapter = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("fixture kind missing"))?.adapter(&Spec::default());
            records.conflict.store(true, Ordering::SeqCst);
            let mut applied = false;
            assert!(journal_edit(&s, &files, edit(), |core, command| { applied = true; adapter.command(core, command); }).await.is_none());
            assert!(!applied, "a failed journal CAS cannot apply the edit");
            assert_eq!(input.controller.lock().capacity().retry_permission(), before);
            assert_eq!(input.controller.lock().lease("edit-message").map(|lease| lease.bytes), Some(bytes));
            assert_eq!(pool.counts().0, bytes, "failed CAS rollback returns the exact resident authority");
            assert!(inbox.pending(&s.id, "edit-message").await?.is_some_and(|pending| pending.current.is_none()));
            assert!(s.core.lock().state.queue.first().is_some_and(|queued| queued.text == words));
            assert!(journal_edit(&s, &files, edit(), |core, command| {
                assert_eq!(input.controller.lock().capacity().retry_permission(), before, "CAS alone has not freed the old queue body");
                assert_eq!(pool.counts().0, bytes, "the old body remains charged until the owner replaces it");
                assert!(core.state.queue.first().is_some_and(|queued| queued.text == words));
                assert!(futures::executor::block_on(inbox.pending(&s.id, "edit-message")).is_ok_and(|pending| pending.is_some_and(|pending| pending.current.is_some())), "the current body is durable before owner application");
                adapter.command(core, command);
            }).await.is_none());
            assert!(s.core.lock().state.queue.first().is_some_and(|queued| queued.text == "short"));
            let after = input.controller.lock().capacity().retry_permission();
            assert_eq!(after, before.checked_add(1).ok_or_else(|| anyhow::anyhow!("fixture retry overflow"))?);
            assert!(pool.counts().0 < bytes);
            let saved = inbox.pending(&s.id, "edit-message").await?.ok_or_else(|| anyhow::anyhow!("fixture original missing"))?;
            assert!(matches!(&saved.command, Some(Command::Send { text, .. }) if text == &words));
            assert!(journal_edit(&s, &files, edit(), |core, command| adapter.command(core, command)).await.is_none());
            assert_eq!(input.controller.lock().capacity().retry_permission(), after, "an equal-sized repeated edit is not another release");
            Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae (its top goal), the runner's side: what a session is told goes on a lock-free
    /// queue. Messages told from every shard at once each reach it once, each sender's in the order sent (a
    /// move gathers them into its queue so), and once the session is gone, its task sees the end.
    #[test]
    fn g5_a_session_takes_what_every_shard_tells_it_once_in_order() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (s, rx) = idle("told");
            let s = Arc::new(s);
            let (senders, per) = (8usize, 300usize);
            let mut telling = Vec::new();
            for t in 0..senders {
                let s = Arc::clone(&s);
                telling.push(crate::rt::spawn_spread_joined(async move { (0..per).all(|n| s.command(message(&format!("{t}-{n}"), "x"))) }));
            }
            for t in telling {
                anyhow::ensure!(t.await.unwrap_or(false), "a message was refused");
            }
            let held = gather(&s, &rx, &mut Vec::new());
            anyhow::ensure!(held.is_empty(), "{} held back", held.len());
            let ids: Vec<String> = s.core.lock().state.queue.iter().map(|q| q.id.clone()).collect();
            anyhow::ensure!(ids.len() == senders * per, "{} of {}", ids.len(), senders * per);
            for t in 0..senders {
                let theirs: Vec<usize> = ids.iter().filter_map(|id| id.strip_prefix(&format!("{t}-"))?.parse().ok()).collect();
                anyhow::ensure!(theirs.iter().copied().eq(0..per), "sender {t}'s: {} of {per}, in order: {}", theirs.len(), theirs.windows(2).all(|w| w.first() < w.get(1)));
            }
            drop(s);
            anyhow::ensure!(matches!(rx.try_recv(), Err(async_channel::TryRecvError::Closed)), "its end, once the session went");
            Ok(())
        })
    }

    /// The person's rule of 2026-11-18 (docs/agentic.md W6; kiln goal 01a1ec34599974448aed2672bafaf9a2): a mode set by
    /// command is the session's grant from then, in its spec (which its restarts and moves carry) and its state (which
    /// carries it to the server's copy), since kiln sends one only as a person asks or as an agent may; a mode kiln can't
    /// place asks; nothing else a command says moves it. The server's copy follows the state's record, and a runner from
    /// before it, saying none, leaves the copy's own. Without it a person's raise of an agent's mode would never be a
    /// grant, and its landings would ask whatever the person chose.
    #[test]
    fn w6_a_mode_set_by_command_is_its_grant_and_the_servers_copy_follows() -> anyhow::Result<()> {
        use super::super::lineage::Level;
        let claude = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no claude kind"))?;
        let set = |m: &str| Command::SetMode { mode: m.into() };
        assert_eq!(grant_of(claude, &set("bypassPermissions")), Some(Level::Bypass));
        assert_eq!(grant_of(claude, &set("plan")), Some(Level::Plan));
        assert_eq!(grant_of(claude, &set("turbo")), Some(Level::Ask), "a mode kiln can't place asks");
        assert_eq!(grant_of(claude, &Command::Interrupt), None);
        assert_eq!(grant_of(claude, &Command::Control { id: "acp:mode".into(), value: None }), None, "a control is no grant");
        let (s, _rx) = idle("granted");
        s.spec.lock().launched = Some(Level::Ask);
        s.core.lock().state.launched = Some(Level::Ask);
        granted_by(&s, claude, &set("bypassPermissions"));
        anyhow::ensure!(s.spec.lock().launched == Some(Level::Bypass) && s.core.lock().state.launched == Some(Level::Bypass), "a person's raise is its grant");
        granted_by(&s, claude, &set("plan"));
        anyhow::ensure!(s.spec.lock().launched == Some(Level::Plan) && s.core.lock().state.launched == Some(Level::Plan), "lowered by anyone, the grant from then");
        granted_by(&s, claude, &Command::Interrupt);
        anyhow::ensure!(s.spec.lock().launched == Some(Level::Plan), "nothing else moves it");
        let mut info = Info { kind: "claude".into(), launched: Some(Level::Ask), ..Info::default() };
        info.apply(&State { mode: "bypassPermissions".into(), launched: Some(Level::Bypass), ..State::default() });
        anyhow::ensure!(info.launched == Some(Level::Bypass) && super::super::lineage::granted(&info) == Level::Bypass, "{info:?}");
        info.apply(&State { mode: "bypassPermissions".into(), launched: None, ..State::default() });
        anyhow::ensure!(info.launched == Some(Level::Bypass), "a runner from before it says none: the copy keeps its own");
        Ok(())
    }

    /// Goal 4, plan 01a1a59c2a9c step 5: whether two infos differ in what lists show, compared field by
    /// field without copying either, is what comparing their copies with the activity time, the queue's
    /// words and what was said cleared said: every field changed alone, and those three changed together.
    #[test]
    fn g4_s5_infos_differ_as_their_copies_did() {
        let was = |a: &Info, b: &Info| {
            let strip = |i: &Info| Info { last_activity: 0, queue: Vec::new(), said: Vec::new(), ..i.clone() };
            strip(a) != strip(b)
        };
        let base = Info { id: "s1".into(), kind: "claude".into(), name: "n".into(), cost_usd: 0.25, ..Info::default() };
        let changes: Vec<(&str, Info)> = vec![
            ("id", Info { id: "s2".into(), ..base.clone() }),
            ("name", Info { name: "m".into(), ..base.clone() }),
            ("status", Info { status: super::super::model::Status::Running, ..base.clone() }),
            ("queued", Info { queued: 1, ..base.clone() }),
            ("cost_usd", Info { cost_usd: 0.5, ..base.clone() }),
            ("summary", Info { summary: "said".into(), ..base.clone() }),
            ("doing", Info { doing: Some("reading".into()), ..base.clone() }),
            ("epoch", Info { epoch: 2, ..base.clone() }),
            ("context_pct", Info { context_pct: Some(40), ..base.clone() }),
            ("keep_off", Info { keep_off: true, ..base.clone() }),
            ("no_bypass", Info { no_bypass: true, ..base.clone() }),
            ("launched", Info { launched: Some(super::super::lineage::Level::Bypass), ..base.clone() }),
            ("parent", Info { parent: Some("p".into()), ..base.clone() }),
            ("last_activity", Info { last_activity: 99, ..base.clone() }),
            ("queue", Info { queue: vec![super::super::queued::Queued::of("q1", "later")], ..base.clone() }),
            ("all three", Info { last_activity: 7, queue: vec![super::super::queued::Queued::of("q1", "x")], said: vec![super::super::model::Given::default()], ..base.clone() }),
        ];
        assert!(!base.differs(&base.clone()), "the same");
        for (what, other) in &changes {
            assert_eq!(base.differs(other), was(&base, other), "{what}");
            assert_eq!(other.differs(&base), was(other, &base), "{what}, the other way");
        }
        assert!(changes.iter().filter(|(w, _)| ["last_activity", "queue", "all three"].contains(w)).all(|(_, o)| !base.differs(o)), "what lists don't show");
        assert!(changes.iter().filter(|(w, _)| !["last_activity", "queue", "all three"].contains(w)).all(|(_, o)| base.differs(o)), "what they show");
    }

    fn message(id: &str, text: &str) -> Command {
        Command::Send { id: id.into(), text: text.into(), mode: super::super::model::SendMode::Now, attachments: Vec::new(), overrides: None, reply_to: None, task: None }
    }

    #[test]
    fn w20_r01_driver_delivers_installed_skills_and_revokes_them() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let sessions = crate::skills::place::root().join("sessions");
            std::fs::create_dir_all(&sessions)?;
            let folder = tempfile::tempdir_in(&sessions)?;
            let id = folder.path().file_name().ok_or_else(|| anyhow::anyhow!("no session folder"))?.to_string_lossy().into_owned();
            let skill = folder.path().join("tools/skills/audit");
            std::fs::create_dir_all(&skill)?;
            std::fs::write(skill.join("SKILL.md"), "---\nname: audit\ndescription: Audit a diff.\n---\nCheck the invariants.")?;
            let (s, _) = idle(&id);
            s.info.lock().kind = "devin".into();
            let (sink, _) = async_channel::unbounded();
            let sink: Sink = sink.into();
            let (stdin, delivered) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
            let prompt = serde_json::json!({"id": 9, "method":"session/prompt", "params":{"sessionId":"native", "prompt":[{"type":"text", "text":"/tools:audit the diff"}]}});
            s.core.lock().write(&prompt);
            flush(&s, &sink, Some(&stdin)).await;
            let line: serde_json::Value = serde_json::from_slice(&delivered.recv().await?)?;
            anyhow::ensure!(line.get("id") == Some(&serde_json::json!(9)));
            anyhow::ensure!(line.to_string().contains("Check the invariants."), "the actual driver omitted the selected instructions");
            std::fs::remove_dir_all(folder.path().join("tools"))?;
            // Removed as kiln removes a skill: its sessions told (skills::reload's SkillsReload), as
            // the bridge keeps the catalogue it read until then.
            s.core.lock().skills_changed();
            s.core.lock().write(&prompt);
            flush(&s, &sink, Some(&stdin)).await;
            let line: serde_json::Value = serde_json::from_slice(&delivered.recv().await?)?;
            anyhow::ensure!(!line.to_string().contains("Check the invariants."), "removal left old instructions in a later delivery");
            Ok(())
        })
    }

    #[test]
    fn mc_attention_owned_change_cannot_overwrite_a_newer_native_turn()->anyhow::Result<()>{
        crate::rt::block_on(async{
            let(s,commands)=idle("single-state-publisher");
            {let mut core=s.core.lock();core.state.status=Status::Idle;core.touch_state();}
            s.publish_owned_change().await.map_err(anyhow::Error::msg)?;
            // A newer native turn is published before the queued owned notification.
            {let mut core=s.core.lock();core.state.status=Status::Running;core.touch_state();}
            let(sink,updates)=async_channel::unbounded();let sink:Sink=sink.into();flush(&s,&sink,None).await;
            assert!(matches!(commands.recv().await?,Ctl::OwnedChanged));
            flush(&s,&sink,None).await;
            let mut states=Vec::new();while let Ok((_,update))=updates.try_recv(){if let Update::State{state}=update{states.push(state.status);}}
            assert_eq!(states,vec![Status::Running],"the deferred notification carries no old Idle snapshot");Ok(())
        })
    }
    #[test]
    fn cp_t3_2_headroom_grants_wake_queued_work_once_and_survive_an_empty_queue() {
        let (s, _rx) = idle("headroom-granted-before-queue");
        s.core.lock().session_id = s.id.clone();
        let admission = crate::headroom::tests::Admission::held(&s.id);
        admission.grant();
        assert!(held_room(&s.core).now_or_never().is_none(), "an empty queue never wakes for a grant");
        s.core.lock().state.queue.push(super::super::model::QueueItem { id: "first".into(), text: "start the work".into(), at: 0, attachments: Vec::new(), overrides: None, reply_to: None });
        assert!(held_room(&s.core).now_or_never().is_some(), "the grant stays available until there is work to wake");
        assert!(held_room(&s.core).now_or_never().is_none(), "each grant wakes the queue once");

        let (s, _rx) = idle("headroom-granted-after-listening");
        s.core.lock().session_id = s.id.clone();
        s.core.lock().state.queue.push(super::super::model::QueueItem { id: "second".into(), text: "continue the work".into(), at: 0, attachments: Vec::new(), overrides: None, reply_to: None });
        let admission = crate::headroom::tests::Admission::held(&s.id);
        let room = held_room(&s.core);
        futures::pin_mut!(room);
        assert!(room.as_mut().now_or_never().is_none(), "held work waits for its grant");
        admission.grant();
        assert!(room.as_mut().now_or_never().is_some(), "a grant wakes a listener that was already waiting");
        assert!(held_room(&s.core).now_or_never().is_none(), "the notification also takes the grant so a second wait stays asleep");
    }

    #[test]
    fn a_first_message_its_harness_never_got_stays_in_what_resumes_it_until_it_goes() {
        let (s, _rx) = idle("never-started");
        *s.spec.lock() = Spec { kind: "claude".into(), prompt: Some("fix the flaky test".into()), ..Spec::default() };
        assert_eq!(s.resume_spec().prompt.as_deref(), Some("fix the flaky test"));
        s.prompted.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(s.resume_spec().prompt, None);
    }

    /// Kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5: an ended agent that ran in a microVM is
    /// restarted (`Command::Restart`, its harness started again from `resume_spec`) in a microVM again,
    /// as it ran: from its image, for its person, at its size, its Agentfile's text with it, on its own
    /// conversation; never as a process on its machine. Mutation: `s.isolation = None` in
    /// `resume_spec` fails it.
    #[test]
    fn s35_an_ended_isolated_agents_restart_keeps_its_isolation() {
        let (s, _rx) = idle("isolated-ended");
        let isolation = Isolation { image: Some("agentfile:0123456789abcdef0123456789abcdef".into()), person: Some("user:u1".into()), memory: Some(4 << 30), ..Isolation::microvm() };
        *s.spec.lock() = Spec { kind: "codex".into(), isolation: Some(isolation.clone()), agentfile: Some("FROM scratch\n".into()), ..Spec::default() };
        {
            let mut core = s.core.lock();
            core.state.harness_session = Some("thread-1".into());
            core.state.status = Status::Exited;
        }
        let again = s.resume_spec();
        assert_eq!((again.isolation, again.agentfile.as_deref(), again.resume.as_deref()), (Some(isolation), Some("FROM scratch\n"), Some("thread-1")));
    }

    /// Kiln plan 01a1dd2e…, P5.5c: a person's pause of a session in a microVM is its boundary's (`Held::pause`), never
    /// its machine's pacer's, which holds no process of a guest: with no microVM of it running, a pause is refused, said
    /// in its conversation and never said held, and a resume lets go of a pause it held. Mutation: the pacer's pause for
    /// every engine (`headroom::pause` whatever `isolation`) says the pacer's words, or says it paused where one paces.
    #[test]
    fn p5_5c_a_microvm_sessions_pause_is_its_boundarys_never_its_pacers() -> anyhow::Result<()> {
        let (s, _rx) = idle("isolated-paused");
        *s.spec.lock() = Spec { kind: "claude".into(), isolation: Some(Isolation::microvm()), ..Spec::default() };
        let s = Arc::new(s);
        let paused = Arc::clone(&s);
        crate::rt::block_on(async move {
            pause_session(&paused, true, None).await;
            anyhow::Ok(())
        })?;
        {
            let core = s.core.lock();
            anyhow::ensure!(core.state.frozen.is_none(), "never said paused");
            let said = core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == "Not paused: nothing of it runs in its microVM now."));
            anyhow::ensure!(said, "its refusal said in its conversation");
        }
        s.core.lock().state.frozen = Some(1);
        let resumed = Arc::clone(&s);
        crate::rt::block_on(async move {
            pause_session(&resumed, false, None).await;
            anyhow::Ok(())
        })?;
        anyhow::ensure!(s.core.lock().state.frozen.is_none(), "a resume lets go of its pause");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cp_t3_2_a_restart_recovers_a_codex_startup_refusal_while_its_process_lives() -> anyhow::Result<()> {
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            for failure in ["initialize", "thread/start"] {
                let dir = tempfile::tempdir()?;
                let program = dir.path().join("codex.py");
                let requests = dir.path().join("requests.jsonl");
                std::fs::write(&program, r##"#!/usr/bin/env python3
import json, os, pathlib, sys
mark = pathlib.Path(os.environ["RESTART_MARK"])
first = not mark.exists()
mark.write_text("started")
for line in sys.stdin:
    request = json.loads(line)
    with pathlib.Path(os.environ["RESTART_REQUESTS"]).open("a") as log:
        log.write(json.dumps(request) + "\n")
    if "id" not in request:
        continue
    method = request.get("method")
    if first and method == os.environ["RESTART_FAILURE"]:
        response = {"error": {"message": "startup refused"}}
    elif method == "thread/start":
        response = {"result": {"thread": {"id": "native-thread", "turns": []}}}
    elif method == "turn/start":
        response = {"result": {"turn": {"id": "native-turn"}}}
    else:
        response = {"result": {}}
    print(json.dumps({"id": request["id"], **response}), flush=True)
"##)?;
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
                let (sink, updates) = async_channel::unbounded();
                let files = Files {
                    host: None,
                    dir: dir.path().to_owned(), take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}),
                    carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
                    settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}),
                };
                let s = start(crate::util::new_id(), Spec {
                    kind: "codex".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
                    prompt: Some("original task".into()), reach: Some("off".into()),
                    env: vec![("RESTART_MARK".into(), dir.path().join("started").to_string_lossy().into_owned()), ("RESTART_FAILURE".into(), failure.into()), ("RESTART_REQUESTS".into(), requests.to_string_lossy().into_owned())],
                    ..Spec::default()
                }, sink, Arc::new(|| {}), files)?;
                let result = async {
                    loop {
                        if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Exited {
                            anyhow::ensure!(state.exit.as_ref().and_then(|e| e.error.as_deref()).is_some_and(|e| e.contains("startup refused")), "unexpected startup error");
                            break;
                        }
                    }
                    anyhow::ensure!(s.pid.lock().is_some(), "the refused app-server must still be alive");
                    let original = s.core.lock().state.queue.first().map(|q| q.id.clone()).ok_or_else(|| anyhow::anyhow!("original prompt disappeared"))?;
                    anyhow::ensure!(s.command(Command::Restart) && s.command(Command::Snapshot), "session refused recovery commands");
                    loop {
                        if let (_, Update::Open { info, .. }) = updates.recv().await? {
                            anyhow::ensure!(info.status != Status::Exited, "Restart left the refused app-server running");
                            break;
                        }
                    }
                    loop {
                        if let (_, Update::State { state }) = updates.recv().await? && state.delivery.get(&original) == Some(&super::super::model::Delivery::Started) {
                            anyhow::ensure!(state.queue.is_empty(), "{failure}: original prompt stayed queued after delivery started");
                            break;
                        }
                    }
                    anyhow::Ok(original)
                }.await;
                s.close();
                while !matches!(updates.recv().await?, (_, Update::Closed)) {}
                let original = result?;
                // `State::given` names only kiln's own messages (a goal's word, a parent's news), so
                // this prompt's delivery once is read where it went: the app-server's requests,
                // across both its processes.
                let calls: Vec<Value> = std::fs::read_to_string(&requests)?.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
                let turns: Vec<&Value> = calls.iter().filter(|v| v.get("method").and_then(Value::as_str) == Some("turn/start")).collect();
                anyhow::ensure!(turns.len() == 1, "{failure}: expected one turn/start across recovery, got {}", turns.len());
                let turn = turns.first().ok_or_else(|| anyhow::anyhow!("{failure}: original prompt never reached the app-server"))?;
                anyhow::ensure!(turn.pointer("/params/clientUserMessageId").and_then(Value::as_str) == Some(original.as_str()), "{failure}: the recovered turn lost the original prompt id");
                let originals = turn.pointer("/params/input").and_then(Value::as_array).into_iter().flatten()
                    .filter(|item| item.get("type").and_then(Value::as_str) == Some("text") && item.get("text").and_then(Value::as_str) == Some("original task")).count();
                anyhow::ensure!(originals == 1, "{failure}: the original task reached the app-server {originals} times");
            }
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35 (ROOT's runs at eeebb5cbd: Cursor's,
    /// Gemini's and Goose's resumed sessions idle, each one's opening prompt "queued" for good): a
    /// session's input takes no writes until its host has read its journal back
    /// (`Host::replay_session_mail`), so an ACP agent that loads its session sooner has its opening
    /// prompt held in kiln's queue (`Core::has_room`). Once the journal is read and its host says
    /// so (`Session::mail_flow`), the prompt goes, though nothing else comes to the session.
    #[cfg(unix)]
    #[test]
    fn s35_a_prompt_held_while_its_input_restores_goes_once_its_input_takes_writes() -> anyhow::Result<()> {
        use super::super::{admission::{FlowEvent, Input, PhysicalBudget}, inbox::{Inbox, Limits as InboxLimits}, model::Delivery};
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("acp.py");
            let prompts = dir.path().join("prompts.jsonl");
            // An ACP agent that loads its sessions, and notes each prompt it's given.
            std::fs::write(&program, r##"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method == "session/prompt":
        with open(os.environ["ACP_PROMPTS"], "a") as log:
            log.write(json.dumps(request["params"]) + "\n")
        result = {"stopReason": "end_turn"}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"##)?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            let records = crate::records::open(&dir.path().join("records.db"))?;
            let input = Input::new(0, PhysicalBudget::new(super::super::state_view::FRAME), Arc::new(Inbox::new(records, InboxLimits::default())));
            // As its host opens it (`Host::open_seeded`): its input restores until its journal is read.
            input.controller.lock().restoring().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let (sink, updates) = async_channel::unbounded();
            let files = Files {
                host: None,
                dir: dir.path().to_owned(), take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}),
                carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
                settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}),
            };
            let id = crate::util::new_id();
            let opening = crate::util::derive_id(&["first-prompt", &id]);
            let s = start_seeded_input(id, Spec {
                kind: "gemini".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
                prompt: Some("take it up again".into()), resume: Some("native-session".into()), reach: Some("off".into()),
                env: vec![("ACP_PROMPTS".into(), prompts.to_string_lossy().into_owned())],
                ..Spec::default()
            }, sink, Arc::new(|| {}), files, None, Some(input.clone()))?;
            let result = async {
                // Its agent loaded its session: idle, its opening prompt held while its input restores.
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Idle {
                        anyhow::ensure!(state.delivery.get(&opening) == Some(&Delivery::Queued) && state.queue.iter().any(|q| q.id == opening), "the opening prompt went while its input restored: {:?}", state.delivery.get(&opening));
                        break;
                    }
                }
                // Its journal read: its input takes writes, and its host says so.
                let capacity = {
                    let mut controller = input.controller.lock();
                    controller.restore_complete().map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    controller.capacity()
                };
                s.mail_flow(FlowEvent::Capacity { capacity });
                // Nothing else comes to it: a snapshot, asked after that word, is answered once the
                // session has taken the word.
                anyhow::ensure!(s.command(Command::Snapshot), "the session took no command");
                let mut delivery = None;
                loop {
                    match updates.recv().await? {
                        (_, Update::State { state }) => delivery = state.delivery.get(&opening).copied(),
                        (_, Update::Open { .. }) => break,
                        _ => {}
                    }
                }
                anyhow::ensure!(matches!(delivery, Some(Delivery::Started | Delivery::Completed)), "its input takes writes, yet its opening prompt stayed {delivery:?}");
                // Its agent answers it.
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.delivery.get(&opening) == Some(&Delivery::Completed) {
                        break;
                    }
                }
                anyhow::Ok(())
            }.await;
            s.close();
            while !matches!(updates.recv().await?, (_, Update::Closed)) {}
            result?;
            let given: Vec<Value> = std::fs::read_to_string(&prompts)?.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
            let words: Vec<&str> = given.iter().filter_map(|p| p.pointer("/prompt/0/text").and_then(Value::as_str)).collect();
            anyhow::ensure!(given.len() == 1 && words == ["take it up again"], "its agent was given {given:?}");
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35: a session whose harness isn't running,
    /// restarted by a person while its input restores (`Core::has_room` holds the start), starts
    /// once its host says its input takes writes (`Session::mail_flow`), though nothing else comes
    /// to it. Its harness never launched, so no wait of its own would start it.
    #[cfg(unix)]
    #[test]
    fn s35_a_restart_held_while_its_input_restores_starts_once_its_input_takes_writes() -> anyhow::Result<()> {
        use super::super::{admission::{FlowEvent, Input, PhysicalBudget}, inbox::{Inbox, Limits as InboxLimits}};
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            // Not there yet: its first launch fails.
            let program = dir.path().join("acp.py");
            let records = crate::records::open(&dir.path().join("records.db"))?;
            let input = Input::new(0, PhysicalBudget::new(super::super::state_view::FRAME), Arc::new(Inbox::new(records, InboxLimits::default())));
            input.controller.lock().restoring().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let (sink, updates) = async_channel::unbounded();
            let files = Files {
                host: None,
                dir: dir.path().to_owned(), take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}),
                carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
                settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}),
            };
            let s = start_seeded_input(crate::util::new_id(), Spec {
                kind: "gemini".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
                reach: Some("off".into()),
                ..Spec::default()
            }, sink, Arc::new(|| {}), files, None, Some(input.clone()))?;
            let result = async {
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Exited {
                        anyhow::ensure!(state.exit.as_ref().is_some_and(|x| x.again_at.is_none()), "a harness that never launched waits for a person, not a wait of its own: {:?}", state.exit);
                        break;
                    }
                }
                // An ACP agent there now, which loads its sessions.
                std::fs::write(&program, r##"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method == "session/new":
        result = {"sessionId": "s1"}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"##)?;
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
                // A person restarts it while its input restores: held.
                anyhow::ensure!(s.command(Command::Restart) && s.command(Command::Snapshot), "the session took no command");
                loop {
                    if let (_, Update::Open { info, .. }) = updates.recv().await? {
                        anyhow::ensure!(info.status == Status::Exited, "it started while its input restored: {:?}", info.status);
                        break;
                    }
                }
                // Its journal read: its input takes writes, and its host says so.
                let capacity = {
                    let mut controller = input.controller.lock();
                    controller.restore_complete().map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    controller.capacity()
                };
                s.mail_flow(FlowEvent::Capacity { capacity });
                anyhow::ensure!(s.command(Command::Snapshot), "the session took no command");
                loop {
                    if let (_, Update::Open { info, .. }) = updates.recv().await? {
                        anyhow::ensure!(info.status != Status::Exited, "its input takes writes, yet the restart a person asked for stayed held");
                        break;
                    }
                }
                // Its agent came up.
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Idle {
                        break;
                    }
                }
                anyhow::Ok(())
            }.await;
            s.close();
            while !matches!(updates.recv().await?, (_, Update::Closed)) {}
            result
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35: a harness that ended part-way through a
    /// turn starts again when its wait is over (`again`), the turn's pick-up first. Its host
    /// saying its input takes writes before then (`Session::input_changed`) starts nothing early:
    /// nobody asked it to start, and the pick-up waiting in its queue isn't an ask.
    #[cfg(unix)]
    #[test]
    fn s35_a_crash_wait_holds_its_restart_when_its_input_takes_writes_first() -> anyhow::Result<()> {
        use serde_json::Value;
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("acp.py");
            let prompts = dir.path().join("prompts.jsonl");
            // An ACP agent whose process ends at its first prompt, and answers each after that.
            std::fs::write(&program, r##"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method == "session/new":
        result = {"sessionId": "s1"}
    elif method == "session/prompt":
        if not os.path.exists(os.environ["ACP_ENDED"]):
            open(os.environ["ACP_ENDED"], "w").close()
            sys.exit(1)
        with open(os.environ["ACP_PROMPTS"], "a") as log:
            log.write(json.dumps(request["params"]) + "\n")
        result = {"stopReason": "end_turn"}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"##)?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            let (sink, updates) = async_channel::unbounded();
            let files = Files {
                host: None,
                dir: dir.path().to_owned(), take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}),
                carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
                settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}),
            };
            let s = start(crate::util::new_id(), Spec {
                kind: "gemini".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
                prompt: Some("first task".into()), reach: Some("off".into()),
                env: vec![("ACP_ENDED".into(), dir.path().join("ended").to_string_lossy().into_owned()), ("ACP_PROMPTS".into(), prompts.to_string_lossy().into_owned())],
                ..Spec::default()
            }, sink, Arc::new(|| {}), files)?;
            let result = async {
                // Ended part-way through its turn: it waits, the pick-up first in its queue.
                let again_at = loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Exited
                        && let Some(again_at) = state.exit.as_ref().and_then(|x| x.again_at) {
                        anyhow::ensure!(state.queue.first().is_some_and(|q| q.text == PICK_UP), "no pick-up queued: {:?}", state.queue);
                        break again_at;
                    }
                };
                // Its input takes writes (there's room for it all along): its wait still holds.
                s.input_changed();
                anyhow::ensure!(s.command(Command::Snapshot), "the session took no command");
                loop {
                    if let (_, Update::Open { info, .. }) = updates.recv().await? {
                        let now = Core::now();
                        anyhow::ensure!(info.status == Status::Exited || now >= again_at, "it started {} ms before its wait was over", again_at.saturating_sub(now));
                        break;
                    }
                }
                // Its wait over, it starts again and picks up its turn.
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Idle && std::fs::read_to_string(&prompts).is_ok_and(|p| !p.is_empty()) {
                        break;
                    }
                }
                anyhow::Ok(())
            }.await;
            s.close();
            while !matches!(updates.recv().await?, (_, Update::Closed)) {}
            result?;
            let given: Vec<Value> = std::fs::read_to_string(&prompts)?.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
            let words: Vec<&str> = given.iter().filter_map(|p| p.pointer("/prompt/0/text").and_then(Value::as_str)).collect();
            anyhow::ensure!(words.first() == Some(&PICK_UP), "its agent was given {given:?}");
            anyhow::Ok(())
        })
    }

    /// docs/agents.md, "Environments": a session's environment, its secret's value among it, is taken
    /// out of its spec as it opens, so nothing that records or moves it carries it (its spec, what
    /// resumes it, the host's record); its harness starts with it, and with the one a person applies
    /// (`Command::Agentenv`), started again on its conversation for it.
    #[cfg(unix)]
    #[test]
    fn a_sessions_environment_is_its_harnesss_in_memory_alone_and_applied_by_a_restart() -> anyhow::Result<()> {
        use super::super::agentenv::{Base, Resolved, Set};
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("acp.py");
            let seen = dir.path().join("seen");
            // Says the variable it started with, then serves ACP as an idle agent does.
            std::fs::write(&program, r##"#!/usr/bin/env python3
import json, os, sys
with open(os.environ["ACP_SEEN"], "a") as f:
    f.write(os.environ.get("AGENTENV_PROBE", "-") + "\n")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method in ("session/new", "session/load"):
        result = {"sessionId": "s1"} if method == "session/new" else {}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"##)?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            let env = |value: &str| Resolved { id: "e1".into(), name: "work".into(), version: 1, base: Base::User, vars: vec![("AGENTENV_PROBE".into(), Set::Value(value.into()))] };
            let (sink, updates) = async_channel::unbounded();
            let files = attachment_files(dir.path().to_owned());
            let s = start(crate::util::new_id(), Spec {
                kind: "gemini".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
                reach: Some("off".into()), env: vec![("ACP_SEEN".into(), seen.to_string_lossy().into_owned())], agentenv: Some(env("fake-secret-1")),
                ..Spec::default()
            }, sink, Arc::new(|| {}), files)?;
            let lines = || std::fs::read_to_string(&seen).unwrap_or_default().lines().map(str::to_owned).collect::<Vec<_>>();
            let mut was = Status::Starting;
            // Until its harness has said it started `n` times and the session is idle.
            let mut started = async |n: usize| -> anyhow::Result<()> {
                while lines().len() < n || was != Status::Idle {
                    if let (_, Update::State { state }) = updates.recv().await? {
                        was = state.status;
                    }
                }
                Ok(())
            };
            let result = crate::rt::timeout(Duration::from_secs(60), async {
                started(1).await?;
                anyhow::ensure!(lines() == ["fake-secret-1"], "its harness started with {:?}", lines());
                // Nothing that records it, or goes with it, has its environment.
                let spec = serde_json::to_string(&*s.spec.lock())?;
                let kept = [spec, serde_json::to_string(&s.resume_spec())?];
                anyhow::ensure!(kept.iter().all(|k| !k.contains("fake-secret") && !k.contains("agentenv")), "{kept:?}");
                anyhow::ensure!(s.command(Command::Agentenv { agentenv: Some(env("fake-secret-2")), restart: true }), "the session took no command");
                started(2).await?;
                anyhow::ensure!(lines() == ["fake-secret-1", "fake-secret-2"], "started again with {:?}", lines());
                anyhow::ensure!(s.resume_spec().agentenv.is_none() && !serde_json::to_string(&s.resume_spec())?.contains("fake-secret"));
                anyhow::Ok(())
            }).await;
            s.close();
            let _ = crate::rt::timeout(Duration::from_secs(10), async { while !matches!(updates.recv().await, Ok((_, Update::Closed)) | Err(_)) {} }).await;
            result.map_err(|_| anyhow::anyhow!("timed out; its harness saw {:?}, the session {was:?}", lines()))?
        })
    }

    /// Live, with the Claude Code installed here and its user's API key exported in their shell's
    /// startup file (as `ANTHROPIC_API_KEY` in `~/.zshrc`): a session with no environment of its own
    /// signs in by that key, which a runner's service never read (it ran on the subscription and paused
    /// at its usage limits, 2026-11-18); one whose environment takes the key away signs in as the
    /// Claude account it's logged in to. Nothing is asked of it: Claude Code says how it signed in as
    /// it starts (its `initialize`), before a turn.
    #[cfg(unix)]
    #[test]
    #[ignore = "starts the Claude Code installed here, signed in, with its user's API key in their shell"]
    fn live_claude_signs_in_by_the_users_key_unless_its_environment_takes_it_away() -> anyhow::Result<()> {
        use super::super::agentenv::{Base, Resolved, Set};
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let plan = async |agentenv: Option<Resolved>| -> anyhow::Result<Option<String>> {
                // Its user's environment as a session's start reads it.
                super::super::agentenv::refresh().await;
                let (sink, updates) = async_channel::unbounded();
                let s = start(crate::util::new_id(), Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), reach: Some("off".into()), agentenv, ..Spec::default() }, sink, Arc::new(|| {}), attachment_files(dir.path().to_owned()))?;
                let said = crate::rt::timeout(Duration::from_secs(90), async {
                    loop {
                        if let (_, Update::State { state }) = updates.recv().await?
                            && state.plan.is_some()
                        {
                            return anyhow::Ok(state.plan);
                        }
                    }
                })
                .await;
                s.close();
                let _ = crate::rt::timeout(Duration::from_secs(10), async { while !matches!(updates.recv().await, Ok((_, Update::Closed)) | Err(_)) {} }).await;
                said.map_err(|_| anyhow::anyhow!("Claude Code said no plan in 90 s"))?
            };
            let keyed = plan(None).await?;
            println!("LIVE no environment: {keyed:?}");
            anyhow::ensure!(keyed.as_deref() == Some("API key"), "a session with its user's environment signed in as {keyed:?}");
            let without = Resolved { id: "e".into(), name: "no key".into(), version: 1, base: Base::User, vars: vec![("ANTHROPIC_API_KEY".into(), Set::Unset)] };
            let account = plan(Some(without)).await?;
            println!("LIVE environment without the key: {account:?}");
            anyhow::ensure!(account.is_some() && account.as_deref() != Some("API key"), "with the key taken away it signed in as {account:?}");
            Ok(())
        })
    }

    /// A stand-in session of `program` (an ACP agent, as `gemini`), with `env`.
    #[cfg(unix)]
    fn acp_stand_in(dir: &std::path::Path, program: &std::path::Path, env: Vec<(String, String)>) -> anyhow::Result<(Arc<Session>, async_channel::Receiver<(String, Update)>)> {
        let (sink, updates) = async_channel::unbounded();
        let files = Files {
            host: None,
            dir: dir.to_owned(), take: Arc::new(|_| None), spawn: Arc::new(|_| Err(String::new())), release: Arc::new(|_| {}),
            carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
            settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}),
        };
        let s = start(crate::util::new_id(), Spec {
            kind: "gemini".into(), cwd: Some(dir.to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()),
            reach: Some("off".into()), env,
            ..Spec::default()
        }, sink, Arc::new(|| {}), files)?;
        Ok((s, updates))
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35 (R03 + `RecoveryBreaker` boundary):
    /// a harness that starts slowly, gets ready, then ends soon after is started again for each of
    /// its first 3 ends (`RECOVERY_MAX_ATTEMPTS = 3`) because each start got ready (progress); on a
    /// 4th rapid crash within 10 minutes the sliding-window breaker trips with `STOPPED_STARTING`
    /// and a `Restart` hint, and an explicit manual `Command::Restart` resets the breaker and brings
    /// it back to `Status::Idle`.
    #[cfg(unix)]
    #[test]
    fn s35_a_harness_that_gets_ready_then_ends_soon_is_started_again_each_time() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("acp.py");
            let ends = dir.path().join("ends");
            let trigger4 = dir.path().join("trigger4");
            // Slow to start (half a second before it answers), ready once its session is open, and
            // ended soon after for its first three starts; on start #4 it waits for `trigger4` and
            // then crashes once more to exercise the 4th-crash RecoveryBreaker boundary.
            std::fs::write(&program, r##"#!/usr/bin/env python3
import json, os, sys, threading, time
ends = os.environ["ACP_ENDS"]
trigger4 = os.environ["ACP_TRIGGER4"]
def watch_trigger():
    while not os.path.exists(trigger4):
        time.sleep(0.02)
    with open(ends, "a") as f:
        f.write(".")
    os._exit(1)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        time.sleep(0.5)
        result = {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}
    elif method in ("session/new", "session/load"):
        result = {"sessionId": "s1"} if method == "session/new" else {}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
    if method in ("session/new", "session/load"):
        n = len(open(ends).read()) if os.path.exists(ends) else 0
        if n < 3:
            time.sleep(0.3)
            with open(ends, "a") as f:
                f.write(".")
            sys.exit(1)
        elif n == 3:
            threading.Thread(target=watch_trigger, daemon=True).start()
"##)?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            let (s, updates) = acp_stand_in(
                dir.path(),
                &program,
                vec![
                    ("ACP_ENDS".into(), ends.to_string_lossy().into_owned()),
                    ("ACP_TRIGGER4".into(), trigger4.to_string_lossy().into_owned()),
                ],
            )?;
            let result = async {
                // Phase 1: first 3 rapid exits recover automatically (attempts 1/3, 2/3, 3/3) to Idle.
                loop {
                    if let (_, Update::State { state }) = updates.recv().await? {
                        if state.status == Status::Exited && let Some(x) = state.exit.as_ref().filter(|x| x.again_at.is_none() && x.error.is_some()) {
                            anyhow::bail!("given up on after {} ends, though each start got ready: {:?}", std::fs::read_to_string(&ends).unwrap_or_default().len(), x.error);
                        }
                        if state.status == Status::Idle && std::fs::read_to_string(&ends).is_ok_and(|e| e.len() == 3) {
                            break;
                        }
                    }
                }
                // Phase 2: 4th rapid crash within 10 minutes trips RecoveryBreaker with explicit Restart hint.
                std::fs::write(&trigger4, b"1")?;
                loop {
                    if let (_, Update::State { state }) = updates.recv().await?
                        && state.status == Status::Exited
                        && let Some(x) = state.exit.as_ref().filter(|x| x.again_at.is_none() && x.error.is_some())
                    {
                        let err = x.error.as_deref().unwrap_or_default();
                        anyhow::ensure!(
                            err.contains(STOPPED_STARTING) && err.contains("3 times within 10 minutes") && err.contains("Restart"),
                            "expected RecoveryBreaker trip notice on 4th crash, got: {err}"
                        );
                        break;
                    }
                }
                // Phase 3: explicit manual Restart resets the tripped breaker and returns to Idle.
                anyhow::ensure!(s.command(Command::Restart), "manual Restart must be accepted");
                loop {
                    if let (_, Update::State { state }) = updates.recv().await?
                        && state.status == Status::Idle
                        && std::fs::read_to_string(&ends).is_ok_and(|e| e.len() == 4)
                    {
                        break;
                    }
                }
                anyhow::Ok(())
            }.await;
            s.close();
            while !matches!(updates.recv().await?, (_, Update::Closed)) {}
            result
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35 (R03): a harness that ends before it is
    /// ready, every time, is started again once (its first end proves nothing about the next), and
    /// given up on once that start ends before ready too: no progress. It waits for a person, its
    /// exit saying why in those words.
    #[cfg(unix)]
    #[test]
    fn s35_a_harness_that_ends_before_ready_every_time_is_given_up_on_saying_why() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("acp.py");
            let launches = dir.path().join("launches");
            // Ends before it answers anything, each start counted.
            std::fs::write(&program, r##"#!/usr/bin/env python3
import os, sys
with open(os.environ["ACP_LAUNCHES"], "a") as f:
    f.write(".")
sys.exit(1)
"##)?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
            let (s, updates) = acp_stand_in(dir.path(), &program, vec![("ACP_LAUNCHES".into(), launches.to_string_lossy().into_owned())])?;
            let result = async {
                let why = loop {
                    // Given up on: no wait, and why (an end's first word, before kiln's rule
                    // decides, has neither).
                    if let (_, Update::State { state }) = updates.recv().await? && state.status == Status::Exited
                        && let Some(why) = state.exit.as_ref().filter(|x| x.again_at.is_none()).and_then(|x| x.error.clone()) {
                        break why;
                    }
                };
                anyhow::ensure!(why.contains("before it was ready") && why.contains("stopped starting it again"), "its reason: {why:?}");
                let n = std::fs::read_to_string(&launches)?.len();
                anyhow::ensure!(n == 2, "started {n} times: its first start, and kiln's one start again");
                anyhow::Ok(())
            }.await;
            s.close();
            while !matches!(updates.recv().await?, (_, Update::Closed)) {}
            result
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35 (R03): kiln's restart rule decides by
    /// the run's evidence alone. A start that got ready waits its kind's slowest start that got
    /// ready (none: its cold start, no wait); a person's start that ends before ready is tried
    /// again once; kiln's own start again that gets no further stops, typed.
    #[test]
    fn s35_the_restart_rule_reads_progress_and_waits_its_kinds_slowest_start() {
        let slowest = Some(Duration::from_millis(1700));
        let ran = Ran { launched: true, ..Ran::default() };
        assert_eq!(again(Ran { launched: false, ..ran }, slowest), Again::Halt(Halt::NeverLaunched));
        // Ended before ready, its first start or a person's: once more, its own record the wait.
        assert_eq!(again(ran, slowest), Again::After(Duration::from_millis(1700)));
        // Cold: nothing learned of its kind here, so no wait; its next start's readiness decides.
        assert_eq!(again(ran, None), Again::After(Duration::ZERO));
        // kiln's own start again, ended before ready: no progress.
        assert_eq!(again(Ran { again: true, ..ran }, slowest), Again::Halt(Halt::NeverReady));
        // Ready, however soon it ended: progress, on kiln's start again too.
        let ready = Ran { again: true, ready: true, ..ran };
        assert_eq!(again(ready, slowest), Again::After(Duration::from_millis(1700)));
        // Cut part-way through the turn it picked up, no turn ended: no progress.
        assert_eq!(again(Ran { picking_up: true, cut: true, ..ready }, slowest), Again::Halt(Halt::CutAgain));
        // A turn ended before it was cut again, or it wasn't picking one up: progress.
        assert_eq!(again(Ran { picking_up: true, cut: true, turned: true, ..ready }, slowest), Again::After(Duration::from_millis(1700)));
        assert_eq!(again(Ran { cut: true, ..ready }, slowest), Again::After(Duration::from_millis(1700)));
        // Each halt says why in words but the one whose start's own error does.
        assert!(halt_words(Halt::NeverLaunched, "exit 1", slowest).is_none());
        let words = halt_words(Halt::NeverReady, "exit 1", None).unwrap_or_default();
        assert!(words.contains("before it was ready") && words.contains("none of its kind's starts") && words.contains("stopped starting it again"), "{words}");
        let words = halt_words(Halt::CutAgain, "exit 1", slowest).unwrap_or_default();
        assert!(words.contains("part-way through the turn") && words.contains("stopped starting it again"), "{words}");
    }

    /// CP-T3.2: a move gathers what a session was sent and hasn't taken (carried while its harness
    /// was down, then still in its channel) into its queue, in the order it came, to go with it; it
    /// holds back everything else; and from then on the session takes no message (its inbox takes
    /// it back, and the sender is told it moved), while commands still go in.
    #[test]
    fn a_move_takes_what_its_session_was_sent_and_lets_no_message_in_after() {
        let (s, rx) = idle("moving");
        s.core.lock().state.queue.push(super::super::model::QueueItem { id: "q0".into(), text: "queued before".into(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None });
        let mut carry = vec![message("c1", "sent while it was down"), Command::Restart];
        assert!(s.command(message("m1", "in its channel")));
        assert!(s.command(Command::Interrupt));
        assert!(s.command(Command::SkillRun { name: "review".into(), args: Some("the diff".into()), id: Some("k1".into()), mode: Default::default() }));
        let held = gather(&s, &rx, &mut carry);
        let queue: Vec<(String, String)> = s.core.lock().state.queue.iter().map(|q| (q.id.clone(), q.text.clone())).collect();
        assert_eq!(
            queue,
            [("q0", "queued before"), ("c1", "sent while it was down"), ("m1", "in its channel"), ("k1", "/review the diff")].map(|(i, t)| (i.to_owned(), t.to_owned())),
            "in the order they came, after what was queued"
        );
        assert!(matches!(held.as_slice(), [Ctl::Cmd(c)] if matches!(**c, Command::Interrupt)), "the rest held back");
        assert!(matches!(carry.as_slice(), [Command::Restart]), "what isn't a message stays carried");
        assert!(s.is_moving());
        assert!(!s.command(message("m2", "too late")), "no message goes in once it's moving");
        assert!(s.command(Command::Interrupt), "a command still does");
    }

    /// CP-T3.2 (the nineteenth adversarial check's): a move gathers a message for one of its
    /// subagents into that subagent's queue, which goes with the session, never into the agent's
    /// own; one for a subagent that takes none now is shown not sent, there.
    #[test]
    fn a_move_keeps_a_message_for_a_subagent_its_subagent_s() {
        use super::super::model::{Delivery, SendMode, Task};
        let (s, rx) = idle("moving-tasks");
        s.core.lock().state.tasks = vec![
            Task { id: "t1".into(), class: Some("agent".into()), status: "running".into(), takes: vec![SendMode::Queue], ..Task::default() },
            Task { id: "t2".into(), class: Some("agent".into()), status: "completed".into(), ..Task::default() },
        ];
        let to = |id: &str, task: &str| Command::Send { id: id.into(), text: format!("for {task}"), mode: SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: Some(task.into()) };
        let mut carry = vec![to("c1", "t1")];
        assert!(s.command(to("m1", "t2")));
        assert!(s.command(message("m2", "for the agent")));
        let _held = gather(&s, &rx, &mut carry);
        let core = s.core.lock();
        let own: Vec<&str> = core.state.queue.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(own, ["m2"], "the agent's own queue holds its own message alone");
        let t1: Vec<&str> = core.state.tasks.iter().find(|t| t.id == "t1").map(|t| t.queue.iter().map(|q| q.id.as_str()).collect()).unwrap_or_default();
        assert_eq!(t1, ["c1"], "the subagent's message waits in its queue, which goes with the session");
        assert!(matches!(core.state.delivery.get("m1"), Some(Delivery::Cancelled)), "one for a subagent that takes none is shown not sent: {:?}", core.state.delivery.get("m1"));
    }

    /// A switch carries the same latitude (never more) and the nearest effort the new model takes,
    /// named by the new harness's own choices: what its page shows while the switch waits, rather
    /// than the old harness's (Opus shown with Codex's Full access, an empty effort, Codex's limit).
    /// CP-T3.2 (the merge with main's one runner a machine, and the eighteenth adversarial check's):
    /// a session handed to its machine's newer runner process carries its inbox's ids, as a move
    /// does, its inbox here fenced before it goes: the newer process keeps an inbox of its own, which
    /// would take a message sent again as new. Refused, the fence lifts and it goes on here. With no
    /// word of it, the newer process may run it: it waits, fenced, and its package goes again until
    /// it's known; once a try went without a word, only the newer process's own word ends it (the
    /// server's own refusal doesn't). Its ids unreadable, it doesn't go at all. And (the nineteenth
    /// adversarial check's) where the machine keeps its record of its hand-overs, that says how it
    /// went, whatever the word: a refusal that's an earlier try's, come late while a newer process
    /// took this one, lets go of it; a refusal takes the try back, unless one took it first; with no
    /// word, it looks, and goes on waiting while it isn't decided, or while the record can't be read.
    #[test]
    fn a_session_handed_to_its_machine_s_newer_runner_takes_its_inbox_s_ids_and_waits_to_know() -> anyhow::Result<()> {
        use super::super::handing::NotHanded;
        use super::super::host::Decided;
        let kind = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no claude kind"))?;
        let mv = Move { to: "newer".into(), cwd: String::new(), note: None, picks_up: false, kind: None, model: None, local: true, native: false, slates: None, isolation: None };
        let kept: CarriedIds = Arc::new(|_| Box::pin(async { Ok(vec![("m1".to_owned(), "d1".to_owned()), ("m2".to_owned(), "d2".to_owned())]) }));
        let unreadable: CarriedIds = Arc::new(|_| Box::pin(async { Err("its records are gone".to_owned()) }));
        let unknown = || -> Result<(), NotHanded> { Err(NotHanded::Unknown("the link dropped".into())) };
        let not_passed = || -> Result<(), NotHanded> { Err(NotHanded::NotPassed("no newer process".into())) };
        let refused = || -> Result<(), NotHanded> { Err(NotHanded::Refused("no room".into())) };
        let none = Vec::<Result<Option<Decided>, String>>::new;
        crate::rt::block_on(async move {
            // (its ids, each try's word, what the machine's record says each time it's asked, how
            // it's fenced, whether it went, how many tries, whether each ask takes the try back)
            for (ids, words, settled, fenced, ok, tries, asks) in [
                (&kept, vec![Ok(())], none(), vec![true], true, 1, vec![]),
                (&kept, vec![refused()], none(), vec![true, false], false, 1, vec![true]),
                (&kept, vec![not_passed()], none(), vec![true, false], false, 1, vec![true]),
                (&kept, vec![unknown(), unknown(), Ok(())], none(), vec![true], true, 3, vec![false, false]),
                (&kept, vec![unknown(), not_passed(), refused()], none(), vec![true, false], false, 3, vec![false, false, true]),
                // Its ids unreadable: fenced first, then the fence lifted, and it stays.
                (&unreadable, vec![Ok(())], none(), vec![true, false], false, 0, vec![]),
                // A refusal that's an earlier try's, come late: the record says it was taken over.
                (&kept, vec![refused()], vec![Ok(Some(Decided::Taken))], vec![true], true, 1, vec![true]),
                (&kept, vec![not_passed()], vec![Ok(Some(Decided::Taken))], vec![true], true, 1, vec![true]),
                // Taken back: decided not taken.
                (&kept, vec![refused()], vec![Ok(Some(Decided::Refused))], vec![true, false], false, 1, vec![true]),
                // No word: it looks, until it's decided.
                (&kept, vec![unknown(), unknown()], vec![Ok(None), Ok(Some(Decided::Taken))], vec![true], true, 2, vec![false, false]),
                (&kept, vec![unknown(), refused()], vec![Ok(None), Ok(Some(Decided::Refused))], vec![true, false], false, 2, vec![false, true]),
                // The record unreadable: a refusal isn't taken at its word; it asks again.
                (&kept, vec![refused(), Ok(())], vec![Err("a disk fault".to_owned())], vec![true], true, 2, vec![true]),
                (&kept, vec![unknown(), refused(), refused()], vec![Ok(None), Err("a disk fault".to_owned()), Ok(Some(Decided::Refused))], vec![true, false], false, 3, vec![false, true, true]),
            ] {
                let (s, _rx) = idle("h1");
                let s = Arc::new(s);
                let calls = Arc::new(Mutex::new(Vec::new()));
                let c = Arc::clone(&calls);
                let fence: FenceFor = Arc::new(move |_, on| {
                    c.lock().push(on);
                    Box::pin(async { Ok(()) })
                });
                let words = Arc::new(Mutex::new(std::collections::VecDeque::from(words)));
                let packages = Arc::new(Mutex::new(Vec::new()));
                let (w, got) = (Arc::clone(&words), Arc::clone(&packages));
                let send = move |bytes: Vec<u8>| {
                    got.lock().push(bytes);
                    let word = w.lock().pop_front().unwrap_or(Ok(()));
                    async move { word }
                };
                let record = Arc::new(Mutex::new(std::collections::VecDeque::from(settled)));
                let asked = Arc::new(Mutex::new(Vec::new()));
                let (r, a) = (Arc::clone(&record), Arc::clone(&asked));
                let settle: SettleFor = Arc::new(move |attempt, _, take_back| {
                    a.lock().push((attempt, take_back));
                    let said = r.lock().pop_front().unwrap_or(Ok(None));
                    Box::pin(async move { said })
                });
                let went = hand_to_newer_by(&s, kind, &mv, ids, &fence, &settle, send, |_| async {}).await;
                let sent = std::mem::take(&mut *packages.lock());
                let asked = std::mem::take(&mut *asked.lock());
                let takes: Vec<bool> = asked.iter().map(|(_, t)| *t).collect();
                anyhow::ensure!(went.is_ok() == ok && *calls.lock() == fenced && sent.len() == tries && takes == asks, "{went:?}, fenced {:?}, {} tries, asked {takes:?}", calls.lock(), sent.len());
                let mut attempts = std::collections::HashSet::new();
                for bytes in sent {
                    let pkg: serde_json::Value = serde_json::from_slice(&bytes)?;
                    anyhow::ensure!(pkg.get("inbox") == Some(&serde_json::json!(["m1", "m2"])) && pkg.get("inbox_digests") == Some(&serde_json::json!(["d1", "d2"])) && pkg.get("handover") == Some(&serde_json::json!(true)), "{pkg}");
                    attempts.insert(pkg.get("attempt").and_then(serde_json::Value::as_str).map(str::to_owned));
                }
                // Each try the same one, and the one the record is asked of.
                attempts.extend(asked.into_iter().map(|(a, _)| Some(a)));
                anyhow::ensure!(attempts.len() <= 1 && !attempts.contains(&None), "the tries' attempts: {attempts:?}");
            }
            Ok(())
        })
    }

    /// Ada, 2026-11-13: a session handed to its machine's newer runner process goes on natively,
    /// by its own id, where that process reads a native package (new→new): an ACP agent (Antigravity's
    /// `agy acp` among them) with the words kept for one that can't load; to one that doesn't (new→old,
    /// a rollback) in words, as before; and the words package an older runner sends (old→new) is
    /// one this build takes. A harness whose record kiln keeps goes on from it either way.
    #[test]
    fn native_handover_new_to_new_natively_new_to_old_in_words_old_to_new_taken() -> anyhow::Result<()> {
        use super::super::moving::{Carry, Package};
        crate::rt::block_on(async move {
            for (kid, native) in [("gemini", true), ("gemini", false), ("antigravity", true), ("antigravity", false), ("claude", true), ("claude", false)] {
                let kind = Kind::get(kid).ok_or_else(|| anyhow::anyhow!("no {kid}"))?;
                let mv = Move { to: "newer".into(), cwd: String::new(), note: None, picks_up: false, kind: None, model: None, local: true, native, slates: None, isolation: None };
                let (s, _rx) = idle("h1");
                {
                    let mut core = s.core.lock();
                    core.state.harness_session = Some("own-1".into());
                    core.upsert("m1", None, super::super::model::Body::Assistant { text: "half way there".into(), streaming: false });
                }
                let s = Arc::new(s);
                let fence: FenceFor = Arc::new(|_, _| Box::pin(async { Ok(()) }));
                let ids: CarriedIds = Arc::new(|_| Box::pin(async { Ok(Vec::new()) }));
                let settle: SettleFor = Arc::new(|_, _, _| Box::pin(async { Ok(None) }));
                let sent = Arc::new(Mutex::new(Vec::new()));
                let got = Arc::clone(&sent);
                let send = move |bytes: Vec<u8>| {
                    got.lock().push(bytes);
                    async { Ok(()) }
                };
                hand_to_newer_by(&s, kind, &mv, &ids, &fence, &settle, send, |_| async {}).await.map_err(|e| anyhow::anyhow!(e))?;
                let bytes = sent.lock().first().cloned().ok_or_else(|| anyhow::anyhow!("{kid}: nothing went"))?;
                let pkg: Package = serde_json::from_slice(&bytes)?;
                match (kid, native, &pkg.carry) {
                    ("gemini" | "antigravity", true, Carry::Native { session, words: Some(w) }) => anyhow::ensure!(session == "own-1" && w.contains("half way there") && pkg.spec.resume.as_deref() == Some("own-1"), "{kid}"),
                    ("gemini" | "antigravity", false, Carry::Words { text }) => anyhow::ensure!(text.contains("half way there") && pkg.version == 2, "{kid}: words for an older build"),
                    ("claude", _, Carry::Nothing) => anyhow::ensure!(pkg.spec.resume.as_deref() == Some("own-1"), "{kid}: its own record, either way"),
                    (k, n, c) => anyhow::bail!("{k} native={n}: {c:?}"),
                }
                anyhow::ensure!(super::super::moving::takes(pkg.version), "{kid}: this build takes what it sent");
            }
            // Old→new: the words package an older runner makes is one this build takes, and gives.
            anyhow::ensure!(super::super::moving::takes(2));
            Ok(())
        })
    }

    /// The hand-over review's point 2: a session handed to its machine's newer runner process fences
    /// its inbox, then reads the ids that go with it, then copies what it holds. What it holds once
    /// its ids are read goes, with every id, so no id goes without its message.
    #[test]
    fn a_hand_over_fences_its_inbox_then_reads_its_ids_then_copies_what_it_holds() -> anyhow::Result<()> {
        let kind = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no claude kind"))?;
        let mv = Move { to: "newer".into(), cwd: String::new(), note: None, picks_up: false, kind: None, model: None, local: true, native: false, slates: None, isolation: None };
        crate::rt::block_on(async move {
            let (s, _rx) = idle("h1");
            let s = Arc::new(s);
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            let l = Arc::clone(&log);
            let fence: FenceFor = Arc::new(move |_, on| {
                l.lock().push(format!("fence {on}"));
                Box::pin(async { Ok(()) })
            });
            // As its ids are read, what it holds is as its lane left it: m1 in its queue.
            let (l, held) = (Arc::clone(&log), Arc::clone(&s));
            let ids: CarriedIds = Arc::new(move |_| {
                l.lock().push("ids".into());
                held.core.lock().state.queue.push(super::super::model::QueueItem { id: "m1".into(), text: "then test it".into(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None });
                Box::pin(async { Ok(vec![("m1".to_owned(), "d1".to_owned())]) })
            });
            let settle: SettleFor = Arc::new(|_, _, _| Box::pin(async { Ok(None) }));
            let sent = Arc::new(Mutex::new(Vec::new()));
            let got = Arc::clone(&sent);
            let send = move |bytes: Vec<u8>| {
                got.lock().push(bytes);
                async { Ok(()) }
            };
            hand_to_newer_by(&s, kind, &mv, &ids, &fence, &settle, send, |_| async {}).await.map_err(|e| anyhow::anyhow!(e))?;
            anyhow::ensure!(*log.lock() == ["fence true", "ids"], "{:?}", log.lock());
            let bytes = sent.lock().first().cloned().ok_or_else(|| anyhow::anyhow!("nothing went"))?;
            let pkg: serde_json::Value = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(pkg.pointer("/state/queue/0/id") == Some(&serde_json::json!("m1")) && pkg.get("inbox") == Some(&serde_json::json!(["m1"])), "{pkg}");
            Ok(())
        })
    }

    #[test]
    fn a_switch_carries_the_same_latitude_and_the_nearest_effort_named_by_the_new_harness() -> anyhow::Result<()> {
        use super::{Kind, carried_choices};
        let codex = Kind::get("codex").ok_or_else(|| anyhow::anyhow!("no codex"))?;
        let claude = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no claude"))?;
        let (mode, effort, modes, efforts) = carried_choices(codex, claude, "full-access", "ultra", true, "opus");
        // Claude offers asking nothing only where Claude Code allows it (not as root outside a
        // sandbox, as CI's containers run): else the most it may.
        let top = if modes.iter().any(|m| m.id == "bypassPermissions") { "bypassPermissions" } else { "auto" };
        assert_eq!((mode.as_deref(), effort.as_deref()), (Some(top), Some("max")));
        assert!(modes.iter().all(|m| m.id != "bypassPermissions" || m.label == "Bypass"), "{modes:?}");
        assert!(efforts.iter().any(|e| e.id == "max"), "{efforts:?}");
        // Without leave to ask nothing: the most it may. Codex's auto: Claude's accept-edits.
        assert_eq!(carried_choices(codex, claude, "full-access", "", false, "opus").0.as_deref(), Some("auto"));
        assert_eq!(carried_choices(codex, claude, "auto", "high", true, "sonnet").0.as_deref(), Some("acceptEdits"));
        // And back: Claude's max is the highest Codex's model takes.
        let (_, effort, _, efforts) = carried_choices(claude, codex, "acceptEdits", "max", true, "gpt-6.1-sol");
        let top = ["max", "xhigh", "high"].into_iter().find(|l| efforts.iter().any(|e| e.id == *l));
        assert_eq!(effort.as_deref(), top, "{efforts:?}");
        Ok(())
    }

    /// A harness that never gets past starting (Devin that can't sign in) is switched out of at
    /// once: no turn is under way to wait for. A turn under way, or an approval, still waits.
    #[test]
    fn a_switch_out_of_a_harness_stuck_starting_goes_at_once() {
        use super::{Status, switch_now};
        let mut core = Core::new();
        core.state.status = Status::Starting;
        assert!(switch_now(&core), "stuck starting");
        core.state.status = Status::Idle;
        assert!(switch_now(&core), "idle");
        core.state.turn_started = Some(1);
        assert!(!switch_now(&core), "a turn under way");
        core.state.turn_started = None;
        core.state.status = Status::Running;
        assert!(!switch_now(&core), "running");
    }

    /// A switch leaves the old harness's to-dos to the note it gives the new one ("The plan as it
    /// stands": the next test): the session goes on with none, so keep-going counts only the list
    /// the new harness keeps, never one it has no way to change (Claude Code without a to-do tool,
    /// after Devin).
    #[test]
    fn a_switch_leaves_the_to_dos_of_the_old_harness_in_its_note() {
        use super::super::model::{State, Todo};
        use super::{Info, for_harness};
        let todo = |text: &str, status: &str| Todo { text: text.into(), status: status.into() };
        let mut st = State { todos: vec![todo("find the cause", "completed"), todo("upgrade the studios", "in_progress"), todo("check them", "pending")], ..State::default() };
        let mut info = Info::default();
        info.apply(&st);
        assert_eq!((info.todos_done, info.todos_total), (1, 3));
        for_harness(&mut st, Some("S2".into()), "opus", Some("auto".into()), Some("max".into()));
        info.apply(&st);
        assert!(st.todos.is_empty(), "{:?}", st.todos);
        assert_eq!((info.todos_done, info.todos_total), (0, 0), "nothing left open for keep-going to count");
    }

    /// A list says what each of its harness's own subagents is doing (a line), never what it
    /// reported, and which subagent asks each request: Mission control's subagent tree draws from
    /// the list, not the agent's whole state.
    #[test]
    fn a_list_says_what_each_subagent_does_and_which_subagent_asks() {
        use super::super::model::{Approval, State, Task, ToolKind};
        use super::Info;
        let long = "x".repeat(500);
        let task = |id: &str, status: &str, last: Option<&str>, summary: Option<&str>| Task {
            id: id.into(),
            description: format!("sub {id}"),
            status: status.into(),
            class: Some("agent".into()),
            last_tool: last.map(str::to_owned),
            summary: summary.map(str::to_owned),
            ..Task::default()
        };
        let ask = Approval {
            id: "ap1".into(),
            tool_id: Some("toolu_1".into()),
            tool_name: "Bash".into(),
            tool: ToolKind::Shell,
            title: "cargo test".into(),
            detail: None,
            input: serde_json::Value::Null,
            command: Some("cargo test".into()),
            cwd: "/w".into(),
            diffs: Vec::new(),
            reason: None,
            always: Vec::new(),
            default_to_no: false,
            questions: Vec::new(),
            plan: None,
            agent: Some("a1".into()),
            at: 5,
        };
        let st = State { tasks: vec![task("a1", "running", Some("Read src/raft/vote.rs"), None), task("a2", "completed", Some(&long), Some(&long))], approvals: vec![ask], ..State::default() };
        let mut info = Info::default();
        info.apply(&st);
        let brief = |id: &str| info.subagents.iter().find(|b| b.id == id);
        assert_eq!(brief("a1").and_then(|b| b.last_tool.as_deref()), Some("Read src/raft/vote.rs"));
        let clipped = brief("a2").and_then(|b| b.last_tool.as_deref()).map_or(0, str::len);
        assert!(clipped > 0 && clipped < long.len(), "what it's doing is clipped to a line: {clipped}");
        let encoded = serde_json::to_value(brief("a2")).unwrap_or_default();
        assert!(encoded.get("summary").is_none(), "what it reported stays out of the list: {encoded}");
        assert_eq!(info.approvals.first().and_then(|a| a.agent.as_deref()), Some("a1"));
    }

    /// Into Devin, Antigravity or another ACP agent too: named by its own modes (kiln's Ask and
    /// Bypass for an agent that says its own only once started), at the same latitude.
    #[test]
    fn a_switch_into_any_harness_is_named_by_its_modes_at_the_same_latitude() -> anyhow::Result<()> {
        use super::{Kind, carried_choices};
        let kind = |id: &str| Kind::get(id).ok_or_else(|| anyhow::anyhow!("no {id}"));
        let (claude, devin, agy, gemini) = (kind("claude")?, kind("devin")?, kind("antigravity")?, kind("gemini")?);
        let (mode, _, modes, _) = carried_choices(claude, devin, "auto", "", true, "");
        assert_eq!(mode.as_deref(), Some("smart"));
        assert!(modes.iter().any(|m| m.id == "bypass" && m.dangerous), "{modes:?}");
        // Antigravity's efforts are its models' own, learned once it starts; its ACP server offers
        // `auto` at latitude 3 (matching Devin's `smart`) and `accept-edits` at latitude 2.
        let (mode, effort, modes, _) = carried_choices(devin, agy, "smart", "high", false, "");
        assert_eq!((mode.as_deref(), effort.as_deref()), (Some("auto"), None));
        assert_eq!(carried_choices(devin, agy, "accept-edits", "", false, "").0.as_deref(), Some("accept-edits"));
        assert!(modes.iter().all(|m| !m.dangerous), "no bypass without leave to: {modes:?}");
        let (mode, effort, modes, efforts) = carried_choices(claude, gemini, "bypassPermissions", "high", true, "");
        assert_eq!(modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [super::super::acp::KILN_ASK, super::super::acp::KILN_BYPASS]);
        assert_eq!((mode.as_deref(), effort), (Some(super::super::acp::KILN_BYPASS), None), "{efforts:?}");
        // Without leave to skip every check: kiln asks.
        assert_eq!(carried_choices(claude, gemini, "bypassPermissions", "", false, "").0.as_deref(), Some(super::super::acp::KILN_ASK));
        // A mode that only reads: nothing that low there, so its own default (kiln asks).
        assert_eq!(carried_choices(claude, gemini, "plan", "", true, "").0, None);
        // And out of one: Devin's plan stays plan in Claude Code.
        assert_eq!(carried_choices(devin, claude, "plan", "", true, "opus").0.as_deref(), Some("plan"));
        Ok(())
    }

    /// A session's page names its settings by its harness's lists before the harness says anything
    /// (started, or switched to it anew): its modes by their names, the effort levels of the model it
    /// runs where this machine has its list, else the harness's. What the harness said stays.
    #[test]
    fn a_harness_s_lists_name_a_session_s_settings_ahead_of_it() -> anyhow::Result<()> {
        use super::super::model::{Meta, ModeOption};
        use super::{Kind, named_ahead};
        let kind = |id: &str| Kind::get(id).ok_or_else(|| anyhow::anyhow!("no {id}"));
        let mut meta = Meta::default();
        named_ahead(&mut meta, kind("codex")?, Some("gpt-6.1-sol"));
        assert!(meta.modes.iter().any(|m| m.id == "untrusted" && m.label == "Ask"), "{:?}", meta.modes);
        assert!(!meta.efforts.is_empty() && !meta.models.is_empty(), "{meta:?}");
        // A model this machine hasn't listed: the harness's levels.
        let mut meta = Meta::default();
        named_ahead(&mut meta, kind("claude")?, Some("claude-unlisted-1"));
        assert!(meta.modes.iter().any(|m| m.id == "acceptEdits" && m.label == "Accept edits"), "{:?}", meta.modes);
        assert_eq!(meta.efforts.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(), ["Low", "Medium", "High", "Extra high", "Max"]);
        assert!(meta.speeds.is_empty(), "{:?}", meta.speeds);
        // An ACP agent's models are its own to list (none before it's signed in); its modes are known.
        let mut meta = Meta::default();
        named_ahead(&mut meta, kind("devin")?, None);
        assert!(meta.modes.iter().any(|m| m.id == "smart" && m.label == "Smart") && meta.models.is_empty(), "{meta:?}");
        let said = vec![ModeOption { id: "said".into(), label: "Said".into(), description: String::new(), dangerous: false }];
        let mut meta = Meta { modes: said.clone(), ..Meta::default() };
        named_ahead(&mut meta, kind("claude")?, None);
        assert_eq!(meta.modes, said);
        Ok(())
    }

    /// A conversation goes from any harness into any other: out of Devin's (kiln's timeline, with
    /// the plan as it stands) into Claude Code's transcript and Codex's thread, each command as
    /// their own call; out of Claude Code's own record into Devin's, and out of Devin's into
    /// Antigravity's, in words with the first message; the permission mode at the same latitude.
    #[test]
    fn a_conversation_goes_from_any_harness_into_any_other() -> anyhow::Result<()> {
        use super::super::handoff;
        use super::super::model::{Body, Event, Todo, ToolCall};
        let kind = |id: &str| Kind::get(id).ok_or_else(|| anyhow::anyhow!("no {id}"));
        let (claude, codex, devin, agy, gemini) = (kind("claude")?, kind("codex")?, kind("devin")?, kind("antigravity")?, kind("gemini")?);
        let ev = |id: &str, body: Body| Event { id: id.into(), seq: 0, at: 0, parent: None, by: None, body };
        let said = |text: &str| Body::User { text: text.into(), images: 0, client_id: None, origin: Some("human".into()), attachments: vec![], reply_to: None };
        let tool: ToolCall = serde_json::from_value(serde_json::json!({"tool_id": "t1", "name": "run_shell_command", "tool": "shell", "title": "date -u", "input": {"command": "date -u"}, "status": "done", "output": "Sun Oct 25 12:00:00 UTC 2026", "exit_code": 0, "started": 0}))?;
        let events = vec![
            ev("u1", said("what time is it?")),
            ev("a1", Body::Assistant { text: "Reading the clock.".into(), streaming: false }),
            ev("t1", Body::Tool(Box::new(tool))),
            ev("a2", Body::Assistant { text: "It's noon, UTC.".into(), streaming: false }),
        ];
        let todos = vec![Todo { text: "read the clock once".into(), status: "in_progress".into() }];
        let nothing: Vec<Event> = Vec::new();
        crate::rt::block_on(async move {
            // Out of Devin into Claude Code: a transcript it resumes, the command its own Bash call.
            let c = carried(devin, claude, &[], None, timeline_of(devin, &events, &todos, &[]), "/w", "", "smart", "high", true, "opus", None).await.map_err(anyhow::Error::msg)?;
            let Record::Claude { session, records } = &c.record else { anyhow::bail!("not a transcript") };
            let lines: Vec<String> = records.iter().map(serde_json::Value::to_string).collect();
            anyhow::ensure!(!session.is_empty() && lines.iter().any(|l| l.contains("what time is it?")) && lines.iter().any(|l| l.contains("\"Bash\"") && l.contains("date -u")), "{lines:?}");
            anyhow::ensure!(lines.iter().any(|l| l.contains("began in Devin") && l.contains("- [~] read the clock once")), "the note, with the plan: {lines:?}");
            assert_eq!((c.mode.as_deref(), c.effort.as_deref(), c.dropped, c.empty), (Some("auto"), Some("high"), 0, false));
            // Into Codex: its new thread's history (from kiln's timeline, its own session's id
            // notwithstanding).
            let c = carried(devin, codex, &[], Some("devin-session".into()), timeline_of(devin, &events, &todos, &[]), "/w", "", "ask", "", true, "gpt-6.1-sol", None).await.map_err(anyhow::Error::msg)?;
            let Record::Codex(items) = &c.record else { anyhow::bail!("not a thread's history") };
            let all = serde_json::to_string(items)?;
            anyhow::ensure!(all.contains("<kiln_handoff>") && all.contains("began in Devin and now continues here in Codex") && all.contains("what time is it?") && all.contains("exec_command") && all.contains("date -u") && all.contains("noon"), "{all}");
            assert_eq!(c.mode.as_deref(), Some("untrusted"));
            // Out of Gemini CLI (an ACP agent's own mode, placed by its words) into Claude Code.
            let c = carried(gemini, claude, &[], None, timeline_of(gemini, &events, &todos, &[]), "/w", "gemini-3-pro", "autoEdit", "", true, "opus", None).await.map_err(anyhow::Error::msg)?;
            let Record::Claude { records, .. } = &c.record else { anyhow::bail!("not a transcript") };
            let all = serde_json::to_string(records)?;
            anyhow::ensure!(all.contains("began in Gemini CLI (model gemini-3-pro)") && all.contains("It's noon, UTC."), "{all}");
            assert_eq!(c.mode.as_deref(), Some("acceptEdits"));
            // Out of Claude Code: from its own record (never kiln's timeline) into Devin, in words.
            let dir = tempfile::tempdir()?;
            let env = vec![("CLAUDE_CONFIG_DIR".to_owned(), dir.path().to_string_lossy().into_owned())];
            let recs = handoff::to_claude(&handoff::from_events(&events), None, "S1", "/w", "claude-opus-5-5");
            handoff::write_claude(&env, "/w", "S1", &recs)?;
            anyhow::ensure!(timeline_of(claude, &events, &todos, &[]).is_none() && timeline_of(codex, &events, &todos, &[]).is_none(), "Claude Code's and Codex's own records are read, not kiln's timeline");
            let c = carried(claude, devin, &env, Some("S1".into()), None, "/w", "claude-opus-5-5", "acceptEdits", "max", true, "", None).await.map_err(anyhow::Error::msg)?;
            let Record::Words(text) = &c.record else { anyhow::bail!("not in words") };
            anyhow::ensure!(text.starts_with("<kiln_handoff>\nThis conversation began in Claude Code (model claude-opus-5-5) and now continues here in Devin") && text.contains("each described in words"), "{text}");
            anyhow::ensure!(text.contains("The person said:\nwhat time is it?") && text.contains("You ran `date -u` (exit code 0); it returned:\nSun Oct 25") && text.ends_with("</kiln_handoff>"), "{text}");
            assert_eq!(c.mode.as_deref(), Some("accept-edits"));
            // Its record unreadable: it says so (and the session stays where it is).
            let e = carried(claude, devin, &env, Some("missing".into()), None, "/w", "", "", "", true, "", None).await.err().unwrap_or_default();
            anyhow::ensure!(e.contains("could not read Claude Code's record"), "{e}");
            // Out of Devin into Antigravity: in words too, a move's note after the switch's.
            let c = carried(devin, agy, &[], None, timeline_of(devin, &events, &todos, &[]), "/w", "", "plan", "", true, "", Some("It moved to mac.")).await.map_err(anyhow::Error::msg)?;
            let Record::Words(text) = &c.record else { anyhow::bail!("not in words") };
            anyhow::ensure!(text.contains("continues here in Antigravity CLI") && text.contains("It moved to mac.") && text.contains("- [~] read the clock once"), "{text}");
            assert_eq!(c.mode.as_deref(), Some("plan"));
            // Nothing said yet: nothing to carry.
            let c = carried(gemini, devin, &[], None, timeline_of(gemini, &nothing, &[], &[]), "/w", "", "", "", true, "", None).await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(c.empty && matches!(c.record, Record::Nothing));
            // A long one goes in words in less room than a harness's own record takes.
            let mut long = vec![ev("u0", said("the goal"))];
            long.extend((0..400).map(|i| ev(&format!("a{i}"), Body::Assistant { text: format!("{i} {}", "x".repeat(1000)), streaming: false })));
            let c = carried(gemini, devin, &[], None, timeline_of(gemini, &long, &[], &[]), "/w", "", "", "", true, "", None).await.map_err(anyhow::Error::msg)?;
            let Record::Words(text) = &c.record else { anyhow::bail!("not in words") };
            anyhow::ensure!(
                c.dropped > 0 && text.len() < handoff::WORDS_BUDGET + 16 * 1024 && text.contains("the goal") && text.contains(&format!("{} older messages were left out", c.dropped)) && text.contains(&format!("[{} earlier message(s)", c.dropped)),
                "{} bytes, {} left out",
                text.len(),
                c.dropped
            );
            let c = carried(gemini, claude, &[], None, timeline_of(gemini, &long, &[], &[]), "/w", "", "", "", true, "", None).await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(c.dropped == 0, "{} left out of Claude Code's", c.dropped);
            Ok(())
        })
    }

    /// CP-T3.2: ACP shows startup input before handing it over. A switch or move carries the
    /// genuine conversation as history and the unsent input only in its durable queue.
    #[test]
    fn cp_t3_2_shown_queued_input_is_not_carried_as_conversation_and_sent_again() -> anyhow::Result<()> {
        use super::super::handoff::Entry;
        use super::super::model::{Body, Delivery};
        crate::rt::block_on(async {
            let source = Kind::get("devin").ok_or_else(|| anyhow::anyhow!("no source harness"))?;
            let mut core = Core::new();
            core.state.cwd = "/work".into();
            core.upsert("past", None, Body::User { text: "past-request".into(), images: 0, client_id: Some("past".into()), origin: None, attachments: Vec::new(), reply_to: None });
            core.upsert("answer", None, Body::Assistant { text: "past-answer".into(), streaming: false });
            // A harness's own queued label doesn't make already handed input kiln's queued input.
            core.state.delivery.insert("past".into(), Delivery::Queued);
            let mut before = source.adapter(&Spec { kind: source.id.into(), ..Spec::default() });
            before.start(&mut core);
            before.command(&mut core, Command::Send { id: "pending".into(), text: "pending-only".into(), mode: super::super::model::SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: None });
            assert!(core.get("pending").is_some());
            assert_eq!(core.state.delivery.get("pending"), Some(&Delivery::Queued));
            let timeline = timeline_of(source, core.events(), &core.state.todos, &core.state.queue).ok_or_else(|| anyhow::anyhow!("no carried timeline"))?;
            assert_eq!(timeline.entries, [Entry::User { text: "past-request".into(), images: Vec::new() }, Entry::Assistant("past-answer".into())]);
            for destination in ["claude", "codex", "antigravity"] {
                let to = Kind::get(destination).ok_or_else(|| anyhow::anyhow!("no {destination}"))?;
                let carried = carried(source, to, &[], None, Some(timeline.clone()), "/work", "", "", "", true, "", None).await.map_err(anyhow::Error::msg)?;
                let history = match carried.record {
                    Record::Claude { records, .. } => serde_json::to_string(&records)?,
                    Record::Codex(items) => serde_json::to_string(&items)?,
                    Record::Words(text) => text,
                    Record::Nothing => anyhow::bail!("{destination} lost the sent conversation"),
                };
                anyhow::ensure!(history.contains("past-request") && history.contains("past-answer") && !history.contains("pending-only"), "{destination} carried queued input as history: {history}");
            }
            let history: Vec<_> = handed_events(core.events(), &core.state.queue).into_iter().cloned().collect();
            for carry in [super::super::moving::words(&history, "handover"), super::super::moving::record(&source.protocol, &[], None, &history, "move").map_err(anyhow::Error::msg)?] {
                let super::super::moving::Carry::Words { text } = carry else { anyhow::bail!("moving lost the sent conversation") };
                anyhow::ensure!(text.contains("past-request") && text.contains("past-answer") && !text.contains("pending-only"), "moving carried queued input as history: {text}");
            }
            assert_eq!(core.state.queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), ["pending"]);
            assert!(core.get("pending").is_some(), "carrying changed the displayed timeline");
            before.exited(&mut core, None, None);
            core.take_writes();
            core.state.exit = None;
            core.set_status(Status::Starting);
            let destination = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no destination harness"))?;
            let mut after = destination.adapter(&Spec { kind: destination.id.into(), ..Spec::default() });
            after.start(&mut core);
            let writes = core.take_writes().iter().map(|line| serde_json::from_str::<serde_json::Value>(line)).collect::<Result<Vec<_>, _>>()?;
            let initialize = writes.iter().find(|v| v.pointer("/request/subtype").and_then(serde_json::Value::as_str) == Some("initialize")).ok_or_else(|| anyhow::anyhow!("no Claude initialization"))?;
            after.line(&mut core, &serde_json::json!({"type": "control_response", "response": {"subtype": "success", "request_id": initialize.get("request_id"), "response": {}}}).to_string());
            let writes = core.take_writes().iter().map(|line| serde_json::from_str::<serde_json::Value>(line)).collect::<Result<Vec<_>, _>>()?;
            let prompts: Vec<_> = writes.iter().filter(|v| v.get("type").and_then(serde_json::Value::as_str) == Some("user")).collect();
            assert_eq!(prompts.len(), 1);
            assert_eq!(prompts.first().and_then(|v| v.get("uuid")), Some(&serde_json::json!("pending")));
            assert_eq!(prompts.first().and_then(|v| v.pointer("/message/content")), Some(&serde_json::json!("pending-only")));
            assert!(core.state.queue.is_empty());
            after.drain(&mut core);
            after.tick(&mut core);
            assert!(!core.take_writes().iter().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok()).any(|v| v.get("type").and_then(serde_json::Value::as_str) == Some("user")), "queued input was sent twice");
            Ok(())
        })
    }

    #[test]
    fn a_turn_stays_open_until_it_ends_not_when_its_harness_does() {
        use super::turn_open;
        assert!(turn_open(Status::Running, false));
        assert!(turn_open(Status::Waiting, false));
        // Its harness ends under it (a restart, a crash) and starts again: still open.
        assert!(turn_open(Status::Exited, true));
        assert!(turn_open(Status::Starting, true));
        assert!(turn_open(Status::Disconnected, true));
        // It ended: closed, and the harness ending after that doesn't open it.
        assert!(!turn_open(Status::Idle, true));
        assert!(!turn_open(Status::Exited, false));
    }

    #[test]
    fn resolve_cwd_expands_home() {
        let home = crate::os::home_dir();
        assert_eq!(super::resolve_cwd(None), home.to_string_lossy());
        assert_eq!(super::resolve_cwd(Some("~")), home.to_string_lossy());
        assert_eq!(super::resolve_cwd(Some("  ")), home.to_string_lossy());
        assert_eq!(super::resolve_cwd(Some("~/Projects/x")), home.join("Projects/x").to_string_lossy());
        assert_eq!(super::resolve_cwd(Some("/srv/repo")), "/srv/repo");
    }
    use super::*;

    /// A session that went on in Claude Code with a Codex subagent kiln never read: its work comes
    /// from Codex's own record of its thread, off the event loop, into the running session.
    #[cfg(unix)]
    #[test]
    fn a_codex_child_never_read_is_read_from_its_rollout_in_the_harness_after_a_switch() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let quiet = dir.path().join("quiet-claude");
            std::fs::write(&quiet, "#!/bin/sh\nexec sleep 30\n")?;
            std::fs::set_permissions(&quiet, std::fs::Permissions::from_mode(0o755))?;
            let thread = "01a15b9d-5652-7722-8f9b-c750ebfe6940";
            let day = dir.path().join("codex/sessions/2026/10/20");
            std::fs::create_dir_all(&day)?;
            let ev = |payload: serde_json::Value| serde_json::json!({"type": "event_msg", "payload": payload}).to_string();
            let rollout = [
                serde_json::json!({"type": "session_meta", "payload": {"id": thread}}).to_string(),
                ev(serde_json::json!({"type": "task_started", "turn_id": "own", "turn_attribution": {"initiating_agent_path": "/root"}, "started_at": 100})),
                ev(serde_json::json!({"type": "item_completed", "turn_id": "own", "item": {"type": "AgentMessage", "id": "msg_answer", "content": [{"type": "Text", "text": "Fits."}]}})),
                ev(serde_json::json!({"type": "task_complete", "turn_id": "own", "completed_at": 103, "duration_ms": 3000})),
            ];
            std::fs::write(day.join(format!("rollout-2026-10-20T16-20-00-{thread}.jsonl")), rollout.join("\n"))?;
            let (tx, _rx) = async_channel::unbounded();
            let host = super::super::host::Host::new(tx, None, super::super::host::Limits::default());
            let home = dir.path().join("codex").to_string_lossy().into_owned();
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(quiet.to_string_lossy().into_owned()),
                env: vec![("CODEX_HOME".into(), home)],
                ..Spec::default()
            };
            let s = host.open(Some("switched".into()), spec)?;
            let started = crate::rt::timeout(Duration::from_secs(10), async {
                while s.core.lock().meta.features.is_empty() {
                    crate::rt::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            anyhow::ensure!(started.is_ok(), "the harness never started");
            s.core.lock().state.tasks.push(Task { id: thread.into(), tool_id: Some("call_spawn".into()), class: Some("agent".into()), status: "completed".into(), ..Task::default() });
            read_unread_children(&s);
            let read = crate::rt::timeout(Duration::from_secs(10), async {
                while s.core.lock().get(&format!("child:{thread}:msg_answer")).is_none() {
                    crate::rt::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            anyhow::ensure!(read.is_ok(), "its work never came");
            let core = s.core.lock();
            assert_eq!(core.get(&format!("child:{thread}:msg_answer")).and_then(|e| e.parent.clone()).as_deref(), Some("call_spawn"));
            assert_eq!(core.state.tasks.iter().find(|t| t.id == thread).and_then(|t| t.summary.clone()).as_deref(), Some("Fits."));
            drop(core);
            host.close("switched");
            Ok(())
        })
    }

    /// CP-T3.2: Codex crashes before opening its thread; its unsent message stays in kiln's
    /// durable queue. A message sent while it is down starts it again, behind the first.
    #[cfg(unix)]
    #[test]
    fn what_a_crashed_harness_held_goes_first_when_its_agent_starts_again() -> anyhow::Result<()> {
        use super::super::model::SendMode;
        use std::os::unix::fs::PermissionsExt;
        // Each wait's bound only ends a hang: a loaded machine starts, crashes and starts again a shell's stand-in
        // in what time it takes (10 s ran out under load: "its start never came", "the crash never came").
        async fn until(s: &Session, what: &str, done: impl Fn(&Core) -> bool) -> anyhow::Result<()> {
            let came = crate::rt::timeout(Duration::from_secs(300), async {
                while !done(&s.core.lock()) {
                    crate::rt::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            let core = s.core.lock();
            anyhow::ensure!(came.is_ok(), "{what} never came: {:?}, its queue {:?}", core.state.status, core.state.queue.iter().map(|q| &q.id).collect::<Vec<_>>());
            Ok(())
        }
        let queue = |c: &Core| c.state.queue.iter().map(|q| q.id.clone()).collect::<Vec<_>>();
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            // A Codex that never opens a thread, and ends (code 3) a moment after it's told to.
            let crash = dir.path().join("crash");
            let codex = dir.path().join("stuck-codex");
            std::fs::write(&codex, format!("#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nsleep 0.3\nexit 3\n", crash.display()))?;
            std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755))?;
            let (tx, _rx) = async_channel::unbounded();
            let host = super::super::host::Host::new(tx, None, super::super::host::Limits::default());
            let spec = Spec { kind: "codex".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(codex.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("held".into()), spec)?;
            let send = |id: &str| Command::Send { id: id.into(), text: format!("{id}'s words"), mode: SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: None };
            until(&s, "its start", |c| !c.meta.features.is_empty()).await?;
            anyhow::ensure!(s.command(send("m1")));
            until(&s, "m1 held", |c| queue(c) == ["m1"]).await?;
            std::fs::write(&crash, "")?;
            until(&s, "the crash", |c| c.state.status == Status::Exited).await?;
            assert_eq!(queue(&s.core.lock()), ["m1"]);
            // Sent while it's down, which starts it again (it ends at once, as it's told to).
            anyhow::ensure!(s.command(send("m2")));
            until(&s, "m2 behind m1", |c| queue(c) == ["m1", "m2"]).await?;
            until(&s, "its second start", |c| c.state.exit.is_none()).await?;
            until(&s, "its second end", |c| c.state.status == Status::Exited).await?;
            let core = s.core.lock();
            assert_eq!(queue(&core), ["m1", "m2"]);
            assert_eq!((core.state.delivery.get("m1"), core.state.delivery.get("m2")), (None, None));
            assert!(core.get("m1").is_none() && core.get("m2").is_none(), "neither process received the queued messages");
            drop(core);
            host.close("held");
            Ok(())
        })
    }

    #[test]
    fn an_ended_agent_shows_nothing_still_running() {
        let row = |id: &str, status: &str| Task { id: id.into(), tool_id: Some(format!("call-{id}")), class: Some("shell".into()), status: status.into(), ..Task::default() };
        let mut core = Core::new();
        core.state.tasks = vec![row("terminal-dev", "running"), row("left-4242", "running"), Task { ended: Some(7), ..row("terminal-done", "completed") }];
        core.upsert("call-terminal-dev", None, super::super::model::Body::Assistant { text: "Serving".into(), streaming: true });
        end_tasks(&mut core);
        assert_eq!(core.state.tasks.iter().map(|t| (t.status.as_str(), t.ended.is_some())).collect::<Vec<_>>(), [("stopped", true), ("stopped", true), ("completed", true)]);
        assert_eq!(core.state.tasks.last().and_then(|t| t.ended), Some(7));
        assert!(core.get("call-terminal-dev").is_some_and(|e| matches!(&e.body, super::super::model::Body::Assistant { streaming: false, .. })));
        assert!(core.take_out().iter().any(|u| matches!(u, Update::State { state } if state.tasks.iter().all(|t| !t.live()))));
    }

    /// CP-T3.2: an agent ended with a message still waiting to go (held for a harness that had
    /// ended, shown queued where it was said) says it was dropped, never queued for good; what it
    /// finished stays done.
    #[test]
    fn an_ended_agent_says_what_never_went_was_dropped() {
        use super::super::model::{Delivery, QueueItem};
        let mut core = Core::new();
        core.state.queue.push(QueueItem { id: "m2".into(), text: "and a search".into(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None });
        core.state.delivery = [("m1".to_owned(), Delivery::Completed), ("m2".to_owned(), Delivery::Queued)].into_iter().collect();
        end_tasks(&mut core);
        assert_eq!((core.state.delivery.get("m1"), core.state.delivery.get("m2")), (Some(&Delivery::Completed), Some(&Delivery::Cancelled)));
    }

    #[test]
    fn info_lists_native_subagents_and_keeps_their_finished_work() -> anyhow::Result<()> {
        let native = |id: &str, kind: &str, status: &str| Task {
            id: id.into(),
            tool_id: Some(format!("spawn-{id}")),
            description: format!("Review {id}"),
            kind: kind.into(),
            class: Some("agent".into()),
            status: status.into(),
            started: 10,
            ..Task::default()
        };
        let mut state = State {
            tasks: vec![
                native("claude-child", "general-purpose", "running"),
                Task {
                    parent_task: Some("claude-child".into()),
                    ended: Some(30),
                    prompt: Some("The full task prompt".into()),
                    summary: Some("A long result".into()),
                    output: Some("/tmp/private-output".into()),
                    ..native("codex-thread", "reviewer", "completed")
                },
                native("failed-child", "", "failed"),
                native("stopped-child", "", "stopped"),
                Task {
                    class: None,
                    ..native("legacy-child", "Explore", "paused")
                },
            ],
            ..State::default()
        };
        for class in ["shell", "monitor", "workflow", "mcp"] {
            state.tasks.push(Task {
                class: Some(class.into()),
                ..native(class, "", "running")
            });
        }
        for kind in [
            "local_bash",
            "monitor",
            "monitor_background",
            "local_workflow",
            "mcp_task",
        ] {
            state.tasks.push(Task {
                class: None,
                ..native(kind, kind, "running")
            });
        }
        let mut info = Info::default();
        info.apply(&state);
        assert_eq!(
            info.subagents
                .iter()
                .map(|s| (s.id.as_str(), s.status.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("claude-child", "running"),
                ("codex-thread", "completed"),
                ("failed-child", "failed"),
                ("stopped-child", "stopped"),
                ("legacy-child", "paused")
            ],
        );
        let encoded = serde_json::to_value(&info.subagents)?;
        assert_eq!(
            encoded.get(1),
            Some(&serde_json::json!({
                "id": "codex-thread", "tool_id": "spawn-codex-thread", "description": "Review codex-thread",
                "status": "completed", "parent_task": "claude-child", "started": 10, "ended": 30,
            })),
            "list entries identify native work without copying prompts, results or output",
        );
        assert!(
            info.parent.is_none(),
            "native tasks are not kiln session lineage"
        );
        Ok(())
    }

    #[test]
    fn info_subagents_update_from_old_runner_state_and_notify_lists() -> anyhow::Result<()> {
        // A list entry from before subagent briefs still loads; the runner's state fills them.
        let old = serde_json::to_value(Info::default())?;
        assert!(
            old.get("subagents").is_none(),
            "empty briefs stay absent on the wire"
        );
        let mut info: Info = serde_json::from_value(old)?;
        assert!(info.subagents.is_empty());
        let mut state = State {
            tasks: vec![Task {
                id: "child".into(),
                description: "é".repeat(400),
                kind: "Explore".into(),
                status: "pending".into(),
                ..Task::default()
            }],
            ..State::default()
        };
        info.apply(&state);
        assert_eq!(info.subagents.len(), 1);
        assert!(
            info.subagents.iter().all(|s| s.description.len() < 256),
            "list labels stay bounded and valid UTF-8"
        );
        let pending = info.clone();
        for task in &mut state.tasks {
            task.status = "completed".into();
            task.ended = Some(50);
        }
        info.apply(&state);
        assert!(
            info.differs(&pending),
            "finishing a native subagent refreshes Mission Control"
        );
        let finished = info.clone();
        for task in &mut state.tasks {
            task.description = "Renamed native task".into();
        }
        info.apply(&state);
        assert!(
            info.differs(&finished),
            "renaming a native subagent refreshes Mission Control"
        );
        state.tasks.clear();
        info.apply(&state);
        assert!(
            info.subagents.is_empty(),
            "clearing task history clears the disclosure too"
        );
        Ok(())
    }

    #[test]
    fn info_follows_state() {
        let mut i = Info {
            start_request: None,
            recovery: None,
            id: "a".into(),
            deferred: Default::default(), queue_partial: false, queue_revision: None, queue_next: None,
            kind: "claude".into(),
            kind_name: "Claude Code".into(),
            target: "local".into(),
            name: "x".into(),
            shell: None,
            cwd: "/w".into(),
            tree: None,
            created_at: 1,
            status: Status::Starting,
            title: String::new(),
            model: String::new(),
            mode: String::new(),
            harness_session: None,
            approvals: vec![],
            queued: 0,
            admission: None,
            queue: Vec::new(),
            said: Vec::new(),
            tasks_running: 0,
            subagents: Vec::new(),
            cost_usd: 0.0,
            activity: None,
            last_activity: 1,
            exit: None,
            goal: String::new(),
            objective: None,
            summary: String::new(),
            doing: None,
            epoch: 0,
            todos_done: 0,
            todos_total: 0,
            files_changed: 0,
            lines_added: 0,
            lines_removed: 0,
            context_pct: None,
            turn_started: None,
            limits: vec![],
            account: None,
            plan: None,
            left_behind: 0,
            reach: None,
            pause: None,
            frozen: None,
            variant_of: None,
            perms: None,
            room_wait: None,
            last_turn: None,
            keep_off: false,
            held: None,
            refused: None,
            move_on_limit: false,
            wait_at_limit: false,
            move_plan: Default::default(),
            pause_at: None,
            max_subagents: None,
            parent: None,
            plan_run: None, experiment: None,
            helper: None,
            subagent: false,
            no_bypass: false,
            launched: None,
            workspace: None,
            isolation: None,
            container: None,
            agentenv: None,
            runs: None,
            starts: Vec::new(),
        };
        let before = i.clone();
        let mut st = State { status: Status::Running, mode: "plan".into(), ..State::default() };
        st.tasks.push(super::super::model::Task { id: "t".into(), status: "running".into(), ..Default::default() });
        i.apply(&st);
        assert_eq!((i.status, i.mode.as_str(), i.tasks_running, i.cwd.as_str()), (Status::Running, "plan", 1, "/w"));
        assert!(i.differs(&before));
        let mut later = i.clone();
        later.last_activity = 99;
        assert!(!later.differs(&i));

        // A name given to it reaches lists through its state; none given leaves the one it had.
        let named = i.clone();
        i.apply(&State { name: "Docs fixer".into(), ..State::default() });
        assert_eq!(i.name, "Docs fixer");
        assert!(i.differs(&named));
        i.apply(&State::default());
        assert_eq!(i.name, "Docs fixer");

        // Where its commands run reaches lists through its state too, and reads as said.
        i.apply(&State { reach: Some("off".into()), ..State::default() });
        assert_eq!(i.reach.as_deref(), Some("off"));
        i.apply(&State::default());
        assert_eq!(i.reach, None, "absent: anywhere it needs");
        assert_eq!(reach_words(None), "Its commands can run on any runner it needs");
        assert_eq!(reach_words(Some("off")), "Its commands run only on its own machine");
        assert_eq!(reach_words(Some("linux/amd64")), "Its commands can run on other runners, linux/amd64 first");
    }

    /// What a machine's agent limit counts (docs/agents.md, "How many agents a machine runs"): a
    /// session at work, as Mission control shows it working or needing you in the middle of a turn;
    /// not one finished, ready, paused, ended or away. Each as its state says it, through
    /// `Info::apply` as a runner and the server's mirror both see it.
    #[test]
    fn only_a_session_at_work_counts_toward_its_machines_limit() {
        use super::super::model::{Pause, Task};
        let at_work = |state: State| {
            let mut i = Info::default();
            i.apply(&state);
            i.at_work()
        };
        let of = |status: Status| State { status, ..State::default() };
        let paused = || Some(Pause { reason: "limit".into(), ..Pause::default() });
        let subagent = |status: &str| Task { id: "t1".into(), kind: "local_agent".into(), class: Some("agent".into()), status: status.into(), description: "looks".into(), ..Task::default() };
        assert!(at_work(of(Status::Starting)), "starting");
        assert!(at_work(of(Status::Running)), "on a turn");
        assert!(at_work(of(Status::Waiting)), "waiting on a person in the middle of a turn");
        assert!(at_work(State { pause: paused(), ..of(Status::Running) }), "a turn a usage limit stops at its next step goes on till then");
        assert!(!at_work(of(Status::Idle)), "finished, or ready");
        assert!(!at_work(of(Status::Exited)), "ended, or stopped");
        assert!(!at_work(of(Status::Disconnected)), "its machine away");
        assert!(!at_work(State { pause: paused(), ..of(Status::Idle) }), "paused at a usage limit");
        assert!(!at_work(State { pause: paused(), ..of(Status::Starting) }), "paused, starting again");
        let mut held = Info::default();
        held.apply(&of(Status::Idle));
        held.held = Some(Held { why: "Paused by the agent: a plan to look at".into(), plan: None, since: 1 });
        assert!(!held.at_work(), "its goals paused for a person");
        // Its turn over, subagents it sent off still at work keep it at work; finished ones don't,
        // nor what it left running that isn't a subagent.
        for s in ["running", "pending", "paused"] {
            assert!(at_work(State { tasks: vec![subagent(s)], ..of(Status::Idle) }), "a subagent {s}");
        }
        for s in ["completed", "failed", "stopped", "killed"] {
            assert!(!at_work(State { tasks: vec![subagent(s)], ..of(Status::Idle) }), "a subagent {s}");
        }
        let shell = Task { class: Some("shell".into()), kind: "local_bash".into(), ..subagent("running") };
        assert!(!at_work(State { tasks: vec![shell], ..of(Status::Idle) }), "a shell left running");
        assert!(!at_work(State { tasks: vec![subagent("running")], pause: paused(), ..of(Status::Idle) }), "paused, its subagents too");
    }

    #[test]
    fn only_loopback_is_fetched() {
        assert_eq!(loopback_target("http://localhost:41234/callback?code=a&state=b"), Some(("localhost".into(), 41234, "/callback?code=a&state=b".into())));
        assert_eq!(loopback_target("http://127.0.0.1:9/?x=1#frag"), Some(("127.0.0.1".into(), 9, "/?x=1".into())));
        assert_eq!(loopback_target("http://[::1]:7/cb"), Some(("::1".into(), 7, "/cb".into())));
        assert_eq!(loopback_target("http://LOCALHOST?code=1"), Some(("localhost".into(), 80, "/?code=1".into())));
        for bad in ["https://localhost/cb", "http://example.com/cb", "http://localhost.example.com/cb", "http://user@localhost/cb", "http://localhost:1/a b", "http://localhost:99999/", "file:///etc/passwd", "http://10.0.0.1/"] {
            assert_eq!(loopback_target(bad), None, "{bad}");
        }
        assert_eq!(fetch_loopback("http://example.com/").0, None);
    }

    #[test]
    fn a_callback_on_loopback_is_fetched() -> anyhow::Result<()> {
        use std::io::{BufRead as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server = std::thread::spawn(move || -> Option<String> {
            let (conn, _) = listener.accept().ok()?;
            let mut reader = std::io::BufReader::new(conn.try_clone().ok()?);
            let mut first = String::new();
            reader.read_line(&mut first).ok()?;
            let mut conn = conn;
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nsigned in").ok()?;
            Some(first)
        });
        let (code, body) = fetch_loopback(&format!("http://127.0.0.1:{port}/callback?code=abc&state=s"));
        assert_eq!((code, body.as_str()), (Some(200), "signed in"));
        let first = server.join().map_err(|_| anyhow::anyhow!("server thread"))?.unwrap_or_default();
        assert_eq!(first.trim_end(), "GET /callback?code=abc&state=s HTTP/1.1");
        Ok(())
    }

    #[test]
    fn reads_are_markdown_files_only() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("kiln-read-{}", crate::util::new_id()));
        std::fs::create_dir_all(dir.join("skill"))?;
        let md = dir.join("skill").join("SKILL.md");
        std::fs::write(&md, "# hi")?;
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "no")?;
        let p = |x: &std::path::Path| x.to_string_lossy().into_owned();
        let missing = dir.join("missing").join("SKILL.md");
        assert_eq!(read_first(&[p(&missing), p(&md)]).get("content").and_then(serde_json::Value::as_str), Some("# hi"));
        assert!(read_first(&[p(&secret)]).get("error").is_some());
        assert!(read_first(&["relative/SKILL.md".to_owned()]).get("error").is_some());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_star_matches_the_newest_directory_first() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("kiln-expand-{}", crate::util::new_id()));
        for (bucket, text) in [("old", "old"), ("new", "new")] {
            std::fs::create_dir_all(dir.join("synced").join(bucket).join("docs"))?;
            std::fs::write(dir.join("synced").join(bucket).join("docs").join("SKILL.md"), text)?;
            std::thread::sleep(Duration::from_millis(20));
        }
        let pattern = dir.join("synced").join("*").join("docs").join("SKILL.md").to_string_lossy().into_owned();
        assert_eq!(read_first(&[pattern]).get("content").and_then(serde_json::Value::as_str), Some("new"));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_takeover_waits_for_the_process_to_end() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let mut short = std::process::Command::new("sleep").arg("0.3").spawn()?;
            let pid = short.id();
            // Reaped as soon as it exits (as the taken-over session's parent would): gone however long a loaded
            // machine takes to end it (the bound only ends a hang).
            let reaper = std::thread::spawn(move || short.wait());
            assert!(gone(pid, Duration::from_secs(300)).await);
            let _ = reaper.join();
            // One that runs on isn't gone: said once its wait is over, never before (a pace under 3 s failed under
            // load), and the wait ends (the bound around it only ends a hang).
            let mut long = std::process::Command::new("sleep").arg("30").spawn()?;
            let t = Instant::now();
            let ended = crate::rt::timeout(Duration::from_secs(300), gone(long.id(), Duration::from_millis(400))).await;
            assert_eq!(ended, Ok(false), "a process still running is never gone, and the wait ends");
            assert!(t.elapsed() >= Duration::from_millis(400), "said before its wait was over: {:?}", t.elapsed());
            let _ = long.kill();
            let _ = long.wait();
            anyhow::Ok(())
        })
    }

    #[test]
    fn native_subagent_output_keeps_results_after_history_eviction_and_bounds_snapshots() {
        use super::super::model::Body;
        let mut core = Core::new();
        let mut task = Task { id: "child".into(), tool_id: Some("spawn".into()), class: Some("agent".into()), status: "completed".into(), ..Task::default() };
        // An empty completed child is unavailable, not a successful empty file read.
        assert!(codex_task_output(&core, &task).get("error").is_some());
        task.summary = Some("The completed result remains available.".into());
        let result = codex_task_output(&core, &task);
        assert_eq!(result.get("data").and_then(serde_json::Value::as_str), task.summary.as_deref());
        assert_eq!(result.get("live").and_then(serde_json::Value::as_bool), Some(false));
        // Newest output is bounded; the final answer is present once even when Task.summary
        // contains its clipped representation.
        let long = format!("{}Final result.", "x".repeat(TASK_TAIL as usize + 20));
        task.summary = Some(super::super::model::clip_middle(&long, super::super::model::OUTPUT_MAX).0);
        core.upsert("child:child:answer", Some("spawn".into()), Body::Assistant { text: long.clone(), streaming: false });
        let result = codex_task_output(&core, &task);
        let text = result.get("data").and_then(serde_json::Value::as_str).unwrap_or_default();
        assert_eq!(text.len(), TASK_TAIL as usize);
        assert!(text.ends_with("Final result."));
        assert_eq!(text.matches("Final result.").count(), 1);
        assert_eq!(result.get("offset").and_then(serde_json::Value::as_u64), Some(long.len() as u64));
        assert_eq!(result.get("truncated").and_then(serde_json::Value::as_bool), Some(true));
    }

    #[test]
    fn task_output_files_and_their_tails() -> anyhow::Result<()> {
        let env = vec![("CLAUDE_CODE_TMPDIR".to_owned(), "/tmp/cc".to_owned())];
        // A path of this machine's, its separators this platform's.
        let file = std::path::Path::new("/tmp/cc").join("-home-u-my-app").join("s1").join("tasks").join("b7.output");
        assert_eq!(claude_task_file(&env, "/home/u/my app", Some("s1"), "b7").as_deref(), file.to_str());
        assert!(claude_task_file(&env, "/w", Some("s1"), "../x").is_none());
        assert!(claude_task_file(&env, "/w", None, "b7").is_none());
        let dir = std::env::temp_dir().join(format!("kiln-tail-{}", crate::util::new_id())).join("tasks");
        std::fs::create_dir_all(&dir)?;
        let f = dir.join("b7.output");
        std::fs::write(&f, "one\ntwo\n")?;
        assert_eq!(read_tail(&f, None), Some(("one\ntwo\n".to_owned(), 8, false)));
        assert_eq!(read_tail(&f, Some(4)), Some(("two\n".to_owned(), 8, false)));
        // Shorter than asked for (written again from the start): from the start.
        assert_eq!(read_tail(&f, Some(100)), Some(("one\ntwo\n".to_owned(), 8, false)));
        std::fs::remove_dir_all(dir.parent().unwrap_or(&dir))?;
        Ok(())
    }
}

#[cfg(test)]
mod move_note_tests {
    use super::*;

    fn notices(core: &Core) -> Vec<(String, String)> {
        core.events()
            .filter_map(|e| match &e.body {
                Body::Notice { text, .. } if is_move_note(&e.id) => Some((e.id.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    /// w-fed-move's finding 3 (kiln goal 91's live move, 2026-11-20): each move asked keeps its own notice, its progress
    /// and how it ended said there, so identical refusals stay one each, counted, and a reader of the timeline counts
    /// them; the latest is the move under way. Do: ask a move, refuse it, ask again, refuse it the same way, ask a third
    /// time and move on. Expect: three notices; the two refusals each kept, word for word but their counts 1 and 2; the
    /// third the move's progress.
    #[test]
    fn fed_move_each_refused_move_keeps_its_own_notice_with_its_count() {
        let mut core = Core::new();
        let why = "Slates refused the move: unplaced [kind: unplaced]";
        for _ in 0..2 {
            move_noted(&mut core, MoveNote::Asked, Level::Info, "Moving to b…".to_owned());
            move_noted(&mut core, MoveNote::Latest, Level::Info, "Moving to b: its workspace volume moves there first".to_owned());
            refuse_move(&mut core, MoveNote::Latest, "b", false, why);
        }
        move_noted(&mut core, MoveNote::Asked, Level::Info, "Moving to b…".to_owned());
        let said: Vec<String> = notices(&core).into_iter().map(|(_, text)| text).collect();
        assert_eq!(
            said,
            [format!("Couldn't move to b: {why} — it goes on here (refused move 1)"), format!("Couldn't move to b: {why} — it goes on here (refused move 2)"), "Moving to b…".to_owned()],
            "one notice for each move asked, each refusal kept with its count"
        );
        assert_eq!(refused_moves(&core), 2);
    }

    fn test_session_fixture(id: &str, kind: &'static Kind, spec: Spec) -> (Arc<Session>, Files) {
        let (ctl, _ctl_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let core = Core::new();
        let info = Info { id: id.to_owned(), kind: kind.id.to_owned(), kind_name: kind.name.to_owned(), ..Info::default() };
        let session = Arc::new(Session {
            node_controls: Default::default(),
            host: None,
            fencing: Default::default(),
            fence_error: Default::default(),
            id: id.to_owned(),
            spec: Mutex::new(spec),
            created_at: 0,
            core: Mutex::new(core),
            info: Mutex::new(info),
            ctl,
            pid: Mutex::new(None),
            turn_open: std::sync::atomic::AtomicBool::new(false),
            ran: Mutex::new((None, Vec::new())),
            left: Mutex::new(Vec::new()),
            moving: Mutex::new(false),
            prompted: std::sync::atomic::AtomicBool::new(false),
            carried: Mutex::new(None),
            ended: std::sync::atomic::AtomicBool::new(false),
            ended_changed: crate::rt::Changed::new(),
            owned_reach: Mutex::new(std::collections::HashMap::new()),
            agentenv: Mutex::new(None),
        });
        let files = Files {
            host: None,
            dir: std::env::temp_dir(),
            take: Arc::new(|_| None),
            spawn: Arc::new(|_| Err("test".into())),
            release: Arc::new(|_| {}),
            carried: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })),
            fence: Arc::new(|_, _| Box::pin(async { Ok(()) })),
            settle: Arc::new(|_, _, _| Box::pin(async { Ok(None) })),
            room: Arc::new(|| true),
            work: Arc::new(|_, _| {}),
        };
        (session, files)
    }

    #[test]
    fn start_latency_stage_starting_ctl_queues_edits_reorders_and_removes_without_duplicates() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (tx, rx) = async_channel::unbounded();
            let sink = Sink::To(To::Channel(tx));
            let kind = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("missing claude kind"))?;
            let spec = Spec { kind: "claude".into(), cwd: Some("/tmp".into()), ..Spec::default() };
            let (session, files) = test_session_fixture("start-stage-1", kind, spec);
            let mut carry = Vec::new();
            let mut deferred = std::collections::VecDeque::new();
            let mut staged = std::collections::HashSet::new();
            let mut pending_mi = None;

            // Pre-existing queued item (not staged during this launch) MUST NOT be mutated or dropped
            // by QueueRemove / QueueEdit during Starting; those commands must defer to the main loop.
            session.core.lock().state.queue.push(crate::harness::model::QueueItem {
                id: "pre-existing".into(),
                text: "prior".into(),
                at: 1,
                attachments: Vec::new(),
                overrides: None,
                reply_to: None,
            });
            let rm_pre = Command::QueueRemove { id: "pre-existing".into() };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(rm_pre))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(session.core.lock().state.queue.iter().any(|q| q.id == "pre-existing"), "pre-existing queue item must not be dropped before durable inbox disposal");
            assert_eq!(deferred.len(), 1, "QueueRemove for pre-existing item must defer to main loop");
            deferred.clear();
            session.core.lock().state.queue.clear();

            // Send two messages + duplicate Send with same id during Status::Starting.
            let send1 = Command::Send { id: "m1".into(), text: "first".into(), mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None };
            let send1_dup = Command::Send { id: "m1".into(), text: "first-dup".into(), mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None };
            let send2 = Command::Send { id: "m2".into(), text: "second".into(), mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(send1))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(send1_dup))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(send2))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            {
                let core = session.core.lock();
                let ids: Vec<&str> = core.state.queue.iter().map(|q| q.id.as_str()).collect();
                assert_eq!(ids, vec!["m1", "m2"]);
            }
            assert_eq!(carry.len(), 2, "duplicate Send id must be deduplicated from carry");

            // Edit m1, move m2 before m1, remove m1 -> both core.state.queue and carry stay in sync.
            let edit = Command::QueueEdit { id: "m1".into(), text: "first-edited".into(), attachments: None };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(edit))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert_eq!(session.core.lock().state.queue.first().map(|q| q.text.as_str()), Some("first-edited"));

            let mv = Command::QueueMove { id: "m2".into(), index: 0 };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(mv))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert_eq!(session.core.lock().state.queue.first().map(|q| q.id.as_str()), Some("m2"));

            let rm = Command::QueueRemove { id: "m1".into() };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(rm))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert_eq!(session.core.lock().state.queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), vec!["m2"]);
            assert_eq!(carry.len(), 1);
            assert!(rx.try_recv().is_ok(), "staged queue changes must flush state updates to sink");

            // Driver-level commands (`PauseAt`, `SetMode`) MUST go to `deferred` (NOT `carry`),
            // and subsequent `Send` preserves exact arrival order behind them while still staging in UI queue.
            let pause_at = Command::PauseAt { percent: Some(80) };
            let set_mode = Command::SetMode { mode: "plan".into() };
            let send3 = Command::Send { id: "m3".into(), text: "after-mode".into(), mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(pause_at))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(set_mode))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(stage_starting_ctl(&session, &sink, &files, Some(Ctl::Cmd(Box::new(send3))), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert_eq!(carry.len(), 1, "PauseAt/SetMode and subsequent Send must not bypass driver dispatcher via carry");
            assert_eq!(deferred.len(), 3, "PauseAt, SetMode, and post-SetMode Send must replay in exact arrival order");
            assert!(session.core.lock().state.queue.iter().any(|q| q.id == "m3"), "post-SetMode Send must still appear queued immediately");

            // Valid-epoch `Ctl::OwnedControl` MUST be buffered into `deferred` (NOT spuriously replied `false`),
            // whereas stale-epoch `Ctl::OwnedControl` replies `false` immediately.
            let epoch = session.epoch();
            let (ok_tx, mut ok_rx) = futures::channel::oneshot::channel();
            let ctl_ok = Ctl::OwnedControl {
                manager: std::sync::Weak::new(),
                epoch,
                command: Box::new(Command::SetMode { mode: "code".into() }),
                reply: ok_tx,
            };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(ctl_ok), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert!(ok_rx.try_recv()?.is_none(), "valid-epoch OwnedControl must stay buffered, not spuriously reject as StaleEpoch");
            assert_eq!(deferred.len(), 4);

            let (stale_tx, mut stale_rx) = futures::channel::oneshot::channel();
            let ctl_stale = Ctl::OwnedControl {
                manager: std::sync::Weak::new(),
                epoch: epoch.saturating_add(1),
                command: Box::new(Command::SetMode { mode: "code".into() }),
                reply: stale_tx,
            };
            assert!(stage_starting_ctl(&session, &sink, &files, Some(ctl_stale), &mut carry, &mut deferred, &mut staged, &mut pending_mi).await.is_none());
            assert_eq!(stale_rx.try_recv()?, Some(false), "mismatched-epoch OwnedControl must reject immediately");

            cancel_deferred_ctls(deferred.drain(..));
            assert_eq!(ok_rx.try_recv()?, Some(false), "cancel_deferred_ctls must answer buffered OwnedControl waiters cleanly on end/fence");
            Ok(())
        })
    }

    #[test]
    fn start_latency_start_adapter_early_sends_only_readonly_initialize_never_prompts() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let kind = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("missing claude kind"))?;
            let spec = Spec { kind: "claude".into(), cwd: Some("/tmp".into()), prompt: Some("secret opening prompt".into()), ..Spec::default() };
            let (session, _files) = test_session_fixture("start-early-1", kind, spec.clone());
            let mut adapter = kind.adapter_in(&spec, None);
            let (stdin_tx, stdin_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
            let meta_before = session.core.lock().meta.clone();

            let early = start_adapter_early(&session, &mut adapter, &stdin_tx).await;

            let mut sent = Vec::new();
            while let Ok(line) = stdin_rx.try_recv() {
                sent.push(String::from_utf8_lossy(&line).into_owned());
            }
            assert!(!sent.is_empty(), "read-only initialize frame must be sent immediately");
            assert!(sent.iter().any(|l| l.contains("\"initialize\"")), "expected initialize handshake frame: {sent:?}");
            assert!(sent.iter().all(|l| !l.contains("secret opening prompt")), "prompts/native_input must NEVER be sent before founding commits: {sent:?}");
            assert_eq!(session.core.lock().meta.modes.len(), meta_before.modes.len(), "start_adapter_early must NOT mutate s.core before founding commits");
            assert!(!early.meta.modes.is_empty(), "EarlyAdapterStart must capture adapter metadata for post-founding commit");
            Ok(())
        })
    }

    #[test]
    fn start_latency_start_adapter_early_preserves_pi_effects_and_codex_harness_status() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            // 1. Pi: `adapter.start` pushes `Effect::Run { args: ["--version"] }` — must NOT mutate
            //    `s.core` before founding and MUST merge into `core.effects` via `apply_early_adapter_start`.
            let pi_kind = Kind::get("pi").ok_or_else(|| anyhow::anyhow!("missing pi kind"))?;
            let pi_spec = Spec { kind: "pi".into(), cwd: Some("/tmp".into()), ..Spec::default() };
            let (pi_session, _files) = test_session_fixture("start-early-pi", pi_kind, pi_spec.clone());
            let mut pi_adapter = pi_kind.adapter_in(&pi_spec, None);
            let (pi_tx, _pi_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
            let pi_early = start_adapter_early(&pi_session, &mut pi_adapter, &pi_tx).await;
            assert!(pi_session.core.lock().effects.is_empty(), "start_adapter_early must NOT mutate s.core.effects before founding");
            assert!(
                pi_early.effects.iter().any(|e| matches!(e, crate::harness::core::Effect::Run { args, .. } if args == &["--version"])),
                "EarlyAdapterStart must capture Pi's startup --version effect: {:?}",
                pi_early.effects
            );
            {
                let mut core = pi_session.core.lock();
                apply_early_adapter_start(&mut core, pi_early);
                assert!(
                    core.effects.iter().any(|e| matches!(e, crate::harness::core::Effect::Run { args, .. } if args == &["--version"])),
                    "apply_early_adapter_start must merge Pi's startup effects into core.effects"
                );
            }

            // 2. Codex: `adapter.start` populates `meta`, `control_values`, and initial `harness_status` —
            //    `start_adapter_early` + `apply_early_adapter_start` must match direct `adapter.start(&mut core)`.
            let codex_kind = Kind::get("codex").ok_or_else(|| anyhow::anyhow!("missing codex kind"))?;
            let codex_spec = Spec { kind: "codex".into(), cwd: Some("/tmp".into()), ..Spec::default() };
            let (codex_session, _files2) = test_session_fixture("start-early-codex", codex_kind, codex_spec.clone());
            let mut ref_core = Core::new();
            {
                let c = codex_session.core.lock();
                ref_core.session_id.clone_from(&c.session_id);
                ref_core.harness.clone_from(&c.harness);
                ref_core.meta = c.meta.clone();
                ref_core.state = c.state.clone();
            }
            let mut ref_adapter = codex_kind.adapter_in(&codex_spec, None);
            ref_adapter.start(&mut ref_core);

            let mut early_adapter = codex_kind.adapter_in(&codex_spec, None);
            let (cx_tx, _cx_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
            let mut codex_early = start_adapter_early(&codex_session, &mut early_adapter, &cx_tx).await;
            // Also verify non-empty `harness_status` propagation explicitly even if default Codex has none on this host.
            if codex_early.harness_status.is_empty() {
                let sample = crate::harness::model::StatusItem { group: "Runtime".into(), label: "Sandbox".into(), value: "workspace-write".into(), tone: None };
                codex_early.harness_status.push(sample.clone());
                ref_core.state.harness_status.push(sample);
            }
            assert!(codex_session.core.lock().state.harness_status.is_empty(), "start_adapter_early must NOT mutate s.core.state.harness_status before founding");
            {
                let mut core = codex_session.core.lock();
                apply_early_adapter_start(&mut core, codex_early);
                assert_eq!(core.state.harness_status, ref_core.state.harness_status, "apply_early_adapter_start must preserve harness_status identically");
                assert_eq!(core.state.control_values, ref_core.state.control_values, "apply_early_adapter_start must preserve control_values identically");
                assert_eq!(core.state.mode, ref_core.state.mode, "apply_early_adapter_start must preserve mode identically");
            }
            Ok(())
        })
    }

    #[test]
    fn start_latency_deferred_ctl_retains_cmds_on_spawn_err_strips_messages_on_reset_and_blocks_archive_quiet() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let kind = Kind::get("claude").ok_or_else(|| anyhow::anyhow!("missing claude kind"))?;
            let spec = Spec { kind: "claude".into(), cwd: Some("/tmp".into()), ..Spec::default() };
            let (session, _files) = test_session_fixture("start-deferred-edges", kind, spec);
            session.core.lock().set_status(Status::Idle);

            let mut carry = vec![
                Command::Send {
                    id: "m-carry-staged".into(),
                    text: "carry queued".into(),
                    mode: Default::default(),
                    attachments: Vec::new(),
                    overrides: None,
                    reply_to: None,
                    task: None,
                },
                Command::SkillRun {
                    name: "lint".into(),
                    args: None,
                    id: Some("sk-carry".into()),
                    mode: Default::default(),
                },
                Command::Send {
                    id: "m-sub".into(),
                    text: "subagent msg".into(),
                    mode: Default::default(),
                    attachments: Vec::new(),
                    overrides: None,
                    reply_to: None,
                    task: Some("child-1".into()),
                },
            ];
            let mut deferred = std::collections::VecDeque::new();
            let mut staged = std::collections::HashSet::from(["m-carry-staged".to_owned(), "m-staged".to_owned()]);
            let (owned_tx, mut owned_rx) = futures::channel::oneshot::channel();
            let (quiet_tx, mut quiet_rx) = futures::channel::oneshot::channel();
            let (hand_tx, mut hand_rx) = futures::channel::oneshot::channel();
            let (hook_tx, mut hook_rx) = futures::channel::oneshot::channel();

            deferred.push_back(Ctl::Cmd(Box::new(Command::SetMode { mode: "plan".into() })));
            deferred.push_back(Ctl::OwnedControl {
                manager: std::sync::Weak::new(),
                epoch: session.epoch(),
                command: Box::new(Command::PauseAt { percent: Some(85) }),
                reply: owned_tx,
            });
            deferred.push_back(Ctl::ArchiveQuiet(quiet_tx));
            deferred.push_back(Ctl::HandOver(hand_tx));
            deferred.push_back(Ctl::Hook(serde_json::json!({"tool": "bash"}), hook_tx));
            deferred.push_back(Ctl::Cmd(Box::new(Command::Send {
                id: "m-staged".into(),
                text: "queued msg".into(),
                mode: Default::default(),
                attachments: Vec::new(),
                overrides: None,
                reply_to: None,
                task: None,
            })));
            deferred.push_back(Ctl::Cmd(Box::new(Command::SkillRun {
                name: "review".into(),
                args: None,
                id: Some("sk-1".into()),
                mode: Default::default(),
            })));
            deferred.push_back(Ctl::Cmd(Box::new(Command::PauseAt { percent: Some(90) })));

            // `ArchiveQuiet` must treat non-empty `deferred_ctl` as pending work (not quiet).
            assert!(!session.archive_quiet_now(!deferred.is_empty()), "non-empty deferred_ctl must block ArchiveQuiet");

            // On spawn `Err(e)`:
            // 1. Ephemeral/oneshot waiters answer negatively & drop while `Ctl::Cmd` entries stay in order.
            // 2. Top-level `Send`s already durably in `core.state.queue` (`staged_queue_ids`) strip from
            //    BOTH `carry` and `deferred_ctl` so `core.state.queue` is the single source of truth,
            //    while `SetMode`, `PauseAt`, `SkillRun`, and subagent `Send { task: Some(_) }` stay intact.
            retain_cmd_deferred_ctls(&mut deferred);
            assert_eq!(owned_rx.try_recv()?, Some(false));
            assert_eq!(quiet_rx.try_recv()?, Some(false));
            assert!(matches!(hand_rx.try_recv()?, Some(Ok(None))));
            assert_eq!(hook_rx.try_recv()?, Some(serde_json::json!({})));
            assert_eq!(deferred.len(), 4, "all 4 Ctl::Cmd entries must survive retain_cmd_deferred_ctls");

            unstage_queued_sends_on_spawn_err(&mut carry, &mut deferred, &mut staged);
            assert!(staged.is_empty(), "spawn Err(e) must clear staged_queue_ids");
            assert_eq!(carry.len(), 2, "staged top-level Send must strip from carry while SkillRun & subagent Send remain");
            assert!(matches!(carry.first(), Some(Command::SkillRun { name, .. }) if name == "lint"));
            assert!(matches!(carry.get(1), Some(Command::Send { id, task: Some(t), .. }) if id == "m-sub" && t == "child-1"));
            assert_eq!(deferred.len(), 3, "staged top-level Send must strip from deferred_ctl while SetMode/SkillRun/PauseAt remain");

            // On `Reset`: remaining message commands (`SkillRun` / any `Send`) strip out and `staged_queue_ids` clears,
            // while non-message controls (`SetMode`, `PauseAt`) remain in arrival order.
            staged.insert("m-reset-staged".into());
            deferred.push_back(Ctl::Cmd(Box::new(Command::Send {
                id: "m-reset-staged".into(),
                text: "reset msg".into(),
                mode: Default::default(),
                attachments: Vec::new(),
                overrides: None,
                reply_to: None,
                task: None,
            })));
            strip_messages_from_deferred_ctls(&mut deferred, &mut staged);
            assert!(staged.is_empty(), "Reset must clear staged_queue_ids");
            assert_eq!(deferred.len(), 2, "Reset must strip Send and SkillRun while preserving non-message controls");
            assert!(matches!(deferred.pop_front(), Some(Ctl::Cmd(c)) if matches!(*c, Command::SetMode { ref mode } if mode == "plan")));
            assert!(matches!(deferred.pop_front(), Some(Ctl::Cmd(c)) if matches!(*c, Command::PauseAt { percent: Some(90) })));
            assert!(session.archive_quiet_now(!deferred.is_empty()), "once deferred_ctl drains, idle session is archive-quiet");
            Ok(())
        })
    }

    #[test]
    fn start_latency_abort_launch_awaits_cancel_and_fences_spawned_child() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            // 1. Pre-cancelled `spawn_duplex_cancellable` refuses before spawning any process.
            let pre_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let bogus = std::process::Command::new("/nonexistent/kiln-never-spawned");
            let pre_res = spawn_duplex_cancellable("start-abort-pre".into(), bogus, pre_cancelled).await;
            assert!(pre_res.is_err(), "pre-cancelled spawn_duplex_cancellable must fail without spawning");

            // 2. Synchronous abort path: even if `launch_fut` spawns a long-lived child right as
            //    `launch_cancel` flips true, setting `launch_cancel` + awaiting `launch_fut.await` +
            //    `kill_unprompted_child` guarantees the child is synchronously reaped before return.
            let sid = format!("start-abort-live-{}", std::process::id());
            let launch_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancel_inner = Arc::clone(&launch_cancel);
            let (spawned_pid_tx, spawned_pid_rx) = futures::channel::oneshot::channel();
            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            let sid_inner = sid.clone();
            let launch_fut = async move {
                #[cfg(unix)]
                let mut cmd = {
                    let mut c = std::process::Command::new("sleep");
                    c.arg("30");
                    c
                };
                #[cfg(windows)]
                let mut cmd = {
                    let mut c = std::process::Command::new("cmd");
                    c.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
                    c
                };
                cmd.env(crate::harness::survivors::MARK, &sid_inner);
                let spawned = spawn_duplex_cancellable(sid_inner.clone(), cmd, Arc::clone(&cancel_inner)).await;
                if let Ok(ref p) = spawned {
                    let _ = spawned_pid_tx.send(p.host_pid());
                }
                let _ = release_rx.await;
                if cancel_inner.load(std::sync::atomic::Ordering::Acquire) {
                    kill_unprompted_child(&sid_inner, spawned, None).await;
                    return Err(anyhow::anyhow!("session launch cancelled"));
                }
                spawned
            }
            .fuse();
            futures::pin_mut!(launch_fut);

            let pid = futures::select_biased! {
                _ = launch_fut => anyhow::bail!("launch_fut should wait on release_rx while child is alive"),
                got = spawned_pid_rx.fuse() => got?,
            };
            let host_pid = pid.ok_or_else(|| anyhow::anyhow!("spawned child missing host pid"))?;
            assert!(crate::os::pid_alive(host_pid), "child should be alive before abort");

            // Mirror overlapped / non-overlapped abort: flip `launch_cancel`, release in-flight
            // future, synchronously await `launch_fut.await` + `kill_unprompted_child`.
            launch_cancel.store(true, std::sync::atomic::Ordering::Release);
            let _ = release_tx.send(());
            if !futures::future::FusedFuture::is_terminated(&launch_fut) {
                let res = launch_fut.await;
                kill_unprompted_child(&sid, res, None).await;
            }
            assert!(!crate::os::pid_alive(host_pid), "synchronous launch_fut.await + kill_unprompted_child must reap the child before returning");
            Ok(())
        })
    }

    #[test]
    fn recovery_breaker_trips_at_3_per_10m_and_resets_on_healthy_or_manual_restart() {
        let mut breaker = RecoveryBreaker::default();
        let t0 = Instant::now();
        assert_eq!(breaker.try_attempt("s1", t0), RecoveryDecision::Allow { attempt: 1, max: 3 });
        assert_eq!(breaker.try_attempt("s1", t0 + Duration::from_secs(10)), RecoveryDecision::Allow { attempt: 2, max: 3 });
        assert_eq!(breaker.try_attempt("s1", t0 + Duration::from_secs(20)), RecoveryDecision::Allow { attempt: 3, max: 3 });
        assert_eq!(breaker.try_attempt("s1", t0 + Duration::from_secs(30)), RecoveryDecision::Tripped { newly_tripped: true, attempts: 3 });
        assert_eq!(breaker.try_attempt("s1", t0 + Duration::from_secs(40)), RecoveryDecision::Tripped { newly_tripped: false, attempts: 3 });
        assert!(breaker.is_tripped("s1", t0 + Duration::from_secs(40)));

        // Manual restart resets the breaker cleanly.
        breaker.reset("s1");
        assert!(!breaker.is_tripped("s1", t0 + Duration::from_secs(45)));
        assert!(!breaker.is_tracked("s1"));
        assert_eq!(breaker.try_attempt("s1", t0 + Duration::from_secs(50)), RecoveryDecision::Allow { attempt: 1, max: 3 });

        // Healthy uptime >= 2 min removes the entry completely so `is_tracked` becomes false.
        breaker.note_healthy("s1", t0 + Duration::from_secs(60));
        assert!(breaker.is_tracked("s1"));
        breaker.note_healthy("s1", t0 + Duration::from_secs(60) + RECOVERY_HEALTHY_RESET);
        assert!(!breaker.is_tracked("s1"));

        // Non-healthy transition (`note_unhealthy`) clears `healthy_since` so dead/paused downtime
        // never counts toward `RECOVERY_HEALTHY_RESET`.
        assert_eq!(breaker.try_attempt("s-down", t0), RecoveryDecision::Allow { attempt: 1, max: 3 });
        breaker.note_failure("s-down", "microVM unavailable".into());
        assert_eq!(breaker.last_reason("s-down"), Some("microVM unavailable"));
        breaker.note_healthy("s-down", t0 + Duration::from_secs(10));
        breaker.note_unhealthy("s-down");
        // Even after >= 2 minutes of downtime, `note_healthy` starts a fresh healthy window
        // instead of clearing prior attempts.
        breaker.note_healthy("s-down", t0 + Duration::from_secs(10) + RECOVERY_HEALTHY_RESET + Duration::from_secs(30));
        assert!(breaker.is_tracked("s-down"));
        assert_eq!(
            breaker.try_attempt("s-down", t0 + Duration::from_secs(10) + RECOVERY_HEALTHY_RESET + Duration::from_secs(35)),
            RecoveryDecision::Allow { attempt: 2, max: 3 }
        );
        // After a true unbroken >= 2 minute healthy span, `note_healthy` removes the entry.
        let h_start = t0 + Duration::from_secs(300);
        breaker.note_healthy("s-down", h_start);
        assert!(breaker.is_tracked("s-down"));
        breaker.note_healthy("s-down", h_start + RECOVERY_HEALTHY_RESET);
        assert!(!breaker.is_tracked("s-down"));

        // Sliding window expires old attempts after 10 minutes.
        assert_eq!(breaker.try_attempt("s2", t0), RecoveryDecision::Allow { attempt: 1, max: 3 });
        assert_eq!(breaker.try_attempt("s2", t0 + Duration::from_secs(5)), RecoveryDecision::Allow { attempt: 2, max: 3 });
        assert_eq!(breaker.try_attempt("s2", t0 + RECOVERY_WINDOW + Duration::from_secs(10)), RecoveryDecision::Allow { attempt: 1, max: 3 });
    }
}
