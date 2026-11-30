//! A machine's agent sessions (the server's own for `local`, a runner's for its machine): starts
//! them, routes commands to them, enforces limits, and keeps a small record on disk so that after
//! the process holding them restarts they continue where they were (each harness resumes its own
//! session), with kiln's queue of waiting messages intact.
//!
//! Its time is its clock's (kiln-seams' `Clock`, docs/seams.md): its watch of what the harnesses
//! run, and the pause that gathers changes into one write of its record, go by kiln's runtime in
//! production and by a simulated clock in tests.
//!
//! What it's told for a session goes down that session's lane, in the order it came, a command at a
//! time. A message goes through the session's inbox first (CP-T3.2, `super::inbox`): taken once,
//! fenced by the session's epoch, its answer said back as [`Update::Inbox`](super::core::Update).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use kiln_seams::Clock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::core::Update;
use super::inbox::{self, Answer, Inbox, Said};
use super::kinds::{Kind, KindInfo};
use super::model::{Body, Command, QueueItem, Status};
use super::session::{self, Info, Session, Sink, Spec};

pub(crate) mod transfer;
mod routed;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Agent sessions at work on this machine at once ([`Info::at_work`]): finished, paused and
    /// ended ones don't count.
    pub per_machine: usize,
}

#[derive(Clone, Copy)]
enum LegacyReconciliation { Debt { from: u64, to: u64 }, Journal }

impl Default for Limits {
    fn default() -> Self {
        Self { per_machine: super::limit::DEFAULT }
    }
}

/// A machine's room for agent sessions at work (`super::limit`): its limit, who's at work, and
/// who waits for room to go to work, the longest first. Its lock is taken last, nothing else
/// locked while it's held, so a session asks with its own state in hand.
#[derive(Debug, Default)]
struct Room {
    limits: Limits,
    /// At work, as each last said, or let go to work (before it says so).
    working: HashSet<String>,
    /// Waiting for room to go to work, the longest first.
    waiting: VecDeque<String>,
}

impl Room {
    /// Room for `id` to go to work: at work already, or a place free with nobody waiting longer.
    /// Let go, it's at work from now on; not, it waits in line.
    fn take(&mut self, id: &str) -> bool {
        if self.working.contains(id) {
            return true;
        }
        let free = self.limits.per_machine.saturating_sub(self.working.len());
        let ahead = self.waiting.iter().position(|w| w == id).unwrap_or(self.waiting.len());
        if ahead < free {
            self.waiting.retain(|w| w != id);
            self.working.insert(id.to_owned());
            return true;
        }
        if ahead == self.waiting.len() {
            self.waiting.push_back(id.to_owned());
        }
        false
    }

    /// Those told there may be room for them now: as many of the longest waiting as places are
    /// free.
    fn wakeable(&self) -> Vec<String> {
        let free = self.limits.per_machine.saturating_sub(self.working.len());
        self.waiting.iter().take(free).cloned().collect()
    }
}

/// What a machine runs and offers, sent to the server on every (re)connect.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Inventory {
    pub sessions: Vec<String>,
    pub kinds: Vec<KindInfo>,
    /// Each session's epoch here: what tells a copy left behind (the server has its session at a
    /// later epoch) from a session just arriving (docs/ci.md W27-R08). A runner from before sends
    /// none.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub epochs: std::collections::BTreeMap<String, u64>,
}

/// Typed error returned by [`Host::resume_from_failover`] on a remote runner (`authority == None`)
/// when resuming a session requires server-only authority (`agentenv` secrets or a kept `Agentfile`).
/// Classified by `agent::drive_session_ownership` so the runner parks cleanly awaiting a
/// server-staged recovery package instead of spinning in a 5-minute retry storm.
#[derive(Debug, Clone)]
pub(crate) struct NeedsServerAuthority {
    pub(crate) session: String,
    pub(crate) what: &'static str,
}

impl std::fmt::Display for NeedsServerAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session {} requires server authority ({})", self.session, self.what)
    }
}

impl std::error::Error for NeedsServerAuthority {}

/// A session as kept on disk, and as it goes to another runner process of this machine when its
/// harness process can't (a blue/green upgrade, `crate::bluegreen`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    id: String,
    #[serde(default)]
    epoch: u64,
    spec: Spec,
    #[serde(default)]
    queue: Vec<QueueItem>,
    /// A pause for a usage limit, which goes on (with its timer) after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause: Option<super::model::Pause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pause_at: Option<u8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    manual_resume: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    move_on_limit: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wait_at_limit: bool,
    #[serde(default, skip_serializing_if = "super::model::MovePlan::is_empty")]
    move_plan: super::model::MovePlan,
    /// A turn of its was under way, and hadn't ended, when this runner last saved it: a restart
    /// (an upgrade, the system stopping the runner, a crash) cut it short, and started again it
    /// is told to go on with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cut: bool,
    /// Its harness's process, and what it started, as last seen (`survivors`): after a restart, a
    /// harness that outlived its runner is stopped before another resumes the conversation, and
    /// what it started that still runs is taken back over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harness: Option<super::survivors::Ran>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ran: Vec<super::survivors::Ran>,
    /// The newest ids its inbox took (its last [`inbox::KEEP`]; the oldest of them first), as it goes
    /// to another runner process of this machine (blue/green): taken there too, so a repeat of one
    /// is answered there, never a second prompt. In its record on disk, the ids it brought that its
    /// inbox hasn't taken in yet ([`Host::recorded`]), taken in as it's started again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inbox: Vec<String>,
    /// Each of `inbox`'s ids' digest, in the same order (`moving::Package::inbox_digests`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inbox_digests: Vec<String>,
    /// Which explicit restore wrote this active record. Distinguishes a new restored snapshot
    /// from an older pre-archive record when a crash interrupts the durable transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore_revision: Option<String>,
    /// Context awaiting provider injection (or the next user message for ACP/Agy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    carried: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owned_reach: Vec<super::model::Task>,
    /// The journal is sent on one extra local SCM descriptor, never expanded in Saved/Frame JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mail: Option<super::mail::TransferManifest>,
    #[serde(skip)]
    journal: Option<Arc<std::fs::File>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mail_bound: bool,
    #[serde(skip)]
    local_mail: Option<transfer::NativeReceipt>,
    #[serde(skip)]
    native_guard: Option<Arc<futures::lock::OwnedMutexGuard<()>>>,
    /// Non-detachable harness PID preserved by [`Host::move_out_signing`] so ZERO live processes
    /// are killed before supervisor promotion commits; stopped & reaped on promotion or rollback.
    #[serde(skip)]
    deferred_stop_pid: Option<u32>,
}

impl Saved {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn mail_manifest(&self) -> Option<&super::mail::TransferManifest> { self.mail.as_ref() }
    pub(crate) fn journal(&self) -> Option<&Arc<std::fs::File>> { self.journal.as_ref() }
    pub(crate) fn attach_journal(&mut self, file: std::fs::File) { self.journal = Some(Arc::new(file)); }
    pub(crate) fn deferred_stop_pid(&self) -> Option<u32> { self.deferred_stop_pid }
    pub(crate) fn set_deferred_stop_pid(&mut self, pid: Option<u32>) { self.deferred_stop_pid = pid; }
    pub(crate) fn take_deferred_stop_pid(&mut self) -> Option<u32> { self.deferred_stop_pid.take() }
}

/// What became of an End ([`Host::end`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// It ended here.
    Closed,
    /// There's no such session here.
    NotHere,
    /// It goes on, for the reason said: its archive or restore is under way.
    Refused(String),
}

/// Attention plan 01a199e1b177752e84dad5dc990e6a15: a restorable session's
/// exact machine-local spec and visible conversation. Kept outside the active-session record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ArchivePhase {
    #[default]
    Archived,
    /// Native work is fenced, but its process or an owned command has not confirmed exit yet.
    Stopping,
    /// All owned work and the native driver confirmed exit. Active-record removal may
    /// still need syncing, so this proof is recoverable but not yet a completed archive.
    Stopped,
    /// Durable restore intent. If no active record exists yet, startup uses this snapshot;
    /// otherwise it uses the newer active record. Retired only after that record is synced.
    Restoring,
}

/// What an archived agent's record says of its workspace, read without the rest of it (its events can be long).
#[derive(Deserialize)]
struct ArchivedWorkspace {
    saved: ArchivedSpec,
}

#[derive(Deserialize)]
struct ArchivedSpec {
    spec: ArchivedSpecWorkspace,
}

#[derive(Deserialize)]
struct ArchivedSpecWorkspace {
    #[serde(default)]
    workspace: Option<crate::workspace::Workspace>,
}

/// Whether an agent archived on this machine (its record in `archives`) keeps the volume `workspace` is in: an archive
/// keeps its agent's workspace for its restore ([`Host::archive`]), whoever else worked in it has ended
/// (docs/agentic.md W3). Never for a workspace with no volume, nor where there are no archives; an archives folder that
/// can't be read keeps it, since what it holds can't be known. A record that can't be read keeps nothing (startup
/// leaves such a one archived, and never restores it).
fn archived_keep(archives: Option<&std::path::Path>, workspace: Option<&crate::workspace::Workspace>) -> bool {
    if workspace.is_none_or(|w| w.made.is_none()) {
        return false;
    }
    let Some(dir) = archives else { return false };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).any(|path| {
        let Ok(file) = std::fs::File::open(&path) else { return false };
        serde_json::from_reader::<_, ArchivedWorkspace>(std::io::BufReader::new(file)).is_ok_and(|a| crate::workspace::same_volume(a.saved.spec.workspace.as_ref(), workspace))
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct ArchivedSession {
    saved: Saved,
    state: super::model::State,
    events: Vec<super::model::Event>,
    #[serde(default)]
    phase: ArchivePhase,
    /// Only this host instance may replay the restoring intent on startup. Explicit Restore
    /// on a newer authoritative instance may claim it under the machine-wide archive lock.
    #[serde(default)]
    restore_host: Option<PathBuf>,
    /// Attachment snapshot beside the machine-wide marker, independent of build instances.
    #[serde(default)]
    files: Option<PathBuf>,
    /// Context installed into a new native session after explicit consent to use kiln's copy.
    /// Kept with restoring intent so a crash cannot start its replacement with an empty history.
    #[serde(default)]
    copy_items: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    copied: bool,
}

impl ArchivedSession {
    fn read(path: &std::path::Path) -> std::io::Result<Self> {
        let archive_file = std::fs::File::open(path)?;
        serde_json::from_reader(std::io::BufReader::new(archive_file)).map_err(std::io::Error::other)
    }

    fn write(&self, path: &std::path::Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        crate::util::write_secret(path, &bytes, 0o600)?;
        path.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir)?;
        path.parent().and_then(std::path::Path::parent).map_or(Ok(()), crate::blobs::chunks::sync_dir)
    }

    /// The completed marker is proof of shutdown, so it follows both process exit and the
    /// durable active-record removal (plan 01a199e1b177752e84dad5dc990e6a15).
    async fn confirm_stopped(mut self, path: PathBuf, stopped: impl std::future::Future<Output = Result<(), String>>, removed: impl std::future::Future<Output = Result<(), String>>) -> Result<(), String> {
        stopped.await?;
        self.phase = ArchivePhase::Stopped;
        let (proof,out)=(self.clone(),path.clone());
        crate::rt::blocking(move || proof.write(&out)).await.map_err(|e|e.to_string())?.map_err(|e|e.to_string())?;
        self.confirm_removed(path,removed).await
    }

    async fn confirm_removed(mut self,path:PathBuf,removed:impl std::future::Future<Output=Result<(),String>>)->Result<(),String>{
        if self.phase!=ArchivePhase::Stopped{return Err("archive has no durable shutdown proof; completion remains pending".into());}
        removed.await?;
        self.phase = ArchivePhase::Archived;
        crate::rt::blocking(move || self.write(&path)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    /// A restored marker is retained under a name startup never replays. This also makes a
    /// later ordinary End final: no old snapshot can resurrect that ended conversation.
    fn retire(path: &std::path::Path) -> std::io::Result<()> {
        let first = path.with_extension("restored");
        // Windows does not replace an existing rename target. Retain every completed
        // lifecycle under a fresh name instead of deleting the previous durable record.
        // The caller holds the per-agent machine lock across this choice and rename.
        let retired = if first.exists() { path.with_extension(format!("{}.restored", uuid::Uuid::new_v4())) } else { first };
        match std::fs::rename(path, retired) {
            Ok(()) => path.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn restore_files(&self, target: &std::path::Path) -> std::io::Result<()> {
        if let Some(source) = &self.files { copy_archive_files(source, target)?; }
        Ok(())
    }

    /// Native restore is safe only when this machine can verify the saved conversation.
    /// Opaque ACP/Agy session IDs cannot be verified from kiln's retained timeline alone.
    fn verify_native(&self) -> Result<(), String> {
        use super::kinds::Protocol;
        let has_conversation = self.events.iter().any(|e| matches!(e.body, Body::User { .. } | Body::Assistant { .. }));
        let Some(native) = self.saved.spec.resume.as_deref() else {
            return if has_conversation { Err("The native conversation is unavailable. Choose Continue from kiln's copy to use the retained conversation.".into()) } else { Ok(()) };
        };
        let kind = Kind::get(&self.saved.spec.kind).ok_or_else(|| "the archived harness is unknown".to_owned())?;
        let usable = |c: super::handoff::Conversation| !has_conversation || !c.entries.is_empty() || c.summary.is_some();
        let found = match kind.protocol {
            Protocol::ClaudeStreamJson => super::handoff::read_claude(&self.saved.spec.env, native).is_some_and(usable),
            Protocol::CodexAppServer => super::handoff::read_codex(&self.saved.spec.env, native).is_some_and(usable),
            Protocol::Acp(_) | Protocol::PiRpc | Protocol::Terminal => return Err("This harness's native conversation cannot be verified. Choose Continue from kiln's copy to use the retained conversation.".into()),
        };
        if found { Ok(()) } else { Err("The native conversation is missing or unreadable. Choose Continue from kiln's copy to use the retained conversation.".into()) }
    }

    /// Explicit continuation is provider input, not just a restored UI timeline. Reuse the
    /// handoff formats already used for moving/switching conversations between harnesses.
    fn prepare_copy(&mut self) -> Result<(), String> {
        use super::kinds::Protocol;
        let kind = Kind::get(&self.saved.spec.kind).ok_or_else(|| "the archived harness is unknown".to_owned())?;
        let mut conversation = super::handoff::from_events(&self.events);
        conversation.todos = self.state.todos.clone();
        let note = "The person chose to continue from kiln's archived copy of this conversation. This is a new native conversation carrying the retained context; continue from that context.";
        let mut spec = self.saved.spec.clone();
        spec.resume = None;
        spec.resume_at = None;
        spec.fork = false;
        spec.prompt = None;
        let mut state = self.state.clone();
        state.harness_session = None;
        let items = match kind.protocol {
            Protocol::ClaudeStreamJson => {
                let native = uuid::Uuid::now_v7().to_string();
                // Where Claude Code resumes it looks for it: under its folder as it sees it, in a microVM its project's
                // place there (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17 part 7).
                let cwd = crate::sandbox::isolated::harness_cwd(&spec);
                let records = super::handoff::to_claude(&conversation, Some(note), &native, &cwd, &state.model);
                let path = super::handoff::write_claude(&spec.env, &cwd, &native, &records).map_err(|e| format!("The retained conversation could not be installed: {e:#}. The archive is kept."))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
                }
                std::fs::File::options().write(true).open(&path).and_then(|file| file.sync_all()).map_err(|e| e.to_string())?;
                path.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir).map_err(|e| e.to_string())?;
                spec.resume = Some(native.clone());
                state.harness_session = Some(native);
                None
            }
            Protocol::CodexAppServer => Some(super::handoff::to_codex(&conversation, Some(note))),
            Protocol::Acp(_) | Protocol::PiRpc => Some(vec![serde_json::json!({"type":super::moving::CONTEXT,"text":super::handoff::as_words(conversation,note,usize::MAX)})]),
            Protocol::Terminal => return Err("This harness cannot take a retained conversation. The archive is kept.".into()),
        };
        self.saved.spec = spec;
        self.state = state;
        self.saved.carried = items.clone();
        self.copy_items = items;
        self.copied = true;
        Ok(())
    }

    fn seed(&self) -> session::Seed {
        session::Seed { events: self.events.clone(), state: self.state.clone(), items: self.copy_items.clone(), from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: false }
    }
}

/// Immutable user attachments are copied without loading them in memory. Existing restored
/// files are retained: retrying an interrupted restore cannot overwrite a newer attachment.
fn copy_archive_files(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        dir.mode(0o700);
    }
    dir.create(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if kind.is_dir() {
            copy_archive_files(&entry.path(), &destination)?;
        } else if kind.is_file() {
            if !destination.exists() {
                let temporary = destination.with_extension(format!("archive-{}", crate::util::new_id()));
                let mut source = std::fs::File::open(entry.path())?;
                let mut target = crate::os::with_mode(std::fs::OpenOptions::new().create_new(true).write(true), 0o600).open(&temporary)?;
                std::io::copy(&mut source, &mut target)?;
                target.sync_all()?;
                drop(target);
                std::fs::rename(temporary, &destination)?;
            }
        } else {
            return Err(std::io::Error::other("an archived attachment must be a regular file or directory"));
        }
    }
    crate::blobs::chunks::sync_dir(target)
}

/// `s` as it is kept: its spec to resume it by, its queue and pause, and whether a turn of its is
/// under way. Takes the session's locks itself: never with one held.
fn record(s: &Session) -> Saved {
    // resume_spec takes the session's lock itself: before this one, never inside it.
    let spec = s.resume_spec();
    let ran = s.ran.lock().clone();
    let mut core = s.core.lock();
    core.sync_owned_reach();
    let st = &core.state;
    Saved {
        id: s.id.clone(),
        epoch: st.epoch,
        spec,
        queue: st.queue.clone(),
        pause: st.pause.clone(),
        pause_at: st.pause_at,
        manual_resume: st.manual_resume,
        move_on_limit: st.move_on_limit,
        wait_at_limit: st.wait_at_limit,
        move_plan: st.move_plan.clone(),
        cut: s.turn_open.load(Ordering::Relaxed),
        harness: ran.0,
        ran: ran.1,
        inbox: Vec::new(),
        inbox_digests: Vec::new(),
        restore_revision: None,
        carried: s.carried.lock().clone(),
        owned_reach: st.tasks.iter().filter(|t|t.id.starts_with(crate::reach::owned::PREFIX) && t.live()).cloned().collect(),
        mail: None,
        journal: None,
        mail_bound: false,
        local_mail: None,
        native_guard: None,
        deferred_stop_pid: None,
    }
}

/// A restored session's owned Reach work, as it was recorded (attention plan 01a199e1b177752e84dad5dc990e6a15). Each run's
/// controller and exit observer stayed with the process that started it, so one still going then can't be followed from
/// here: it's said lost, as reach says of a run its runner no longer has, and no longer counts as the session's work.
fn restore_owned_reach(session: &Session, tasks: Vec<super::model::Task>) {
    let now = crate::util::now_ms();
    let mut core = session.core.lock();
    for mut task in tasks {
        if task.live() {
            task.status = "lost".into();
            task.ended = Some(now);
            task.stoppable = false;
            task.summary = Some("kiln lost track of it when its runner restarted".into());
        }
        core.owned_reach.insert(task.id.clone(), task);
    }
    core.sync_owned_reach();
}

/// What a runner answers a hand-over of a session it runs from before it ([`Host::adopt`]: a copy
/// left behind), after [`crate::reach::node::NOT_TAKEN`]. A runner from before that said it alone,
/// and to a hand-over tried again after one whose answer never came, it meant that one took it over
/// (`crate::reach::node::Handle::adopt`).
pub const RUNS_HERE: &str = "that session runs here already";

/// What a machine's newest runner process answers a local hand-over ([`Host::adopt`] of a package
/// marked `handover`) its machine took over before, where this process doesn't run it: another of
/// its processes does (or did, and it ended there or went on elsewhere). The process that handed it
/// over lets go, and the server doesn't take this one for its holder (CP-T3.2, the nineteenth
/// adversarial check's).
pub const TAKEN_ELSEWHERE: &str = "taken over on this machine before, and not run by this process: ";

/// What a runner process handing everything to a new build of it, or retiring after it, answers a
/// local hand-over, after [`crate::reach::node::NOT_TAKEN`]: it takes none (it would end with it);
/// the older process goes on with it, asked for it again once the new build has taken over.
const LEAVING: &str = "this runner process is handing over to a new build of it, and leaving";

/// Why a hand-over wasn't taken over here ([`Host::adopt`]).
enum Refused {
    /// It isn't here: the runner that handed it over goes on with it.
    NotTaken(String),
    /// Whether it was taken over here before can't be said now: that runner asks again.
    Unsure(String),
    /// A local hand-over its machine took over, that this process doesn't run ([`TAKEN_ELSEWHERE`]).
    Elsewhere(String),
}

/// How a try at handing a session to its machine's newer runner process went
/// ([`super::moving::Package::attempt`]): decided once for the machine, by whichever of its processes
/// came first ([`Host::settle`], [`Host::adopt`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decided {
    /// A newer process took it over: the one that handed it over lets go of it.
    Taken,
    /// Not taken over (refused, or taken back by the process that handed it over), and no process
    /// takes that try over now: that process goes on with it.
    Refused,
}

/// A try's decision as the machine keeps it ([`Handovers`]): its session, whether it was taken over,
/// the epoch the session goes on at there, and when (unix ms).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Decision {
    session: String,
    taken: bool,
    epoch: u64,
    at: i64,
}

/// Hand-overs a machine remembers taking ([`Handovers`]), at most: past it, the oldest go.
pub const HANDOVERS_MAX: usize = 4096;

/// The hand-overs a machine took ([`Host::adopt`]): each session's newest epoch taken over at, and
/// when (unix ms); its newest [`HANDOVERS_MAX`]. Kept in the machine's state folder, where each of
/// its runner processes finds them (blue/green's new build is a process of its own, its folder
/// `<state>/instances/<id>`), written whole and synced (and its folder), one process at a time.
/// Those that couldn't be written are still known to the process that took them, and go with the
/// next written.
///
/// Beside them, how each try at handing a session to the machine's newer runner process went
/// (`decided`, its newest [`HANDOVERS_MAX`]): decided once, under the same lock, by whichever of its
/// processes comes first (one taking it over, or refusing it; or the process that handed it over
/// taking it back), written and synced before it's said or acted on. So whatever word of it reaches
/// the process that handed it over, from whichever try and however late, two of the machine's
/// processes never run it (CP-T3.2, the nineteenth adversarial check's).
struct Handovers {
    path: PathBuf,
    decided: PathBuf,
    unwritten: Mutex<HashMap<String, (u64, i64)>>,
}

/// The machine's hand-overs, this process's alone until it's dropped ([`Handovers::locked`]).
struct Locked<'a> {
    handovers: &'a Handovers,
    _lock: std::fs::File,
}

impl Locked<'_> {
    fn decisions(&self) -> std::io::Result<HashMap<String, Decision>> {
        match std::fs::read(&self.handovers.decided) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(e),
        }
    }

    /// How try `attempt` went: none while it isn't decided.
    fn decided(&self, attempt: &str) -> std::io::Result<Option<Decided>> {
        Ok(self.decisions()?.get(attempt).map(|d| if d.taken { Decided::Taken } else { Decided::Refused }))
    }

    /// Whether a try at handing session `id` over was taken over, to go on above `epoch`.
    fn taken_above(&self, id: &str, epoch: u64) -> std::io::Result<bool> {
        Ok(self.decisions()?.values().any(|d| d.taken && d.session == id && d.epoch > epoch))
    }

    /// Try `attempt` at handing session `id` over went `how` (taken: to go on at `epoch`), at `at`:
    /// written and synced, its folder too.
    fn decide(&self, attempt: &str, id: &str, how: Decided, epoch: u64, at: i64) -> std::io::Result<()> {
        let mut all = self.decisions()?;
        all.insert(attempt.to_owned(), Decision { session: id.to_owned(), taken: how == Decided::Taken, epoch, at });
        if all.len() > HANDOVERS_MAX {
            let mut by_age: Vec<(String, i64)> = all.iter().map(|(k, d)| (k.clone(), d.at)).collect();
            by_age.sort_by_key(|(_, at)| *at);
            for (k, _) in by_age.into_iter().take(all.len().saturating_sub(HANDOVERS_MAX)) {
                all.remove(&k);
            }
        }
        let json = serde_json::to_vec(&all).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        crate::util::write_secret(&self.handovers.decided, &json, 0o600)?;
        self.handovers.decided.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir)
    }

    /// [`Handovers::note`], with this lock held.
    fn note(&self, id: &str, epoch: u64, at: i64) -> std::io::Result<()> {
        self.handovers.note_by(id, epoch, at, |held| self.handovers.write_held(held))
    }
}

impl Handovers {
    /// The machine's, for a runner process whose own folder is `own_dir`.
    fn of(own_dir: &std::path::Path) -> Self {
        let state = match own_dir.parent() {
            Some(instances) if instances.file_name().is_some_and(|n| n == "instances") => instances.parent().unwrap_or(own_dir),
            _ => own_dir,
        };
        Self { path: state.join("handovers-taken.json"), decided: state.join("handovers-decided.json"), unwritten: Mutex::new(HashMap::new()) }
    }

    /// The machine's hand-overs, this process's (and this thread's) alone until what's returned is
    /// dropped.
    fn locked(&self) -> std::io::Result<Locked<'_>> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // One process at a time: blue/green's two may both take one over, and a machine's newer
        // processes may each be handed one.
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.path.with_extension("lock"))?;
        lock.lock()?;
        Ok(Locked { handovers: self, _lock: lock })
    }

    fn read(&self) -> std::io::Result<HashMap<String, (u64, i64)>> {
        match std::fs::read(&self.path) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(e),
        }
    }

    /// The epoch session `id` was last taken over at on this machine: none if never.
    fn taken(&self, id: &str) -> std::io::Result<Option<u64>> {
        let held = self.unwritten.lock().get(id).map(|(epoch, _)| *epoch);
        match self.read() {
            Ok(all) => Ok(all.get(id).map(|(epoch, _)| *epoch).max(held)),
            Err(_) if held.is_some() => Ok(held),
            Err(e) => Err(e),
        }
    }

    /// Session `id` taken over on this machine at `epoch`, at `at`: written with any not written
    /// before. Not written, it's still known here.
    fn note(&self, id: &str, epoch: u64, at: i64) -> std::io::Result<()> {
        // The machine's lock first, then what this process holds, as every path takes them (the
        // twentieth adversarial check's: the other way round, a take holding the lock would wait for
        // this note, and this note for the lock).
        match self.locked() {
            Ok(locked) => locked.note(id, epoch, at),
            Err(e) => self.note_by(id, epoch, at, |_| Err(e)),
        }
    }

    /// [`Handovers::note`], written by `write`.
    fn note_by(&self, id: &str, epoch: u64, at: i64, write: impl FnOnce(&HashMap<String, (u64, i64)>) -> std::io::Result<()>) -> std::io::Result<()> {
        let mut held = self.unwritten.lock();
        let was = held.get(id).map_or(0, |(e, _)| *e);
        held.insert(id.to_owned(), (epoch.max(was), at));
        // While its writes fail, its newest [`HANDOVERS_MAX`] are what's kept here, as in the file
        // (the twelfth adversarial check's): one more at a time, the oldest goes.
        if held.len() > HANDOVERS_MAX
            && let Some(oldest) = held.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone())
        {
            held.remove(&oldest);
        }
        write(&held)?;
        held.clear();
        Ok(())
    }

    /// `new` written into the machine's hand-overs, their lock held.
    fn write_held(&self, new: &HashMap<String, (u64, i64)>) -> std::io::Result<()> {
        let mut all = self.read()?;
        for (id, (epoch, at)) in new {
            let was = all.get(id).map_or(0, |(e, _)| *e);
            all.insert(id.clone(), ((*epoch).max(was), *at));
        }
        if all.len() > HANDOVERS_MAX {
            let mut by_age: Vec<(String, i64)> = all.iter().map(|(k, (_, at))| (k.clone(), *at)).collect();
            by_age.sort_by_key(|(_, at)| *at);
            for (k, _) in by_age.into_iter().take(all.len().saturating_sub(HANDOVERS_MAX)) {
                all.remove(&k);
            }
        }
        let json = serde_json::to_vec(&all).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        crate::util::write_secret(&self.path, &json, 0o600)?;
        // Its new name lasts too: a power loss after it keeps the note.
        self.path.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir)
    }
}

/// What a session's hand-over or move hears when its host has gone (CP-T3.2): it stays, as its
/// inbox's ids can't go with it.
const HOST_GONE: &str = "this runner's host of its sessions is gone, so it stays here";

/// A session's depth starts where its own was, kept with its state (a restart, an upgrade's
/// handover, a move): never another session's, as how a person works with one says nothing of
/// another (W20 learned depth). One that never learned starts from its own waiting senders.
fn seed_learned(input: &super::admission::Input, depth: Option<usize>) {
    if let Some(depth) = depth { let _ = input.controller.lock().seed(depth); }
}

/// What kiln says first to a session whose turn an unplanned restart cut short (`s.cut == true`).
/// Clean quiesced handovers and graceful shutdowns finish turns first (`s.cut == false`), so they
/// never inject this prompt.
const CUT_BY_RESTART: &str = "kiln restarted on this machine part-way through your last turn, which stopped it. Pick up where you left off.";

pub struct Host {
    /// Its sessions' byte authorities, one each (W20): none takes another's room.
    input_budgets: super::admission::SessionBudgets,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    sink: Sink,
    /// What its sessions are held to, who's at work and who waits for room ([`Room`]): its most
    /// at work at once can change as it runs (`super::limit`).
    room: Mutex<Room>,
    file: Option<PathBuf>,
    /// Serializes active-record snapshots and their atomic writes. Archive/restore ACKs must
    /// observe a successful, synced write, never an overlapping older snapshot.
    record_write: Mutex<()>,
    /// One archive/restore transition per session, held across awaits. Ordinary End refuses
    /// a concurrent transition rather than removing a just-restored or half-archived session.
    archive_ops: Mutex<HashMap<String, Arc<futures::lock::Mutex<()>>>>,
    restore_revisions: Mutex<HashMap<String, String>>,
    dirty: AtomicBool,
    /// What the sessions' harnesses run is being looked at (`watch`).
    watching: AtomicBool,
    me: Weak<Host>,
    /// Where files attached to messages are kept, one directory per session.
    files_dir: PathBuf,
    /// Files received (whole), by file id.
    received: Mutex<HashMap<String, PathBuf>>,
    received_changed: crate::rt::Changed,
    clock: Arc<dyn Clock>,
    /// Looks the watch has taken, and records written: told to `changed`'s listeners.
    looks: AtomicU64,
    saves: AtomicU64,
    /// Where its looks and record writes are counted for /metrics (kiln's, `metrics::agents()`).
    metrics: &'static crate::metrics::AgentMetrics,
    /// Told after each look and each record written (`crate::rt::Changed`, no lock; goal 5, plan 01a1a59c2aae, its top
    /// goal: it was an event-listener `Event`, its list behind a `Mutex`).
    changed: crate::rt::Changed,
    /// Its sessions' inboxes (CP-T3.2): none without their records (`KILN_INBOX` off, or they
    /// couldn't be opened), and messages then go on as they come, unchecked.
    owner_fences: Arc<inbox::fencing::Fences>,
    inbox: Option<Arc<Inbox>>,
    /// What waits in each session's own journal here to be handed to it ([`routed::Waiting`]).
    waiting: Mutex<HashMap<String, routed::Waiting>>,
    /// What the server last said it holds for each session in its own custody ([`routed::ServerMail`]).
    server_mail: Mutex<routed::ServerMail>,
    /// Each session's lane: a high-priority control queue (stops, approvals, effort/model/mode
    /// changes) that preempts queued prompts/mail bursts on the data queue, plus a completion
    /// handle. Each is a lock-free queue (goal 5, plan 01a1a59c2aae).
    lanes: Mutex<HashMap<String, SessionLane>>,
    /// Lanes on their way out, each done once what it holds is done: a session's next lane waits for
    /// its last (a session taken back right after it went: its fence first, then its opening).
    ending: Mutex<HashMap<String, crate::memory::queue::Receiver<()>>>,
    /// It took its sessions over from the runner process it upgrades (blue/green) and isn't
    /// promoted yet: that one takes them back if it never is, so this one takes no messages till
    /// then (each refused `moved`, and sent again).
    held: AtomicBool,
    /// Set by [`Host::move_out_signing`] once active sessions are detached for blue/green handover:
    /// prevents any pre-armed or newly scheduled `mark_dirty()` timer from overwriting `harness.json`
    /// with `[]` before green promotes (cleared if a session is later opened/re-adopted here).
    handed_over: AtomicBool,
    /// The hand-overs this machine took (CP-T3.2), kept for every runner process of it: none
    /// without a record file.
    handovers: Option<Handovers>,
    /// Where this machine holds isolated agents' harnesses, microVMs of their own (kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 17, `crate::sandbox::microvm`): none where its kiln
    /// carries no microVM runtime, and then it holds no isolated agent.
    microvm: Mutex<Option<Arc<crate::sandbox::Microvms>>>,
    /// Where this machine keeps its persons' harness homes, one per person and harness
    /// (`<state>/homes`, `super::isolated::home::root` of kiln's state, which outlives a runner's
    /// instances), as an isolated launch reads what its session uses
    /// (`crate::sandbox::isolated::reach_of`): as its maker keeps them ([`Host::keep_homes`]), none
    /// till then.
    homes: std::sync::OnceLock<PathBuf>,
    /// Local conversation store source (for durable `is_closed_committed` checks during handover/rollback).
    convo: std::sync::OnceLock<crate::convo::inbox::Source>,
    /// Per-host automatic harness recovery toggle (`[agent] auto_recover` / `KILN_AGENT_AUTO_RECOVER`).
    /// Scoped per `Host` so independent hubs/hosts in one process never clobber one another.
    auto_recover: AtomicBool,
}

/// Per-session lane handles: priority control commands take `high` and preempt `data`.
struct SessionLane {
    high: crate::memory::queue::Sender<Lane>,
    data: crate::memory::queue::Sender<Lane>,
    ended: crate::memory::queue::Receiver<()>,
}

/// Most of what waits in one session's lane: past it, what's sent is refused (a message, `Full`).
pub const LANE: usize = 1024;

/// Capacity of each session's priority control channel (stops, approvals, settings changes).
const CONTROL_LANE: usize = 256;

impl crate::memory::room::ShareFollower for Host {
    fn resize(&self, bytes: usize) { self.set_input_budget(bytes); }
}

/// The runtime's shard that owns agent session `id` (`super::copies::owner_of` of the shards a fan has session loops for):
/// where its tasks run (its harness's drive, its lane) and where its frames are taken (a runner's session loop,
/// `crate::wire::fan`; the server's copy of it, `super::copies`), so a frame for it crosses no other thread on its way to
/// it (runner-fan). They ran wherever its opening ran: every session of a runner on its loop's shard.
pub fn owner_shard(id: &str) -> usize {
    super::copies::owner_of(id, crate::wire::fan::shards())
}

/// Longest a move waits for what its sessions' lanes hold to be done before it reads what their
/// inboxes took: a lane can wait on a sink nobody drains while its runner hands its sessions over.
const SETTLE_WAIT: Duration = Duration::from_secs(10);

/// What goes down a session's lane.
enum Lane {
    /// The session is here at `epoch`: the ids of the messages it brought from where it was taken in
    /// ([`Inbox::bring`]), and its inbox opened; `back`: taken back by this host at the epoch it left
    /// at (its inbox's fence lifted).
    Open { epoch: u64, back: bool },
    ReplayFounded(u64),
    /// A command or a message for it, sent for `epoch`; `at`: when it was handed to the lane, for its wait there
    /// (`crate::route_latency::InLeg::ToSession`; runner-fan).
    Cmd { c: Box<Command>, epoch: Option<u64>, at: std::time::Instant },
    /// A message for it, sent for `epoch`, that this machine couldn't read, its id `message` read:
    /// its inbox says what became of it ([`unread_message`]); `why`, as it's said.
    Unread { message: String, epoch: Option<u64>, why: String },
    /// Everything before it is done.
    Mark(futures::channel::oneshot::Sender<()>),
    /// It went on elsewhere from `epoch`, the epoch it was at here: its inbox here takes nothing
    /// more for it.
    Fence { epoch: u64, handover: bool },
    /// It ended for good: its inbox goes.
    Forget,
    /// A message routed to it (docs/sends.md, "Routed to its session"), sent for `epoch`, with its route: taken into
    /// custody by its own inbox, and handed to it as its admission allows ([`Host::take_routed`]).
    Routed { c: Box<Command>, epoch: Option<u64>, at: std::time::Instant, route: Box<super::route::Route>, reply: routed::Reply },
    /// Its room changed while messages wait in its own journal here: those it has room for now are handed to it
    /// ([`Host::admit_waiting`]).
    Admit,
}

/// Largest file a message can carry.
pub const ATTACHMENT_MAX: u64 = 25 << 20;
/// Largest package of a session going on here from the server's store (its whole transcript).
pub const PACKAGE_MAX: u64 = 1 << 30;

impl Host {
    pub fn new(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits) -> Arc<Self> {
        Self::with_clock(sink, file, limits, crate::rt::clock())
    }

    pub(crate) async fn legacy_recovery_pending(&self, id: &str, from: u64, to: u64) -> Result<bool, inbox::PromotionError> {
        if let Some(session) = self.get(id) { return Ok(session.core.lock().input.as_ref().is_some_and(|input| input.controller.lock().promoting_epoch(from, to))); }
        let host = self.me.upgrade().ok_or_else(|| inbox::PromotionError::Storage { why: HOST_GONE.into() })?;
        let id = id.to_owned();
        crate::rt::blocking(move || host.legacy_fence_epochs(&id)).await.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?.map(|epochs| epochs == Some((from, to))).map_err(|why| inbox::PromotionError::Storage { why })
    }
    pub(crate) async fn legacy_promotion(&self, id: &str) -> Result<Option<inbox::Promotion>, inbox::PromotionError> {
        self.inbox.as_ref().ok_or_else(|| inbox::PromotionError::Storage { why: "source journal is unavailable".into() })?.promotion(id).await
    }

    pub(crate) async fn legacy_promotion_next(&self, after: Option<String>) -> Result<Option<(String, inbox::Promotion)>, inbox::PromotionError> {
        self.inbox.as_ref().ok_or_else(|| inbox::PromotionError::Storage { why: "source journal is unavailable".into() })?.promotion_next(after).await
    }

    pub(crate) async fn prepare_legacy_promotion(&self, id: &str, from: u64, to: u64, proof: crate::runner::custody::LegacyProof) -> Result<(), inbox::PromotionError> {
        proof.validate(id, from, to).map_err(|why| inbox::PromotionError::Invalid { why })?;
        let host = self.me.upgrade().ok_or_else(|| inbox::PromotionError::Storage { why: HOST_GONE.into() })?;
        let session = id.to_owned();
        crate::rt::blocking(move || host.persist_legacy_fence(&session, from, to)).await.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?.map_err(|why| inbox::PromotionError::Storage { why })?;
        let input = self.get(id).and_then(|session| session.core.lock().input.clone());
        self.inbox.as_ref().ok_or_else(|| inbox::PromotionError::Storage { why: "source journal is unavailable".into() })?.prepare_promotion(id, from, to, proof, &self.input_budgets.budget(), input.as_ref()).await?;
        self.wake_legacy_promotion(id).await
    }

    pub(crate) async fn promote_legacy(&self, id: &str, to: u64) -> Result<(), inbox::PromotionError> {
        let promotion = self.legacy_promotion(id).await?.ok_or(inbox::PromotionError::Stale)?;
        if promotion.to_epoch != to { return Err(inbox::PromotionError::Stale); }
        if promotion.phase == inbox::PromotionPhase::AwaitingPromotion {
            let input = self.get(id).and_then(|session| session.core.lock().input.clone());
            self.inbox.as_ref().ok_or(inbox::PromotionError::Stale)?.advance_promotion(id, to, inbox::PromotionPhase::AwaitingCertificate, &self.input_budgets.budget(), input.as_ref()).await?;
        }
        self.wake_legacy_promotion(id).await
    }

    pub(crate) async fn certify_legacy(&self, id: &str, to: u64) -> Result<(), inbox::PromotionError> {
        let promotion = self.legacy_promotion(id).await?.ok_or(inbox::PromotionError::Stale)?;
        if promotion.to_epoch != to { return Err(inbox::PromotionError::Stale); }
        crate::runner::custody::legacy_certificate_ready(id, to, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        if promotion.phase == inbox::PromotionPhase::AwaitingPromotion { return Err(inbox::PromotionError::WaitingForCertificate { why: "the destination has not been promoted".into() }); }
        if self.get(id).is_none() {
            let host = self.me.upgrade().ok_or_else(|| inbox::PromotionError::Storage { why: HOST_GONE.into() })?;
            let session = id.to_owned();
            crate::rt::blocking(move || host.recover_legacy_owner(&session, &promotion)).await.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })??;
        }
        self.wake_legacy_promotion(id).await
    }

    async fn wake_legacy_promotion(&self, id: &str) -> Result<(), inbox::PromotionError> {
        let promotion = self.legacy_promotion(id).await?.ok_or(inbox::PromotionError::Stale)?;
        crate::runner::custody::legacy_waiting(id, &promotion).map_err(|why| inbox::PromotionError::Invalid { why })?;
        if let Some(session) = self.get(id) { session.promotion_changed().await.map_err(|why| inbox::PromotionError::Storage { why })?; }
        Ok(())
    }

    fn recover_legacy_owner(&self, id: &str, promotion: &inbox::Promotion) -> Result<(), inbox::PromotionError> {
        if self.get(id).is_some() { return Ok(()); }
        let mut saved = self.native_active_record(id).map_err(|why| inbox::PromotionError::Storage { why })?;
        if (promotion.phase == inbox::PromotionPhase::Active && saved.epoch != promotion.to_epoch) || (saved.epoch != promotion.from_epoch && saved.epoch != promotion.to_epoch) { return Err(inbox::PromotionError::Stale); }
        crate::runner::custody::legacy_certificate_ready(id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        if let Some(harness) = &saved.harness {
            let actual = super::survivors::alive(std::slice::from_ref(harness));
            super::survivors::stop(&actual.iter().map(|run| run.pid).collect::<Vec<_>>());
        }
        saved.manual_resume = true; saved.cut = false; saved.spec.prompt = None;
        self.open_record(saved, None, Vec::new(), u64::try_from(self.clock.unix_ms().max(0)).unwrap_or(0) / 1000, false).map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?;
        if let Some(session) = self.get(id) { session.core.lock().upsert("legacy-native-uncertain", None, super::model::Body::Notice { level: super::model::Level::Warn, text: "The runner restarted during legacy ownership promotion. Existing originals and provider-flight debt are retained. The native result is uncertain; review it before resuming.".into() }); }
        Ok(())
    }

    async fn finish_legacy_promotion(&self, session: &Session, input: &super::admission::Input, from: u64, to: u64) -> Result<(), inbox::PromotionError> {
        let host = self.me.upgrade().ok_or_else(|| inbox::PromotionError::Storage { why: HOST_GONE.into() })?;
        let id = session.id.clone();
        crate::rt::blocking(move || { host.save_checked().map_err(|error| error.to_string())?; host.clear_legacy_fence(&id, from, to) }).await.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?.map_err(|why| inbox::PromotionError::Storage { why })?;
        input.inbox.retire_promotion(&session.id, to, &self.input_budgets.budget(), Some(input)).await?;
        // No await between durable retirement and opening this exact controller's gate.
        crate::runner::custody::legacy_completed(&session.id, to);
        {
            let mut controller = input.controller.lock();
            controller.complete_legacy_reconciliation().map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?;
            controller.activate_legacy_epoch(from, to).map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?;
        }
        let capacity = input.controller.lock().capacity(); session.mail_flow(super::admission::FlowEvent::Capacity { capacity });
        Ok(())
    }

    pub(super) async fn reconcile_legacy_owner(&self, session: &Session) -> Result<(), inbox::PromotionError> {
        let Some(input) = session.core.lock().input.clone() else { return Ok(()) };
        let Some(promotion) = input.inbox.promotion(&session.id).await? else { return Ok(()) };
        if promotion.phase == inbox::PromotionPhase::Active || !input.controller.lock().promoting_epoch(promotion.from_epoch, promotion.to_epoch) { return Ok(()) }
        self.settled(&session.id).await;
        input.observe_physical();
        if promotion.phase == inbox::PromotionPhase::Rebinding {
            crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
            return self.rebind_legacy_owner(session, &input, &promotion).await;
        }
        if session.epoch() != promotion.from_epoch || input.controller.lock().capacity().epoch != promotion.from_epoch { return Err(inbox::PromotionError::Stale); }
        self.reconcile_legacy_mail(session, &input, LegacyReconciliation::Debt { from: promotion.from_epoch, to: promotion.to_epoch }).await?;
        if promotion.phase == inbox::PromotionPhase::AwaitingPromotion { return Ok(()) }
        crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        self.reconcile_legacy_mail(session, &input, LegacyReconciliation::Journal).await
    }

    async fn rebind_legacy_owner(&self, session: &Session, input: &super::admission::Input, promotion: &inbox::Promotion) -> Result<(), inbox::PromotionError> {
        let mut after = None;
        while let Some((cursor, pending)) = input.inbox.pending_next(&session.id, after).await? {
            if !matches!(pending.origin, inbox::Origin::LegacyRetained | inbox::Origin::LegacyOpaque) || pending.lease.token.is_some() { return Err(inbox::PromotionError::Invalid { why: "legacy journal custody changed".into() }); }
            if pending.lease.epoch != promotion.from_epoch && pending.lease.epoch != promotion.to_epoch { return Err(inbox::PromotionError::Stale); }
            if pending.disposition.is_none() { input.controller.lock().restore_legacy_debt(pending.lease, promotion.from_epoch, promotion.to_epoch).map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?; }
            after = Some(cursor);
        }
        input.observe_physical();
        let mut conflict = None;
        loop {
            match input.inbox.rebind_promotion_step(&session.id, input).await {
                Ok(inbox::promotion::RebindStep::Row) => conflict = None,
                Ok(inbox::promotion::RebindStep::Complete) => break,
                Err(inbox::PromotionError::Conflict { revision }) if conflict.is_none_or(|prior| revision > prior) => conflict = Some(revision),
                Err(error) => return Err(error),
            }
        }
        {
            let mut core = session.core.lock();
            input.controller.lock().rebind_legacy_epoch(promotion.from_epoch, promotion.to_epoch).map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?;
            core.state.epoch = promotion.to_epoch;
            core.touch_state();
        }
        let mut after = None;
        while let Some((cursor, pending)) = input.inbox.pending_next(&session.id, after).await? {
            if pending.lease.epoch != promotion.to_epoch || pending.lease.token.is_some() || !matches!(pending.origin, inbox::Origin::LegacyRetained | inbox::Origin::LegacyOpaque) { return Err(inbox::PromotionError::Invalid { why: "legacy journal custody changed".into() }); }
            if pending.disposition.is_none() { input.controller.lock().restore(pending.lease).map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?; }
            after = Some(cursor);
        }
        Ok(())
    }

    pub(super) async fn progress_legacy_promotion(&self, session: &Session) -> Result<(), inbox::PromotionError> {
        let input = session.core.lock().input.clone().ok_or_else(|| inbox::PromotionError::Storage { why: "legacy owner input is not initialized".into() })?;
        let (revision, promotion) = input.inbox.promotion_snapshot(&session.id).await?;
        input.promotion_cursor.fetch_max(revision, Ordering::AcqRel);
        input.promotion_head.store(revision, Ordering::Release);
        let Some(promotion) = promotion else {
            let epochs = input.controller.lock().promoting_epochs();
            if let Some((from, to)) = epochs {
                if session.epoch() != to || input.inbox.epoch(&session.id).await? != Some((to, false)) { return Err(inbox::PromotionError::Stale); }
                return self.finish_legacy_promotion(session, &input, from, to).await;
            }
            return Ok(());
        };
        if promotion.phase == inbox::PromotionPhase::Active {
            if session.epoch() != promotion.to_epoch || input.controller.lock().capacity().epoch != promotion.to_epoch { return Err(inbox::PromotionError::Stale); }
            crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
            return self.finish_legacy_promotion(session, &input, promotion.from_epoch, promotion.to_epoch).await;
        }
        input.controller.lock().begin_legacy_epoch(promotion.from_epoch, promotion.to_epoch).map_err(|error| inbox::PromotionError::Invalid { why: format!("{error:?}") })?;
        if promotion.phase == inbox::PromotionPhase::AwaitingPromotion {
            let capacity = input.controller.lock().capacity(); session.mail_flow(super::admission::FlowEvent::Capacity { capacity }); return Ok(());
        }
        crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        self.settled(&session.id).await;
        if promotion.phase == inbox::PromotionPhase::AwaitingCertificate {
            input.inbox.advance_promotion(&session.id, promotion.to_epoch, inbox::PromotionPhase::Rebinding, &self.input_budgets.budget(), Some(&input)).await?;
        }
        self.rebind_legacy_owner(session, &input, &promotion).await?;
        let host = self.me.upgrade().ok_or_else(|| inbox::PromotionError::Storage { why: HOST_GONE.into() })?;
        crate::rt::blocking(move || host.save_checked()).await.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?.map_err(|error| inbox::PromotionError::Storage { why: error.to_string() })?;
        crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        input.inbox.advance_promotion(&session.id, promotion.to_epoch, inbox::PromotionPhase::Active, &self.input_budgets.budget(), Some(&input)).await?;
        crate::runner::custody::legacy_certificate_ready(&session.id, promotion.to_epoch, &promotion.proof).map_err(|why| inbox::PromotionError::WaitingForCertificate { why })?;
        self.finish_legacy_promotion(session, &input, promotion.from_epoch, promotion.to_epoch).await
    }

    /// A host whose time is `clock`'s, its sessions' inboxes keeping their records beside its own
    /// record of them.
    pub fn with_clock(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>) -> Arc<Self> {
        Self::counting_into(sink, file, limits, clock, crate::metrics::agents())
    }

    /// A host whose time is `clock`'s, its looks and record writes counted into `metrics`, its
    /// sessions' inboxes keeping their records beside its own record of them.
    pub fn counting_into(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>, metrics: &'static crate::metrics::AgentMetrics) -> Arc<Self> {
        let records = file.as_ref().and_then(|f| f.parent()).and_then(open_records);
        Self::build(sink, file, limits, clock, records, metrics, crate::memory::room::server())
    }

    /// A host whose sessions' inboxes and journals are kept in its machine's conversation store (`store`: the runner's,
    /// held for its sessions' updates, or the server's own), beside their conversations and fed with them
    /// ([`crate::convo::inbox`]; Ada, 2026-11-20). Its records file from before, beside its record of its sessions, is
    /// brought into the store once. None: as [`Host::counting_into`] (the store is off here).
    pub fn keeping_in(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>, store: Option<crate::convo::inbox::Source>) -> Arc<Self> {
        let Some(store) = store else { return Self::counting_into(sink, file, limits, clock, crate::metrics::agents()) };
        let convo_ref = match &store {
            crate::convo::inbox::Source::Held(h) => crate::convo::inbox::Source::Held(h.clone()),
            crate::convo::inbox::Source::Store(st) => crate::convo::inbox::Source::Store(st.clone()),
        };
        let records = inbox_records(file.as_ref().and_then(|f| f.parent()), store);
        let host = Self::build(sink, file, limits, clock, records, crate::metrics::agents(), crate::memory::room::server());
        let _ = host.convo.set(convo_ref);
        host
    }

    /// A host whose sessions' inboxes keep their records in `records` (none: no inboxes).
    pub fn with_records(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>, records: Option<Arc<dyn kiln_seams::Records>>) -> Arc<Self> {
        Self::build(sink, file, limits, clock, records, crate::metrics::agents(), crate::memory::room::server())
    }

    /// [`Self::with_records`], its sessions' input budgets resized by `shares` alone: a test that is its host's
    /// resource authority (`set_input_budget`), which no other host's resource event in the process resizes (the
    /// server's shares are the process's: each host built on them measures them again, `Shares::follow_input`).
    #[cfg(test)]
    pub(crate) fn with_records_following(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>, records: Option<Arc<dyn kiln_seams::Records>>, shares: &crate::memory::room::Shares) -> Arc<Self> {
        Self::build(sink, file, limits, clock, records, crate::metrics::agents(), shares)
    }

    fn build(sink: impl Into<Sink>, file: Option<PathBuf>, limits: Limits, clock: Arc<dyn Clock>, records: Option<Arc<dyn kiln_seams::Records>>, metrics: &'static crate::metrics::AgentMetrics, shares: &crate::memory::room::Shares) -> Arc<Self> {
        let sink: Sink = sink.into();
        // The models its harnesses' sessions list are kept beside its record of them.
        if let Some(dir) = file.as_ref().and_then(|f| f.parent()) {
            super::kinds::keep_models_in(dir.join("harness-models.json"));
        }
        #[cfg(not(test))]
        super::acp::warm_models();
        let files_dir = file.as_ref().and_then(|f| f.parent()).map_or_else(
            || std::env::temp_dir().join(format!("kiln-attachments-{}", crate::os::uid())),
            |d| d.join("attachments"),
        );
        let handovers = file.as_ref().and_then(|f| f.parent()).map(Handovers::of);
        let owner_fences=Arc::new(inbox::fencing::Fences::open(file.as_deref().map(inbox::fencing::Fences::location)));
        let host = Arc::new_cyclic(|me| Self {
            input_budgets: super::admission::SessionBudgets::default(),
            sessions: Mutex::new(HashMap::new()),
            sink,
            room: Mutex::new(Room { limits, ..Room::default() }),
            file,
            record_write: Mutex::new(()),
            archive_ops: Mutex::new(HashMap::new()),
            restore_revisions: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(false),
            watching: AtomicBool::new(false),
            me: me.clone(),
            files_dir,
            received: Mutex::new(HashMap::new()),
            received_changed: crate::rt::Changed::new(),
            clock,
            looks: AtomicU64::new(0),
            saves: AtomicU64::new(0),
            metrics,
            changed: crate::rt::Changed::new(),
            owner_fences:owner_fences.clone(),
            inbox: records.map(|r| Arc::new(Inbox::with_fences(r, inbox::Limits::default(),owner_fences))),
            waiting: Mutex::new(HashMap::new()),
            server_mail: Mutex::new(HashMap::new()),
            lanes: Mutex::new(HashMap::new()),
            ending: Mutex::new(HashMap::new()),
            held: AtomicBool::new(false),
            handed_over: AtomicBool::new(false),
            handovers,
            microvm: Mutex::new(crate::sandbox::microvm()),
            homes: std::sync::OnceLock::new(),
            convo: std::sync::OnceLock::new(),
            auto_recover: AtomicBool::new(true),
        });
        shares.follow_input(&host);
        host
    }

    /// Update this host's automatic harness recovery setting (`[agent] auto_recover`).
    pub fn set_auto_recover(&self, enabled: bool) {
        self.auto_recover.store(enabled, Ordering::Release);
    }

    /// Whether automatic harness recovery on unexpected exit is enabled for sessions on this host.
    pub fn auto_recover_enabled(&self) -> bool {
        self.auto_recover.load(Ordering::Acquire)
    }

    /// Keeps its persons' harness homes in `root` (`super::isolated::home::root` of kiln's state): the
    /// first it's given.
    pub fn keep_homes(&self, root: PathBuf) {
        let _ = self.homes.set(root);
    }

    /// Where this machine keeps its persons' harness homes (`<state>/homes`), if it keeps any.
    pub fn homes(&self) -> Option<&std::path::Path> {
        self.homes.get().map(PathBuf::as_path)
    }

    /// Where this machine holds isolated agents' harnesses (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
    /// step 17): its microVMs, where its kiln carries their runtime.
    pub fn microvm(&self) -> Option<Arc<crate::sandbox::Microvms>> {
        self.microvm.lock().clone()
    }

    /// Holds isolated agents' harnesses in `vms` from now on: the machine's microVMs as its runner holds them
    /// (`crate::sandbox::hold`, through Hex), or a test's stand-in.
    pub fn hold_isolated_in(&self, vms: impl Into<Arc<crate::sandbox::Microvms>>) {
        *self.microvm.lock() = Some(vms.into());
    }

    /// Takes no messages (`on`), or takes them again: a new build that takes its sessions over from
    /// the runner process it upgrades takes none until it's promoted, as that one takes them back
    /// (with what they'd taken) if it never is.
    pub fn hold(&self, on: bool) {
        self.held.store(on, Ordering::Release);
    }

    /// It takes no messages now ([`Host::hold`]).
    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    /// What sessions new to this machine are held to now.
    pub fn limits(&self) -> Limits {
        self.room.lock().limits
    }

    /// At most `n` of its sessions at work from now on (`super::limit`): those at work go on,
    /// however many are; raised, those waiting longest are told there may be room. Whether that
    /// changed it.
    pub fn set_max_sessions(&self, n: usize) -> bool {
        let (changed, wake) = {
            let mut r = self.room.lock();
            let changed = r.limits.per_machine != n;
            r.limits.per_machine = n;
            (changed, r.wakeable())
        };
        self.wake(wake);
        changed
    }

    /// How many of its sessions are at work, and how many wait for room (`super::limit`).
    pub fn room_counts(&self) -> (usize, usize) {
        let r = self.room.lock();
        (r.working.len(), r.waiting.len())
    }

    /// Whether session `id` may go to work now (`super::limit`): at work already, or room for one
    /// more with nobody waiting longer, it may, and it's at work from now on; else it waits in
    /// line, told when there may be room ([`Session::room`]).
    pub fn room_for(&self, id: &str) -> bool {
        self.room.lock().take(id)
    }

    /// How session `id` stands now, and whether anything waits to go to its harness: one at work
    /// no longer frees its place, one with nothing to go leaves the line, and those waiting longest
    /// are told there may be room.
    pub fn stands(&self, id: &str, work: session::Work, waits: bool) {
        let wake = {
            let mut r = self.room.lock();
            let mut moved = false;
            match work {
                session::Work::Yes => {
                    r.waiting.retain(|w| w != id);
                    r.working.insert(id.to_owned());
                }
                // Let go to work, it keeps its place till it's on a turn or isn't.
                session::Work::Starting => {}
                session::Work::No => moved = r.working.remove(id),
            }
            if work != session::Work::Yes && !waits {
                let before = r.waiting.len();
                r.waiting.retain(|w| w != id);
                moved |= r.waiting.len() != before;
            }
            if moved { r.wakeable() } else { Vec::new() }
        };
        self.wake(wake);
    }

    /// Session `id` is this machine's no longer (closed, gone on elsewhere): its place, and its
    /// place in line, go.
    fn leave(&self, id: &str) {
        let wake = {
            let mut r = self.room.lock();
            let freed = r.working.remove(id);
            let before = r.waiting.len();
            r.waiting.retain(|w| w != id);
            if freed || r.waiting.len() != before { r.wakeable() } else { Vec::new() }
        };
        self.wake(wake);
    }

    /// Tells sessions `ids` there may be room on this machine for them to go to work.
    fn wake(&self, ids: Vec<String>) {
        for id in ids {
            if let Some(s) = self.get(&id) {
                s.room();
            }
        }
    }

    /// Its sessions' inboxes, when it keeps them.
    pub fn inbox(&self) -> Option<&Arc<Inbox>> {
        self.inbox.as_ref()
    }

    /// Looks the watch has taken at what the harnesses run.
    pub fn looks(&self) -> u64 {
        self.looks.load(Ordering::Acquire)
    }

    /// Records of the sessions written (a write that failed isn't one).
    pub fn saves(&self) -> u64 {
        self.saves.load(Ordering::Acquire)
    }

    /// Completes once `holds` holds, looked at again after each look and each record written.
    pub async fn until(&self, holds: impl Fn(&Self) -> bool) {
        loop {
            let listener = self.changed.listen();
            if holds(self) {
                return;
            }
            listener.await;
        }
    }

    /// A piece of a file attached to a message for `session` (blocking; small writes).
    pub fn receive(&self, session: &str, file: &str, offset: u64, data: &[u8], done: bool) -> anyhow::Result<()> {
        use std::io::{Read as _, Seek as _, Write as _};
        let safe = |s: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') && !s.is_empty() && s.len() <= 64;
        if !safe(session) || !safe(file) {
            anyhow::bail!("bad file or session id");
        }
        if offset.saturating_add(data.len() as u64) > ATTACHMENT_MAX {
            anyhow::bail!("attachment too large");
        }
        let dir = self.files_dir.join(session).join("incoming");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(file);
        // A completed deterministic fid is immutable. Reconnect replay verifies the same range;
        // it must not truncate bytes already materialized or used by an accepted communication.
        if path.try_exists()? {
            let mut f = std::fs::File::open(&path)?;
            let size = f.metadata()?.len();
            let end = offset.checked_add(u64::try_from(data.len())?).ok_or_else(|| anyhow::anyhow!("attachment range overflow"))?;
            anyhow::ensure!(end <= size && (!done || end == size), "completed attachment retry changed its size");
            f.seek(std::io::SeekFrom::Start(offset))?;
            let mut expected = vec![0; data.len()];
            f.read_exact(&mut expected)?;
            anyhow::ensure!(expected == data, "completed attachment retry changed its bytes");
            return Ok(());
        }
        let partial = dir.join(format!("{file}.partial"));
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(offset == 0).open(&partial)?;
        anyhow::ensure!(offset <= f.metadata()?.len(), "attachment range has a gap");
        f.seek(std::io::SeekFrom::Start(offset))?;
        f.write_all(data)?;
        if done {
            f.sync_all()?;
            drop(f);
            std::fs::rename(&partial, &path)?;
            self.received.lock().insert(format!("{session}/{file}"), path);
            self.received_changed.notify();
        }
        Ok(())
    }

    /// A piece of the package of a session the server sends to go on here (it went on from the
    /// server's conversation store: its machine is gone). Blocking (small writes). The package,
    /// once its last piece is here.
    pub fn receive_package(&self, session: &str, offset: u64, data: &[u8], done: bool) -> anyhow::Result<Option<PathBuf>> {
        use std::io::{Seek as _, Write as _};
        if session.is_empty() || session.len() > 64 || !session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            anyhow::bail!("bad session id");
        }
        if offset.saturating_add(data.len() as u64) > PACKAGE_MAX {
            anyhow::bail!("a session package too large");
        }
        let dir = self.files_dir.join(session);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("package.json");
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(offset == 0).open(&path)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        f.write_all(data)?;
        Ok(done.then_some(path))
    }

    /// Take over the session in the package the server sent (`receive_package`). Blocking. Whether
    /// an older runner process of this machine handed it over (`super::handing`: this one says how
    /// it went), and how it went. `leaving`: this process hands everything to a new build of it,
    /// or retires after it: a hand-over isn't taken, as it would end with this process; the older
    /// one goes on with it, and is asked for it again once the new build has taken over.
    pub fn adopt_package(&self, path: &std::path::Path, leaving: bool) -> (bool, Result<(), String>) {
        let bytes = std::fs::read(path).map_err(|e| format!("the session's package: {e}"));
        let _ = std::fs::remove_file(path);
        let Ok(bytes) = bytes else { return (false, bytes.map(|_| ())) };
        let handover = super::moving::handed_over(&bytes);
        (handover, self.adopt_as(if handover { "an older kiln runner of this machine" } else { "the kiln server" }, &bytes, handover && leaving))
    }

    /// The server's word on a hand-over of session `id` to this machine's newer runner process
    /// (`Command::HandedOver`). The session waiting on it goes on, or lets go (it waits until it's
    /// known: `super::handing`). Heard with nothing waiting for it: taken, it lets go; refused,
    /// the fence its hand-over left lifts, unless the machine's record says a try at handing it over
    /// was taken over (this word an earlier try's: it lets go then); not known, it stays as it is. A
    /// session handing itself over now decides by itself ([`Host::settle`]).
    pub fn handed_over(&self, id: &str, error: Option<String>, unsure: bool, by_newest: bool) {
        if super::handing::answered(id, error.clone(), unsure, by_newest) || self.get(id).is_some_and(|s| s.is_moving()) {
            return;
        }
        match error {
            None => {
                if self.let_go(id) {
                    tracing::info!(session = %id, "this machine's newer runner process took the agent session over after all: let go of it here");
                }
            }
            // Not known still: it stays as it is.
            Some(_) if unsure => {}
            // It didn't, after all: its inbox, fenced while that wasn't known, takes messages here
            // again (CP-T3.2) — unless the machine's record says a newer process took it over.
            Some(_) => {
                if let (Some(h), Some(s)) = (self.me.upgrade(), self.get(id)) {
                    let (id, epoch) = (id.to_owned(), s.epoch());
                    crate::rt::spawn(async move {
                        let looked = Arc::clone(&h);
                        let at = id.clone();
                        match crate::rt::blocking(move || looked.taken_on_machine(&at, epoch)).await.map_err(|e| format!("{e:#}")).and_then(|r| r) {
                            Ok(true) => {
                                if h.let_go(&id) {
                                    tracing::info!(session = %id, "a word that a hand-over was refused came late, while this machine's record says a newer runner process took it over: let go of it here");
                                }
                                return;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                tracing::warn!(target: "kiln.sends", event = "unfence_failed", session = %id, error = %e, "a word that a hand-over was refused came late, and this machine's record of its hand-overs can't be read: its inbox stays fenced until it's handed over");
                                return;
                            }
                        }
                        if let Err(e) = h.moving_fence(&id, false).await {
                            tracing::warn!(target: "kiln.sends", event = "unfence_failed", session = %id, error = %e, "a session whose hand-over failed couldn't take messages again: its inbox stays fenced until it's handed over");
                        }
                    });
                }
            }
        }
    }

    /// The machine's decision on try `attempt` at handing session `id` to its newer runner process
    /// (CP-T3.2, the nineteenth adversarial check's): as whichever of its processes came first
    /// decided it; or, none yet and `take_back`, decided now, not taken over (this process goes on
    /// with it, and no process takes that try over after). None while it isn't decided, or where
    /// this host keeps no record of the machine's hand-overs (the server's word alone says then).
    /// Blocking.
    pub fn settle(&self, attempt: &str, id: &str, take_back: bool) -> Result<Option<Decided>, String> {
        let Some(h) = &self.handovers else { return Ok(None) };
        let locked = h.locked().map_err(|e| format!("this machine's record of its hand-overs: {e}"))?;
        match locked.decided(attempt).map_err(|e| format!("this machine's record of its hand-overs: {e}"))? {
            Some(how) => Ok(Some(how)),
            None if take_back => {
                let epoch = self.get(id).map_or(0, |s| s.epoch());
                locked.decide(attempt, id, Decided::Refused, epoch, self.clock.unix_ms()).map_err(|e| format!("this machine's record of its hand-overs: {e}"))?;
                Ok(Some(Decided::Refused))
            }
            None => Ok(None),
        }
    }

    /// Whether this machine's record says session `id`, here at `epoch`, was taken over by a newer
    /// runner process of it (a try at handing it over taken, or its note of the hand-overs it took).
    /// Blocking.
    fn taken_on_machine(&self, id: &str, epoch: u64) -> Result<bool, String> {
        let Some(h) = &self.handovers else { return Ok(false) };
        let locked = h.locked().map_err(|e| e.to_string())?;
        let decided = locked.taken_above(id, epoch).map_err(|e| e.to_string())?;
        Ok(decided || h.taken(id).map_err(|e| e.to_string())?.is_some_and(|at| at > epoch))
    }

    /// Session `id` went on on another machine since: its harness here stops, and this machine
    /// lets go of it (it isn't closed).
    pub fn let_go(&self, id: &str) -> bool {
        let s = self.get(id);
        if let Some(s) = &s {
            s.let_go();
        }
        s.is_some()
    }

    /// Completed input remains immutable on disk until its communication's custody ends. The
    /// deterministic path also resolves it after restart, without a parallel receipt cache.
    fn take_file(&self, session: &str, file: &str) -> Option<PathBuf> {
        if file.is_empty() || file.len() > 64 || !file.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { return None; }
        let path = self.received.lock().remove(&format!("{session}/{file}")).unwrap_or_else(|| self.files_dir.join(session).join("incoming").join(file));
        std::fs::symlink_metadata(&path).ok().filter(|metadata| metadata.is_file()).map(|_| path)
    }

    /// Transfer preparation waits on an actual completed immutable file, never on a name-only
    /// descriptor. The caller's existing operation deadline/cancellation bounds this future.
    pub async fn attachment_ready(&self, session: &str, file: &str, sha256: &str, size: u64) -> Result<PathBuf, String> {
        if session.is_empty() || session.len() > 64 || !session.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || file.is_empty() || file.len() > 64 || !file.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || sha256.len() != 64 || !sha256.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) || size > ATTACHMENT_MAX
        { return Err("invalid attachment transfer descriptor".into()); }
        let path = self.files_dir.join(session).join("incoming").join(file);
        loop {
            let completed = self.received_changed.listen();
            let probe = path.clone();
            let expected = sha256.to_owned();
            let verified = crate::rt::blocking(move || {
                use sha2::Digest as _;
                struct Hash(sha2::Sha256);
                impl std::io::Write for Hash {
                    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> { self.0.update(bytes); Ok(bytes.len()) }
                    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
                }
                let metadata = match std::fs::symlink_metadata(&probe) { Ok(metadata) => metadata, Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false), Err(error) => return Err(error) };
                if !metadata.is_file() || metadata.len() != size { return Err(std::io::Error::other("completed attachment size differs")); }
                let mut hash = Hash(sha2::Sha256::new());
                let copied = std::io::copy(&mut std::fs::File::open(&probe)?, &mut hash)?;
                if copied != size || hex::encode(hash.0.finalize()) != expected { return Err(std::io::Error::other("completed attachment digest differs")); }
                Ok(true)
            }).await.map_err(|_| "attachment verification worker is unavailable".to_owned())?.map_err(|_| "completed attachment could not be verified".to_owned())?;
            if verified { return Ok(path); }
            completed.await;
        }
    }

    /// Whether this host holds no agent session: a runner that handed everything to its new build
    /// retires only then, so a session the new build didn't take ends with it, never with no one.
    pub fn holds_none(&self) -> bool {
        self.sessions.lock().is_empty()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().get(id).cloned()
    }

    /// Whether this runner refuses run `req` before anything of it starts (kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 32): one an agent session here held in a microVM of its own
    /// asks for, as its client's process tells it or as the run names its agent (`KILN_REACH_AGENT`,
    /// either enough), runs in a microVM or not at all, never on a bare host, and no runner runs kiln's
    /// commands in a microVM yet. Unix alone, as its one caller is (`crate::reach::owned::run`).
    #[cfg(unix)]
    pub(crate) fn refuses_run(&self, req: &crate::reach::local::RunReq) -> Option<crate::reach::local::Refused> {
        let isolated = |s: &str| self.get(s).is_some_and(|s| s.spec.lock().isolation.is_some());
        req.asker.clone().into_iter().chain(crate::reach::keeper::agent_of(&req.env)).find(|s| isolated(s)).map(|session| crate::reach::local::Refused::Isolated { session })
    }

    /// Register under the same admission fence Archive holds, and sync ownership before launch.
    #[cfg(any(unix, test))]
    pub(crate) async fn begin_owned_reach(&self,agent:&str,req:&crate::reach::local::RunReq)->Result<(Arc<crate::reach::owned::Run>,crate::rt::Shutdown),String>{
        let operation=self.archive_lock(agent);let _admission=operation.lock().await;
        if self.archive_path(agent).is_ok_and(|path|path.exists()){return Err("the agent has an archive transition in progress; no new owned commands may start".into());}
        let session=self.get(agent).ok_or_else(||"the owning agent is no longer on this runner".to_owned())?;
        let host=self.me.upgrade().ok_or_else(||"the owning host ended".to_owned())?;
        let(run,stop)=crate::reach::owned::Run::new(&host,&session);
        session.owned_reach.lock().insert(run.id.clone(),run.clone());
        {let mut core=session.core.lock();core.owned_reach.insert(run.id.clone(),super::model::Task{id:run.id.clone(),kind:"reach".into(),class:Some("shell".into()),description:"Owned Reach command".into(),status:"pending".into(),background:true,command:Some(req.command.clone()),cwd:req.cwd.clone(),stoppable:true,..Default::default()});core.sync_owned_reach();}
        if let Err(error)=self.publish_owned(&session).await{
            session.owned_reach.lock().remove(&run.id);
            {let mut core=session.core.lock();core.owned_reach.remove(&run.id);core.state.tasks.retain(|t|t.id!=run.id);core.touch_state();}
            let _=session.publish_owned_change().await;
            return Err(format!("owned command was not launched because its ownership could not be saved: {error}"));
        }
        Ok((run,stop))
    }

    #[cfg(any(unix, test))]
    pub(crate) async fn publish_owned(&self,session:&Session)->Result<(),String>{
        self.persist_archive_transition().await?;
        // The session's driver is the single state publisher. Sending a snapshot taken
        // before the disk await could overwrite a newer native turn with stale Idle state.
        session.publish_owned_change().await
    }

    fn owned_controllers(&self,session:&Session)->Result<Vec<Arc<crate::reach::owned::Run>>,String>{
        let live:Vec<String>={let mut core=session.core.lock();core.sync_owned_reach();core.state.tasks.iter().filter(|t|t.id.starts_with(crate::reach::owned::PREFIX) && t.live()).map(|t|t.id.clone()).collect()};
        let controllers=session.owned_reach.lock();
        for task in live{
            if !controllers.contains_key(&task){return Err(format!("owned command {task} has no live controller after restart; its exit is unconfirmed"));}
        }
        // The controller inventory is authoritative even if a native adapter replaced its
        // visible task list. A requested kill is not evidence of an actual remote exit.
        Ok(controllers.values().cloned().collect())
    }

    /// Kill each owned Reach command and wait for its transport to confirm the exit (`crate::reach::owned::Run::wait`):
    /// no deadline of its own (attention plan 01a199e1b177752e84dad5dc990e6a15). A transport that ends without
    /// confirming one fails it, and the archive stays Stopping, durable and retried, until every exit is confirmed.
    async fn stop_owned_reach(&self,session:&Session)->Result<(),String>{
        let runs=self.owned_controllers(session)?;
        for run in &runs{run.stop();}
        for run in runs{
            run.wait().await.map_err(|why|format!("owned command {} has not confirmed exit ({why}); Archive is still pending",run.id))?;
        }
        Ok(())
    }

    /// Each session and its harness's process, where one runs (which agent a process is: a
    /// `kiln` command run by an agent's tool, `super::socket`). The sessions' own locks are taken
    /// after this host's is let go.
    pub fn harness_pids(&self) -> Vec<(String, Option<u32>)> {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        sessions.iter().map(|s| (s.id.clone(), *s.pid.lock())).collect()
    }

    pub(crate) fn session_ids(&self) -> Vec<String> { self.sessions.lock().keys().cloned().collect() }

    pub fn list(&self) -> Vec<Info> {
        let mut v: Vec<Info> = self.sessions.lock().values().map(|s| s.info()).collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        v
    }

    /// What each session's harness keeps as its record, for the conversation store to follow.
    /// The sessions' locks are taken after this host's is let go.
    pub fn record_sources(&self) -> Vec<crate::convo::record::Source> {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        sessions.iter().filter_map(|s| s.record_source()).collect()
    }

    /// CP-T3.2. Name delegation may precede normal process restore. Include the active
    /// record on disk, persisted transfer decisions and fences even when no process runs.
    pub(crate) fn historical_session_names(&self, names: &mut std::collections::BTreeSet<String>) -> anyhow::Result<()> {
        names.extend(self.session_ids());
        if let Some(file) = &self.file {
            Self::read_session_names(file, names)?;
            names.extend(self.native_restore_fences().map_err(anyhow::Error::msg)?);
        }
        if let Some(handovers) = &self.handovers {
            let held = handovers.locked()?;
            names.extend(handovers.read()?.into_keys());
            names.extend(held.decisions()?.into_values().map(|d| d.session));
            names.extend(handovers.unwritten.lock().keys().cloned());
        }
        Ok(())
    }

    pub(crate) fn read_session_names(file: &std::path::Path, names: &mut std::collections::BTreeSet<String>) -> anyhow::Result<()> {
        #[derive(serde::Deserialize)]
        struct SessionId { id: String }
        let file = match std::fs::File::open(file) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let saved: Vec<SessionId> = serde_json::from_reader(std::io::BufReader::new(file))?;
        names.extend(saved.into_iter().map(|s| s.id));
        Ok(())
    }

    pub fn inventory(&self) -> Inventory {
        let sessions: Vec<(String, Arc<Session>)> = self.sessions.lock().iter().map(|(id, s)| (id.clone(), Arc::clone(s))).collect();
        Inventory { epochs: sessions.iter().map(|(id, s)| (id.clone(), s.epoch())).collect(), sessions: sessions.into_iter().map(|(id, _)| id).collect(), kinds: super::kinds::offered() }
    }

    /// Sessions still working on something (an upgrade waits for these).
    pub fn busy(&self) -> usize {
        self.sessions.lock().values().filter(|s| matches!(s.core.lock().state.status, Status::Running | Status::Waiting)).count()
    }

    /// Start a session (`id` keeps a known one's identity, e.g. one the server named). A subagent
    /// opens as its parent runs here ([`Host::like_its_parent`]).
    pub fn open(&self, id: Option<String>, spec: Spec) -> anyhow::Result<Arc<Session>> {
        self.open_with_creation(id, spec).map(|(session, _)| session)
    }

    /// Report creation while holding the same locks that publish the session. A batch may
    /// compensate only the sessions it actually created (W20).
    pub(crate) fn open_with_creation(&self, id: Option<String>, spec: Spec) -> anyhow::Result<(Arc<Session>, bool)> {
        self.open_admitted(id, spec, false)
    }

    /// A forwarded placement that acquired its claim before launching must not charge it
    /// a second time when the provider is published.
    pub(crate) fn open_admitted(&self, id: Option<String>, spec: Spec, claim_held: bool) -> anyhow::Result<(Arc<Session>, bool)> {
        // Held in a microVM of its own or not at all (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
        // steps 17 and 32): a machine whose kiln carries no microVM runtime refuses an isolated
        // agent, never running it as a process.
        if spec.isolation.is_some() {
            if self.microvm().is_none() {
                anyhow::bail!("{}", crate::sandbox::NO_MICROVM);
            }
            // And only as kiln's balancer placed it: under the claim that holds its microVM's room here from its start to
            // its end, its measured use charged to it (step 32). One that came without one went round the balancer.
            if spec.claim.is_none() {
                anyhow::bail!("an isolated agent starts only under the claim kiln's balancer placed it with, which holds its microVM's room here, and none came with it (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32)");
            }
        }
        let spec = self.like_its_parent(spec);
        let claim = spec.claim.clone();
        let (s, created) = self.open_with_result(id, spec, None, None, Vec::new(), false, true, None)?;
        // Placed here by a runner's owner: its room is held while it runs, what it uses read from its
        // own group (AUDIT M4). An isolated one's microVM is charged from its group as its launch names
        // it (`crate::reach::place::vm_group`, steps 17 and 32).
        if created && !claim_held && let Some(c) = claim {
            hold_claim(c, crate::reach::place::Group::Session(s.id.clone()));
        }
        Ok((s, created))
    }

    /// A subagent (`Spec::subagent`) whose parent runs on this machine takes what only the machine
    /// knows of how its parent runs: the environment its parent was given (its shell's, or what a
    /// take-over found: `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, an API's address), so it has its parent's
    /// account and configuration, and, in its parent's harness, its parent's program. What its own
    /// spec says stays.
    fn like_its_parent(&self, mut spec: Spec) -> Spec {
        if !spec.subagent {
            return spec;
        }
        let Some(parent) = spec.parent.as_deref().and_then(|p| self.get(p)) else { return spec };
        let theirs = parent.spec.lock();
        if spec.env.is_empty() {
            spec.env.clone_from(&theirs.env);
        }
        if spec.program.is_none() && theirs.kind == spec.kind {
            spec.program.clone_from(&theirs.program);
        }
        drop(theirs);
        spec
    }

    /// Take over a session another runner handed this one (`super::moving`): its record where its
    /// harness here looks, then the session, under its own id, its timeline as it was. Blocking
    /// (writes the record). A hand-over taken over here before (sent again, its answer lost on the
    /// way back) is answered as taken, whatever became of the session since: it ended here, or went
    /// on elsewhere (CP-T3.2). Each refusal says it wasn't taken
    /// ([`crate::reach::node::NOT_TAKEN`]); but whether it was can't be said while this host's
    /// records can't be read, and the runner that handed it over asks again. A try at handing it over
    /// from an older runner process of this machine is decided once for the machine
    /// ([`Decided`]): taken over before where this process doesn't run it, it's answered
    /// [`TAKEN_ELSEWHERE`].
    pub fn adopt(&self, from: &str, data: &[u8]) -> Result<(), String> {
        self.adopt_as(from, data, false)
    }

    /// [`Host::adopt`]; `leaving`: this process hands everything to a new build of it, or retires
    /// after it, so a hand-over isn't taken here (it would end with this process), as the machine's
    /// record says (a try taken here before is answered so).
    fn adopt_as(&self, from: &str, data: &[u8], leaving: bool) -> Result<(), String> {
        self.take_over(from, data, leaving).map_err(|r| match r {
            Refused::NotTaken(why) => format!("{}{why}", crate::reach::node::NOT_TAKEN),
            Refused::Unsure(why) => why,
            Refused::Elsewhere(why) => format!("{TAKEN_ELSEWHERE}{why}"),
        })
    }

    fn move_authority(&self) -> Result<Option<Arc<crate::convo::raft::Manager>>, Refused> {
        match &self.inbox {
            Some(inbox) => inbox.session_authority().map_err(|e| Refused::Unsure(e.to_string())),
            None => Ok(None),
        }
    }

    fn take_over(&self, from: &str, data: &[u8], leaving: bool) -> Result<(), Refused> {
        // What came, read as every payload is (`crate::wire::payload`): its fields this build
        // doesn't know taken and counted.
        let read = std::str::from_utf8(data).map_err(|e| e.to_string()).and_then(|json| crate::wire::payload::<super::moving::Package>(crate::wire::unread::Wire::ServerPayload, "HarnessPackage", json).map_err(|e| e.to_string()));
        let pkg = match read {
            Ok(pkg) => pkg,
            Err(_) if leaving => return Err(Refused::NotTaken(LEAVING.into())),
            Err(e) => return Err(Refused::NotTaken(format!("the session from {from} is unreadable: {e}"))),
        };
        if pkg.version == super::moving::RAFT_STAGE {
            if leaving { return Err(Refused::NotTaken(LEAVING.into())); }
            return self.stage_raft_move(from, &pkg, data);
        }
        if !pkg.handover && self.move_authority()?.is_some_and(|m| m.status(&pkg.id).is_some()) {
            return Err(Refused::NotTaken("managed session requires a staged Raft transfer".into()));
        }
        self.take_over_package(from, pkg, leaving)
    }

    fn stage_raft_move(&self, from: &str, pkg: &super::moving::Package, data: &[u8]) -> Result<(), Refused> {
        use std::io::Write as _;
        pkg.verify_move(data).map_err(Refused::NotTaken)?;
        let stage = pkg.raft_move.as_ref().ok_or_else(|| Refused::NotTaken("missing Raft move metadata".into()))?;
        if crate::convo::inbox::session_ok(pkg.id.as_bytes()).is_none() || pkg.handover || !super::moving::takes(stage.format) {
            return Err(Refused::NotTaken("invalid native move package".into()));
        }
        let manager = self.move_authority()?.ok_or_else(|| Refused::NotTaken("destination has no session Raft manager".into()))?;
        let st = manager.status(&pkg.id).ok_or_else(|| Refused::NotTaken("destination has not joined the session group".into()))?;
        let epoch = pkg.state.epoch.checked_add(1).ok_or_else(|| Refused::NotTaken("session epoch overflow".into()))?;
        let on_source = (st.owner.as_ref() == Some(&stage.source) || (st.owner.is_none() && st.founded && !st.closed && !st.recovering))
            && st.leader_name.as_ref() == Some(&stage.source)
            && st.epoch == pkg.state.epoch;
        let already_moved = st.is_leader && st.owner.as_ref() == Some(&stage.target) && st.epoch == epoch && st.native_move_digest.as_ref() == Some(&stage.digest);
        if stage.target != st.node || (from != "the kiln server" && from != stage.source) || (!on_source && !already_moved) {
            return Err(Refused::NotTaken("destination cannot confirm the move's source and epoch".into()));
        }
        if on_source && stage.source == stage.target && self.get(&pkg.id).is_some_and(|s| !matches!(s.info().status, Status::Crashed | Status::Exited)) {
            return Err(Refused::NotTaken("the session already has a live provider on this runner".into()));
        }
        let path = self.files_dir.join(&pkg.id).join(format!("raft-move-{epoch}-{}.json", stage.digest));
        let from_server = from == "the kiln server";
        let keep = || -> anyhow::Result<()> {
            let dir = path.parent().ok_or_else(|| anyhow::anyhow!("missing native package directory"))?;
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(data)?;
            tmp.as_file().sync_all()?;
            match tmp.persist_noclobber(&path) {
                Ok(_) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    anyhow::ensure!(std::fs::read(&path)? == data, "another move has already staged different native state at this epoch");
                }
                Err(e) => return Err(e.error.into()),
            }
            if from_server {
                // Authenticated server-staged packages carry server-resolved `agentenv` and kept
                // `Agentfile` authority; write atomically (temp + sync + rename) and propagate I/O
                // errors so `resume_from_failover` never misclassifies a server-staged move.
                let marker = path.with_extension("server");
                let mut tmp_marker = tempfile::NamedTempFile::new_in(dir)?;
                tmp_marker.write_all(b"1")?;
                tmp_marker.as_file().sync_all()?;
                tmp_marker.persist(&marker).map_err(|e| e.error)?;
            }
            crate::blobs::chunks::sync_dir(dir)?;
            Ok(())
        };
        keep().map_err(|e| Refused::NotTaken(format!("staging native move: {e:#}")))
    }

    fn take_over_package(&self, from: &str, pkg: super::moving::Package, leaving: bool) -> Result<(), Refused> {
        // It goes on here an epoch up (`session::start_seeded`).
        let epoch = pkg.state.epoch.saturating_add(1);
        // One take at a time on the machine (CP-T3.2, the nineteenth adversarial check's): two of its
        // processes given one package (a try sent again, the newest gone meanwhile; a move's sent
        // again after a blue/green upgrade) take it over once, the second finding the first's note.
        // A try at handing it over from an older process of this machine is decided once besides,
        // by whichever of its processes comes first: decided, it's answered so; not, it's decided
        // here, written before it's said or acted on. Its record unreadable or unwritable now, it's
        // neither: that process asks again. A package that names no try (a move, or a process from
        // before) is taken over as before where the lock can't be had.
        let attempt = pkg.attempt.clone().filter(|_| pkg.handover);
        let unsure = |e: std::io::Error| Refused::Unsure(format!("how this machine's hand-overs went can't be read or written now: {e}"));
        let locked = match (&self.handovers, &attempt) {
            (None, _) => None,
            (Some(h), Some(_)) => Some(h.locked().map_err(unsure)?),
            (Some(h), None) => match h.locked() {
                Ok(locked) => Some(locked),
                Err(e) => {
                    tracing::warn!(target: "kiln.sends", event = "adopt_unlocked", session = %pkg.id, error = %e, "this machine's lock on its hand-overs couldn't be had: a session is taken over here without it");
                    None
                }
            },
        };
        if let (Some(locked), Some(attempt)) = (&locked, &attempt) {
            match locked.decided(attempt).map_err(unsure)? {
                Some(Decided::Taken) if self.get(&pkg.id).is_some_and(|s| s.epoch() >= epoch) => return Ok(()),
                Some(Decided::Taken) => return Err(Refused::Elsewhere("this try at handing it over was taken over before".into())),
                Some(Decided::Refused) => return Err(Refused::NotTaken("this try at handing it over was decided before: not taken over".into())),
                None => {}
            }
        }
        let id = pkg.id.clone();
        let taken = self.take_over_now(from, pkg, epoch, locked.as_ref(), attempt.as_deref(), leaving);
        // Not taken over, for good: whatever comes of this try after, from any process, says so.
        if let (Err(Refused::NotTaken(why)), Some(locked), Some(attempt)) = (&taken, &locked, &attempt)
            && let Err(e) = locked.decide(attempt, &id, Decided::Refused, epoch, self.clock.unix_ms())
        {
            return Err(Refused::Unsure(format!("{why}; and that it wasn't taken over couldn't be written down: {e}")));
        }
        taken
    }

    /// [`Host::take_over`], its try at handing it over (if it's one) not decided yet, with the
    /// machine's hand-overs `locked` (where they could be): `attempt`, the try, is written as taken
    /// before the session opens here (or it's answered as taken).
    fn take_over_now(&self, from: &str, pkg: super::moving::Package, epoch: u64, locked: Option<&Locked<'_>>, attempt: Option<&str>, leaving: bool) -> Result<(), Refused> {
        let taken = |id: &str| match (locked, attempt) {
            (Some(locked), Some(attempt)) => locked.decide(attempt, id, Decided::Taken, epoch, self.clock.unix_ms()).map_err(|e| Refused::Unsure(format!("that it was taken over couldn't be written down: {e}"))),
            _ => Ok(()),
        };
        // A local hand-over is answered as taken only by the process that runs it: the machine's
        // note of the hand-overs it took is every one of its processes', and another of them may
        // run it (or did, and it ended there), so the one that handed it over lets go without this
        // one becoming its holder.
        if pkg.handover && !self.get(&pkg.id).is_some_and(|s| s.epoch() >= epoch) && self.taken_before(&pkg.id, epoch)? {
            taken(&pkg.id)?;
            return Err(Refused::Elsewhere(format!("the machine's note says it went on at epoch {epoch} or later")));
        }
        if pkg.raft_move.is_none() && self.taken_before(&pkg.id, epoch)? {
            taken(&pkg.id)?;
            tracing::info!(target: "kiln.sends", event = "adopt_again", session = %pkg.id, from = %from, epoch, "a hand-over taken over here before, sent again: answered as taken");
            return Ok(());
        }
        // Leaving: not taken over here (it would end with this process), as written down for the try.
        if leaving {
            return Err(Refused::NotTaken(LEAVING.into()));
        }
        if !super::moving::takes(pkg.version) {
            return Err(Refused::NotTaken(format!("a session packed as version {} (this runner takes up to {})", pkg.version, super::moving::VERSION)));
        }
        let kind = Kind::get(&pkg.spec.kind).ok_or_else(|| Refused::NotTaken(format!("this runner doesn't know {}", pkg.spec.kind)))?;
        // A copy of it from before this hand-over (left behind here), whatever this machine has
        // installed: a sender trying again takes this answer as the session being here.
        if self.get(&pkg.id).is_some() {
            return Err(Refused::NotTaken(RUNS_HERE.into()));
        }
        // Its harness: isolated sessions require microVM runtime support here (never host CLI);
        // host sessions require the named program or harness binary on this machine.
        if pkg.spec.isolation.is_some() {
            if self.microvm().is_none() {
                return Err(Refused::NotTaken(crate::sandbox::NO_MICROVM.to_owned()));
            }
        } else if !pkg.spec.program.as_deref().map_or_else(|| kind.available(), |p| crate::os::which(p).is_some()) {
            return Err(Refused::NotTaken(format!("{} is not installed on this machine", kind.name)));
        }
        let mut pkg = pkg;
        // P0-1 (Blocker #9): untrusted peer runners never author `agentenv`, inline `Agentfile`
        // text, `build_secrets`, or `egress_ceiling` policy overrides; strip them unconditionally
        // when `!pkg.handover && from != "the kiln server"` so the target receives authoritative
        // secrets and policy exclusively from the kiln server.
        strip_untrusted_peer_spec(from, pkg.handover, &mut pkg.spec);
        let target_claim = if pkg.handover { None } else { pkg.spec.claim.clone() };
        // A workspace volume that moved here with it (K4): its mount re-placed under this machine's own place for
        // workspaces and its folder there, mounted as the session starts (`workspace::prepare`).
        let volume_here = crate::workspace::arrived_here(&mut pkg.spec);
        let mut cwd = session::resolve_cwd(pkg.spec.cwd.as_deref());
        // Its folder isn't here (it wasn't a repository kiln keeps in step): it works in home. A
        // worktree it brings is made once its repository's files are here.
        let mut note = None;
        if !volume_here && !std::path::Path::new(&cwd).is_dir() && pkg.worktree.is_none() {
            note = Some(format!("{cwd} isn't on this machine, so it works in the home folder"));
            cwd = session::resolve_cwd(None);
            pkg.spec.cwd = Some(cwd.clone());
        }
        let items = super::moving::install_in(&pkg, &cwd, self.homes()).map_err(Refused::NotTaken)?;
        // What its harness keeps for it in its home (its memories, tasks, plans, checkpoints), said
        // with the move.
        let said = super::moving::install_home_in_root(&pkg, &cwd, note.is_none(), self.homes());
        let note = note.into_iter().chain(said).reduce(|a, b| format!("{a}. {b}"));
        // Its repository's state, the files git ignores and its worktree, kept on disk until its
        // files are here (a restart keeps them too), readable by this user alone: they may hold
        // secrets.
        if let Some(g) = pkg.git.take() {
            let dir = self.files_dir.join(&pkg.id);
            let kept = super::moving::MovedGit { from: pkg.from.clone(), state: g, ignored: pkg.ignored.take(), worktree: pkg.worktree.take() };
            std::fs::create_dir_all(&dir).and_then(|()| super::moving::keep_private(&super::moving::moved_git(&dir), &serde_json::to_vec(&kept).unwrap_or_default())).map_err(|e| Refused::NotTaken(format!("keeping its repository's state: {e}")))?;
        }
        let id = pkg.id.clone();
        // What waited in its journal where it was (a resume from the server's store): taken again here once it's open.
        let waiting = std::mem::take(&mut pkg.waiting);
        // One this machine ran already (its older runner process handed it over) isn't new here:
        // it's never refused for the machine's limits.
        let new = !pkg.handover;
        // Its giver's signed hand-on goes on to the server, and this process's receipt waits for
        // its identity at the epoch it goes on at (docs/ci.md W27-R08).
        if let Some(h) = &pkg.hand_on {
            crate::runner::custody::took(&pkg.id, epoch, &pkg.events, h).map_err(Refused::NotTaken)?;
        }
        let seed = session::Seed { events: pkg.events, state: pkg.state, items, from: pkg.from, from_cwd: pkg.from_cwd, picks_up: pkg.picks_up, note, restored: false, synced: pkg.synced, local: pkg.handover };
        // Taken over, written so before anything of it runs here: no other process of the machine
        // takes this try over, and the one that handed it over doesn't go on with it.
        if pkg.raft_move.is_some() && !self.move_authority()?.is_some_and(|mgr| crate::agent::owns_session(&mgr, &id, epoch)) {
            return Err(Refused::NotTaken("Raft custody changed before native activation".into()));
        }
        taken(&id)?;
        let opened = self.open_seeded(Some(pkg.id), pkg.spec, Some(seed), None, kept_pairs(pkg.inbox, pkg.inbox_digests), false, new).map_err(|e| Refused::NotTaken(format!("{e:#}")))?;
        if let Some(claim) = target_claim {
            hold_claim(claim, crate::reach::place::Group::Session(opened.id.clone()));
        }
        self.take_carried(&id, waiting);
        // Its record written as it arrives, with the ids it brought until they're taken in: a
        // restart a moment later still has them (CP-T3.2).
        self.save_now();
        // Kept past its end here, and past this runner process (blue/green), so this hand-over
        // sent again is answered as taken.
        let noted = match (locked, &self.handovers) {
            (Some(locked), _) => locked.note(&id, epoch, self.clock.unix_ms()),
            (None, Some(h)) => h.note(&id, epoch, self.clock.unix_ms()),
            (None, None) => Ok(()),
        };
        if let Err(e) = noted {
            tracing::warn!(target: "kiln.sends", event = "adopt_unnoted", session = %id, error = %e, "a hand-over taken over couldn't be written down: this process still knows it, and writes it with the next; restarted first, it wouldn't know it (sent again after the session left, it would be taken over again)");
        }
        Ok(())
    }

    /// Session `id` was taken over here at `epoch` or later: it runs here so, or this machine's
    /// note of the hand-overs it took says it was (whatever became of it since). The note
    /// unreadable now, that can't be said.
    fn taken_before(&self, id: &str, epoch: u64) -> Result<bool, Refused> {
        if self.get(id).is_some_and(|s| s.epoch() >= epoch) {
            return Ok(true);
        }
        let Some(h) = &self.handovers else { return Ok(false) };
        match h.taken(id) {
            Ok(at) => Ok(at.is_some_and(|at| at >= epoch)),
            Err(e) => Err(Refused::Unsure(format!("whether it was taken over here before can't be read now: {e}"))),
        }
    }

    /// Let go of a session that went on on another machine: it is no longer this machine's, and it
    /// isn't closed (its viewers follow it there). Its inbox here takes nothing more for it.
    pub fn release(&self, id: &str) {
        let gone = self.sessions.lock().remove(id);
        if let Some(s) = &gone {
            free_claim(s.spec.lock().claim.clone());
        }
        self.end_lane(id, Lane::Fence { epoch: gone.as_ref().map_or(0, |s| s.epoch()), handover: false });
        self.leave(id);
        if gone.is_some()
            && let Err(e) = self.save_checked()
        {
            tracing::warn!(session = id, error = %e, "could not persist agent session record on release");
            self.mark_dirty();
        }
    }

    /// CP-T3.2. Close the old lane and stop the provider even if the inbox disk fails.
    /// Keep the intent through restart until both the inbox and the host record confirm it.
    pub async fn fence_stale_owner(&self, id: &str, new_epoch: u64) -> anyhow::Result<()> {
        let lock = self.archive_lock(id);
        let _one = lock.lock().await;
        let live = self.get(id).filter(|s| s.epoch() <= new_epoch);
        let inbox = self.inbox.clone();
        let previous = self.owner_fences.get(id);
        let Some(old) = live
            .as_ref()
            .map(|s| s.epoch())
            .or_else(|| previous.as_ref().filter(|p| !p.confirmed).map(|p| p.old))
        else {
            return Ok(());
        };
        let target = new_epoch.max(old);
        if live.is_some()
            && old == target
            && let Some(inbox) = &inbox
            && let Some(mgr) = inbox.session_authority().ok().flatten()
            && mgr
                .with_status(id, |s| {
                    s.founded && !s.recovering && s.epoch == old && s.owner.as_deref() == Some(&s.node) && (s.is_leader || s.execution_held)
                })
                .unwrap_or(false)
            && previous.is_none()
        {
            return Ok(());
        }
        if let Some(s) = &live {
            s.stop_taking();
        }
        let mut marker = {
            let mut lanes = self.lanes.lock();
            let marker = self.owner_fences.begin(id, old, target);
            self.end_lane_locked(
                &mut lanes,
                id,
                Lane::Fence {
                    epoch: old,
                    handover: false,
                },
            );
            marker
        };
        let provider_pid = live.as_ref().and_then(|s| *s.pid.lock()).filter(|pid| *pid > 1);
        if marker.provider.is_none() && let Some(pid) = provider_pid {
            let captured = live.as_ref().and_then(|s| s.ran.lock().0.as_ref().filter(|r| r.pid == pid).map(|r| r.started));
            let started = match captured {
                Some(started) => Some(started),
                None => crate::rt::blocking(move || crate::os::proc::started_at(pid)).await.ok().flatten(),
            };
            marker.provider = started.filter(|born| *born > 0).map(|born| (pid,born));
        }
        let save = |f: inbox::fencing::Fence| {
            let fences = self.owner_fences.clone();
            crate::rt::blocking(move || fences.save(&f))
        };
        let write = async {
            save(marker.clone()).await??;
            if !marker.confirmed {
                let inbox = inbox.as_ref().ok_or_else(|| anyhow::anyhow!("the session has no durable inbox"))?;
                inbox.fence_old_owner(id, old).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        let stop = async {
            if let Some(s) = &live { s.fence_and_wait().await?; }
            if let Some((pid, started)) = marker.provider {
                // A crash can interrupt the process supervisor. Positively match the saved
                // provider lifetime before stopping any survivor or allowing a replacement.
                crate::rt::blocking(move || {
                    let prior = super::survivors::Ran { pid, started, ppid: 0, command: String::new() };
                    if !super::survivors::alive(std::slice::from_ref(&prior)).is_empty() {
                        super::survivors::stop_tree(&prior);
                        anyhow::ensure!(super::survivors::alive(std::slice::from_ref(&prior)).is_empty(),
                            "old provider {pid} is still running");
                    }
                    Ok::<(), anyhow::Error>(())
                }).await??;
            }
            Ok::<(), anyhow::Error>(())
        };
        let (written, stopped) = futures::join!(write, stop);
        let result = async {
            written?;
            stopped?;
            if !marker.confirmed {
                let mut confirmed = marker.clone();
                confirmed.confirmed = true;
                save(confirmed).await??;
            }
            Ok::<(),anyhow::Error>(())
        }.await;
        if let Err(e) = &result {
            let mut info = marker.clone();
            info.cause = Some(format!("{e:#}"));
            if info.at == 0 {
                info.at = self.clock.unix_ms();
            }
            if let Some(s) = &live {
                info.seq = s.core.lock().events().next_back().map_or(0, |ev| ev.seq);
            }
            self.owner_fences.show(&info);
            if let Err(why) = save(info).await.and_then(|r| r) {
                tracing::warn!(session=%id,error=%why,"could not persist the fence diagnostic; admission remains closed");
            }
            crate::metrics::convo_raft().owner_fence_failures.inc();
            tracing::error!(session=%id,old_epoch=old,target_epoch=target,error=%format!("{e:#}"),"durable inbox fence failed; local admission remains closed");
            if let Some(s) = &live {
                s.core.lock().upsert(&format!("owner-fence-{old}"),None,super::model::Body::Notice {level:super::model::Level::Warn,text:format!("Inbox fencing failed at epoch {old} while advancing to {target}. The old owner refuses new messages. {e:#}")});
                s.input_changed();
            }
        }
        self.forget_waiting(id);
        result.map_err(|e| anyhow::Error::new(inbox::fencing::Pending(format!("durable fence for {id} at {old} pending: {e:#}"))))
    }

    pub(crate) fn fence_notice(&self, id: &str) -> Option<super::model::Event> {
        self.owner_fences.notice(id)
    }

    pub(crate) fn pending_owner_fences(&self) -> Vec<String> {
        self.owner_fences.pending()
    }

    pub(crate) fn pending_owner_epoch(&self, id: &str) -> Option<u64> {
        self.owner_fences.get(id).filter(|f| !f.confirmed).map(|f| f.target)
    }

    async fn prepare_recovered_owner(&self, id: &str, epoch: u64, mgr: &crate::convo::raft::Manager) -> anyhow::Result<()> {
        anyhow::ensure!(
            crate::agent::owns_session(mgr, id, epoch),
            "no local committed execution owner for {id} at {epoch}"
        );
        let running = self.get(id).map(|s| s.epoch());
        if running.is_some_and(|installed| installed != epoch) || self.pending_owner_epoch(id).is_some() {
            // A restored journal can be older than this provider. Stop its actual epoch and keep
            // the durable floor until a later committed owner can safely reopen the session.
            self.fence_stale_owner(id, running.map_or(epoch, |installed| installed.max(epoch))).await?;
        }
        if let Some(i) = &self.inbox
            && i.owner_fences.get(id).is_some()
        {
            let lock = self.archive_lock(id);
            let _one = lock.lock().await;
            anyhow::ensure!(
                crate::agent::owns_session(mgr, id, epoch),
                "ownership changed before reactivating {id}"
            );
            let fs = i.owner_fences.clone();
            let name = id.to_owned();
            crate::rt::blocking(move || fs.activate(&name, epoch))
                .await
                .and_then(|r| r)
                .map_err(|e| inbox::fencing::Pending(format!("could not reactivate {id} after fencing: {e:#}")))?;
        }
        if let Some(i) = &self.inbox {
            i.owner_fences.check_epoch(id, Some(epoch)).map_err(|e| inbox::fencing::Pending(format!("cannot recover {id} at {epoch}: {e:#}")))?;
        }
        Ok(())
    }

    /// Automatic Raft failover takeover: called on a node that just won a per-session Raft
    /// election and claimed `new_epoch` after the previous owning runner died without a handoff.
    /// Reads the Raft-replicated conversation history and inbox state from `store`, advances this
    /// node's inbox head to `new_epoch` while preserving every previously accepted message id
    /// (guaranteeing exact-once deduplication and pending message recovery), and opens/resumes the
    /// session locally at `new_epoch`.
    pub async fn resume_from_failover(&self, id: &str, new_epoch: u64, store: &crate::convo::store::Store, manager: &Arc<crate::convo::raft::Manager>, authority: Option<&crate::hub::Hub>) -> anyhow::Result<bool> {
        self.prepare_recovered_owner(id,new_epoch,manager).await?;
        if self.get(id).is_some_and(|s| s.epoch() == new_epoch) {
            if let Some(digest) = manager.status(id).filter(|s| !s.native_move_ready).and_then(|s| s.native_move_digest) {
                let (mgr, session) = (manager.clone(), id.to_owned());
                crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || mgr.confirm_native_activation(&session, new_epoch, digest)).await??;
            }
            return Ok(false);
        }
        anyhow::ensure!(crate::agent::owns_session(manager, id, new_epoch), "local custody changed before provider recovery");
        anyhow::ensure!(crate::convo::inbox::session_ok(id.as_bytes()).is_some(), "invalid session id");
        // Bugbash #15 (M3/M7) & RT-Fix-2 (#3): enforce all 4 anti-resurrection tombstone layers
        // (Turso `closed_sessions`, Raft `archive/<gid>.json`, `pending-closes.json`, `closed-sessions.log`)
        // so failover or staged moves can never resurrect a closed session.
        if manager.is_closed_or_terminal(id) {
            return Ok(false);
        }
        {
            let db = store.clone();
            let sid = id.to_owned();
            let state_dir = self.state_dir();
            let own_dir = self.file.as_ref().and_then(|f| f.parent().map(std::path::Path::to_path_buf));
            let closed = crate::rt::blocking(move || -> anyhow::Result<bool> {
                let file_tombstoned = state_dir
                    .as_deref()
                    .is_some_and(|dir| crate::convo::resume::has_disk_tombstone_files(dir, &sid))
                    || own_dir
                        .as_deref()
                        .is_some_and(|own| crate::convo::resume::has_disk_tombstone_files(own, &sid));
                if file_tombstoned {
                    if !is_closed_in_store(&db, &sid) {
                        db.put(vec![crate::convo::rows::Row::Closed { session: sid.clone(), at: crate::util::now_ms() }]);
                        if let Err(e) = db.sync() {
                            tracing::warn!(session = %sid, error = %format!("{e:#}"), "failed to backfill Row::Closed during failover check; refusing failover from disk tombstone");
                        }
                    }
                    return Ok(true);
                }
                // Blocker #5: NEVER fail open when `db.sync()` or store reads error; propagate
                // errors so failover refuses resurrection on transient store failures.
                db.sync()?;
                Ok(db.is_closed_committed(&sid)? || db.is_closed(&sid)?)
            })
            .await??;
            if closed {
                return Ok(false);
            }
        }
        let intent = manager.status(id).and_then(|s| s.native_move_digest);
        let path = intent.map(|digest| (self.files_dir.join(id).join(format!("raft-move-{new_epoch}-{digest}.json")), digest));
        let staged = crate::rt::blocking(move || -> anyhow::Result<Option<(super::moving::Package, bool)>> {
            let Some((path, expected_digest)) = path else { return Ok(None) };
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let pkg: super::moving::Package = serde_json::from_slice(&bytes)?;
                    pkg.verify_move(&bytes).map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(pkg.raft_move.as_ref().is_some_and(|m| m.digest == expected_digest), "staged native package differs from its committed checksum");
                    let from_server = path.with_extension("server").is_file();
                    Ok(Some((pkg, from_server)))
                }
                Err(e) => Err(e.into()),
            }
        }).await??;
        if let Some((mut pkg, from_server)) = staged {
            let stage = pkg.raft_move.as_ref().ok_or_else(|| anyhow::anyhow!("missing staged native move"))?;
            anyhow::ensure!(pkg.id == id && pkg.version == super::moving::RAFT_STAGE && stage.target == manager.identity().0 && pkg.state.epoch.checked_add(1) == Some(new_epoch), "native move does not match committed custody");
            let inbox = self.inbox.as_ref().ok_or_else(|| anyhow::anyhow!("destination has no durable inbox"))?;
            inbox.takeover_epoch(id, new_epoch, self.clock.unix_ms()).await.map_err(|e| anyhow::anyhow!("inbox takeover: {e}"))?;
            let (mgr, db, session) = (manager.clone(), store.clone(), id.to_owned());
            let host = self.me.upgrade().ok_or_else(|| anyhow::anyhow!("session host is closing"))?;
            let source = if from_server { "the kiln server".to_owned() } else { stage.source.clone() };
            let digest = stage.digest.clone();
            pkg.version = stage.format;
            crate::agent::drain_session(&mgr, &db, &session, new_epoch, true).await?;
            return crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || -> anyhow::Result<bool> {
                host.take_over_package(&source, pkg, false).map_err(|why| match why { Refused::NotTaken(s) | Refused::Unsure(s) | Refused::Elsewhere(s) => anyhow::anyhow!(s) })?;
                anyhow::ensure!(host.get(&session).is_some_and(|s| s.epoch() == new_epoch), "native activation did not install the expected provider");
                mgr.confirm_native_activation(&session, new_epoch, digest)?;
                Ok(true)
            }).await?;
        }
        let (database, state_dir, session, node) = (store.clone(), self.state_dir(), id.to_owned(), manager.identity().0);
        let same_machine = manager.status(id).is_some_and(|s| s.previous_owner.as_deref() == Some(node.as_str()));
        let prepared = crate::rt::blocking(move || -> anyhow::Result<_> {
            let Some((mut pkg, env)) = crate::convo::resume::after_election_for(&database, state_dir.as_deref(), &session, &node, same_machine)? else { return Ok(None); };
            let volume = crate::workspace::arrived_here(&mut pkg.spec);
            let cwd = session::resolve_cwd(pkg.spec.cwd.as_deref());
            anyhow::ensure!(volume || std::path::Path::new(&cwd).is_dir(), "session workspace {cwd} is unavailable on the elected node");
            Ok(Some((pkg, env, cwd)))
        }).await??;
        let Some((mut pkg, env, cwd)) = prepared else { return Ok(false) };
        if pkg.spec.isolation.is_some() && self.microvm().is_none() {
            anyhow::bail!("{}", crate::sandbox::NO_MICROVM);
        }
        if let Some(id_needed) = env {
            let Some(hub) = authority else {
                return Err(anyhow::Error::new(NeedsServerAuthority { session: id.to_owned(), what: "session credential authority (agentenv)" }));
            };
            let env = crate::agentenvs::resolve::again(hub, id, pkg.spec.isolation.is_some(), "elected owner restoring session").await.map_err(|e| anyhow::anyhow!(e.said()))?;
            anyhow::ensure!(env.as_ref().is_some_and(|e| e.id == id_needed), "the required provider environment is unavailable");
            pkg.spec.agentenv = env;
        }
        if let Some(isolation) = pkg.spec.isolation.as_ref()
            && isolation.image.as_deref().is_some_and(|s| s.starts_with(crate::sandbox::isolated::KEPT)) {
            let Some(hub) = authority else {
                return Err(anyhow::Error::new(NeedsServerAuthority { session: id.to_owned(), what: "authorized Agentfile" }));
            };
            super::lineage::kept_agentfile(hub, Some(isolation), isolation.person.as_deref()).await.map_err(anyhow::Error::msg)?.into_spec(&mut pkg.spec);
        }
        let homes = self.homes().map(std::path::Path::to_path_buf);
        let (mut pkg, items) = crate::rt::blocking(move || -> anyhow::Result<_> {
            let items = super::moving::install_in(&pkg, &cwd, homes.as_deref()).map_err(anyhow::Error::msg)?;
            Ok((pkg, items))
        }).await??;
        anyhow::ensure!(crate::agent::owns_session(manager, id, new_epoch), "custody changed during provider recovery");
        let inbox = self.inbox.as_ref().ok_or_else(|| anyhow::anyhow!("the elected node has no durable inbox"))?;
        inbox.takeover_epoch(id, new_epoch, self.clock.unix_ms()).await.map_err(|e| anyhow::anyhow!("inbox takeover: {e}"))?;
        crate::agent::drain_session(manager, store, id, new_epoch, true).await?;
        pkg.state.epoch = new_epoch;
        let seed = session::Seed { events: pkg.events, state: pkg.state, items, from: pkg.from, from_cwd: pkg.from_cwd, picks_up: false, note: None, restored: true, synced: pkg.synced, local: true };
        anyhow::ensure!(crate::agent::owns_session(manager, id, new_epoch), "custody changed before provider start");
        let live = self.open_seeded(Some(id.to_owned()), pkg.spec, Some(seed), None, Vec::new(), false, false)?;
        anyhow::ensure!(live.epoch() == new_epoch, "a different owner already holds the provider");
        Ok(true)
    }

    /// What session `id` reaches its host through: its attached files, branches, letting go, and its
    /// inbox's ids, fence and hand-overs' record. Its host gone, the session can neither read its
    /// inbox's ids nor fence it (CP-T3.2): a hand-over or move of it stays, never going without them;
    /// nor read how a try at handing it over was decided, so it never goes on as if it was refused.
    fn files_for(&self, id: &str) -> session::Files {
        let me = self.me.clone();
        let session_id = id.to_owned();
        let me2 = self.me.clone();
        let me3 = self.me.clone();
        let me4 = self.me.clone();
        let me5 = self.me.clone();
        let me6 = self.me.clone();
        session::Files {
            host: Some(self.me.clone()),
            dir: self.files_dir.join(id),
            take: Arc::new(move |f: &str| me.upgrade().and_then(|h| h.take_file(&session_id, f))),
            // A branch: another session on this machine.
            spawn: Arc::new(move |spec: Spec| {
                let h = me2.upgrade().ok_or_else(|| HOST_GONE.to_owned())?;
                h.open(None, spec).map(|s| s.id.clone()).map_err(|e| {
                    tracing::warn!(error = %format!("{e:#}"), "could not branch an agent session");
                    format!("{e:#}")
                })
            }),
            release: Arc::new(move |id: &str| {
                if let Some(h) = me3.upgrade() {
                    h.release(id);
                }
            }),
            carried: Arc::new(move |id: String| {
                let h = me4.upgrade();
                Box::pin(async move {
                    match h {
                        Some(h) => h.carried(&id).await.map_err(|e| e.to_string()),
                        None => Err(HOST_GONE.into()),
                    }
                })
            }),
            fence: Arc::new(move |id: String, on: bool| {
                let h = me5.upgrade();
                Box::pin(async move {
                    match h {
                        Some(h) => h.moving_fence(&id, on).await.map_err(|e| e.to_string()),
                        None => Err(HOST_GONE.into()),
                    }
                })
            }),
            settle: Arc::new(move |attempt: String, id: String, take_back: bool| {
                let h = me6.upgrade();
                Box::pin(async move {
                    match h {
                        Some(h) => crate::rt::blocking(move || h.settle(&attempt, &id, take_back)).await.map_err(|e| format!("{e:#}")).and_then(|r| r),
                        None => Err(HOST_GONE.into()),
                    }
                })
            }),
            room: {
                let (me, id) = (self.me.clone(), id.to_owned());
                Arc::new(move || me.upgrade().is_none_or(|h| h.room_for(&id)))
            },
            work: {
                let (me, id) = (self.me.clone(), id.to_owned());
                Arc::new(move |work, waits| {
                    if let Some(h) = me.upgrade() {
                        h.stands(&id, work, waits);
                    }
                })
            },
        }
    }

    /// `brought`: the ids of the messages it had where it was before (its inbox's newest, from a
    /// move or blue/green), taken by its inbox here; a seed brings more (its queue and its
    /// timeline's messages). `back`: this host takes it back at the epoch it left at (blue/green
    /// that never happened), lifting its inbox's fence. `new`: it's new to this machine, so held to
    /// its limits; one it ran already (continued after a restart, taken back, handed over by
    /// another of its runner processes) never is, whatever its limits say now (`super::limit`).
    #[allow(clippy::too_many_arguments, reason = "each says how the session comes to be here")]
    fn open_seeded(&self, id: Option<String>, spec: Spec, seed: Option<session::Seed>, handed: Option<Box<session::Handed>>, brought: Vec<(String, String)>, back: bool, new: bool) -> anyhow::Result<Arc<Session>> {
        self.open_seeded_with_input(id, spec, seed, handed, brought, back, new, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_seeded_with_input(&self, id: Option<String>, spec: Spec, seed: Option<session::Seed>, handed: Option<Box<session::Handed>>, brought: Vec<(String, String)>, back: bool, new: bool, prepared_input: Option<super::admission::Input>) -> anyhow::Result<Arc<Session>> {
        self.open_with_result(id, spec, seed, handed, brought, back, new, prepared_input).map(|(s, _)| s)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_result(&self, id: Option<String>, spec: Spec, seed: Option<session::Seed>, handed: Option<Box<session::Handed>>, brought: Vec<(String, String)>, back: bool, new: bool, prepared_input: Option<super::admission::Input>) -> anyhow::Result<(Arc<Session>, bool)> {
        if Kind::get(&spec.kind).is_none() {
            anyhow::bail!("unknown harness {:?}", spec.kind);
        }
        let id = id.unwrap_or_else(crate::util::new_id);
        self.owner_fences.check(&id)?;
        let start_epoch = match (&handed, &seed) {
            (Some(h), _) => h.core.epoch(),
            (_, Some(s)) => s.start_epoch()?,
            _ => 0,
        };
        {
            let g = self.sessions.lock();
            if let Some(s) = g.get(&id) {
                return Ok((Arc::clone(s), false));
            }
            // A new one goes to work at once (its harness starting, its first message): it takes a
            // place, refused while the machine is full. Those at work count, and those waiting for
            // room; finished, ready, paused and ended ones don't.
            if new {
                let mut r = self.room.lock();
                let (working, waiting, max) = (r.working.len(), r.waiting.len(), r.limits.per_machine);
                if working + waiting >= max {
                    let waiting = if waiting == 0 { String::new() } else { format!(" and {waiting} waiting for room") };
                    anyhow::bail!(
                        "this machine already has {working} agent{} at work{waiting} (its limit is {max}): wait for one to finish, or raise the limit on the Runners page or with [agent] max_agent_sessions",
                        if working == 1 { "" } else { "s" },
                    );
                }
                r.working.insert(id.clone());
            }
        }
        let me = self.me.clone();
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(h) = me.upgrade() {
                h.mark_dirty();
                h.changed.notify();
            }
        });
        let files = self.files_for(&id);
        // What its timeline and queue show first, what its inbox took last (in its own order, the
        // newest last): past its inbox's bound, the newest are the ones its inbox here keeps.
        let brought = match &seed {
            Some(sd) => {
                let mut all = brought_ids(sd);
                all.extend(brought);
                all
            }
            None => brought,
        };
        // Whatever is sent to it waits until it's in and its lane is open, its first word there.
        let mut lanes = self.lanes.lock();
        if let Err(e)=self.owner_fences.check_epoch(&id,Some(start_epoch)) {
            if new {self.leave(&id);}
            return Err(e);
        }
        // Started meanwhile (by another call, its lock first): that one.
        if let Some(s) = self.sessions.lock().get(&id) {
            return Ok((Arc::clone(s), false));
        }
        let input = prepared_input.or_else(|| self.inbox.clone().map(|inbox| {
            let input = super::admission::Input::new(0, self.input_budgets.budget(), inbox);
            let _ = input.controller.lock().restoring();
            input
        }));
        if let Some(input) = &input {
            let depth = seed.as_ref().and_then(|sd| super::admission::learned_depth(&sd.state)).or_else(|| handed.as_ref().and_then(|h| h.core.learned_depth()));
            seed_learned(input, depth);
        }
        let started = match handed {
            Some(h) => session::start_handed_input(id.clone(), spec, self.sink.clone(), on_change, files, h, input),
            None => session::start_seeded_input(id.clone(), spec, self.sink.clone(), on_change, files, seed, input),
        };
        let s = match started {
            Ok(s) => s,
            Err(e) => {
                // Not started: the place it took goes.
                if new {
                    self.leave(&id);
                }
                return Err(e);
            }
        };
        let epoch = s.epoch();
        // The ids it brought wait in its inbox until they're taken in (its lane's first word): its
        // record keeps them meanwhile, from the first time it's written, so a restart before then
        // brings them again.
        if let Some(inbox) = &self.inbox {
            inbox.bring(&id, &brought);
        }
        self.handed_over.store(false, Ordering::Release);
        self.sessions.lock().insert(id.clone(), Arc::clone(&s));
        self.open_lane(&mut lanes, &id, epoch, back);
        drop(lanes);
        self.mark_dirty();
        self.watch();
        Ok((s, true))
    }

    /// Hands `c` to session `id`; see [`Host::command_at`].
    pub fn command(&self, id: &str, c: Command) -> bool {
        self.command_at(id, c, None)
    }

    /// A message for session `id`, sent for `epoch`, that this machine couldn't read, its id
    /// `message` read: down the session's lane after what came before it, its inbox says what
    /// became of it ([`unread_message`]). Its lane full, it's refused so, as a message is
    /// ([`Host::command_at`]), to be sent again. False when the session has no lane here, or its
    /// lane is ending.
    pub fn unreadable_at(&self, id: &str, message: String, epoch: Option<u64>, why: String) -> bool {
        let operation = self.archive_lock(id);
        let Some(_guard) = operation.try_lock() else { return false };
        let Some(lane) = self.lanes.lock().get(id).map(|l| l.data.clone()) else { return false };
        match lane.try_send(Lane::Unread { message, epoch, why }) {
            Ok(()) => true,
            Err(async_channel::TrySendError::Full(Lane::Unread { message, .. })) => {
                let said = Said { message, answer: Err(inbox::Refusal::Full { session: id.to_owned(), limit: LANE }) };
                let (sink, id) = (self.sink.clone(), id.to_owned());
                crate::rt::spawn(async move {
                    let _ = sink.send((id, Update::Inbox { said: Box::new(said) })).await;
                });
                true
            }
            Err(_) => false,
        }
    }

    /// Hands `c` to session `id`, sent for its `epoch` when the sender says so (the server, from what
    /// it last heard of the session): after whatever it was told before, in order. A message goes
    /// through its inbox first, and what became of it is said back ([`Update::Inbox`]). False when
    /// there's no session `id` here, or its lane holds its most (a message is answered `Full`).
    pub fn command_at(&self, id: &str, c: Command, epoch: Option<u64>) -> bool {
        // The transition lock is taken before enqueueing, so archive's barrier sees every
        // command we accepted. Commands arriving during the transition are refused, never
        // accepted after the captured state and then silently lost when its lane disappears.
        let operation = self.archive_lock(id);
        let Some(_guard) = operation.try_lock() else { return false };
        let Some(lane) = self.lanes.lock().get(id).map(|l| if c.is_priority_control() { l.high.clone() } else { l.data.clone() }) else { return false };
        if !self.prepare_admit(id, &c) { return true; }
        match lane.try_send(Lane::Cmd { c: Box::new(c), epoch, at: std::time::Instant::now() }) {
            Ok(()) => true,
            Err(async_channel::TrySendError::Full(Lane::Cmd { c, .. })) => {
                self.release_unaccepted(id, &c);
                if let Some(message) = crate::harness::registry::message_id(&c) {
                    let said = Said { message, answer: Err(inbox::Refusal::Full { session: id.to_owned(), limit: LANE }) };
                    let (sink, id) = (self.sink.clone(), id.to_owned());
                    crate::rt::spawn(async move {
                        let _ = sink.send((id, Update::Inbox { said: Box::new(said) })).await;
                    });
                }
                false
            }
            Err(async_channel::TrySendError::Closed(Lane::Cmd { c, .. })) => { self.release_unaccepted(id, &c); false }
            Err(_) => false,
        }
    }

    /// A session's new input at `epoch`, its depth starting where its own was ([`seed_learned`]).
    fn learned_input(&self, epoch: u64, inbox: Arc<inbox::Inbox>, depth: Option<usize>) -> super::admission::Input {
        let input = super::admission::Input::new(epoch, self.input_budgets.budget(), inbox);
        seed_learned(&input, depth);
        input
    }

    /// Each session's input is held to a resource-derived strict budget of its own, through all
    /// its stages: `bytes`, the share Root's resource events measure, is each one's bound. One
    /// session's backlog never takes another's room. No timer is introduced.
    pub fn set_input_budget(&self, bytes: usize) {
        self.input_budgets.resize(bytes);
    }
    /// A transient copy's own budget, at the share: as any one session's, it takes no other's room.
    pub(crate) fn reserve_input_buffer(&self, bytes: usize) -> Result<Option<super::admission::BufferCharge>, super::admission::Error> { self.input_budgets.budget().reserve_buffer(bytes) }

    fn prepare_admit(&self, id: &str, c: &Command) -> bool {
        let Command::Admit { peer, token, epoch, generation, peers, command } = c else { return true };
        let Some(s) = self.get(id) else { return true };
        let Some(message) = crate::harness::registry::message_id(command) else { return true };
        let mut core = s.core.lock();
        let current_epoch = core.state.epoch;
        let Some(inbox) = self.inbox.clone() else {
            let mut controller = super::admission::Controller::new(current_epoch, self.input_budgets.budget());
            let _ = controller.unavailable();
            let capacity = controller.capacity();
            core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token: *token, epoch: *epoch, cause: super::admission::WaitCause::SourceUnavailable, capacity }) });
            drop(core);
            s.input_changed();
            return false;
        };
        let depth = super::admission::learned_depth(&core.state);
        let input = core.input.get_or_insert_with(|| self.learned_input(current_epoch, inbox, depth)).clone();
        let bytes = match super::admission::command_bytes(command) {
            Ok(bytes) => bytes,
            Err(_) => {
                let capacity = input.controller.lock().capacity();
                core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token: *token, epoch: *epoch, cause: super::admission::WaitCause::SourceUnavailable, capacity }) });
                drop(core); s.input_changed(); return false;
            }
        };
        let (decision, capacity) = {
            let mut controller = input.controller.lock();
            let _ = controller.peers(peers);
            let decision = controller.offer_publication(&message, peer, *epoch, bytes, Some(*generation), token.revision, input.now_ns());
            if matches!(decision, Ok(super::admission::Admission::Reserved(_))) { let _ = controller.bind(&message, *token); }
            (decision, controller.capacity())
        };
        input.observe_physical();
        core.state.admission = Some(capacity.clone());
        core.touch_state();
        let cause = match decision {
            Ok(super::admission::Admission::Reserved(_) | super::admission::Admission::Existing(_)) => return true,
            Ok(super::admission::Admission::Waiting { cause, .. }) => cause,
            Err(super::admission::Error::StaleEpoch) => super::admission::WaitCause::Fenced,
            Err(_) => super::admission::WaitCause::SourceUnavailable,
        };
        core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Waiting { token: *token, epoch: *epoch, cause, capacity }) });
        drop(core);
        s.input_changed();
        false
    }

    fn release_unaccepted(&self, id: &str, c: &Command) {
        let Command::Admit { command, .. } = c else { return };
        let Some(message) = crate::harness::registry::message_id(command) else { return };
        let Some(s) = self.get(id) else { return };
        let input = s.core.lock().input.clone();
        if let Some(input) = input {
            let mut c = input.controller.lock();
            if c.lease(&message).is_some_and(|l| l.stage == super::admission::Stage::Reserved) {
                let _ = c.finish(&message, super::admission::Disposition::Cancelled { reason: super::admission::CancelReason::BeforeAcceptance }, input.now_ns(), false);
            }
        }
    }

    /// Opens session `id`'s lane (with `lanes` held), its first word that the session is here at
    /// `epoch` (`back`: taken back). It goes once its last lane is done.
    fn open_lane(&self, lanes: &mut HashMap<String, SessionLane>, id: &str, epoch: u64, back: bool) {
        if let (Some(s), Some(inbox)) = (self.get(id), self.inbox.clone()) {
            let mut core = s.core.lock();
            let depth = super::admission::learned_depth(&core.state);
            let input = core.input.get_or_insert_with(|| self.learned_input(epoch, inbox, depth));
            let _ = input.controller.lock().restoring();
        }
        // High-priority control commands (stops, approvals, effort/model/mode changes) ride `high`
        // so they preempt queued prompts and bulk mail bursts on `data`. `Open` enters `high` first
        // so it is always processed before any command on either channel.
        let (high_tx, high_rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, CONTROL_LANE);
        let (tx, rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, LANE);
        let _ = high_tx.try_send(Lane::Open { epoch, back });
        // Dropped as the lane ends: what waits on it goes on.
        let (done, ended) = crate::memory::queue::places::<()>(&crate::memory::owners::CHANNELS, 1);
        lanes.insert(id.to_owned(), SessionLane { high: high_tx, data: tx, ended: ended.clone() });
        let before = self.ending.lock().remove(id);
        let (me, id) = (self.me.clone(), id.to_owned());
        // On its session's own shard, beside its harness's task and the loop that takes its frames (runner-fan).
        crate::rt::spawn_owner(owner_shard(&id), async move {
            use futures::FutureExt as _;
            if let Some(before) = before {
                let _ = before.recv().await;
            }
            let mut next: Option<Lane> = None;
            let mut high_open = true;
            let mut data_open = true;
            loop {
                let item = if high_open && let Ok(item) = high_rx.try_recv() {
                    item
                } else if let Some(item) = next.take() {
                    item
                } else if high_open && data_open {
                    let hi = high_rx.recv();
                    let lo = rx.recv();
                    futures::pin_mut!(hi, lo);
                    futures::select_biased! {
                        r = hi.fuse() => match r {
                            Ok(item) => item,
                            Err(_) => { high_open = false; continue; }
                        },
                        r = lo.fuse() => match r {
                            Ok(item) => item,
                            Err(_) => { data_open = false; continue; }
                        },
                    }
                } else if high_open {
                    match high_rx.recv().await {
                        Ok(item) => item,
                        Err(_) => break,
                    }
                } else if data_open {
                    match rx.recv().await {
                        Ok(item) => item,
                        Err(_) => break,
                    }
                } else {
                    break;
                };
                let Some(h) = me.upgrade() else { return };
                match item {
                    // Routed messages waiting one behind another go on together: the session's own store syncs their
                    // takes in one commit ([`Host::take_routed_burst`]). A replaceable status goes alone, in its turn.
                    Lane::Routed { c, epoch, at, route, reply } if route.status.is_none() => {
                        crate::route_latency::observe_in(crate::route_latency::InLeg::ToSession, crate::route_latency::InKind::Session, at.elapsed());
                        let more = routed::following(&rx, &high_rx, &mut next);
                        h.take_routed_burst(&id, (*c, epoch, *route, reply), more).await;
                    }
                    item => h.step(&id, item).await,
                }
            }
            drop(done);
            if let Some(h) = me.upgrade() {
                let mut ending = h.ending.lock();
                if ending.get(&id).is_some_and(|e| e.same_channel(&ended)) {
                    ending.remove(&id);
                }
            }
        });
    }

    /// Session `id`'s lane ends with `last` (its inbox fenced, or forgotten), once what's ahead of
    /// it is done.
    fn end_lane(&self, id: &str, last: Lane) {
        let mut lanes = self.lanes.lock();
        self.end_lane_locked(&mut lanes, id, last);
    }

    fn end_lane_locked(&self, lanes: &mut HashMap<String, SessionLane>, id: &str, last: Lane) {
        let Some(lane) = lanes.remove(id) else { return };
        self.ending.lock().insert(id.to_owned(), lane.ended);
        let data = lane.data;
        let high = lane.high;
        crate::rt::spawn(async move {
            let _ = data.send(last).await;
            drop(high);
        });
    }

    pub(super) async fn replay_founded(&self, id: &str, epoch: u64) {
        let lane = self.lanes.lock().get(id).map(|l| l.high.clone());
        if let Some(lane) = lane { let _ = lane.send(Lane::ReplayFounded(epoch)).await; }
    }

    /// Once everything session `id`'s lane holds now is done (a message its inbox took and its
    /// session then refused is taken back by then).
    async fn settled(&self, id: &str) {
        let Some(lane) = self.lanes.lock().get(id).map(|l| l.data.clone()) else { return };
        let (tx, rx) = futures::channel::oneshot::channel();
        if lane.send(Lane::Mark(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Session `id`'s inbox fenced as it moves to another machine, before its conversation goes
    /// (`on`), or the fence lifted: its move failed, and it goes on here.
    pub async fn moving_fence(&self, id: &str, on: bool) -> Result<(), inbox::Refusal> {
        let (Some(inbox), Some(s)) = (&self.inbox, self.get(id)) else { return Ok(()) };
        let epoch = s.epoch();
        let input = s.core.lock().input.clone();
        if on && let Some(input) = &input { input.controller.lock().fence(true).map_err(|_| inbox::Refusal::Unavailable { session: id.to_owned(), why: "its source admission fence could not advance".into() })?; }
        let result = if on { inbox.fence(id, epoch).await } else { inbox.take_back(id, epoch).await.map(|_| ()) };
        if let Some(input) = input {
            let capacity = {
                let mut controller = input.controller.lock();
                if result.is_ok() && !on { let _ = controller.fence(false); }
                if matches!(&result, Err(inbox::Refusal::Unavailable { .. })) { let _ = controller.unavailable(); }
                controller.capacity()
            };
            {
                let mut core = s.core.lock();
                core.state.admission = Some(capacity.clone());
                core.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) });
                core.touch_state();
            }
            s.input_changed();
        }
        result
    }

    /// The ids of the messages session `id` took that go with it when it moves: its inbox's newest,
    /// once what its lane holds is done (a message its inbox took and its session then refused, as
    /// it moves, is taken back by then). None without an inbox. Refused when they can't be read, or
    /// while its lane isn't done within [`SETTLE_WAIT`]: an id read then may be one its inbox takes
    /// back after, which would go without its message, and a retry of that message would be taken
    /// where it went as a repeat and never delivered (the hand-over review's point 2).
    pub async fn carried(&self, id: &str) -> Result<Vec<(String, String)>, inbox::Refusal> {
        let Some(inbox) = &self.inbox else { return Ok(Vec::new()) };
        if crate::rt::timeout(SETTLE_WAIT, self.settled(id)).await.is_err() {
            tracing::warn!(target: "kiln.sends", event = "settle_timed_out", session = %id, "a moving session's lane didn't settle in time: it doesn't go, so no id goes without its message");
            return Err(inbox::Refusal::Unavailable { session: id.to_owned(), why: "a message it was being sent is still being taken".to_owned() });
        }
        carry(inbox, id).await
    }

    /// One thing down session `id`'s lane.
    async fn step(&self, id: &str, item: Lane) {
        match item {
            Lane::Cmd { c, epoch, at } => {
                // Its wait in the lane, behind what the session was told before it (runner-fan).
                crate::route_latency::observe_in(crate::route_latency::InLeg::ToSession, crate::route_latency::InKind::Session, at.elapsed());
                self.take(id, *c, epoch).await
            }
            Lane::Unread { message, epoch, why } => self.unread(id, message, epoch, &why).await,
            Lane::Routed { c, epoch, at, route, reply } => {
                crate::route_latency::observe_in(crate::route_latency::InLeg::ToSession, crate::route_latency::InKind::Session, at.elapsed());
                self.take_routed_burst(id, (*c, epoch, *route, reply), || None).await;
            }
            Lane::Admit => self.admit_waiting(id).await,
            Lane::ReplayFounded(epoch) => {
                if let Some(session) = self.get(id).filter(|s| s.epoch() == epoch) { self.replay_session_mail(&session).await; }
            }
            Lane::Mark(done) => {
                let _ = done.send(());
            }
            Lane::Open { epoch, back } => {
                if let Some(inbox) = &self.inbox {
                    arrive(inbox, id, epoch, &[], back, self.clock.unix_ms()).await;
                    // What it brought may have taken it past its bound.
                    let _ = inbox.tidy(id).await;
                }
                if let Some(s) = self.get(id) { self.replay_session_mail(&s).await; }
            }
            // Only for a session not here (again) by now.
            Lane::Fence { epoch, handover } => {
                if self.get(id).is_none() {
                    // What waited in its journal here went with it, its journal's transfer carrying it.
                    self.forget_waiting(id);
                }
                if let Some(inbox) = &self.inbox && self.get(id).is_none() {
                    if inbox.owner_fences.get(id).is_none() && let Err(e) = inbox.fence_for(id, epoch, handover).await {
                        tracing::warn!(target: "kiln.sends", event = "inbox_fence_failed", session = %id, error = %e, "a session's inbox couldn't be fenced after it went on elsewhere");
                    }
                    // What it brought and hadn't taken in went with it.
                    inbox.let_go(id);
                }
            }
            Lane::Forget => {
                if self.get(id).is_none() {
                    self.forget_waiting(id);
                }
                if let Some(inbox) = &self.inbox
                    && self.get(id).is_none() && inbox.owner_fences.check(id).is_ok()
                    && let Err(e) = inbox.forget(id).await
                {
                    tracing::warn!(target: "kiln.sends", event = "inbox_forget_failed", session = %id, error = %e, "an ended session's inbox couldn't be let go of");
                }
            }
        }
    }

    /// Command `c` for session `id`, in its turn: a message through its inbox, and on to the
    /// session if it's new there; anything else straight on.
    async fn take(&self, id: &str, c: Command, epoch: Option<u64>) {
        let c = match c {
            Command::Admit { peer: _, token, epoch, generation: _, peers: _, command } => {
                self.take_admitted(id, *command, token, epoch).await;
                return;
            }
            Command::MailAck { message, token, epoch, disposition } => {
                if let Some(inbox) = &self.inbox { let _ = inbox.acknowledge_pending(id, &message, epoch, &token, disposition.as_ref()).await; }
                return;
            }
            Command::MailPeers { epoch, peers, demand } => {
                if let Some(s) = self.get(id) {
                    let input = s.core.lock().input.clone();
                    if let Some(input) = input {
                        if input.controller.lock().capacity().epoch != epoch { return; }
                        // The server's custody (W20), beside what waits in the session's own journal here.
                        self.server_mail.lock().insert(id.to_owned(), (peers, demand));
                        if !self.set_demand(id, &input) { return; }
                        let capacity = {
                            let mut c = input.controller.lock();
                            c.advertised_ready(input.now_ns());
                            c.capacity()
                        };
                        s.mail_flow(super::admission::FlowEvent::Capacity { capacity });
                    }
                }
                return;
            }
            other => other,
        };
        let s = self.get(id);
        // Held (a new build not promoted yet): a message is refused before anything takes it.
        if self.is_held()
            && let Some(s) = &s
            && let Some(message) = crate::harness::registry::message_id(&c)
        {
            self.say(id, Said { message, answer: Err(inbox::Refusal::Moved { session: id.to_owned(), epoch: s.epoch() }) }).await;
            return;
        }
        let at = self.clock.unix_ms();
        let c = match session::prepare(&self.files_for(id), c).await {
            Ok(command) => command,
            Err(failure) => {
                if let Some(message) = failure.message { self.say(id, Said { message, answer: Err(inbox::Refusal::Unavailable { session: id.to_owned(), why: "attachment materialization is unavailable; no partial communication was accepted".into() }) }).await; }
                return;
            }
        };
        if let Some(said) = take_message(self.inbox.as_deref(), id, s.as_deref(), c, epoch, at).await {
            self.say(id, said).await;
            // Its answer gone: an inbox past its bound lets its oldest ids go now, off the answer's way.
            if let Some(inbox) = &self.inbox {
                let _ = inbox.tidy(id).await;
            }
        }
    }

    async fn take_admitted(&self, id: &str, c: Command, token: super::mail::Token, epoch: u64) {
        use super::admission::{Disposition, FlowEvent, Stage, WaitCause};
        let Some(s) = self.get(id) else { return };
        let Some((message, digest)) = message_of(&c) else { return };
        let Some(input) = s.core.lock().input.clone() else { return };
        let lease = input.controller.lock().lease(&message).cloned();
        let Some(mut lease) = lease else { return };
        if self.is_held() || s.is_moving() {
            self.release_unaccepted(id, &Command::Admit { peer: lease.peer.clone(), token, epoch, generation: 0, peers: Vec::new(), command: Box::new(c) });
            let capacity = input.controller.lock().capacity();
            s.mail_flow(FlowEvent::Waiting { token, epoch, cause: WaitCause::Fenced, capacity });
            return;
        }
        lease.stage = Stage::InboxAccepted;
        let existing = input.inbox.pending(id, &message).await;
        let original = if matches!(&existing, Ok(None)) && matches!(&c, Command::Send { attachments, .. } if !attachments.is_empty()) {
            match input.clone_command(&c) {
                Ok(Some(original)) => Some(original),
                _ => {
                    let capacity = { let mut controller = input.controller.lock(); let _ = controller.finish(&message, Disposition::Cancelled { reason: super::admission::CancelReason::BeforeAcceptance }, input.now_ns(), false); controller.capacity() };
                    s.mail_flow(FlowEvent::Waiting { token, epoch, cause: WaitCause::PhysicalBytes, capacity });
                    return;
                }
            }
        } else { None };
        let prepared = match existing {
            Ok(Some(_)) => Ok(c),
            Ok(None) => session::prepare(&self.files_for(id), c).await,
            Err(_) => Err(session::PreparationFailure { message: Some(message.clone()), code: session::PreparationCode::WorkerUnavailable }),
        };
        let c = match prepared {
            Ok(command) => command,
            Err(_) => {
                let capacity = {
                    let mut controller = input.controller.lock();
                    if controller.lease(&message).is_some_and(|lease| lease.stage == Stage::Reserved) { let _ = controller.finish(&message, Disposition::Cancelled { reason: super::admission::CancelReason::BeforeAcceptance }, input.now_ns(), false); }
                    controller.capacity()
                };
                s.mail_flow(FlowEvent::Waiting { token, epoch, cause: WaitCause::SourceUnavailable, capacity });
                self.say(id, Said { message, answer: Err(inbox::Refusal::Unavailable { session: id.to_owned(), why: "attachment materialization or source custody is unavailable; original communication remains retained".into() }) }).await;
                return;
            }
        };
        if matches!(existing, Ok(None)) {
            let materialized = super::admission::command_bytes(&c);
            let reserved = match materialized { Ok(bytes) => input.controller.lock().resize(&message, bytes), Err(error) => Err(error) };
            if !matches!(reserved, Ok(true)) {
                let capacity = {
                    let mut controller = input.controller.lock();
                    if controller.lease(&message).is_some_and(|lease| lease.stage == Stage::Reserved) { let _ = controller.finish(&message, Disposition::Cancelled { reason: super::admission::CancelReason::BeforeAcceptance }, input.now_ns(), false); }
                    controller.capacity()
                };
                s.mail_flow(FlowEvent::Waiting { token, epoch, cause: WaitCause::PhysicalBytes, capacity });
                return;
            }
            if let Some(current) = input.controller.lock().lease(&message) { lease.bytes = current.bytes; }
        }
        let original_command = original.as_ref().map_or(&c, |(original, _charge)| original);
        let answer = input.inbox.accept_input(id, &message, &digest, epoch, self.clock.unix_ms(), &lease, original_command, lease.bytes, &input).await;
        drop(original);
        match answer {
            Ok(answer) => {
                if !answer.repeat {
                    let _ = input.controller.lock().stage(&message, Stage::InboxAccepted);
                    // The durable original remains even if the session stops between the inbox
                    // commit and its ctl handoff. No rollback may erase accepted custody.
                    if s.command(c) { let _ = input.controller.lock().stage(&message, Stage::InCtl); }
                }
                if let Ok(Some(original)) = input.inbox.pending(id, &message).await {
                    self.publish_pending(id, &input, original);
                }
                self.say(id, Said { message, answer: Ok(answer) }).await;
            }
            Err(refusal) => {
                let _ = input.controller.lock().finish(&message, Disposition::Cancelled { reason: super::admission::CancelReason::BeforeAcceptance }, input.now_ns(), false);
                let capacity = input.controller.lock().capacity();
                s.mail_flow(FlowEvent::Waiting { token, epoch, cause: WaitCause::SourceUnavailable, capacity });
                self.say(id, Said { message, answer: Err(refusal) }).await;
            }
        }
    }

    fn publish_pending(&self, id: &str, input: &super::admission::Input, pending: inbox::Pending) {
        use super::admission::{Disposition, FlowEvent};
        let Some(token) = pending.lease.token else { return };
        let capacity = { let mut c = input.controller.lock(); c.advertised_ready(input.now_ns()); c.capacity() };
        let event = match pending.disposition {
            Some(Disposition::Consumed { boundary }) => FlowEvent::Consumed { token, epoch: pending.lease.epoch, boundary, capacity },
            Some(disposition) => FlowEvent::Disposed { token, epoch: pending.lease.epoch, disposition, capacity },
            None => FlowEvent::Accepted { token, epoch: pending.lease.epoch, capacity },
        };
        if let Some(s) = self.get(id) { s.mail_flow(event); }
    }

    /// A connection/open event replays durable custody receipts through the ordinary harness
    /// feed. One row is read and emitted at a time; there is no timer or assembled journal.
    pub async fn replay_mail(&self) {
        let sessions: Vec<_> = self.sessions.lock().values().cloned().collect();
        for s in sessions { self.replay_session_mail(&s).await; }
    }

    /// [`Host::replay_mail`] of `ids`' sessions alone (those here): a session whose stream started
    /// over, not every session the runner holds.
    pub async fn replay_mail_of(&self, ids: &std::collections::BTreeSet<String>) {
        let sessions: Vec<_> = { let held = self.sessions.lock(); ids.iter().filter_map(|id| held.get(id).cloned()).collect() };
        for s in sessions { self.replay_session_mail(&s).await; }
    }

    async fn replay_session_mail(&self, s: &Arc<Session>) {
        let Some(inbox) = self.inbox.clone() else {
            let capacity = { let mut c = super::admission::Controller::new(s.epoch(), self.input_budgets.budget()); let _ = c.unavailable(); c.capacity() };
            s.mail_flow(super::admission::FlowEvent::Capacity { capacity });
            return;
        };
        let input = {
            let mut core = s.core.lock();
            let epoch = core.state.epoch;
            let depth = super::admission::learned_depth(&core.state);
            core.input.get_or_insert_with(|| self.learned_input(epoch, inbox, depth)).clone()
        };
        match input.inbox.promotion(&s.id).await {
            Ok(Some(promotion)) if promotion.phase != inbox::PromotionPhase::Active => {
                {
                    let core = s.core.lock();
                    let mut controller = input.controller.lock();
                    // A Head read can finish after this actor completed the transition. It
                    // cannot re-enter old promotion or restore a completed legacy flight.
                    if core.state.epoch >= promotion.to_epoch && controller.capacity().epoch == core.state.epoch && !controller.promoting_epoch(promotion.from_epoch, promotion.to_epoch) { return; }
                    if controller.begin_legacy_epoch(promotion.from_epoch, promotion.to_epoch).is_err() { let _ = controller.unavailable(); return; }
                }
                let capacity = input.controller.lock().capacity(); s.mail_flow(super::admission::FlowEvent::Capacity { capacity });
                let _ = s.promotion_changed().await;
                return;
            }
            Ok(Some(promotion)) if s.epoch() != promotion.to_epoch => { let _ = input.controller.lock().unavailable(); return; }
            Err(_) => { let _ = input.controller.lock().unavailable(); return; }
            _ => {}
        }
        let mut after = None;
        let _ = input.controller.lock().restoring();
        // What an earlier stay on this machine left in its journal, at an epoch it has since left
        // (it went on elsewhere and came back), goes first: none of it can be restored at this one,
        // and one restored refused its admission for good (CP-T3.2, W20; Slates, 2026-11-20).
        let epoch = input.controller.lock().capacity().epoch;
        let left_behind = input.inbox.let_go_left_behind(&s.id, epoch).await;
        if let Err(e) = &left_behind {
            tracing::warn!(target: "kiln.sends", event = "left_behind_failed", session = %s.id, error = %e, "what an earlier stay left in a session's journal couldn't be let go of: it takes no messages until it can");
        }
        let reconciled = left_behind.is_ok() && self.reconcile_legacy_mail(s, &input, LegacyReconciliation::Journal).await.is_ok();
        if !reconciled { let _ = input.controller.lock().unavailable(); }
        loop {
            if !reconciled { break; }
            let next = input.inbox.pending_next(&s.id, after).await;
            let (key, pending) = match next {
                Ok(Some(next)) => next,
                Ok(None) => { let _ = input.controller.lock().restore_complete(); break; }
                Err(_) => { let _ = input.controller.lock().unavailable(); break; }
            };
            after = Some(key);
            // Routed to it here and still waiting in its journal: it holds no lease, and is handed on in its turn.
            if pending.waiting_here() {
                self.add_waiting(&s.id, routed::Waiter { message: pending.lease.message.clone(), sender: pending.lease.peer.clone(), seq: pending.seq().unwrap_or(0), status: pending.status.clone() });
                continue;
            }
            let newly_restored = input.controller.lock().lease(&pending.lease.message).is_none_or(|lease| lease.stage == super::admission::Stage::Carried);
            if pending.disposition.is_none() && input.controller.lock().restore(pending.lease.clone()).is_err() {
                let _ = input.controller.lock().unavailable();
                break;
            }
            if newly_restored && pending.disposition.is_none() && pending.lease.stage != super::admission::Stage::ProviderFlight {
                let already_queued = { let core = s.core.lock(); core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|t| &t.queue)).any(|q| q.id == pending.lease.message) || core.input_stages.contains(&pending.lease.message) };
                if let Some(command) = pending.current_command() && !already_queued && s.command(command.clone()) { let _ = input.controller.lock().stage(&pending.lease.message, super::admission::Stage::InCtl); }
            }
            self.publish_pending(&s.id, &input, pending);
        }
        // What waits in its own journal here is handed on in its turn, from now on as its room changes.
        if self.waiting.lock().get(&s.id).is_some_and(|w| !w.queue.is_empty()) {
            self.set_demand(&s.id, &input);
            self.watch_room(&s.id, &input);
        }
        let capacity = { let mut c = input.controller.lock(); c.advertised_ready(input.now_ns()); c.capacity() };
        s.mail_flow(super::admission::FlowEvent::Capacity { capacity });
        if input.inbox.promotion(&s.id).await.ok().flatten().is_some() { let _ = s.promotion_changed().await; }
    }

    /// An old live provider has no new journal yet. Its complete queue bodies and actual native
    /// flight identities become existing charged debt before an empty journal can grant room.
    /// At most one extra communication representation is held while its row is committed.
    async fn reconcile_legacy_mail(&self, s: &Session, input: &super::admission::Input, mode: LegacyReconciliation) -> Result<(), inbox::PromotionError> {
        use super::admission::{Lease, Stage};
        let invalid = |error| inbox::PromotionError::Invalid { why: format!("{error:?}") };
        // Its opening prompt is its opener's, a person's, held to no depth (`mail::person`); what
        // else it holds with no row is held to the depth: whose it is isn't known here (step 35).
        let opening = session::opening_prompt_id(&s.id);
        let opener = s.spec.lock().opener.as_deref().and_then(super::mail::opener_sender).unwrap_or_default();
        let peer_of = |message: &str| if message == opening { opener.clone() } else { String::new() };
        let mut after: Option<String> = None;
        loop {
            let next = {
                let core = s.core.lock();
                core.state.queue.iter().chain(core.state.tasks.iter().flat_map(|task| &task.queue))
                    .filter(|item| after.as_deref().is_none_or(|after| item.id.as_str() > after))
                    .min_by(|left, right| left.id.cmp(&right.id)).map(|item| item.id.clone())
            };
            let Some(message) = next else { break };
            after = Some(message.clone());
            match input.inbox.pending(&s.id, &message).await {
                Ok(Some(pending)) => {
                    if pending.disposition.is_none() { input.controller.lock().restore(pending.lease).map_err(invalid)?; }
                    continue;
                }
                Ok(None) => {}
                Err(error) => return Err(error.into()),
            }
            let recovered = {
                let core = s.core.lock();
                let item = core.state.queue.iter().map(|item| (None, item)).chain(core.state.tasks.iter().flat_map(|task| task.queue.iter().map(move |item| (Some(task.id.as_str()), item)))).find(|(_, item)| item.id == message);
                let Some((task, item)) = item else { continue };
                let bytes = super::admission::queued_command_bytes(item, task).map_err(invalid)?;
                let lease = Lease { message: message.clone(), peer: peer_of(&message), epoch: core.state.epoch, bytes, stage: Stage::Queued, token: None, handoff: None };
                {
                    let mut controller = input.controller.lock();
                    if let LegacyReconciliation::Debt { from, to } = mode {
                        if core.state.epoch != from || controller.capacity().epoch != from || !controller.promoting_epoch(from, to) { return Ok(()); }
                        controller.restore(lease).map_err(invalid)?;
                        continue;
                    }
                    controller.restore(lease.clone()).map_err(invalid)?;
                }
                let charge = input.reserve_buffer(bytes).map_err(invalid)?.ok_or(inbox::PromotionError::ResourceHeld)?;
                let command = Command::Send { id: item.id.clone(), text: item.text.clone(), mode: super::model::SendMode::Queue, attachments: item.attachments.clone(), overrides: item.overrides.clone(), reply_to: item.reply_to.clone(), task: task.map(str::to_owned) };
                (inbox::Pending::legacy(lease, command), charge)
            };
            let (pending, _charge) = recovered;
            input.inbox.adopt_pending(&s.id, pending, self.clock.unix_ms()).await?;
        }
        let mut after: Option<String> = None;
        loop {
            let next = {
                let core = s.core.lock();
                core.input_legacy_flights.iter().filter(|flight| after.as_deref().is_none_or(|after| flight.id.as_str() > after)).min_by(|left, right| left.id.cmp(&right.id)).map(|flight| flight.id.clone())
            };
            let Some(message) = next else { break };
            after = Some(message.clone());
            match input.inbox.pending(&s.id, &message).await {
                Ok(Some(pending)) => {
                    if pending.disposition.is_none() { input.controller.lock().restore(pending.lease).map_err(invalid)?; }
                    continue;
                }
                Ok(None) => {}
                Err(error) => return Err(error.into()),
            }
            let recovered = {
                let core = s.core.lock();
                let Some(flight) = core.input_legacy_flights.iter().find(|flight| flight.id == message) else { continue };
                let bytes = core.writes.iter().filter(|wire| flight.matches(wire)).fold(std::mem::size_of::<super::admission::LegacyFlight>().checked_add(flight.id.capacity()), |bytes, wire| bytes.and_then(|bytes| bytes.checked_add(std::mem::size_of::<String>())).and_then(|bytes| bytes.checked_add(wire.capacity())));
                let bytes = bytes.ok_or_else(|| inbox::PromotionError::Invalid { why: "legacy retained byte count overflowed".into() })?;
                let lease = Lease { message: message.clone(), peer: peer_of(&message), epoch: core.state.epoch, bytes, stage: Stage::ProviderFlight, token: None, handoff: None };
                {
                    let mut controller = input.controller.lock();
                    if let LegacyReconciliation::Debt { from, to } = mode {
                        if core.state.epoch != from || controller.capacity().epoch != from || !controller.promoting_epoch(from, to) { return Ok(()); }
                        controller.restore(lease).map_err(invalid)?;
                        continue;
                    }
                    controller.restore(lease.clone()).map_err(invalid)?;
                }
                let charge = input.reserve_buffer(bytes).map_err(invalid)?.ok_or(inbox::PromotionError::ResourceHeld)?;
                let writes = core.writes.iter().filter(|wire| flight.matches(wire)).cloned().collect();
                (inbox::Pending::opaque(lease, writes), charge)
            };
            let (pending, _charge) = recovered;
            input.inbox.adopt_pending(&s.id, pending, self.clock.unix_ms()).await?;
        }
        Ok(())
    }

    /// A message for session `id` this machine couldn't read, as its inbox answers it
    /// ([`unread_message`]); held (a new build not promoted yet), refused as any message is.
    async fn unread(&self, id: &str, message: String, epoch: Option<u64>, why: &str) {
        let s = self.get(id);
        if self.is_held()
            && let Some(s) = &s
        {
            self.say(id, Said { message, answer: Err(inbox::Refusal::Moved { session: id.to_owned(), epoch: s.epoch() }) }).await;
            return;
        }
        if let Some(said) = unread_message(self.inbox.as_deref(), id, s.as_deref(), message, epoch, why, self.clock.unix_ms()).await {
            self.say(id, said).await;
        }
    }

    /// Tells whoever sent a message to session `id` what became of it.
    async fn say(&self, id: &str, said: Said) {
        let _ = self.sink.send((id.to_owned(), Update::Inbox { said: Box::new(said) })).await;
    }

    fn archive_path(&self, id: &str) -> Result<PathBuf, String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return Err("invalid agent id".into());
        }
        self.archive_dir().map(|p| p.join(format!("{id}.json"))).ok_or_else(|| "this host has no durable session record".into())
    }

    /// Machine state directory (`<state>`), stripping `instances/<id>` when `self.file` lives
    /// inside a blue/green instance directory (matching `archive_dir` and `bluegreen::is_closed_tombstone`).
    pub(crate) fn state_dir(&self) -> Option<PathBuf> {
        if let Some(homes) = self.homes.get()
            && let Some(parent) = homes.parent()
        {
            return Some(parent.to_path_buf());
        }
        let own = self.file.as_ref()?.parent()?;
        let root = match own.parent() {
            Some(instances) if instances.file_name().is_some_and(|n| n == "instances") => instances.parent().unwrap_or(own),
            _ => own,
        };
        Some(root.to_path_buf())
    }

    /// True when `id` has a durable per-machine blue/green close tombstone in `closed-sessions.log`.
    pub(crate) fn is_closed_tombstoned(&self, id: &str) -> bool {
        self.state_dir().is_some_and(|dir| crate::bluegreen::is_closed_tombstone(&dir, id))
            || self.file.as_ref().and_then(|f| f.parent()).is_some_and(|own| crate::bluegreen::is_closed_tombstone(own, id))
    }

    /// Blue/green runner instances have their active records in <state>/instances/<id>.
    /// Archives belong to the machine, so a later instance can explicitly restore them.
    pub(crate) fn archive_dir(&self) -> Option<PathBuf> {
        let own = self.file.as_ref()?.parent()?;
        let root = match own.parent() {
            Some(instances) if instances.file_name().is_some_and(|n| n == "instances") => instances.parent().unwrap_or(own),
            _ => own,
        };
        Some(root.join("archived"))
    }

    async fn archive_file_lock(path: PathBuf) -> Result<std::fs::File, String> {
        crate::rt::blocking(move || -> std::io::Result<std::fs::File> {
            if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
            let lock = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(false).write(true), 0o600).open(path.with_extension("lock"))?;
            lock.lock()?;
            Ok(lock)
        }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    fn archive_lock(&self, id: &str) -> Arc<futures::lock::Mutex<()>> {
        self.archive_ops.lock().entry(id.to_owned()).or_insert_with(|| Arc::new(futures::lock::Mutex::new(()))).clone()
    }

    async fn persist_archive_transition(&self) -> Result<(), String> {
        let host = self.me.upgrade().ok_or_else(|| "the agent host is shutting down".to_owned())?;
        crate::rt::blocking(move || host.save_checked()).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    /// Stop the session and its work, retaining its workspace, attachments and exact spec.
    /// The synced marker precedes removal: a crash in between finishes the stop at startup.
    pub async fn archive(&self, id: &str) -> Result<(), String> {
        self.archive_mode(id,false).await.map(|_|())
    }

    /// Automatic archive may decline only before writing intent or stopping anything.
    /// `false` is a no-stop proof; errors after a pending transition retain its intent.
    pub async fn archive_if_quiet(&self,id:&str)->Result<bool,String>{
        self.archive_mode(id,true).await
    }

    async fn archive_mode(&self,id:&str,only_if_quiet:bool)->Result<bool,String>{
        let path = self.archive_path(id)?;
        let operation = self.archive_lock(id);
        let _guard = operation.lock().await;
        let _machine_guard = Self::archive_file_lock(path.clone()).await?;
        if let Ok(proof)=ArchivedSession::read(&path) && proof.phase==ArchivePhase::Stopped{
            // A crash or write failure after shutdown must not require resurrecting a driver
            // just to finish the archive. A retained closed retry handle is safe to close again.
            let retained=self.get(id);
            if let Some(session)=&retained{
                self.stop_owned_reach(session).await?;
                self.sessions.lock().remove(id);
                self.end_lane(id,Lane::Fence{epoch:session.epoch(),handover:false});
                self.leave(id);
                session.close_wait().await;
            }
            let result=proof.confirm_removed(path,self.persist_archive_transition()).await;
            if result.is_err() && let Some(session)=retained{self.sessions.lock().entry(id.into()).or_insert(session);}
            return result.map(|()|true);
        }
        let Some(s) = self.get(id) else {
            return match ArchivedSession::read(&path) {
                Ok(a) if a.phase == ArchivePhase::Archived => Ok(true),
                Ok(a) if a.phase == ArchivePhase::Stopping => Err("archive shutdown was interrupted before a durable stopped proof was recorded. The conversation is retained, but this runner cannot confirm its owned work stopped. Complete Archive on the original live runner if available; otherwise inspect the owned work on its execution machines. Restore remains blocked until shutdown is confirmed.".into()),
                Ok(_) => Err("this session has a restore in progress; retry restoring it first".into()),
                Err(e) => Err(format!("no archived agent {id} here: {e}")),
            };
        };
        if let Err(error)=self.owned_controllers(&s){
            return if only_if_quiet && !path.exists(){Ok(false)}else{Err(error)};
        }
        self.settled(id).await;
        // Hold every existing local true-subagent admission fence while checking its actor.
        // A standalone child is independent and is deliberately outside this family.
        let sessions:Vec<_>=self.sessions.lock().values().cloned().collect();
        let mut family=HashSet::from([id.to_owned()]);
        if only_if_quiet{
            loop{
                let before=family.len();
                for session in &sessions{let spec=session.spec.lock();if spec.subagent && spec.parent.as_ref().is_some_and(|parent|family.contains(parent)){family.insert(session.id.clone());}}
                if family.len()==before{break;}
            }
        }
        let mut children:Vec<_>=family.iter().filter(|child|child.as_str()!=id).map(|child|(child.clone(),self.archive_lock(child))).collect();children.sort_by(|a,b|a.0.cmp(&b.0));
        let mut fences=Vec::new();
        if only_if_quiet{
            let mut quiet=true;
            for(_,operation)in &children{match operation.try_lock(){Some(guard)=>fences.push(guard),None=>{quiet=false;break;}}}
            if quiet{
                // Under the fence, what was taken before it has reached each session; then each says now whether it's
                // quiet (`Session::archive_quiet`). Not quiet declines: the next maintenance pass asks again.
                for session in sessions.iter().filter(|session|family.contains(&session.id)){
                    self.settled(&session.id).await;
                    if session.archive_quiet().await!=Ok(true){quiet=false;break;}
                }
            }
            if !quiet{
                return if path.exists(){Err("the pending archive cannot finish automatically while work or queued input remains".into())}else{Ok(false)};
            }
        }
        let mut saved = self.recorded(&s);
        saved.cut = false;
        let (state, events) = { let core = s.core.lock(); (core.state.clone(), core.events().cloned().collect()) };
        let source_files = self.files_dir.join(id);
        let backup_files = path.with_file_name(format!("{id}-{}.files", crate::util::new_id()));
        let out = path.clone();
        crate::rt::blocking(move || {
            let files = match std::fs::symlink_metadata(&source_files) {
                Ok(metadata) if metadata.is_dir() => { copy_archive_files(&source_files, &backup_files)?; Some(backup_files) }
                Ok(_) => return Err(std::io::Error::other("the session's attachments must be in a regular directory")),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            ArchivedSession { saved, state, events, phase: ArchivePhase::Stopping, restore_host: None, files, copy_items: None, copied: false }.write(&out)
        }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        self.stop_owned_reach(&s).await?;
        let mut archived=ArchivedSession::read(&path).map_err(|e|e.to_string())?;
        archived.saved=self.recorded(&s);
        {let core=s.core.lock();archived.state=core.state.clone();archived.events=core.events().cloned().collect();}
        let result = archived.confirm_stopped(path, async {
            self.sessions.lock().remove(id);
            self.end_lane(id, Lane::Fence { epoch: s.epoch(), handover: false });
            self.leave(id);
            // Bugbash #15: reversible archive uses `archive_wait` (`Ctl::Archive` ->
            // `Update::Archived`) so `conversations.db` does NOT record a terminal `Row::Closed`.
            s.archive_wait().await;
            Ok(())
        },self.persist_archive_transition()).await;
        if result.is_err() {
            // Retain the closed session as a retry handle if either durable write failed.
            // The pending marker continues to fence commands and new owned launches.
            self.sessions.lock().entry(id.to_owned()).or_insert(s);
        }
        result.map(|()|true)
    }

    /// A restore is durable intent first, then an active session, then a synced active record.
    /// Retrying after any failure completes that transition. Startup follows the same phases.
    pub async fn restore_archive(&self, id: &str) -> Result<(), String> {
        self.restore_archive_mode(id, false).await
    }

    /// A person's explicit choice to continue using the retained timeline in a new native
    /// conversation. Successful members of a partial group restore stay untouched on retry.
    pub async fn restore_archive_copy(&self, id: &str) -> Result<(), String> {
        self.restore_archive_mode(id, true).await
    }

    async fn restore_archive_mode(&self, id: &str, from_copy: bool) -> Result<(), String> {
        let path = self.archive_path(id)?;
        let operation = self.archive_lock(id);
        let _guard = operation.lock().await;
        let _machine_guard = Self::archive_file_lock(path.clone()).await?;
        // RT-Fix-2 (#5): refuse restoring any permanently closed session (store tombstone OR
        // per-machine `closed-sessions.log`) and retire any stale archive file on disk.
        let closed = {
            let me = self.me.upgrade();
            let sid = id.to_owned();
            let retire_path = path.clone();
            crate::rt::blocking(move || {
                let is_closed = me.as_ref().is_some_and(|h| h.is_closed_committed(&sid));
                if is_closed && retire_path.exists() {
                    let _ = ArchivedSession::retire(&retire_path);
                }
                is_closed
            })
            .await
            .unwrap_or(false)
        };
        if closed {
            return Err("session was permanently closed and cannot be restored".into());
        }
        let read = path.clone();
        let archive = crate::rt::blocking(move || ArchivedSession::read(&read)).await.map_err(|e| e.to_string())?;
        let mut archive = match archive {
            Ok(a) => a,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.get(id).is_some() => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if archive.phase==ArchivePhase::Stopping{return Err("archive shutdown is unconfirmed; the retained conversation cannot be restored while owned work may still run. Complete Archive on its original live runner or inspect the owned work on its execution machines.".into());}
        if archive.phase==ArchivePhase::Stopped{return Err("shutdown is confirmed but archive completion was interrupted; retry Archive to finish its durable record before restoring".into());}
        if self.get(id).is_none() {
            let mut checked = archive.clone();
            archive = crate::rt::blocking(move || {
                if from_copy && !checked.copied { checked.prepare_copy()?; }
                else if !checked.copied { checked.verify_native()?; }
                Ok::<_, String>(checked)
            }).await.map_err(|e| e.to_string())??;
        }
        if archive.phase == ArchivePhase::Archived {
            if self.get(id).is_some() { return Err("the session's archive has not finished stopping it; retry archiving it first".into()); }
            let now = self.clock.unix_s().saturating_mul(1_000);
            archive.state.status = super::model::Status::Idle;
            archive.state.turn_started = None;
            archive.state.approvals.clear();
            for task in archive.state.tasks.iter_mut().filter(|t| t.live()) {
                task.status = "stopped".into();
                task.ended = Some(now);
            }
            archive.saved.harness = None;
            archive.saved.ran.clear();
            archive.saved.cut = false;
            archive.saved.restore_revision = Some(crate::util::new_id());
            archive.phase = ArchivePhase::Restoring;
            archive.restore_host = self.file.clone();
            let (out, intent) = (path.clone(), archive.clone());
            crate::rt::blocking(move || intent.write(&out)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        }
        if archive.restore_host != self.file || (from_copy && self.get(id).is_none()) {
            // An explicit request at this instance claims a restore interrupted in an older
            // instance. No automatic startup scan may make that decision for a foreign host.
            archive.restore_host = self.file.clone();
            let (out, intent) = (path.clone(), archive.clone());
            crate::rt::blocking(move || intent.write(&out)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        }
        if let Some(revision) = &archive.saved.restore_revision { self.restore_revisions.lock().insert(id.to_owned(), revision.clone()); }
        if self.get(id).is_none() {
            let (files, target) = (archive.files.clone(), self.files_dir.join(id));
            crate::rt::blocking(move || match files { Some(source) => copy_archive_files(&source, &target), None => Ok(()) }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            let seed = archive.seed();
            self.open_record(archive.saved, Some(seed), Vec::new(), u64::try_from(self.clock.unix_s()).unwrap_or_default(), true).map_err(|e| e.to_string())?;
        }
        self.persist_archive_transition().await?;
        crate::rt::blocking(move || ArchivedSession::retire(&path)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// End session `id` for good: whether it ended here ([`Host::end`]).
    pub fn close(&self, id: &str) -> bool {
        self.end(id) == Ended::Closed
    }

    /// End session `id` for good. An archive marker it still has (an archive or a restore that didn't finish:
    /// attention plan 01a199e1b177752e84dad5dc990e6a15) is retired first, under this machine's lock of it, so no later
    /// start brings the ended conversation back ([`ArchivedSession::retire`]). Without a marker there is nothing of an
    /// archive to keep in step with, so no lock is taken. Refused, saying why, while an archive or restore of it is
    /// under way; the person ends it once that's done.
    pub fn end(&self, id: &str) -> Ended { self.end_matching(id, None).0 }

    /// End session `id` for good and wait for its driver task to finish stopping and emitting its
    /// terminal `Update::Closed` (Bugbash #15 M3).
    pub async fn end_wait(&self, id: &str) -> Ended {
        let (ended, session) = self.end_matching(id, None);
        if let Some(s) = session {
            s.close_wait().await;
        }
        ended
    }

    pub(crate) fn end_created(&self, session: &Arc<Session>) -> Ended { self.end_matching(&session.id, Some(session)).0 }

    fn end_matching(&self, id: &str, expected: Option<&Arc<Session>>) -> (Ended, Option<Arc<Session>>) {
        let operation = self.archive_lock(id);
        let Some(_guard) = operation.try_lock() else { return (Ended::Refused("its archive or restore is under way: end it once that's done".into()), None) };
        if self.get(id).is_some_and(|live| expected.is_some_and(|opened| !Arc::ptr_eq(opened, &live))) {
            return (Ended::NotHere, None);
        }
        // RT-Fix-2 (#5): ALWAYS retire any leftover `<archive_dir>/<id>.json` on explicit close
        // (`expected.is_none()`) even when `self.get(id)` is `None` (already archived or stopped).
        let mut machine_guard = None;
        let mut retired_archive = false;
        if (expected.is_none() || self.get(id).is_some())
            && let Ok(path) = self.archive_path(id)
            && path.exists()
        {
            let lock = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(false).write(true), 0o600).open(path.with_extension("lock"));
            match lock {
                Ok(lock) if lock.try_lock().is_ok() => machine_guard = Some(lock),
                Ok(_) => return (Ended::Refused("another runner process of this machine is archiving or restoring it: end it once that's done".into()), None),
                Err(e) => return (Ended::Refused(format!("its unfinished archive's lock couldn't be opened: {e}")), None),
            }
            if let Err(e) = ArchivedSession::retire(&path) {
                tracing::warn!(session = %id, error = %e, "could not retire a session's archive before ending it");
                return (Ended::Refused(format!("its unfinished archive couldn't be retired: {e}")), None);
            }
            retired_archive = true;
        }
        if self.get(id).is_none() {
            if retired_archive
                && expected.is_none()
                && let Some(dir) = self.state_dir()
                && let Err(e) = crate::bluegreen::record_closed_tombstone(&dir, id)
            {
                tracing::warn!(session = id, error = %e, "could not record per-machine close tombstone for retired archive");
            }
            drop(machine_guard);
            return (Ended::NotHere, None);
        }
        // Open publishes both the process and its lane under this same lock. A changed
        // incarnation cannot be removed, nor can a late cleanup forget its successor's lane.
        let mut lanes = self.lanes.lock();
        let s = {
            let mut sessions = self.sessions.lock();
            if sessions.get(id).is_none_or(|live| expected.is_some_and(|opened| !Arc::ptr_eq(opened,live))) { return (Ended::NotHere, None); }
            sessions.remove(id)
        };
        self.restore_revisions.lock().remove(id);
        self.end_lane_locked(&mut lanes, id, Lane::Forget);
        self.leave(id);
        // A stable operation may restart a rolled-back slot immediately. Detach its old
        // attachment directory before the new slot can publish files under the same id.
        let dir = self.files_dir.join(id);
        let retired = self.files_dir.join(format!(".retired-{}",crate::util::new_id()));
        match std::fs::rename(&dir, &retired) {
            Ok(()) => { crate::rt::spawn(async move { let _ = crate::rt::blocking(move || std::fs::remove_dir_all(retired)).await; }); }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(session=id,error=%e,"could not detach the ended session's attachment directory"),
        }
        drop(lanes);
        let found = s.is_some();
        if let Some(s) = &s {
            free_claim(s.spec.lock().claim.clone());
            // Bugbash #15 (M3/M4): queue the durable close tombstone right away if this host owns
            // a conversation store so an immediate restart cannot resurrect the ended session.
            if let Some(store) = self.inbox.as_ref().and_then(|i| i.session_authority().ok().flatten()).and_then(|m| m.store()) {
                store.put(vec![crate::convo::rows::Row::Closed { session: id.to_owned(), at: self.clock.unix_ms() }]);
            }
            // Its harness as it runs here (none between its runs, or in a microVM): its end is awaited with its group's.
            let harness = *s.pid.lock();
            s.close();
            // Its workspace ends with it, once no other agent here works in it (a child in its parent's volume, or a
            // parent its child outlived: docs/agentic.md W3) and no archived one keeps it (an archive keeps its
            // agent's workspace for its restore, [`Host::archive`]): the last of them ends it.
            let spec = s.spec.lock().clone();
            let others: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
            let last = !others.iter().any(|o| crate::workspace::same_volume(o.spec.lock().workspace.as_ref(), spec.workspace.as_ref()));
            let on_a_mount = spec.workspace.as_ref().and_then(|w| w.made.as_ref()).is_some_and(|m| !m.mount.is_empty());
            if last || on_a_mount {
                let archives = self.archive_dir();
                let ending = Arc::clone(s);
                crate::rt::spawn(async move {
                    // Its processes gone first. What holds a mount busy is a process with a file or its working
                    // directory there, and an agent's are those kiln started for it: its harness, which works in the
                    // mount, and its group. Its close stops them, and their ends, as the OS tells each
                    // ([`processes_ended`]), come before anything of its mount moves: its conversation's record, which
                    // its harness writes until it ends, and the mount itself, asked to go once (`workspace::release`).
                    ending.close_wait().await;
                    processes_ended(&ending.id, harness).await;
                    // Its conversation back to its person's folder's project before its mount goes, whoever else still
                    // works in the volume: the project its harness kept for the mount's folder goes with the volume
                    // (docs/agentic.md W2).
                    if on_a_mount {
                        let conversation = ending.core.lock().state.harness_session.clone();
                        crate::workspace::send_conversation_home(&spec, conversation).await;
                    }
                    if last {
                        let probe = spec.clone();
                        // Unread, it's kept: an archived agent's work is never lost to a failed look.
                        let kept = crate::rt::blocking(move || archived_keep(archives.as_deref(), probe.workspace.as_ref())).await.unwrap_or(true);
                        if !kept {
                            crate::workspace::release(&spec).await;
                        }
                    }
                });
            }
        }
        // Bugbash #15 (M4): persist `harness.json` / `local.json` synchronously so an immediate
        // restart within the 500ms `mark_dirty` window never resurrects the ended session.
        if let Err(e) = self.save_checked() {
            tracing::warn!(session = id, error = %e, "could not persist agent session record on close");
            self.mark_dirty();
        }
        drop(machine_guard);
        (if found { Ended::Closed } else { Ended::NotHere }, s)
    }

    /// Stop every harness process now (this process is about to end, and a fresh one continues
    /// the sessions from the record saved here: an upgrade by a successor on macOS). Blocks up to
    /// a few seconds.
    pub fn stop_all(&self) {
        self.save_now();
        let pids: Vec<u32> = self.sessions.lock().values().filter_map(|s| *s.pid.lock()).collect();
        for pid in pids {
            stop_process(pid);
            // The process that continues them won't wait for it: reaped now.
            #[cfg(unix)]
            let _ = crate::os::try_reap(pid);
        }
    }

    /// Hand every session's harness process, still running, to this process's next image (it
    /// re-executes itself next: an in-place upgrade), where each goes on as it was, mid-turn
    /// included ([`Host::restore`]). One that can't be handed over is stopped, and starts again
    /// there from its record (its conversation goes on). Returns how many were handed over.
    pub async fn hand_over_all(&self) -> Result<usize, String> {
        Ok(self.hand_over_all_inner(true).await?.len())
    }

    /// Like [`Host::hand_over_all`], but for a successor upgrade (macOS and Windows take a new binary
    /// up as a fresh process, not a re-exec): the sessions are handed over and their detached
    /// descriptors returned, ordered by session id, for the supervisor to carry to the fresh runner,
    /// which re-maps them in the same order ([`Host::restore`], [`os::supervise::to_supervisor`]).
    /// A session that can't be handed over stops and resumes from its record, as in place.
    pub async fn hand_over_all_for_successor(&self) -> Result<Vec<crate::proc::Detached>, String> {
        Ok(self.hand_over_all_inner(false).await?.into_values().map(|h| h.process).collect())
    }

    /// The shared work of [`Host::hand_over_all`] and [`Host::hand_over_all_for_successor`]: hand
    /// each session's harness process over, write the handover record, and return the handed
    /// sessions ordered by id (so a successor hands their descriptors over in that order).
    /// `keep_across_exec` clears close-on-exec on the pipes for an in-place re-exec; a successor
    /// carries them a different way (the supervisor's duplicated/inherited descriptors) and keeps
    /// nothing across an exec.
    async fn hand_over_all_inner(&self, keep_across_exec: bool) -> Result<std::collections::BTreeMap<String, Box<session::Handed>>, String> {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        self.save_checked().map_err(|_| "the active sessions could not be durably recorded before handover".to_owned())?;
        let prepared = futures::future::join_all(sessions.iter().map(|s| async move { (Arc::clone(s), s.hand_over().await) })).await;
        let mut handed = Vec::new();
        let mut failure = None;
        for (session, result) in prepared {
            match result {
                Ok(h) => handed.push((session, h)),
                Err(why) => { failure.get_or_insert(why); },
            }
        }
        if let Some(why) = failure {
            self.resume_prepared(handed).await?;
            return Err(why);
        }
        // Ordered by id, so a successor's descriptors and the fresh runner's re-mapping agree.
        let mut out: std::collections::BTreeMap<String, Box<session::Handed>> = std::collections::BTreeMap::new();
        for (s, h) in handed {
            match h {
                Some(h) => {
                    out.insert(s.id.clone(), h);
                }
                None => {
                    if let Some(pid) = s.pid.lock().take() {
                        stop_process(pid);
                        #[cfg(unix)]
                        let _ = crate::os::try_reap(pid);
                    }
                }
            }
        }
        self.save_now();
        if let Some(path) = self.handover_path() {
            let wrote = serde_json::to_vec(&out).map_err(std::io::Error::other).and_then(|json| crate::util::write_secret(&path, &json, 0o600));
            if let Err(e) = wrote {
                // The next image can't take them: stopped, and they start again from their records.
                tracing::warn!(error = %e, file = %path.display(), "couldn't write the agent sessions' handover: they start again after the upgrade");
                for h in out.values() {
                    stop_process(h.process.pid);
                    #[cfg(unix)]
                    let _ = crate::os::try_reap(h.process.pid);
                }
                return Err("the next image's native handover record could not be durably written".into());
            }
            // Their pipes kept open across the exec that comes next, only now: a process started
            // while they were handed over would hold them for good.
            if keep_across_exec {
                for (id, h) in &out {
                    if let Err(e) = h.process.keep_across_exec() {
                        tracing::warn!(session = %id, error = %e, "an agent session's pipes can't be kept across the upgrade: it starts again after it");
                    }
                }
            }
        }
        Ok(out)
    }

    /// Every session, handed to another runner process of this machine (a blue/green upgrade,
    /// `crate::bluegreen`): each with its spec and, still running, its harness process (`None`:
    /// it couldn't be handed over, was stopped, and starts again there from its spec). They are no
    /// longer this runner's.
    pub async fn move_out(&self) -> Result<Vec<(Saved, Option<Box<session::Handed>>)>, String> {
        Ok(self.move_out_signing(false, None).await?.into_iter().map(|(rec, handed, _)| (rec, handed)).collect())
    }

    /// [`Host::move_out`], each session signed for as it goes when `sign` (the new build takes
    /// sessions so, docs/ci.md W27-R08): its hand-on, at the epoch it has, of its timeline as it's
    /// handed over, if this process holds its key at that epoch.
    pub(crate) async fn move_out_signing(&self, sign: bool, destination: Option<transfer::NativeDestination>) -> Result<Vec<(Saved, Option<Box<session::Handed>>, Option<serde_json::Value>)>, String> {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        // An older green cannot silently ignore the journal descriptor. Refuse before any
        // native detach, and never substitute in-memory IDs for an unreadable source journal.
        // They take no messages as they're handed over: sent again, those go where they went.
        for s in &sessions {
            s.stop_taking();
        }
        // What their lanes hold is done first, all at once and for a while at most.
        if crate::rt::timeout(SETTLE_WAIT, futures::future::join_all(sessions.iter().map(|s| self.settled(&s.id)))).await.is_err() {
            for session in &sessions { session.resume_taking(); }
            return Err("source lanes did not settle; the current owner is retained".into());
        }
        let mut carried = HashMap::new();
        if let Some(inbox) = &self.inbox {
            for session in &sessions {
                let kept = match inbox.pending_next(&session.id, None).await {
                    Ok(Some(_)) if destination.as_ref().is_some_and(|destination| !destination.mail || !super::handing::takes_mail()) => Err("the new runner/server has not negotiated journal handover; the source is retained".into()),
                    Ok(_) => carry(inbox, &session.id).await.map_err(|_| "source inbox identities could not be read before handover".to_owned()),
                    Err(_) => Err("source mail journal could not be read before handover".to_owned()),
                };
                match kept {
                    Ok(kept) => { carried.insert(session.id.clone(), kept); },
                    Err(why) => { for session in &sessions { session.resume_taking(); } return Err(why); },
                }
            }
        }
        let prepared = futures::future::join_all(sessions.iter().map(|s| async move { (Arc::clone(s), s.hand_over().await) })).await;
        let mut handed = Vec::new();
        let mut failure = None;
        for (session, result) in prepared {
            match result {
                Ok(h) => handed.push((session, h)),
                Err(why) => { session.resume_taking(); failure.get_or_insert(why); },
            }
        }
        if let Some(why) = failure { self.resume_prepared(handed).await?; return Err(why); }
        // Every native actor has now acknowledged its reversible pause and final journal
        // flush. Export only after that acknowledgment, never against an earlier live picture.
        let mut exports = HashMap::new();
        let mut guards = HashMap::new();
        let mut failure = None;
        for (session, native) in &handed {
            guards.insert(session.id.clone(), Arc::new(self.archive_lock(&session.id).lock_owned().await));
            match self.export_native_journal(session, native.as_deref(), destination.as_ref()).await {
                Ok(export) => { exports.insert(session.id.clone(), export); },
                Err(why) => { failure = Some(why); break; },
            }
        }
        if let Some(why) = failure {
            // export_native_journal does not return an error after an uncertain Offer. It
            // reconciles that exact phase; only a known abort may reach this rollback.
            let successful: Vec<_> = exports.values().filter_map(|export| export.as_ref().map(|(manifest, journal, bound)| {
                let session = handed.iter().find(|(session, _)| session.id == manifest.session).map(|(session, _)| Arc::clone(session));
                session.map(|session| { let mut saved = record(&session); saved.mail = Some(manifest.clone()); saved.journal = Some(Arc::clone(journal)); saved.mail_bound = *bound; saved.local_mail = (!bound).then(|| self.inbox.as_ref().map(|inbox| transfer::NativeReceipt::new(Arc::clone(inbox)))).flatten(); saved })
            })).flatten().collect();
            if !self.abort_native_records(&successful).await? {
                return Err("native destination committed custody; source remains durably fenced".into());
            }
            self.resume_prepared(handed).await?;
            return Err(why);
        }
        // Suppress delayed `mark_dirty()` saves before detaching active sessions so neither a
        // pre-armed 500ms timer nor a post-detach dirty signal can overwrite `harness.json` with
        // `[]` before green promotes.
        self.handed_over.store(true, Ordering::Release);
        let mut out = Vec::new();
        for (s, h) in handed {
            // ZERO pre-promotion kills (Redteam-1): preserve any non-detachable harness PID on
            // `Saved` so `agent.rs` stops & reaps it ONLY after `sup.promote` commits (or during
            // rollback when the session is skipped/restarted).
            let deferred_stop_pid = if h.is_none() { s.pid.lock().take() } else { None };
            let mut rec = record(&s);
            rec.deferred_stop_pid = deferred_stop_pid;
            rec.native_guard = guards.remove(&s.id);
            if let Some(Some((manifest, journal, bound))) = exports.remove(&s.id) {
                rec.mail = Some(manifest);
                rec.journal = Some(journal);
                rec.mail_bound = bound;
                rec.local_mail = (!bound).then(|| self.inbox.as_ref().map(|inbox| transfer::NativeReceipt::new(Arc::clone(inbox)))).flatten();
            }
            if let Some(kept) = carried.remove(&s.id) {
                (rec.inbox, rec.inbox_digests) = split_kept(kept);
            }
            self.sessions.lock().remove(&s.id);
            self.leave(&s.id);
            // A handover's fence: started again with its session (the handover never finished),
            // this runner goes on with it.
            self.end_lane(&s.id, Lane::Fence { epoch: s.epoch(), handover: true });
            let signed = sign.then(|| {
                let core = s.core.lock();
                (core.state.epoch, core.events().cloned().collect::<Vec<_>>())
            });
            let hand_on = signed.and_then(|(epoch, events)| crate::runner::custody::hand_on(&s.id, epoch, &events, "handed to this machine's new build (blue/green)"));
            out.push((rec, h, hand_on));
        }
        // Leave `harness.json` intact until green promotes or blue rolls back (which writes it
        // cleanly via `save_checked()` / `mark_dirty()`), so a crash before promotion still
        // restores in-flight sessions instead of reading a wiped `[]` after the 500ms dirty timer.
        Ok(out)
    }

    /// Only used for a known pre-offer preparation failure. No uncertain/committed destination
    /// is rolled back here. Retained native handles are reattached through the existing path.
    async fn resume_prepared(&self, prepared: Vec<(Arc<Session>, Option<Box<session::Handed>>)>) -> Result<(), String> {
        let mut failure = None;
        for (session, handed) in prepared {
            if let Some(inbox) = &self.inbox { inbox.take_back(&session.id, session.epoch()).await.map_err(|e| e.to_string())?; }
            if handed.is_some() {
                let rec = record(&session);
                self.sessions.lock().remove(&session.id);
                if self.move_in_plain(rec, handed, None, true).is_err() { failure.get_or_insert("a prepared native process could not resume; its accepted journal remains retained".to_owned()); }
            } else { session.resume_taking(); }
        }
        match failure { Some(why) => Err(why), None => Ok(()) }
    }

    /// Take over a session another runner process of this machine handed over (blue/green): with
    /// its process (its descriptors are this process's now), or started again from its record (a
    /// turn its stop cut short is picked up first).
    pub async fn move_in(&self, rec: Saved, handed: Option<Box<session::Handed>>) -> anyhow::Result<()> {
        if let (Some(inbox), Some(manifest)) = (&self.inbox, &rec.mail)
            && inbox.transfer(&rec.id).await?.is_some_and(|state| state.manifest == *manifest && state.role == inbox::transfer::Role::Source)
        {
            return self.restore_native_source(rec, handed).await;
        }
        let prepared = self.prepare_native_import(rec, handed).await.map_err(anyhow::Error::msg)?;
        self.move_in_prepared(prepared, !self.is_held()).await
    }

    /// True when the local conversation store OR per-machine `closed-sessions.log` already holds a
    /// durable close tombstone for `id` (Bugbash #15 / RT-Fix-2 anti-resurrection).
    pub fn is_closed_committed(&self, id: &str) -> bool {
        if self.is_closed_tombstoned(id) {
            return true;
        }
        let store = match self.convo.get() {
            Some(crate::convo::inbox::Source::Store(st)) => Some(st.clone()),
            Some(crate::convo::inbox::Source::Held(h)) => h.current(),
            None => None,
        };
        store.is_some_and(|st| is_closed_in_store(&st, id))
    }

    /// Pre-handover active drain (Part 3): stop admitting new turns, wait up to `max_wait` for
    /// active streaming turns to reach a clean turn boundary and flush `input_stages` /
    /// `input_retained` / `input_receipts`, and cleanly drain any remaining `owned_reach` runs.
    /// Returns `true` if every session reached a clean turn boundary before `max_wait`.
    pub async fn quiesce_for_handover(&self, max_wait: Duration) -> bool {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        if sessions.is_empty() {
            return true;
        }
        for s in &sessions {
            s.stop_taking();
        }
        let all_quiesced = || sessions.iter().all(|s| s.quiesced_for_handover());
        let deadline = std::time::Instant::now() + max_wait;
        while !all_quiesced() {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            let wait = self.changed.listen();
            if all_quiesced() {
                break;
            }
            if crate::rt::timeout(rem, wait).await.is_err() {
                break;
            }
        }
        for s in &sessions {
            if !s.owned_reach.lock().is_empty() {
                s.drain_owned_reach();
            }
        }
        all_quiesced()
    }

    /// Resume admitting turns on all sessions after a rolled-back blue/green handover.
    pub fn resume_taking_all(&self) {
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        for s in sessions {
            s.resume_taking();
        }
    }

    fn move_in_plain(&self, rec: Saved, handed: Option<Box<session::Handed>>, input: Option<super::admission::Input>, stop_outlived: bool) -> anyhow::Result<()> {
        if self.is_closed_committed(&rec.id) {
            tracing::info!(session = %rec.id, "refusing move_in for session with durable close tombstone");
            if let Some(h) = handed {
                stop_process(h.process.pid);
            }
            return Ok(());
        }
        match handed {
            Some(h) => {
                let (harness, ran) = (rec.harness.clone(), rec.ran.clone());
                let session = self.open_seeded_with_input(Some(rec.id), rec.spec, None, Some(h), kept_pairs(rec.inbox, rec.inbox_digests), true, false, input)?;
                // What its harness runs stays under it; the watch finds the rest again.
                *session.ran.lock() = (harness, ran);
                *session.carried.lock() = rec.carried;
                restore_owned_reach(&session, rec.owned_reach);
                Ok(())
            }
            None => {
                // ZERO pre-promotion kills (Rev-RT-Tidy P1): during blue/green pre-promotion
                // import (`take_session` passes `stop_outlived = false`, and green's `Host` is
                // held), blue still owns the live harness process and stops/reaps it strictly
                // AFTER `sup.promote` commits (or during `roll_back`).
                if stop_outlived && !self.is_held() {
                    let outlived = super::survivors::alive(&rec.harness.iter().cloned().collect::<Vec<_>>());
                    if !outlived.is_empty() {
                        super::survivors::stop(&outlived.iter().map(|r| r.pid).collect::<Vec<_>>());
                    }
                }
                // Also by the process groups and sessions what it was seen running made (macOS hides Apple programs' marks).
                let known = HashMap::from([(rec.id.clone(), rec.harness.iter().chain(&rec.ran).cloned().collect())]);
                let found = super::survivors::scan_known(&[(rec.id.clone(), None)], &known);
                let apart = found.get(&rec.id).map(|f| f.apart.clone()).unwrap_or_default();
                let now_s = u64::try_from(self.clock.unix_s()).unwrap_or(0);
                let seed = (rec.epoch > 0).then(|| session::Seed { events: Vec::new(), state: super::model::State { epoch: rec.epoch, ..Default::default() }, items: None, from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: true });
                self.open_record_with_input(rec, seed, apart, now_s, true, input).map(|_| ())
            }
        }
    }

    /// The image the sessions were handed to never came (the exec failed): this one goes on with
    /// them, their processes included.
    pub fn take_back(&self) {
        self.sessions.lock().clear();
        // Each says how it stands again as it goes on.
        {
            let mut r = self.room.lock();
            r.working.clear();
            r.waiting.clear();
        }
        // Their lanes end as what they hold is done, and each session's next lane waits for its
        // last: what it was sent before goes first.
        let lanes: Vec<(String, SessionLane)> = self.lanes.lock().drain().collect();
        {
            let mut ending = self.ending.lock();
            for (id, lane) in lanes {
                ending.insert(id, lane.ended);
            }
        }
        self.restore();
    }

    /// Where the sessions handed to the next image are written: beside their record.
    fn handover_path(&self) -> Option<PathBuf> {
        self.file.as_ref().map(|f| f.with_file_name("agent-handover.json"))
    }

    /// The sessions the previous image of this process handed over ([`Host::hand_over_all`]),
    /// once: the file goes as it's read.
    fn take_handover(&self) -> HashMap<String, Box<session::Handed>> {
        let Some(path) = self.handover_path() else { return HashMap::new() };
        let Ok(raw) = std::fs::read(&path) else { return HashMap::new() };
        let _ = std::fs::remove_file(&path);
        let mut map: HashMap<String, Box<session::Handed>> = serde_json::from_slice(&raw).unwrap_or_else(|e| {
            tracing::warn!(error = %e, file = %path.display(), "unreadable agent session handover: they start again");
            HashMap::new()
        });
        // A successor upgrade (macOS, Windows): the descriptors in the record are the previous
        // runner's, not this process's. The supervisor carried the real ones to this process and
        // named them in the environment, three per session on Unix (five on Windows: the process
        // and job handles too), in the order the sessions were handed (sorted by id), which this
        // re-maps the same way. An in-place re-exec (Linux) carries the descriptors at their own
        // numbers, so nothing is named and nothing is re-mapped.
        if let Some(carried) = crate::os::supervise::handed_sessions() {
            remap_handed(&mut map, &carried);
        }
        map
    }

    /// Continue the sessions recorded before a restart (`restore_from`, without the conversation
    /// store).
    pub fn restore(&self) {
        self.restore_from(None);
    }

    /// Continue the sessions recorded before a restart. Those the previous image of this process
    /// handed over go on with their processes, still running. The rest start again, each with its
    /// timeline and state as the conversation store kept them (`crate::convo`), when it kept any;
    /// otherwise as before (a Claude Code session's history from its transcript).
    pub fn restore_from(&self, store: Option<&crate::convo::store::Store>) {
        self.restore_with_authority(store, None);
    }

    pub(crate) fn restore_with_authority(&self, store: Option<&crate::convo::store::Store>, manager: Option<&crate::convo::raft::Manager>) {
        tracing::info!(how = %crate::os::contain::how(), "agents' processes are held together by");
        let fenced = match self.native_restore_fences() {
            Ok(fenced) => fenced,
            Err(why) => { tracing::warn!(%why, "native ownership markers could not be read; automatic restore remains fenced"); return; }
        };
        let mut handed = self.take_handover();
        // A marker only withholds action. Exact durable ownership is reconciled asynchronously
        // before this process may stop a shared survivor or start a replacement writer.
        handed.retain(|id, _| !fenced.contains(id));
        let mut saved: Vec<Saved> = match self.file.as_ref().map(|f| (f, std::fs::read(f))) {
            Some((file, Ok(raw))) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                tracing::warn!(error = %e, file = %file.display(), "unreadable agent session record; starting without it");
                Vec::new()
            }),
            _ => Vec::new(),
        };
        saved.retain(|saved| !fenced.contains(&saved.id));
        // Restoring intent can precede the active-record write. Recover that snapshot only
        // when no newer active record exists. Corrupt markers remain safely archived.
        let mut recovering = HashMap::new();
        let mut snapshot_restore = HashSet::new();
        let mut foreign_or_busy = fenced.clone();
        let mut archive_file_guards = Vec::new();
        let directory = self.archive_dir();
        if let Some(entries) = directory.and_then(|p| std::fs::read_dir(p).ok()) {
            for entry in entries.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")) {
                let path = entry.path();
                let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned();
                if fenced.contains(&id) { continue; }
                let lock = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(false).write(true), 0o600).open(path.with_extension("lock"));
                let lock = match lock {
                    Ok(lock) if lock.try_lock().is_ok() => lock,
                    _ => { foreign_or_busy.insert(id); continue; }
                };
                // Hold the machine lock through replay, active save and marker retirement.
                archive_file_guards.push(lock);
                match ArchivedSession::read(&path) {
                    Ok(archive) if archive.phase == ArchivePhase::Restoring && archive.restore_host == self.file => {
                        let id = archive.saved.id.clone();
                        if self.archive_path(&id).is_ok_and(|expected| expected == path) {
                            let matching = saved.iter().any(|s| s.id == id && s.restore_revision.is_some() && s.restore_revision == archive.saved.restore_revision);
                            if !matching {
                                saved.retain(|s| s.id != id);
                                saved.push(archive.saved.clone());
                                snapshot_restore.insert(id.clone());
                            }
                            recovering.insert(id, (path, archive));
                        }
                    }
                    Ok(archive) if archive.phase == ArchivePhase::Restoring => { foreign_or_busy.insert(id); }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(file = %path.display(), error = %e, "unreadable agent archive; left archived"),
                }
            }
        }
        for record in &saved {
            if self.owner_fences.check(&record.id).is_err() {foreign_or_busy.insert(record.id.clone());}
            // A Raft group reopens from its committed state once the election establishes ownership.
            // The process record is only evidence of a survivor that must be stopped first.
            if let Some(status)=manager.and_then(|m|m.status(&record.id)) {
                foreign_or_busy.insert(record.id.clone());
                if status.owner.as_ref().is_some_and(|owner|owner!=&status.node) && status.epoch>=record.epoch
                    && let Some(inbox)=&self.inbox && inbox.owner_fences.get(&record.id).is_none() {
                    // A crash can precede the first loss notification. The former local process
                    // record and the newer committed owner establish the same durable retry intent.
                    let mut fence=inbox.owner_fences.begin(&record.id,record.epoch,status.epoch);
                    fence.provider=record.harness.as_ref().map(|r|(r.pid,r.started));
                    if let Err(e)=inbox.owner_fences.save(&fence) {tracing::error!(session=%record.id,error=%e,"could not persist the restored former-owner fence");}
                }
            } else if manager.is_some()
                && !matches!(store.map(|db| db.has_raft_projection(&record.id)), Some(Ok(false))) {
                // An unpublished Raft group needs its durable state and an elected owner.
                // A failed lookup also withholds local replay until custody is established.
                foreign_or_busy.insert(record.id.clone());
            }
            if let Some(revision) = &record.restore_revision { self.restore_revisions.lock().insert(record.id.clone(), revision.clone()); }
        }
        let mut restored = Vec::new();
        let mut pruned_closed = false;
        // A harness that outlived the runner it ran under (a crash, the system stopping only the
        // runner) is stopped first, so no second one resumes its conversation beside it; what it
        // started is kept, and taken back over with the rest.
        let outlived: Vec<super::survivors::Ran> =
            super::survivors::alive(&saved.iter().filter(|s| !handed.contains_key(&s.id)).filter_map(|s| s.harness.clone()).collect::<Vec<_>>());
        if !outlived.is_empty() {
            tracing::info!(processes = ?outlived.iter().map(|r| r.pid).collect::<Vec<_>>(), "agent harnesses outlived their runner: stopped before their sessions resume");
            super::survivors::stop(&outlived.iter().map(|r| r.pid).collect::<Vec<_>>());
        }
        let now_s = u64::try_from(self.clock.unix_s()).unwrap_or(0);
        // What the sessions started that still runs: found by their mark, by the process groups and sessions what
        // they were seen running made (macOS hides Apple programs' marks), and as recorded.
        let known: HashMap<String, Vec<super::survivors::Ran>> = saved.iter().map(|s| (s.id.clone(), s.harness.iter().chain(&s.ran).cloned().collect())).collect();
        let found = super::survivors::scan_known(&saved.iter().map(|s| (s.id.clone(), None)).collect::<Vec<_>>(), &known);
        for s in saved {
            let id = s.id.clone();
            if foreign_or_busy.contains(&id) {
                // Another instance is restoring this id. The old record must neither start
                // it again nor kill the new instance's process group by the shared id.
                if let Some(h) = handed.remove(&id) { stop_process(h.process.pid); }
                continue;
            }
            // Bugbash #15 (M4) & RT-Fix-2 (#3, #5): check durable close tombstones (`closed-sessions.log`
            // AND conversation store `closed_sessions` / `sessions.closed_at`) UNCONDITIONALLY, even
            // when a stale `recovering` archive marker exists on disk! Backfill `Row::Closed` into
            // `store`, retire stale archive markers, stop orphaned processes, and prune `harness.json`.
            let tombstoned = self.is_closed_tombstoned(&id);
            let closed_in_store = store.is_some_and(|st| is_closed_in_store(st, &id)) || self.is_closed_committed(&id);
            if tombstoned || closed_in_store {
                if tombstoned
                    && let Some(st) = store
                    && !is_closed_in_store(st, &id)
                {
                    st.put(vec![crate::convo::rows::Row::Closed { session: id.clone(), at: crate::util::now_ms() }]);
                    let _ = st.sync();
                }
                if let Some((path, _)) = recovering.get(&id) {
                    if let Err(e) = ArchivedSession::retire(path) {
                        tracing::warn!(session = %id, file = %path.display(), error = %e, "could not retire stale recovering archive for closed session");
                    }
                } else if let Ok(path) = self.archive_path(&id)
                    && path.exists()
                    && let Err(e) = ArchivedSession::retire(&path)
                {
                    tracing::warn!(session = %id, file = %path.display(), error = %e, "could not retire stale archive for closed session");
                }
                if let Some(h) = handed.remove(&id) { stop_process(h.process.pid); }
                let mut processes = super::survivors::alive(&s.ran);
                if let Some(h) = &s.harness { processes.extend(super::survivors::alive(std::slice::from_ref(h))); }
                if let Some(found) = found.get(&id) { processes.extend(found.apart.iter().chain(&found.agents).cloned()); }
                super::survivors::stop(&processes.iter().map(|r| r.pid).collect::<Vec<_>>());
                if let Some(group) = crate::os::contain::Group::existing(&id) { group.kill(); group.remove(); }
                pruned_closed = true;
                continue;
            }
            if let Some((_, archive)) = recovering.get(&id) {
                if let Err(e) = archive.restore_files(&self.files_dir.join(&id)) {
                    tracing::warn!(session = %id, error = %e, "restored agent's attachments could not be recovered; intent retained");
                    continue;
                }
                // A restore can start its harness before saving that process's PID. Stop all
                // marked work before replaying its intent, not merely recorded harness PIDs.
                let mut processes = super::survivors::alive(&s.ran);
                if let Some(h) = &s.harness { processes.extend(super::survivors::alive(std::slice::from_ref(h))); }
                if let Some(found) = found.get(&id) { processes.extend(found.apart.iter().chain(&found.agents).cloned()); }
                super::survivors::stop(&processes.iter().map(|r| r.pid).collect::<Vec<_>>());
                if let Some(h) = handed.remove(&id) { stop_process(h.process.pid); }
                if let Some(group) = crate::os::contain::Group::existing(&id) { group.kill(); group.remove(); }
            }
            if !recovering.contains_key(&id) && self.archive_path(&id).is_ok_and(|p| p.exists()) {
                // A crash between the durable archive and active-record removal must finish
                // stopping that session, including its recorded background work.
                let mut processes = super::survivors::alive(&s.ran);
                if let Some(found) = found.get(&id) { processes.extend(found.apart.iter().chain(&found.agents).cloned()); }
                super::survivors::stop(&processes.iter().map(|r| r.pid).collect::<Vec<_>>());
                if let Some(group) = crate::os::contain::Group::existing(&id) { group.kill(); group.remove(); }
                continue;
            }
            if let Some(h) = handed.remove(&id) {
                let pid = h.process.pid;
                // With the ids it brought and hasn't taken in, which its record keeps (CP-T3.2).
                match self.open_seeded(Some(s.id.clone()), s.spec.clone(), None, Some(h), kept_pairs(s.inbox.clone(), s.inbox_digests.clone()), false, false) {
                    Ok(session) => {
                        // What its harness runs stays under it; the watch finds the rest again.
                        *session.ran.lock() = (s.harness.clone(), s.ran.clone());
                        *session.carried.lock() = s.carried.clone();
                        restore_owned_reach(&session, s.owned_reach.clone());
                        if let Some((path, _)) = recovering.get(&id) { restored.push(path.clone()); }
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(session = %id, error = %format!("{e:#}"), "could not go on with an agent session's process: it starts again");
                        stop_process(pid);
                    }
                }
            }
            let seed = if snapshot_restore.contains(&id) {
                recovering.get(&id).map(|(_, archive)| archive.seed())
            } else {
                store.and_then(|st| kept_seed(st, &id)).or_else(|| recovering.get(&id).map(|(_, archive)| archive.seed()))
            };
            let from_store = seed.is_some();
            let cut = s.cut;
            let apart = found.get(&id).map(|f| f.apart.clone()).unwrap_or_default();
            // Its claim's room is held again as placement starts (LB03): let go if it can't go on.
            let claim = s.spec.claim.clone();
            match self.open_record(s, seed, apart, now_s, false) {
                Ok(left) => {
                    tracing::info!(session = %id, from_store, cut, left_running = left, "agent session continued after a restart");
                    if let Some((path, _)) = recovering.get(&id) { restored.push(path.clone()); }
                }
                Err(e) => {
                    tracing::warn!(session = %id, error = %format!("{e:#}"), "could not continue an agent session");
                    free_claim(claim);
                }
            }
        }
        if !restored.is_empty() {
            match self.save_checked() {
                Ok(()) => for path in restored {
                    if let Err(e) = ArchivedSession::retire(&path) { tracing::warn!(file = %path.display(), error = %e, "restored agent's marker could not be retired; retry remains safe"); }
                },
                Err(e) => tracing::warn!(error = %e, "restored agents' records were not synced; restore intents retained"),
            }
        } else if pruned_closed
            && let Err(e) = self.save_checked()
        {
            tracing::warn!(error = %e, "could not prune closed agent records from host state");
        }
        drop(archive_file_guards);
        // Handed over without a record to go on from: nothing goes on with them.
        for h in handed.into_values() {
            stop_process(h.process.pid);
        }
    }

    /// Start a session again from its record: its queue and pause as they were and, when a turn of
    /// its was cut short, that turn picked up first.
    /// `apart`: what it started that still runs on its own, found by its mark (`survivors::scan`).
    /// What it started that still runs (that, and what its record says) is taken back over as
    /// left running. How many such were found. `back`: this host takes it back (blue/green that
    /// never happened).
    fn open_record(&self, s: Saved, seed: Option<session::Seed>, apart: Vec<super::survivors::Ran>, now_s: u64, back: bool) -> anyhow::Result<usize> {
        self.open_record_with_input(s, seed, apart, now_s, back, None)
    }

    fn open_record_with_input(&self, s: Saved, seed: Option<session::Seed>, apart: Vec<super::survivors::Ran>, now_s: u64, back: bool, input: Option<super::admission::Input>) -> anyhow::Result<usize> {
        let seed = match s.carried.clone() {
            Some(items) => {
                let mut seed = seed.unwrap_or_else(|| session::Seed { events: Vec::new(), state: super::model::State { cwd: session::resolve_cwd(s.spec.cwd.as_deref()), ..Default::default() }, items: None, from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: false });
                seed.items = Some(items);
                Some(seed)
            }
            None => seed,
        };
        // The epoch its record keeps is the least it goes on at: the conversation store's copy of
        // its state can be from before a hand-over raised it, and a session the store kept nothing
        // of has no state at all. Started below it, the server takes it for a copy left behind and
        // has this machine let it go, and no machine runs it (Hex, 2026-11-11: at 0, the server at 3).
        let seed = match seed {
            Some(mut seed) => {
                seed.state.epoch = seed.state.epoch.max(s.epoch);
                Some(seed)
            }
            None if s.epoch > 0 => Some(session::Seed { events: Vec::new(), state: super::model::State { epoch: s.epoch, cwd: session::resolve_cwd(s.spec.cwd.as_deref()), ..Default::default() }, items: None, from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: true }),
            None => None,
        };
        let cut = s.cut;
        // What it started that still runs, taken back over (its stopped harness not among it).
        let mut alive = apart;
        for r in super::survivors::alive(&s.ran).into_iter().filter(|r| !super::survivors::login_agent(&r.command)) {
            if !alive.iter().any(|a| a.pid == r.pid) {
                alive.push(r);
            }
        }
        if let Some(h) = &s.harness {
            alive.retain(|r| r.pid != h.pid);
        }
        let trees = super::survivors::trees(&alive);
        let session = self.open_seeded_with_input(Some(s.id), s.spec, seed, None, kept_pairs(s.inbox, s.inbox_digests), back, false, input)?;
        restore_owned_reach(&session, s.owned_reach);
        let paused = s.pause.is_some() || s.pause_at.is_some() || s.manual_resume || s.move_on_limit || s.wait_at_limit;
        if !trees.is_empty() {
            session.ran.lock().1.clone_from(&alive);
            *session.left.lock() = trees.iter().map(|(root, _)| root.clone()).collect();
        }
        // Shown once each, and what it showed as left running that has ended since, ended.
        let apart = alive.iter().map(|r| r.pid).collect();
        let mut core = session.core.lock();
        if settle_left(&mut core.state.tasks, trees.iter().map(|(root, _)| super::survivors::task(root)).collect(), &apart, now_s) {
            core.touch_state();
        }
        drop(core);
        if !s.queue.is_empty() || paused || cut {
            let mut core = session.core.lock();
            // Records written before inline image base64 was removed from `State` carry both
            // `path` and `data_base64`: drop the redundant base64 so restored queues stay small.
            let mut queue = s.queue;
            for item in &mut queue {
                for a in &mut item.attachments {
                    if a.path.is_some() {
                        a.data_base64.clear();
                    }
                }
            }
            core.state.queue = queue;
            // A check under way when it stopped is asked again.
            core.state.pause = s.pause.map(|p| super::model::Pause { checking: None, ..p });
            core.state.pause_at = s.pause_at;
            core.state.manual_resume = s.manual_resume;
            core.state.move_on_limit = s.move_on_limit;
            core.state.wait_at_limit = s.wait_at_limit;
            core.state.move_plan = s.move_plan;
            // Forced crash mid-turn (`s.cut == true`): queue pick-up with any surviving processes.
            // Clean quiesced handover/shutdown finishes turns first (`s.cut == false`).
            if cut {
                picks_up(&mut core.state.queue, &super::survivors::said(&trees, now_s));
            }
            core.touch_state();
        }
        Ok(trees.len())
    }

    /// Every [`WATCH_EVERY`] by its clock, what each session's harness runs: noted (and kept in the
    /// record when it changes), and what it started that runs on once no longer under it (a command
    /// that daemonized, a harness started again) taken over as left running, until it ends.
    fn watch(&self) {
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.me.clone();
        let clock = Arc::clone(&self.clock);
        crate::rt::spawn(async move {
            loop {
                clock.sleep(WATCH_EVERY).await;
                let Some(h) = me.upgrade() else { return };
                let sessions: Vec<Arc<Session>> = h.sessions.lock().values().cloned().collect();
                let which: Vec<(String, Option<u32>)> = sessions.iter().map(|s| (s.id.clone(), *s.pid.lock())).collect();
                let known: Vec<super::survivors::Ran> = sessions.iter().flat_map(|s| s.ran.lock().1.clone()).collect();
                let now_s = u64::try_from(clock.unix_s()).unwrap_or(0);
                // Agents between turns whose harness runs: what their commands left running apart
                // from it (`nohup … &`, a daemon, what a harness before this one started) goes now.
                // Their harness's own background tasks run under it, and end with the agent.
                let settled: std::collections::HashSet<String> = sessions.iter().filter(|s| s.pid.lock().is_some() && super::session::settled(s)).map(|s| s.id.clone()).collect();
                let adopted: Vec<(String, super::survivors::Ran)> = sessions.iter().filter(|s| settled.contains(&s.id)).flat_map(|s| s.left.lock().iter().map(|r| (s.id.clone(), r.clone())).collect::<Vec<_>>()).collect();
                let harnesses = sessions.clone();
                let seen_running: HashMap<String, Vec<super::survivors::Ran>> = sessions.iter().map(|s| (s.id.clone(), { let r = s.ran.lock(); r.0.iter().chain(&r.1).cloned().collect() })).collect();
                let look = move || {
                    let mut seen = super::survivors::scan_known(&which, &seen_running);
                    // Never an agent's own harness (`survivors::spare`): each is read again once the
                    // look is over, for one that started while it went on.
                    let now: HashMap<String, Option<u32>> = harnesses.iter().map(|s| (s.id.clone(), *s.pid.lock())).collect();
                    let host = std::process::id();
                    let stale = super::survivors::spare(&mut seen, &which, &now, host);
                    let running: std::collections::HashSet<u32> = now.values().flatten().copied().collect();
                    let adopted: Vec<super::survivors::Ran> = adopted.into_iter().filter(|(id, r)| !stale.contains(id) && super::survivors::leftover(r, &running, host)).map(|(_, r)| r).collect();
                    // Shells' ssh-agents are no session's work: stopped once old enough.
                    let (agents, leftovers) = super::survivors::to_stop(&seen, &settled, now_s);
                    if !agents.is_empty() {
                        tracing::info!(count = agents.len(), "stopping the ssh-agents shells' startup files left in agents' sessions");
                        super::survivors::stop(&agents);
                    }
                    if !leftovers.is_empty() || !adopted.is_empty() {
                        let what: Vec<String> = seen.iter().filter(|(id, _)| settled.contains(*id)).flat_map(|(_, s)| &s.apart).chain(&adopted).take(8).map(|r| format!("{} {}", r.pid, super::survivors::shown(&r.command))).collect();
                        tracing::info!(count = leftovers.len() + adopted.len(), ?what, "stopping what agents' commands left running, now that they're between turns");
                        super::survivors::stop(&leftovers);
                        adopted.iter().for_each(super::survivors::stop_tree);
                    }
                    (seen, super::survivors::alive(&known), stale)
                };
                let Ok((seen, alive, stale)) = crate::rt::blocking(look).await else { continue };
                let alive: HashMap<u32, u64> = alive.into_iter().map(|r| (r.pid, r.started)).collect();
                let mut changed = false;
                // One whose harness changed while it was looked at is looked at again next time.
                for s in sessions.iter().filter(|s| !stale.contains(&s.id)) {
                    if h.note(s, seen.get(&s.id).cloned().unwrap_or_default(), &alive, now_s) {
                        changed = true;
                    }
                }
                if changed {
                    h.mark_dirty();
                }
                h.looks.fetch_add(1, Ordering::AcqRel);
                h.metrics.harness_polls.inc();
                h.changed.notify();
            }
        });
    }

    /// One session's look (`watch`): whether what's kept of it changed. What it started that runs
    /// apart from its harness (marked as its, or as recorded and still running) is left running.
    fn note(&self, s: &Session, seen: super::survivors::Seen, alive: &HashMap<u32, u64>, now_s: u64) -> bool {
        let harness = *s.pid.lock();
        let running = harness.is_some();
        let mut ran = s.ran.lock();
        let still = |r: &super::survivors::Ran| alive.get(&r.pid) == Some(&r.started);
        // Everything under it now, not only what's noted (a record keeps so many).
        let under = |pid: u32| seen.below.contains(&pid) || seen.under.iter().any(|r| r.pid == pid);
        let mut apart = seen.apart;
        // As recorded, still running, neither under it nor marked (it cleared its environment).
        // Never its harness, which an older look may have noted apart from it (`survivors::spare`).
        let own: std::collections::HashSet<u32> = harness.into_iter().collect();
        for r in ran.1.iter().filter(|r| !under(r.pid) && still(r) && !super::survivors::login_agent(&r.command) && super::survivors::leftover(r, &own, std::process::id())) {
            if !apart.iter().any(|a| a.pid == r.pid) {
                apart.push(r.clone());
            }
        }
        let now_apart: std::collections::HashSet<u32> = apart.iter().map(|r| r.pid).collect();
        let mut left = s.left.lock();
        let mut new_left = Vec::new();
        for (root, _) in super::survivors::trees(&apart) {
            if !left.iter().any(|l| l.pid == root.pid) {
                new_left.push(root.clone());
                left.push(root);
            }
        }
        // Left running that ended.
        left.retain(|l| now_apart.contains(&l.pid));
        let mut next = (if running { seen.harness } else { ran.0.clone() }, seen.under);
        next.1.extend(apart);
        let changed = *ran != next;
        *ran = next;
        drop((ran, left));
        let taken = new_left.iter().map(|root| super::model::Task { summary: Some(format!("Left running, apart from the agent (process {})", root.pid)), ..super::survivors::task(root) }).collect();
        let mut core = s.core.lock();
        if settle_left(&mut core.state.tasks, taken, &now_apart, now_s) {
            core.touch_state();
        }
        changed
    }

    fn mark_dirty(&self) {
        if self.file.is_none() || self.handed_over.load(Ordering::Acquire) || self.dirty.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.me.clone();
        let clock = Arc::clone(&self.clock);
        crate::rt::spawn(async move {
            // Coalesce bursts (a session's id arriving, its queue changing) into one write.
            clock.sleep(SAVE_AFTER).await;
            if let Some(h) = me.upgrade() {
                h.dirty.store(false, Ordering::Release);
                if h.handed_over.load(Ordering::Acquire) {
                    return;
                }
                let _ = crate::rt::blocking(move || h.save_now()).await;
            }
        });
    }

    /// `s`'s record ([`record`]), with the ids it brought that its inbox hasn't taken in yet
    /// ([`Inbox::waiting`]): a restart before they're in brings them again, so a message it took
    /// where it was, sent again here, is still its repeat.
    fn recorded(&self, s: &Session) -> Saved {
        let mut rec = record(s);
        rec.restore_revision = self.restore_revisions.lock().get(&s.id).cloned();
        if let Some(inbox) = &self.inbox {
            let waiting = inbox.waiting(&s.id);
            if !waiting.is_empty() {
                (rec.inbox, rec.inbox_digests) = split_kept(waiting);
            }
        }
        rec
    }

    fn save_now(&self) {
        if let Err(e) = self.save_checked() {
            tracing::warn!(error = %e, file = ?self.file, "could not record agent sessions");
        }
    }

    /// Archive/restore must not acknowledge a failed record write. Serialize both snapshots
    /// and writes so a delayed ordinary save cannot replace a transition's newer snapshot.
    fn save_checked(&self) -> std::io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let _write = self.record_write.lock();
        let sessions: Vec<Arc<Session>> = self.sessions.lock().values().cloned().collect();
        let saved: Vec<Saved> = sessions.iter().map(|s| self.recorded(s)).collect();
        let json = serde_json::to_vec_pretty(&saved).map_err(std::io::Error::other)?;
        crate::util::write_secret(file, &json, 0o600)?;
        file.parent().map_or(Ok(()), crate::blobs::chunks::sync_dir)?;
        self.saves.fetch_add(1, Ordering::AcqRel);
        self.metrics.harness_records_written.inc();
        self.changed.notify();
        Ok(())
    }
}

/// Whether `KILN_INBOX` turns sessions' inboxes off here (said once as it's read).
fn inbox_off() -> bool {
    let off = std::env::var("KILN_INBOX").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"));
    if off {
        tracing::info!(target: "kiln.sends", event = "inbox_off", "sessions' inboxes are off (KILN_INBOX): messages aren't checked for repeats");
    }
    off
}

/// The records a host's sessions' inboxes keep in its folder `dir`, where it keeps no conversation store: none when
/// `KILN_INBOX` is off, or they can't be opened (said, and messages then go on unchecked).
fn open_records(dir: &std::path::Path) -> Option<Arc<dyn kiln_seams::Records>> {
    if inbox_off() {
        return None;
    }
    let path = dir.join(crate::records::FILE);
    match crate::records::open(&path) {
        Ok(r) => Some(r),
        Err(e) => {
            tracing::warn!(target: "kiln.sends", event = "inbox_unavailable", file = %path.display(), error = %format!("{e:#}"), "sessions' inboxes couldn't open their records: messages aren't checked for repeats");
            None
        }
    }
}

/// Each session's inbox and journal in the machine's conversation store (`store`, [`crate::convo::inbox`]): none when
/// `KILN_INBOX` is off. The host's records file from before in `dir` is brought into the store the first time it's asked
/// anything; one that can't be opened is said, and the inbox goes on without its rows (their messages, sent again, are
/// taken again).
fn inbox_records(dir: Option<&std::path::Path>, store: crate::convo::inbox::Source) -> Option<Arc<dyn kiln_seams::Records>> {
    if inbox_off() {
        return None;
    }
    let path = dir.map(|d| d.join(crate::records::FILE)).filter(|p| p.exists());
    let legacy = path.and_then(|path| match crate::records::open(&path) {
        Ok(r) => Some((r, path)),
        Err(e) => {
            tracing::warn!(target: "kiln.sends", event = "inbox_legacy_unreadable", file = %path.display(), error = %format!("{e:#}"), "the inbox's file from before couldn't be opened: its rows aren't brought into the conversation store");
            None
        }
    });
    Some(Arc::new(crate::convo::inbox::InboxRecords::new(store, inbox::FAMILIES, legacy)))
}

/// A message's id and digest ([`inbox::digest`]): what a session's inbox takes once. None for a
/// command that isn't a message, or a message without an id.
/// A session as the lane hands it what it's sent: `Session` here, a stand-in in the sends
/// simulation, which runs this code (`inbox::sim`).
pub(crate) trait Taker {
    /// It's on its way elsewhere: it takes no messages.
    fn is_moving(&self) -> bool;
    /// The epoch it's at.
    fn epoch(&self) -> u64;
    /// Hands `c` to it: false when it can't take it (it's on its way elsewhere, or it ended).
    fn hand(&self, c: Command) -> bool;
}

impl Taker for Session {
    fn is_moving(&self) -> bool {
        Session::is_moving(self)
    }

    fn epoch(&self) -> u64 {
        Session::epoch(self)
    }

    fn hand(&self, c: Command) -> bool {
        self.command(c)
    }
}

/// Command `c` for session `id` (held here as `s`; none: it isn't), in its turn down its lane, sent
/// for `epoch` when the sender says, at `at`: a message through its `inbox` (none: unchecked), and
/// on to the session if it's new there; anything else straight on. What to tell the message's
/// sender (none for a command that isn't a message).
pub(crate) async fn take_message<T: Taker + ?Sized>(inbox: Option<&Inbox>, id: &str, s: Option<&T>, c: Command, epoch: Option<u64>, at: i64) -> Option<Said> {
    let message = message_of(&c);
    let Some(s) = s else {
        return message.map(|(message, _)| Said { message, answer: Err(inbox::Refusal::NoSession { session: id.to_owned() }) });
    };
    let Some((message, digest)) = message else {
        s.hand(c);
        return None;
    };
    // On its way elsewhere: refused before its inbox takes it, so what goes with it stays as it
    // was when it began to move.
    if s.is_moving() {
        return Some(Said { message, answer: Err(gone(s, id)) });
    }
    let answer = match inbox {
        Some(inbox) => {
            let took = std::time::Instant::now();
            let mut answer = inbox.accept(id, &message, &digest, epoch, at).await;
            // Its inbox isn't at the epoch it's at (opening it failed): behind it, or fenced at one
            // it has left (it came back here higher). Opened now, and the message taken again.
            let lagging = match &answer {
                Err(inbox::Refusal::Behind { here, .. }) => *here < s.epoch(),
                Err(inbox::Refusal::Moved { epoch: at, .. }) => *at < s.epoch(),
                _ => false,
            };
            if lagging {
                match inbox.open(id, s.epoch()).await {
                    Ok(_) => answer = inbox.accept(id, &message, &digest, epoch, at).await,
                    Err(e) => tracing::warn!(target: "kiln.sends", event = "inbox_open_failed", session = %id, error = %e, "a session's inbox couldn't be opened: its messages are refused until it can"),
                }
            }
            crate::metrics::sends().take_seconds.observe(took.elapsed().as_secs_f64());
            if let Ok(a) = &answer
                && !a.repeat
                && !s.hand(c)
            {
                // It couldn't take it after all: it's on its way elsewhere, or it ended. Taken
                // back, so it's taken where it goes when it's sent again.
                if let Err(e) = inbox.unaccept(id, &message).await {
                    tracing::warn!(target: "kiln.sends", event = "unaccept_failed", session = %id, %message, error = %e, "a message a session couldn't take stays taken: its repeat would be answered, not delivered");
                }
                answer = Err(gone(s, id));
            }
            answer
        }
        // No inbox: on as it comes, unchecked (place 0).
        None if s.hand(c) => Ok(Answer { session: id.to_owned(), message: message.clone(), epoch: s.epoch(), at, seq: 0, repeat: false }),
        None => Err(gone(s, id)),
    };
    Some(Said { message, answer })
}

/// A message for session `id` (held here as `s`; none: it isn't), sent for `epoch`, that this machine
/// couldn't read, its id `message` read: what to tell its sender, from its `inbox`
/// ([`Inbox::unreadable`]). A repeat of one it took is answered as one, so its sender's retry is
/// never a second message; one it never took is refused for good; one for an epoch the session
/// isn't at here is refused so, and sent where it is. Nothing is said while the inbox can't be read,
/// or without one: the sender's wait ends as it does.
pub(crate) async fn unread_message<T: Taker + ?Sized>(inbox: Option<&Inbox>, id: &str, s: Option<&T>, message: String, epoch: Option<u64>, why: &str, at: i64) -> Option<Said> {
    let Some(s) = s else {
        return Some(Said { message, answer: Err(inbox::Refusal::NoSession { session: id.to_owned() }) });
    };
    if s.is_moving() {
        return Some(Said { message, answer: Err(gone(s, id)) });
    }
    let inbox = inbox?;
    let mut answer = inbox.unreadable(id, &message, epoch, why, at).await;
    // Its inbox behind the epoch it's at (opening it failed): opened now, and asked again.
    let lagging = match &answer {
        Err(inbox::Refusal::Behind { here, .. }) => *here < s.epoch(),
        Err(inbox::Refusal::Moved { epoch: at, .. }) => *at < s.epoch(),
        _ => false,
    };
    if lagging && inbox.open(id, s.epoch()).await.is_ok() {
        answer = inbox.unreadable(id, &message, epoch, why, at).await;
    }
    if let Err(e @ inbox::Refusal::Unavailable { .. }) = &answer {
        tracing::warn!(target: "kiln.sends", event = "unread_unanswered", session = %id, %message, error = %e, "a message this machine couldn't read isn't answered: its inbox can't be read now");
        return None;
    }
    Some(Said { message, answer })
}

/// Session `id` is here at `epoch` (`back`: taken back by this host at the epoch it left at), with
/// the ids of the messages it `brought`: its inbox opened (or taken back), and those taken as its own.
pub(crate) async fn arrive(inbox: &Inbox, id: &str, epoch: u64, brought: &[(String, String)], back: bool, at: i64) {
    if let Err(e) = inbox.arrive(id, epoch, brought, back, at).await {
        tracing::warn!(target: "kiln.sends", event = "inbox_open_failed", session = %id, error = %e, "a session's inbox couldn't take in what it brought, or be opened: its messages are refused until it can");
    }
}

/// The ids of the messages session `id` took that go with it when it leaves, each with its digest:
/// its inbox's newest ([`inbox::KEEP`]), the oldest of them first. Refused when they can't be read:
/// a session doesn't leave without them (CP-T3.2), or a message sent again where it went would be
/// taken there as new.
pub(crate) async fn carry(inbox: &Inbox, id: &str) -> Result<Vec<(String, String)>, inbox::Refusal> {
    inbox.carried(id, usize::try_from(inbox::KEEP).unwrap_or(usize::MAX)).await.inspect_err(|e| {
        tracing::warn!(target: "kiln.sends", event = "carry_failed", session = %id, error = %e, "a leaving session's inbox couldn't be read: it doesn't leave without the ids it took");
    })
}

pub(crate) fn message_of(c: &Command) -> Option<(String, String)> {
    match c {
        Command::Send { id, text, attachments, mode, overrides, reply_to, task } if !id.is_empty() => {
            let payload = inbox::send_digest(super::ops::peer_words(text), attachments);
            // Plain queued sends retain their exact historical identity. A command that
            // changes dispatch cannot answer one of their receipts as a successful repeat.
            let digest = if *mode == super::model::SendMode::Queue && overrides.is_none() && reply_to.is_none() && task.is_none() {
                payload
            } else {
                inbox::dispatch_digest(payload, ("send", mode, overrides, reply_to, task))?
            };
            Some((id.clone(), digest))
        }
        Command::SkillRun { id: Some(id), name, args, mode } if !id.is_empty() => {
            let legacy = inbox::digest(&format!("/{name} {}", args.as_deref().unwrap_or_default()), &[]);
            Some((id.clone(), inbox::dispatch_digest(legacy, ("skill", name, args, mode))?))
        }
        _ => None,
    }
}

/// Why session `s` couldn't take a message its inbox took: it's on its way elsewhere, or ended.
fn gone<T: Taker + ?Sized>(s: &T, id: &str) -> inbox::Refusal {
    if s.is_moving() { inbox::Refusal::Moved { session: id.to_owned(), epoch: s.epoch() } } else { inbox::Refusal::NoSession { session: id.to_owned() } }
}

/// Carried ids with their digests, from the lists a package or a record keeps them in (`ids`, and
/// `digests` in the same order): one from a runner before digests has none, and each is empty.
fn kept_pairs(ids: Vec<String>, digests: Vec<String>) -> Vec<(String, String)> {
    let mut d = digests.into_iter();
    ids.into_iter().map(|id| (id, d.next().unwrap_or_default())).collect()
}

/// `kept` (ids with their digests) as the lists a package or a record keeps them in: no digests
/// when none is known.
pub(crate) fn split_kept(kept: Vec<(String, String)>) -> (Vec<String>, Vec<String>) {
    let digests = if kept.iter().all(|(_, d)| d.is_empty()) { Vec::new() } else { kept.iter().map(|(_, d)| d.clone()).collect() };
    (kept.into_iter().map(|(id, _)| id).collect(), digests)
}

/// The ids of the messages a session brings from where it was: those in its queue, and those its
/// timeline shows it was sent (their words as its timeline keeps them may differ from how they
/// came: no digest).
fn brought_ids(seed: &session::Seed) -> Vec<(String, String)> {
    let mut ids: Vec<String> = seed.events.iter().filter_map(|e| match &e.body {
        Body::User { client_id: Some(c), .. } if !c.is_empty() => Some(c.clone()),
        _ => None,
    }).collect();
    ids.extend(seed.state.queue.iter().map(|q| q.id.clone()).filter(|q| !q.is_empty()));
    ids.into_iter().map(|id| (id, String::new())).collect()
}

/// What a session shows as left running, against what runs apart from it now (`apart`, by pid):
/// the tasks of the roots taken over now (`taken`) shown, once each (one that came back with its
/// timeline after a restart or an upgrade is shown already), and every one shown that no longer
/// runs ended, those it came back with included, which may have ended while no runner looked.
/// Whether any changed.
fn settle_left(tasks: &mut Vec<super::model::Task>, taken: Vec<super::model::Task>, apart: &std::collections::HashSet<u32>, now_s: u64) -> bool {
    use super::survivors::LEFT;
    // A second copy of one shown goes (older images showed it again on each restart).
    let mut shown = std::collections::HashSet::new();
    let before = tasks.len();
    tasks.retain(|t| !(t.live() && t.id.starts_with(LEFT)) || shown.insert(t.id.clone()));
    let mut changed = tasks.len() != before;
    for t in taken {
        if !shown.contains(&t.id) {
            tasks.push(t);
            changed = true;
        }
    }
    let ended = i64::try_from(now_s).unwrap_or(0).saturating_mul(1000);
    for t in tasks.iter_mut().filter(|t| t.live() && t.id.strip_prefix(LEFT).and_then(|p| p.parse::<u32>().ok()).is_some_and(|p| !apart.contains(&p))) {
        t.status = "completed".to_owned();
        t.ended = Some(ended);
        changed = true;
    }
    changed
}

/// The turn an unplanned restart cut short goes on first: kiln's word (shown as kiln's), ahead of
/// what was already queued, with what it started that still runs (`also`), unless it's waiting
/// there already (a second crash before it went out).
fn picks_up(queue: &mut Vec<QueueItem>, also: &str) {
    if queue.first().is_some_and(|q| q.text.starts_with(CUT_BY_RESTART)) {
        return;
    }
    let now = super::core::Core::now();
    queue.insert(0, QueueItem { id: format!("{}restart-{now}", super::core::KEEP_ID), text: format!("{CUT_BY_RESTART}{also}"), at: now, attachments: Vec::new(), overrides: None, reply_to: None });
}

/// How often what the harnesses run is looked at.
pub const WATCH_EVERY: Duration = Duration::from_secs(10);
/// How long changes are gathered before the record is written.
pub const SAVE_AFTER: Duration = Duration::from_millis(500);

/// True when `store` already holds a durable close tombstone (`closed_sessions` or `sessions.closed_at`) for `id`.
fn is_closed_in_store(store: &crate::convo::store::Store, id: &str) -> bool {
    store.is_closed_committed(id).unwrap_or(false)
        || store.is_closed(id).unwrap_or(false)
        || store.kept_committed(id, 0).ok().flatten().is_some_and(|k| k.closed_at.is_some())
        || store.kept(id, 0).ok().flatten().is_some_and(|k| k.closed_at.is_some())
}

/// P0-1 (Blocker #9): strip server-authoritative fields from any session package arriving from
/// an untrusted peer runner (`!handover && from != "the kiln server"`), regardless of whether the
/// isolation image carries the `KEPT` prefix.
fn strip_untrusted_peer_spec(from: &str, handover: bool, spec: &mut session::Spec) {
    if !handover && from != "the kiln server" {
        spec.agentenv = None;
        spec.agentfile = None;
        spec.build_secrets.clear();
        spec.egress_ceiling.clear();
    }
}

/// A session's timeline and state as the conversation store kept them, for its restart: None when
/// the store kept nothing of it (or can't say in time), and the session starts as it always did.
fn kept_seed(store: &crate::convo::store::Store, id: &str) -> Option<session::Seed> {
    let kept = match store.kept(id, super::core::MAX_EVENTS) {
        Ok(Some(k)) => k,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(session = %id, error = %format!("{e:#}"), "the conversation store couldn't say what it kept of an agent session");
            return None;
        }
    };
    if kept.closed_at.is_some() {
        return None;
    }
    let state: super::model::State = kept.state.as_deref().and_then(|s| serde_json::from_str(s).ok())?;
    let mut events: Vec<super::model::Event> = kept.events.iter().filter_map(|e| serde_json::from_str(&e.body).ok()).collect();
    // Cut at the bound: from where a run of the server's digests begins, as the timeline lets go
    // of its oldest (`crate::wire::sums::run_after`).
    if kept.events.len() >= super::core::MAX_EVENTS
        && let Some(first) = events.first().map(|e| e.seq)
    {
        let from = crate::wire::sums::run_after(first);
        events.retain(|e| e.seq >= from);
    }
    if events.is_empty() {
        return None;
    }
    Some(session::Seed { events, state, items: None, from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: false })
}

/// Re-map the handed sessions' descriptors from what the supervisor carried to this process across
/// a successor upgrade (Unix: three pipes per session; the record's are the previous runner's).
/// The sessions are taken in id order, the order they were handed over, so each gets its own.
#[cfg(unix)]
fn remap_handed(map: &mut HashMap<String, Box<session::Handed>>, carried: &[i64]) {
    let mut ids: Vec<String> = map.keys().cloned().collect();
    ids.sort();
    for (i, id) in ids.iter().enumerate() {
        let Some(h) = map.get_mut(id) else { continue };
        if let Some(&[stdin, stdout, stderr]) = carried.get(i * 3..i * 3 + 3) {
            h.process.stdin = stdin as i32;
            h.process.stdout = stdout as i32;
            h.process.stderr = stderr as i32;
            // The harness is this process's to serve but not its child: watched, not reaped.
            h.process.foreign = true;
        } else {
            tracing::warn!(session = %id, "an agent session's pipes did not come across the upgrade; it starts again from its record");
        }
    }
}

/// Re-map the handed sessions' descriptors from what the supervisor carried to this process across
/// a successor upgrade (Windows: five handles per session — three pipes, the process and the job).
#[cfg(windows)]
fn remap_handed(map: &mut HashMap<String, Box<session::Handed>>, carried: &[i64]) {
    let mut ids: Vec<String> = map.keys().cloned().collect();
    ids.sort();
    for (i, id) in ids.iter().enumerate() {
        let Some(h) = map.get_mut(id) else { continue };
        if let Some(&[stdin, stdout, stderr, process, job]) = carried.get(i * 5..i * 5 + 5) {
            h.process.stdin = stdin;
            h.process.stdout = stdout;
            h.process.stderr = stderr;
            h.process.process = process;
            h.process.job = job;
            h.process.foreign = true;
        } else {
            tracing::warn!(session = %id, "an agent session's handles did not come across the upgrade; it starts again from its record");
        }
    }
}

/// Until every process kiln started for agent session `id` has ended, each end as the OS tells it
/// (`os::watch::exited`: a pidfd on Linux, kqueue's `EVFILT_PROC` on macOS, its handle on Windows), never a clock: its
/// harness `harness` where one ran on this machine, and every process its group follows (`os::contain::Group`), those
/// forked while it ended among them, its group asked again after each round of ends until it holds none not seen to
/// end. Its close stops them all, and its group's end kills whatever is left in it (`session::end_group`), so this ends
/// with them. What holds a workspace's mount busy is a process with a file or its working directory there, and an
/// agent's are these: its mount is asked to go after this, once (`workspace::release`). A process whose end the OS can't
/// tell (refused by kind: no pidfd before Linux 5.3, descriptors exhausted) isn't waited on, which held the release until
/// the runner restarted: it is said, and the mount's one unmount says whether it still holds it.
pub(crate) async fn processes_ended(id: &str, harness: Option<u32>) {
    let unwatched = processes_ended_by(&OsEnds, id, harness).await;
    if !unwatched.is_empty() {
        let said: Vec<String> = unwatched.iter().map(ToString::to_string).collect();
        tracing::warn!(session = %id, unwatched = %said.join("; "), "an ended agent's processes the OS can't watch to their end aren't waited on: its workspace's mount is asked to go, and refused by kind where one still holds it");
    }
}

/// What [`processes_ended`] asks of this machine, apart so a test holds a watch the OS refuses: the processes an
/// agent's group follows now (`os::contain::Group`), and one process's end as the OS tells it (`os::watch::exited`).
trait Ends {
    async fn members(&self, session: &str) -> Vec<u32>;
    async fn exited(&self, pid: u32) -> Result<(), Vec<crate::os::watch::Unwatched>>;
}

/// [`Ends`] on this machine.
struct OsEnds;

impl Ends for OsEnds {
    async fn members(&self, session: &str) -> Vec<u32> {
        let session = session.to_owned();
        crate::rt::blocking(move || crate::os::contain::Group::existing(&session).map(|g| g.pids()).unwrap_or_default()).await.unwrap_or_default()
    }

    async fn exited(&self, pid: u32) -> Result<(), Vec<crate::os::watch::Unwatched>> {
        crate::os::watch::exited(&[pid]).await
    }
}

/// [`processes_ended`] by `ends`: what it couldn't wait on, each process the OS can't watch to its end, by kind. Such a
/// process isn't waited on, since its end would never be told, and is counted with those ended, so the group's next
/// reading doesn't ask after it again: the mount's one unmount then says, by kind, whether it still holds the mount.
async fn processes_ended_by(ends: &impl Ends, id: &str, harness: Option<u32>) -> Vec<crate::os::watch::Unwatched> {
    let mut ended: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut unwatched = Vec::new();
    let mut next: Vec<u32> = harness.into_iter().collect();
    loop {
        next.extend(ends.members(id).await);
        next.retain(|pid| !ended.contains(pid));
        next.sort_unstable();
        next.dedup();
        if next.is_empty() {
            return unwatched;
        }
        tracing::info!(session = %id, pids = ?next, "an ended agent's processes are awaited before its workspace's mount comes down");
        for pid in next.drain(..) {
            if let Err(refused) = ends.exited(pid).await {
                unwatched.extend(refused);
            }
            ended.insert(pid);
        }
    }
}

/// SIGTERM a harness's process group, then SIGKILL it if it is still there after 3 s.
#[cfg(unix)]
pub(crate) fn stop_process(pid: u32) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let Ok(p) = i32::try_from(pid) else { return };
    if p <= 0 {
        return;
    }
    let _ = killpg(Pid::from_raw(p), Signal::SIGTERM);
    let end = std::time::Instant::now() + Duration::from_secs(3);
    let mut pause = Duration::from_millis(1);
    while std::time::Instant::now() < end {
        if !crate::os::pid_alive(pid) {
            return;
        }
        std::thread::sleep(pause);
        pause = super::survivors::next_look(pause);
    }
    let _ = killpg(Pid::from_raw(p), Signal::SIGKILL);
}

#[cfg(windows)]
pub(crate) fn stop_process(pid: u32) {
    crate::os::proc::taskkill_tree(pid);
}

/// Stop a harness process group and reap its PID on Unix so no zombie lingers (including children
/// that ignored `SIGTERM` and were terminated asynchronously by `SIGKILL`).
pub(crate) fn stop_and_reap_process(pid: u32) {
    stop_process(pid);
    #[cfg(unix)]
    {
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let mut pause = Duration::from_millis(1);
        loop {
            match crate::os::try_reap(pid) {
                Ok(Some(_)) => return,
                Err(e) if e.raw_os_error() == Some(nix::libc::ECHILD) => {
                    if !crate::os::pid_alive(pid) {
                        return;
                    }
                }
                Ok(None) | Err(_) => {
                    if !crate::os::pid_alive(pid)
                        && (!matches!(crate::os::try_reap(pid), Ok(None)) || !crate::os::is_zombie(pid))
                    {
                        return;
                    }
                }
            }
            if std::time::Instant::now() >= end {
                let _ = crate::os::try_reap(pid);
                return;
            }
            std::thread::sleep(pause);
            pause = super::survivors::next_look(pause);
        }
    }
}

/// The working directory and environment of a shell (by pid), to start an agent in.
pub fn shell_context(pid: u32) -> (Option<String>, Vec<(String, String)>) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        false,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always).with_environ(UpdateKind::Always).without_tasks(),
    );
    let Some(p) = sys.process(pid) else { return (None, Vec::new()) };
    let cwd = p.cwd().map(|c| c.to_string_lossy().into_owned()).filter(|c| !c.is_empty());
    let env = p
        .environ()
        .iter()
        .filter_map(|kv| {
            let kv = kv.to_string_lossy();
            let (k, v) = kv.split_once('=')?;
            (!k.is_empty()).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect();
    (cwd, env)
}

/// Updates that show a session this machine could not start (and why), so it can be dismissed.
pub fn refusal(id: &str, spec: &Spec, error: &str) -> Vec<super::core::Update> {
    let now = crate::util::now_ms();
    let kind = Kind::get(&spec.kind);
    let exit = super::model::ExitInfo::now(None, Some(error.to_owned()));
    let info = Info {
        start_request: spec.start_request.clone(),
        recovery: super::session::RecoverySettings::of(spec),
        id: id.to_owned(),
        deferred: Default::default(), queue_partial: false, queue_revision: None, queue_next: None,
        kind: spec.kind.clone(),
        kind_name: kind.map_or_else(|| spec.kind.clone(), |k| k.name.to_owned()),
        target: String::new(),
        name: spec.name.clone().unwrap_or_else(|| kind.map_or_else(|| spec.kind.clone(), |k| k.name.to_owned())),
        shell: spec.shell.clone(),
        cwd: spec.cwd.clone().unwrap_or_default(),
        tree: None,
        created_at: now,
        status: Status::Exited,
        title: String::new(),
        model: String::new(),
        mode: String::new(),
        harness_session: None,
        approvals: Vec::new(),
        queued: 0,
        admission: None,
        queue: Vec::new(),
        said: Vec::new(),
        tasks_running: 0,
        subagents: Vec::new(),
        cost_usd: 0.0,
        activity: None,
        last_activity: now,
        exit: Some(exit.clone()),
        goal: spec.prompt.clone().map(|p| super::model::clip_middle(&p, 200).0).unwrap_or_default(),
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
        max_subagents: None,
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
    let state = super::model::State { status: Status::Exited, exit: Some(exit), reach: spec.reach.clone(), ..Default::default() };
    vec![super::core::Update::Open { info: Box::new(info), since: None }, super::core::Update::State { state: Box::new(state) }]
}

/// The Claude Code stand-in host's tests run agents on, for other modules' tests too (attention plan
/// 01a199e1b177752e84dad5dc990e6a15).
#[cfg(all(test, unix))]
pub(crate) use tests::stand_in;

/// An agent session placed here under `c` started: this runner's placement holds its room
/// (AUDIT M4), what it uses read from group `at`, off the caller's thread.
fn hold_claim(c: crate::reach::place::Claim, at: crate::reach::place::Group) {
    let Some(reach) = crate::reach::node::global() else { return };
    crate::rt::spawn(async move {
        if !reach.session_started(c.clone(), Some(at)).await.unwrap_or(false) {
            tracing::info!(run = %c.run, owner = %c.owner, "an agent session's claim here wasn't live: it runs, and its room isn't held");
        }
    });
}

/// An agent session placed here ended (closed, or gone on elsewhere): its room is free.
fn free_claim(c: Option<crate::reach::place::Claim>) {
    let (Some(c), Some(reach)) = (c, crate::reach::node::global()) else { return };
    crate::rt::spawn(async move { reach.session_ended(c).await });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_seams::clock::SimClock;
    use crate::util::Must as _;

    /// docs/agentic.md W3 (kiln goal 01a1ec34599974448aed2672bafaf9a2): when the last live agent working in a volume
    /// ends, an agent archived on its machine that worked in it keeps it for its restore; an archive of another volume, of
    /// none, one that can't be read, a restored marker and no archives at all keep nothing, and a workspace with no
    /// volume is never kept.
    #[test]
    fn w3_an_archived_agents_volume_outlives_the_last_live_agent_working_in_it() -> anyhow::Result<()> {
        use crate::workspace::{Workspace, slates::Made};
        let dir = tempfile::tempdir()?;
        let ws = |volume: &str| Workspace { kind: "volume".into(), over: Some("/src".into()), made: Some(Made { volume: volume.into(), name: format!("kiln-{volume}"), mount: format!("/w/kiln-{volume}"), ..Default::default() }), ..Workspace::default() };
        let record = |w: Option<Workspace>| serde_json::json!({"saved": {"id": "a", "spec": {"kind": "claude", "workspace": w}}, "state": {}, "events": [{"long": "history"}], "phase": "archived"});
        std::fs::write(dir.path().join("a.json"), serde_json::to_vec(&record(Some(ws("v1"))))?)?;
        std::fs::write(dir.path().join("b.json"), serde_json::to_vec(&record(None))?)?;
        std::fs::write(dir.path().join("c.json"), b"{not a record")?;
        std::fs::write(dir.path().join("d.restored"), serde_json::to_vec(&record(Some(ws("v2"))))?)?;
        assert!(archived_keep(Some(dir.path()), Some(&ws("v1"))), "its archived agent's, for its restore");
        assert!(!archived_keep(Some(dir.path()), Some(&ws("v2"))), "a restored marker is no archive");
        assert!(!archived_keep(Some(dir.path()), Some(&ws("v3"))), "no archive worked in it");
        assert!(!archived_keep(Some(dir.path()), Some(&Workspace { kind: "folder".into(), ..Workspace::default() })), "no volume");
        assert!(!archived_keep(Some(dir.path()), None));
        assert!(!archived_keep(Some(&dir.path().join("none")), Some(&ws("v1"))), "no archives yet");
        assert!(!archived_keep(None, Some(&ws("v1"))), "no durable record here");
        Ok(())
    }

    /// W3 (kiln goal 01a1ec34599974448aed2672bafaf9a2): an ended agent's mount comes down once every process kiln started
    /// for it has ended, each end as the OS tells it (`os::watch::exited`), never on a clock: the wait goes on while its
    /// harness runs and is over once it has ended; with nothing of it running here it's over at once. kiln's clippy
    /// found the clock its unmount's retries waited on instead (2026-11-18).
    #[test]
    fn w3_an_ended_agents_processes_are_awaited_by_their_ends() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            // A harness that runs until its input ends: `sort` reads to its end on every host.
            let mut harness = std::process::Command::new("sort").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn()?;
            let mut ended = std::pin::pin!(processes_ended("w3-a-session-with-no-group", Some(harness.id())));
            anyhow::ensure!(crate::rt::timeout(Duration::from_millis(500), ended.as_mut()).await.is_err(), "over while its harness still ran");
            drop(harness.stdin.take());
            crate::rt::timeout(Duration::from_secs(30), ended).await.map_err(|_| anyhow::anyhow!("not over once its harness had ended"))?;
            anyhow::ensure!(harness.try_wait()?.is_some(), "over before its harness had ended");
            crate::rt::timeout(Duration::from_secs(5), processes_ended("w3-a-session-with-nothing-running", None)).await.map_err(|_| anyhow::anyhow!("nothing of it ran here, yet it waited"))?;
            Ok(())
        })
    }

    /// W3 (kiln goal 01a1ec34599974448aed2672bafaf9a2; UI goal 88): an ended agent's process the OS can't watch to its
    /// end (refused by kind: no pidfd before Linux 5.3, `ENOSYS`; descriptors exhausted) is never waited on for ever,
    /// which held its workspace's release until the runner restarted: the wait is over at once, each such process named
    /// with why, its group asked again as ever, so its mount is asked to go, and refused by kind where one still holds
    /// it. Asked once, no clock: the OS's refusal is the fake's at once.
    #[test]
    fn w3_an_ended_agents_process_the_os_cant_watch_holds_no_release() {
        use crate::os::watch::{Unwatchable, Unwatched};
        use futures::FutureExt as _;
        /// An agent whose group holds `group`, on an OS that can watch no process's end (`ENOSYS`, a Linux before 5.3).
        struct Refusing {
            group: Vec<u32>,
        }
        impl Ends for Refusing {
            async fn members(&self, _session: &str) -> Vec<u32> {
                self.group.clone()
            }
            async fn exited(&self, pid: u32) -> Result<(), Vec<Unwatched>> {
                Err(vec![Unwatched { pid, why: Unwatchable::Unsupported }])
            }
        }
        let refusing = Refusing { group: vec![4243, 4244] };
        let over = processes_ended_by(&refusing, "w3-a-session-the-os-cant-watch", Some(4242)).now_or_never();
        let unwatched = |pid| Unwatched { pid, why: Unwatchable::Unsupported };
        assert_eq!(over, Some(vec![unwatched(4242), unwatched(4243), unwatched(4244)]), "over at once, each process it couldn't watch named by kind");
    }

    /// A1 (step 30's follow-up): across a successor upgrade, the fresh runner gives each handed
    /// session the descriptors the supervisor carried, in session-id order (the order the runner
    /// before it handed them in, `Host::hand_over_all_for_successor`), each marked foreign (the
    /// fresh runner isn't the harness's parent); a session the carried list has none for keeps what
    /// its record says, and starts again from it.
    #[cfg(unix)]
    #[test]
    fn a1_carried_descriptors_go_to_their_sessions_in_id_order() {
        let handed = |stdin: i32| {
            Box::new(session::Handed {
                kind: "claude".into(),
                process: crate::proc::Detached { pid: 1, stdin, stdout: stdin + 1, stderr: stdin + 2, foreign: false },
                core: crate::harness::core::Core::new().freeze(),
                adapter: crate::harness::kinds::Frozen::Claude(Box::new(crate::harness::claude::Claude::new(false))),
                partial: String::new(),
            })
        };
        let mut map: HashMap<String, Box<session::Handed>> = HashMap::new();
        map.insert("b".into(), handed(100));
        map.insert("a".into(), handed(200));
        map.insert("c".into(), handed(300));
        // Carried for the first two sessions in id order only (a, then b): c had none.
        remap_handed(&mut map, &[10, 11, 12, 20, 21, 22]);
        let pipes = |id: &str| map.get(id).map(|h| (h.process.stdin, h.process.stdout, h.process.stderr, h.process.foreign));
        assert_eq!(pipes("a"), Some((10, 11, 12, true)));
        assert_eq!(pipes("b"), Some((20, 21, 22, true)));
        assert_eq!(pipes("c"), Some((300, 301, 302, false)), "no carried descriptors: its record's, unchanged");
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35: a session's opening prompt, adopted
    /// from its queue or its provider flight with no journal row, is its opener's, a person's
    /// (`Spec::opener`, the owner writing as `admin`), held to no depth; what else its queue holds
    /// with no row, an agent's word among it, is still held to the depth, as before.
    #[test]
    fn s35_a_legacy_adopted_opening_prompt_is_its_openers_and_held_to_no_depth() -> anyhow::Result<()> {
        use super::super::admission::{FlightProtocol, Input, LegacyFlight};
        crate::rt::block_on(async {
            for (flying, opener, writes_as) in [(false, "user:ada", "user:ada"), (true, "owner", "admin")] {
                let directory = tempfile::tempdir()?;
                let records = crate::records::open(&directory.path().join("records.db"))?;
                let (sink, _updates) = async_channel::unbounded();
                let host = Host::with_records(sink, None, Limits::default(), Arc::new(SimClock::new()), Some(records));
                let spec = Spec { opener: Some(opener.into()), prompt: Some("map the repository".into()), ..no_harness(directory.path()) };
                let session = host.open(Some(format!("s35-opening-{flying}")), spec)?;
                host.settled(&session.id).await;
                crate::rt::timeout(super::super::registry::ANSWER_WAIT, session.close_wait()).await.map_err(|_| anyhow::anyhow!("fixture owner did not stop"))?;
                let inbox = host.inbox().cloned().ok_or_else(|| anyhow::anyhow!("fixture journal missing"))?;
                let input = Input::new(0, host.input_budgets.budget(), Arc::clone(&inbox));
                let opening = crate::util::derive_id(&["first-prompt", &session.id]);
                let agents = "0123456789abcdef0123456789abcdef".to_owned();
                let queued = |id: &str, text: &str| QueueItem { id: id.into(), text: text.into(), at: 1, attachments: Vec::new(), overrides: None, reply_to: None };
                {
                    let mut core = session.core.lock();
                    core.input = Some(input.clone());
                    core.state.epoch = 0;
                    core.state.status = Status::Running;
                    core.state.manual_resume = false;
                    core.writes.clear();
                    core.state.queue = vec![queued(&agents, "a word from agent a1")];
                    if flying { core.input_legacy_flights = vec![LegacyFlight { id: opening.clone(), protocol: FlightProtocol::Claude, request: None }]; }
                    else { core.state.queue.push(queued(&opening, "map the repository")); }
                }
                host.set_input_budget(super::super::state_view::FRAME);
                host.reconcile_legacy_mail(&session, &input, LegacyReconciliation::Journal).await.map_err(|error| anyhow::anyhow!("{error:?}"))?;
                let peer = |id: &str| input.controller.lock().lease(id).map(|lease| lease.peer.clone());
                anyhow::ensure!(peer(&opening).as_deref() == Some(writes_as), "the opening prompt is its opener's ({writes_as}), flying {flying}: {:?}", peer(&opening));
                anyhow::ensure!(super::super::mail::person(writes_as), "{writes_as} is a person, held to no depth");
                let kept = inbox.pending(&session.id, &opening).await?.ok_or_else(|| anyhow::anyhow!("the opening prompt has no durable row"))?;
                anyhow::ensure!(kept.lease.peer == writes_as, "its durable row says whose it is: {:?}", kept.lease.peer);
                anyhow::ensure!(peer(&agents).is_some_and(|p| !super::super::mail::person(&p)), "what else it held is still held to the depth: {:?}", peer(&agents));
            }
            Ok(())
        })
    }

    /// The journal failure is the real Host adoption path, not a synthetic consumption event.
    /// Certificate verification is covered by the isolated native upgrade proof; this fixture
    /// drives the owner/journal ordering beneath that boundary on real file-backed Records.
    #[test]
    fn legacy_reconciliation_retries_before_epoch_activation_after_original_only_budget() -> anyhow::Result<()> {
        use super::super::admission::{FlightProtocol, Input, LegacyFlight, Stage};
        use kiln_seams::records::Consistency;
        crate::rt::block_on(async {
            for prior_unavailable in [false, true] {
                let directory = tempfile::tempdir()?;
                let records = crate::records::open(&directory.path().join("records.db"))?;
                let (sink, _updates) = async_channel::unbounded();
                let host = Host::with_records(sink, None, Limits::default(), Arc::new(SimClock::new()), Some(records.clone()));
                let session = host.open(Some("legacy-original-before-rebind".into()), no_harness(directory.path()))?;
                host.settled(&session.id).await;
                crate::rt::timeout(super::super::registry::ANSWER_WAIT, session.close_wait()).await.map_err(|_| anyhow::anyhow!("fixture owner did not stop"))?;
                let inbox = host.inbox().cloned().ok_or_else(|| anyhow::anyhow!("fixture journal missing"))?;
                let input = Input::new(0, host.input_budgets.budget(), Arc::clone(&inbox));
                let flight = LegacyFlight { id: "0123456789abcdef0123456789abcdef".into(), protocol: FlightProtocol::Claude, request: None };
                let bytes = size_of::<LegacyFlight>() + flight.id.capacity();
                {
                    let mut core = session.core.lock();
                    core.input = Some(input.clone());
                    core.state.epoch = 0;
                    core.state.status = Status::Running;
                    core.state.manual_resume = false;
                    core.input_legacy_flights = vec![flight.clone()];
                    core.writes.clear();
                }
                if prior_unavailable { input.controller.lock().unavailable().map_err(|error| anyhow::anyhow!("{error:?}"))?; }
                let frozen = session.core.lock().freeze();
                let (_, events) = frozen.handover_source();
                let proof = crate::runner::custody::LegacyProof::of(&session.id, 0, events, None).map_err(anyhow::Error::msg)?;
                host.set_input_budget(super::super::state_view::FRAME);
                inbox.prepare_promotion(&session.id, 0, 1, proof, &host.input_budgets.budget(), Some(&input)).await?;
                inbox.advance_promotion(&session.id, 1, inbox::PromotionPhase::AwaitingCertificate, &host.input_budgets.budget(), Some(&input)).await?;
                // Existing retained bytes fit; the temporary representation required by adoption
                // does not. No original is removed to make a journal copy fit.
                host.set_input_budget(bytes);
                host.replay_session_mail(&session).await;
                assert_eq!(input.controller.lock().capacity().epoch, 0);
                assert!(inbox.pending(&session.id, &flight.id).await?.is_none());
                assert_eq!(records.scan("inbox-pending", kiln_seams::records::Scan { prefix: Vec::new(), after: None, limit: 1, at: Consistency::Linearizable }).await?.rows.len(), 0);
                // A real external budget improvement permits the existing owner to reconcile.
                host.set_input_budget(super::super::state_view::FRAME);
                assert!(host.reconcile_legacy_mail(&session, &input, LegacyReconciliation::Journal).await.is_ok(), "the complete retained original must become replayable before row rebinding");
                let original = inbox.pending(&session.id, &flight.id).await?.ok_or_else(|| anyhow::anyhow!("original has no durable row before rebind"))?;
                assert_eq!(original.origin, inbox::Origin::LegacyOpaque);
                assert!(original.command.is_none() && original.lease.token.is_none() && original.disposition.is_none());
                assert_eq!((original.lease.message.as_str(), original.lease.epoch, original.lease.bytes, original.lease.stage), (flight.id.as_str(), 0, bytes, Stage::ProviderFlight));
                assert_eq!(input.controller.lock().capacity().epoch, 0, "durability must precede controller epoch change");
                inbox.advance_promotion(&session.id, 1, inbox::PromotionPhase::Rebinding, &host.input_budgets.budget(), Some(&input)).await?;
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await?, inbox::promotion::RebindStep::Row);
                assert_eq!(inbox.rebind_promotion_step(&session.id, &input).await?, inbox::promotion::RebindStep::Complete);
                assert_eq!(inbox.pending(&session.id, &flight.id).await?.must()?.lease.epoch, 1);
                {
                    let mut controller = input.controller.lock();
                    controller.rebind_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    controller.complete_legacy_reconciliation().map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    controller.activate_legacy_epoch(0, 1).map_err(|error| anyhow::anyhow!("{error:?}"))?;
                    let capacity = controller.capacity();
                    assert_eq!((capacity.epoch, capacity.admitted, capacity.bytes), (1, 1, bytes));
                    if prior_unavailable { assert_eq!(capacity.target, 0, "a genuine prior unavailable state must remain held"); }
                    // Taking messages again: a target of none is "takes none" (W20 learned depth:
                    // with nothing waiting, its one place is taken by the restored debt).
                    else { assert!(capacity.target > 0, "successful owner reconciliation left promotion unavailable after a temporary copy refusal"); }
                }
            }
            Ok(())
        })
    }

    /// A host on a simulated clock of its own, never moved: its watch never looks and its record
    /// is written only when a test says (`save_now`).
    fn sim(tx: impl Into<Sink>, file: Option<PathBuf>, limits: Limits) -> Arc<Host> {
        Host::with_clock(tx, file, limits, Arc::new(SimClock::new()))
    }

    /// `Host::until`, failing the test rather than waiting forever when what it waits for never
    /// comes (a write that failed): 30 s, which no passing run comes near.
    async fn until(host: &Host, holds: impl Fn(&Host) -> bool) -> anyhow::Result<()> {
        crate::rt::timeout(Duration::from_secs(30), host.until(holds)).await.map_err(|_| anyhow::anyhow!("what the test waited for didn't come in 30 s"))
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32: an isolated agent starts here only under
    /// the claim kiln's balancer placed it with, which holds its microVM's room here for its life.
    /// Where no microVM holds it, it's refused even under its claim (step 17's `NO_MICROVM`); on a
    /// machine whose kiln holds microVMs (the simulator's here), one that came without its claim is
    /// refused too, before anything starts: never as a process.
    #[test]
    fn step32_an_isolated_agent_starts_only_under_its_balancers_claim_never_as_a_process() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (sink, _updates) = async_channel::unbounded::<(String, super::super::core::Update)>();
            let host = Host::new(sink, None, Limits::default());
            let spec = Spec { isolation: Some(super::super::session::Isolation::microvm()), ..no_harness(dir.path()) };
            let why = host.open(None, Spec { claim: Some(balancers_claim()), ..spec.clone() }).err().map(|e| format!("{e:#}")).unwrap_or_default();
            anyhow::ensure!(why == crate::sandbox::NO_MICROVM, "under its claim, with no microVM to hold it: {why}");
            let (images, _) = crate::sandbox::image::tests::holding(dir.path(), claude_image()?)?;
            host.hold_isolated_in(crate::sandbox::Microvms::new(Arc::new(kiln_seams::sandbox::SimSandbox::new()), images));
            let why = host.open(None, spec).err().map(|e| format!("{e:#}")).unwrap_or_default();
            anyhow::ensure!(why.contains("kiln's balancer"), "no claim: {why}");
            anyhow::ensure!(host.inventory().sessions.is_empty(), "nothing started");
            Ok(())
        })
    }

    /// The claim kiln's balancer places an isolated agent here under (kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 32), which a test's start of one comes with.
    fn balancers_claim() -> crate::reach::place::Claim {
        crate::reach::place::Claim { owner: "mac".into(), epoch: 1, run: "session-1".into(), fence: kiln_ci::sched::Fence::default() }
    }

    fn no_harness(dir: &std::path::Path) -> Spec {
        Spec {
            kind: "claude".into(),
            cwd: Some(dir.to_string_lossy().into_owned()),
            program: Some(dir.join("no-such-claude").to_string_lossy().into_owned()),
            ..Spec::default()
        }
    }

    #[cfg(unix)]
    async fn mc_attention_wait_idle(session:&Session,updates:&async_channel::Receiver<(String,Update)>)->anyhow::Result<()>{
        // A bound on a hang, not a pace: a loaded machine starts its Python stand-ins slowly.
        crate::rt::timeout(Duration::from_secs(60),async{
            loop{if session.info().status==Status::Idle{return Ok::<_,anyhow::Error>(());}updates.recv().await?;}
        }).await.map_err(|_|anyhow::anyhow!("the stand-in never became idle"))?
    }

    #[cfg(unix)]
    #[test]
    fn mc_attention_automatic_archive_does_not_kill_input_accepted_before_its_fence()->anyhow::Result<()>{
        crate::rt::block_on(async{
            let dir=tempfile::tempdir()?;let(program,_)=stand_in(dir.path())?;
            let(tx,updates)=async_channel::unbounded();let host=sim(tx,Some(dir.path().join("harness.json")),Limits::default());
            let session=host.open(Some("auto-input-fence".into()),Spec{kind:"claude".into(),program:Some(program.to_string_lossy().into_owned()),cwd:Some(dir.path().to_string_lossy().into_owned()),..Default::default()})?;
            mc_attention_wait_idle(&session,&updates).await?;
            assert!(host.command(&session.id,message("accepted-before-auto","long accepted work")));
            assert_eq!(host.archive_if_quiet(&session.id).await,Ok(false));
            assert!(host.get(&session.id).is_some());assert!(session.pid.lock().is_some());
            assert!(!host.archive_path(&session.id).map_err(anyhow::Error::msg)?.exists());
            let info=session.info();
            assert!(info.status==Status::Running || session.turn_open.load(Ordering::Acquire) || info.queued>0,"the accepted input must have reached the actor before quiet admission");
            assert!(host.close(&session.id));session.close_wait().await;Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn mc_attention_automatic_archive_rechecks_live_work_and_true_children()->anyhow::Result<()>{
        crate::rt::block_on(async{
            let dir=tempfile::tempdir()?;let(program,_)=stand_in(dir.path())?;
            let(tx,updates)=async_channel::unbounded();let host=sim(tx,Some(dir.path().join("harness.json")),Limits::default());
            let spec=Spec{kind:"claude".into(),program:Some(program.to_string_lossy().into_owned()),cwd:Some(dir.path().to_string_lossy().into_owned()),..Default::default()};
            let parent=host.open(Some("auto-family-parent".into()),spec.clone())?;mc_attention_wait_idle(&parent,&updates).await?;
            for class in ["agent","shell","monitor","workflow","mcp"]{
                parent.core.lock().state.tasks.push(super::super::model::Task{id:"guard-work".into(),class:Some(class.into()),status:"running".into(),..Default::default()});
                assert_eq!(host.archive_if_quiet(&parent.id).await,Ok(false),"live {class} work must not be stopped automatically");
                assert!(!host.archive_path(&parent.id).map_err(anyhow::Error::msg)?.exists());
                parent.core.lock().state.tasks.retain(|task|task.id!="guard-work");
            }
            let child=host.open(Some("auto-true-child".into()),Spec{parent:Some(parent.id.clone()),subagent:true,..spec.clone()})?;mc_attention_wait_idle(&child,&updates).await?;
            assert!(host.command(&child.id,message("child-accepted","long child work")));
            assert_eq!(host.archive_if_quiet(&parent.id).await,Ok(false));assert!(!host.archive_path(&parent.id).map_err(anyhow::Error::msg)?.exists());
            assert!(host.close(&child.id));child.close_wait().await;
            let standalone=host.open(Some("auto-independent-child".into()),Spec{parent:Some(parent.id.clone()),subagent:false,..spec})?;mc_attention_wait_idle(&standalone,&updates).await?;
            assert!(host.command(&standalone.id,message("standalone-accepted","long standalone work")));host.settled(&standalone.id).await;
            assert_eq!(host.archive_if_quiet(&parent.id).await,Ok(true),"standalone children retain independent work and status");
            assert!(host.get(&standalone.id).is_some());assert!(standalone.pid.lock().is_some());
            assert!(host.close(&standalone.id));standalone.close_wait().await;Ok(())
        })
    }

    /// Plan 01a199e1b177752e84dad5dc990e6a15: a second lifecycle must also retire on
    /// Windows, whose rename cannot overwrite the first retained restored marker.
    #[test]
    fn mc_attention_repeated_archive_retirement_keeps_both_completed_intents() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("same-chat.json");
        std::fs::write(&marker, "first")?;
        ArchivedSession::retire(&marker)?;
        std::fs::write(&marker, "second")?;
        ArchivedSession::retire(&marker)?;
        assert!(!marker.exists());
        assert_eq!(std::fs::read_to_string(marker.with_extension("restored"))?, "first");
        let contents: Vec<_> = std::fs::read_dir(dir.path())?.filter_map(Result::ok).map(|entry| std::fs::read_to_string(entry.path())).collect::<Result<_, _>>()?;
        assert_eq!(contents.len(), 2);
        assert!(contents.iter().any(|value| value == "second"));
        Ok(())
    }

    #[test]
    fn mc_attention_archive_completion_waits_for_shutdown_and_durable_removal() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(dir.path().join("harness.json")), Limits::default());
            let session = host.open(Some("completion-fence".into()), no_harness(dir.path()))?;
            let marker = host.archive_path(&session.id).map_err(anyhow::Error::msg)?;
            let archive = ArchivedSession { saved: host.recorded(&session), state: session.core.lock().state.clone(), events: Vec::new(), phase: ArchivePhase::Stopping, restore_host: None, files: None, copy_items: None, copied: false };
            archive.write(&marker)?;
            let (release, stopped) = futures::channel::oneshot::channel::<()>();
            let completed = archive.clone().confirm_stopped(marker.clone(), async { stopped.await.map_err(|e| e.to_string()) },async{Ok(())});
            let observe = async {
                assert_eq!(ArchivedSession::read(&marker)?.phase, ArchivePhase::Stopping, "an unfinished stop must not be published as Archived");
                release.send(()).map_err(|_| anyhow::anyhow!("archive did not wait for process exit"))?;
                Ok::<_, anyhow::Error>(())
            };
            let (completed, observed) = futures::join!(completed, observe);
            observed?;
            completed.map_err(anyhow::Error::msg)?;
            assert_eq!(ArchivedSession::read(&marker)?.phase, ArchivePhase::Archived);
            archive.write(&marker)?;
            assert!(archive.clone().confirm_stopped(marker.clone(), async { Err("process shutdown was not confirmed".into()) },async{Ok(())}).await.is_err());
            assert_eq!(ArchivedSession::read(&marker)?.phase, ArchivePhase::Stopping);
            assert!(archive.confirm_stopped(marker.clone(),async{Ok(())},async{Err("active record was not synced".into())}).await.is_err());
            assert_eq!(ArchivedSession::read(&marker)?.phase,ArchivePhase::Stopped,"confirmed shutdown must survive a later record-write failure");
            assert!(host.close(&session.id));
            Ok(())
        })
    }

    #[test]
    fn mc_attention_archive_stopped_proof_finishes_after_restart_with_empty_or_stale_active_record()->anyhow::Result<()>{
        crate::rt::block_on(async{
            for stale in [false,true]{
                let dir=tempfile::tempdir()?;let file=dir.path().join("harness.json");
                let(tx,_updates)=async_channel::unbounded();let host=sim(tx,Some(file.clone()),Limits::default());
                let session=host.open(Some("stopped-recovery".into()),no_harness(dir.path()))?;
                host.save_checked()?;let active=std::fs::read(&file)?;
                host.archive(&session.id).await.map_err(anyhow::Error::msg)?;
                let marker=host.archive_path(&session.id).map_err(anyhow::Error::msg)?;
                // Model interruption after the durable stopped proof: the previous active
                // file may still be present, or its removal may have been synced already.
                let mut proof=ArchivedSession::read(&marker)?;proof.phase=ArchivePhase::Stopped;proof.write(&marker)?;
                drop(host);drop(session);
                if stale{std::fs::write(&file,&active)?;}
                let(tx,_updates2)=async_channel::unbounded();let restarted=sim(tx,Some(file.clone()),Limits::default());restarted.restore();
                assert!(restarted.get("stopped-recovery").is_none(),"a stopped archive never restarts native work");
                restarted.archive("stopped-recovery").await.map_err(anyhow::Error::msg)?;
                assert_eq!(ArchivedSession::read(&marker)?.phase,ArchivePhase::Archived);
                let saved:Vec<Saved>=serde_json::from_reader(std::fs::File::open(&file)?)?;
                assert!(saved.iter().all(|record|record.id!="stopped-recovery"));
                restarted.restore_archive("stopped-recovery").await.map_err(anyhow::Error::msg)?;
                assert!(restarted.get("stopped-recovery").is_some());assert!(restarted.close("stopped-recovery"));
            }Ok(())
        })
    }

    #[test]
    fn mc_attention_archive_without_shutdown_proof_keeps_actionable_pending_state()->anyhow::Result<()>{
        crate::rt::block_on(async{
            let dir=tempfile::tempdir()?;let file=dir.path().join("harness.json");
            let(tx,_updates)=async_channel::unbounded();let host=sim(tx,Some(file.clone()),Limits::default());
            let session=host.open(Some("unconfirmed-recovery".into()),no_harness(dir.path()))?;
            host.archive(&session.id).await.map_err(anyhow::Error::msg)?;
            let marker=host.archive_path(&session.id).map_err(anyhow::Error::msg)?;
            let mut pending=ArchivedSession::read(&marker)?;pending.phase=ArchivePhase::Stopping;pending.write(&marker)?;
            drop(host);drop(session);
            let(tx,_updates2)=async_channel::unbounded();let restarted=sim(tx,Some(file),Limits::default());restarted.restore();
            let archive=restarted.archive("unconfirmed-recovery").await;
            assert!(archive.as_ref().is_err_and(|error|error.contains("durable stopped proof") && !error.contains("retry restoring")));
            let restore=restarted.restore_archive("unconfirmed-recovery").await;
            assert!(restore.as_ref().is_err_and(|error|error.contains("unconfirmed") && error.contains("execution machines")));
            assert_eq!(ArchivedSession::read(&marker)?.phase,ArchivePhase::Stopping);
            assert!(restarted.get("unconfirmed-recovery").is_none());Ok(())
        })
    }

    /// Plan 01a199e1b177752e84dad5dc990e6a15, archive/restore: the native spec,
    /// timeline and attachments survive, while the archive has no active session/process.
    #[test]
    fn mc_attention_archive_keeps_context_and_files_and_restores_the_same_id() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let file = dir.path().join("harness.json");
            let host = sim(tx, Some(file.clone()), Limits::default());
            let mut spec = no_harness(dir.path());
            spec.name = Some("My work".into());
            spec.resume = Some("native-conversation".into());
            spec.env.push(("CLAUDE_CONFIG_DIR".into(), dir.path().join("claude").to_string_lossy().into_owned()));
            let mut conversation = super::super::handoff::Conversation::default();
            conversation.entries.push(super::super::handoff::Entry::Assistant("Keep this context".into()));
            let records = super::super::handoff::to_claude(&conversation, None, "native-conversation", &session::resolve_cwd(spec.cwd.as_deref()), "");
            super::super::handoff::write_claude(&spec.env, &session::resolve_cwd(spec.cwd.as_deref()), "native-conversation", &records)?;
            let session = host.open(Some("archived-chat".into()), spec)?;
            session.core.lock().upsert("remember", None, Body::Assistant { text: "Keep this context".into(), streaming: false });
            let attachment = host.files_dir.join("archived-chat").join("note.txt");
            if let Some(parent) = attachment.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(&attachment, "an attached file")?;
            host.archive("archived-chat").await.map_err(anyhow::Error::msg)?;
            assert!(host.get("archived-chat").is_none());
            let marker = host.archive_path("archived-chat").map_err(anyhow::Error::msg)?;
            assert_eq!(ArchivedSession::read(&marker)?.phase, ArchivePhase::Archived);
            let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            assert!(saved.is_empty());
            assert_eq!(std::fs::read_to_string(&attachment)?, "an attached file");
            host.restore_archive("archived-chat").await.map_err(anyhow::Error::msg)?;
            let back = host.get("archived-chat").ok_or_else(|| anyhow::anyhow!("not restored"))?;
            assert_eq!(back.id, "archived-chat");
            assert_eq!(back.spec.lock().name.as_deref(), Some("My work"));
            assert_eq!(back.spec.lock().resume.as_deref(), Some("native-conversation"));
            assert!(back.core.lock().events().any(|e| e.id == "remember"));
            assert!(!marker.exists());
            assert!(marker.with_extension("restored").exists());
            assert!(host.close("archived-chat"));
            Ok(())
        })
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17 part 7: kiln's copy of an isolated Claude
    /// Code's conversation is kept where Claude Code in its microVM looks for it, under its project's
    /// name there (`sandbox::isolated::guest_path`): a Windows machine's folder's path as WSL names it
    /// (`/mnt/c/…`, Shards' D235), a Unix one's own path; Claude Code on its machine, the machine's.
    #[test]
    fn s17_an_isolated_claudes_copy_is_kept_under_its_guest_folders_name() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            for (host_cwd, told, isolated) in [(r"C:\src\app", "/mnt/c/src/app", true), ("/Users/ada/src/app", "/Users/ada/src/app", true), (r"C:\src\app", r"C:\src\app", false)] {
                let dir = tempfile::tempdir()?;
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(dir.path().join("harness.json")), Limits::default());
                let session = host.open(Some("copied".into()), no_harness(dir.path()))?;
                let mut saved = host.recorded(&session);
                assert!(host.close("copied"));
                let config = dir.path().join("claude");
                saved.spec.cwd = Some(host_cwd.into());
                saved.spec.isolation = isolated.then(session::Isolation::microvm);
                saved.spec.env.push(("CLAUDE_CONFIG_DIR".into(), config.to_string_lossy().into_owned()));
                let events = vec![super::super::model::Event { id: "said".into(), seq: 1, at: 1_001, parent: None, by: None, body: Body::Assistant { text: "Keep this context".into(), streaming: false } }];
                let mut archive = ArchivedSession { saved, state: Default::default(), events, phase: ArchivePhase::Archived, restore_host: None, files: None, copy_items: None, copied: false };
                archive.prepare_copy().map_err(anyhow::Error::msg)?;
                let native = archive.saved.spec.resume.clone().ok_or_else(|| anyhow::anyhow!("{host_cwd}: no native conversation"))?;
                let kept = super::super::handoff::claude_project_dir(&config, told).join(format!("{native}.jsonl"));
                anyhow::ensure!(kept.is_file(), "{host_cwd}: not at {}", kept.display());
                let records = std::fs::read_to_string(&kept)?;
                anyhow::ensure!(records.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter_map(|r| r.get("cwd").cloned()).all(|c| c == told), "{host_cwd}: {records}");
            }
            Ok(())
        })
    }

    /// A crash after archive intent but before active-record removal must not resurrect it.
    #[test]
    fn mc_attention_archived_intent_blocks_restart_of_an_old_active_record() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file.clone()), Limits::default());
            let session = host.open(Some("stop-on-restart".into()), no_harness(dir.path()))?;
            host.save_checked()?;
            let archive = ArchivedSession { saved: host.recorded(&session), state: session.core.lock().state.clone(), events: Vec::new(), phase: ArchivePhase::Archived, restore_host: None, files: None, copy_items: None, copied: false };
            let path = host.archive_path("stop-on-restart").map_err(anyhow::Error::msg)?;
            archive.write(&path)?;
            let (tx, _rx) = async_channel::unbounded();
            let restarted = sim(tx, Some(file), Limits::default());
            restarted.restore();
            assert!(restarted.get("stop-on-restart").is_none());
            assert_eq!(ArchivedSession::read(&path)?.phase, ArchivePhase::Archived);
            assert!(host.close("stop-on-restart"));
            Ok(())
        })
    }

    /// Restore intent precedes its active record. The revision also distinguishes an old
    /// pre-archive active record from a newer restored one, so the wrong context never wins.
    #[test]
    fn mc_attention_restoring_intent_recovers_with_missing_or_stale_active_record() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            for stale_record in [false, true] {
                let dir = tempfile::tempdir()?;
                let file = dir.path().join("harness.json");
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                let session = host.open(Some("recover-restore".into()), no_harness(dir.path()))?;
                let old = host.recorded(&session);
                host.archive("recover-restore").await.map_err(anyhow::Error::msg)?;
                let path = host.archive_path("recover-restore").map_err(anyhow::Error::msg)?;
                let mut archive = ArchivedSession::read(&path)?;
                archive.phase = ArchivePhase::Restoring;
                archive.restore_host = Some(file.clone());
                archive.saved.restore_revision = Some("new-restore".into());
                archive.saved.spec.name = Some("Restoring context".into());
                archive.saved.cut = false;
                archive.saved.harness = None;
                archive.saved.ran.clear();
                archive.write(&path)?;
                if stale_record { crate::util::write_secret(&file, &serde_json::to_vec(&vec![old])?, 0o600)?; }
                let (tx, _rx) = async_channel::unbounded();
                let restarted = sim(tx, Some(file.clone()), Limits::default());
                restarted.restore();
                let restored = restarted.get("recover-restore").ok_or_else(|| anyhow::anyhow!("restore intent lost"))?;
                assert_eq!(restored.spec.lock().name.as_deref(), Some("Restoring context"));
                assert!(!path.exists());
                let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
                assert_eq!(saved.first().and_then(|s| s.restore_revision.as_deref()), Some("new-restore"));
                assert!(restarted.close("recover-restore"));
                restarted.save_checked()?;
                let (tx, _rx) = async_channel::unbounded();
                let ended = sim(tx, Some(file), Limits::default());
                ended.restore();
                assert!(ended.get("recover-restore").is_none(), "normal End must not replay the archived snapshot");
            }
            Ok(())
        })
    }

    #[test]
    fn mc_attention_failed_restore_save_keeps_retryable_intent_and_end_waits_for_transition() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file.clone()), Limits::default());
            host.open(Some("retry-restore".into()), no_harness(dir.path()))?;
            host.archive("retry-restore").await.map_err(anyhow::Error::msg)?;
            std::fs::remove_file(&file)?;
            std::fs::create_dir(&file)?;
            assert!(host.restore_archive("retry-restore").await.is_err(), "failed durable save must not be acknowledged");
            let path = host.archive_path("retry-restore").map_err(anyhow::Error::msg)?;
            assert_eq!(ArchivedSession::read(&path)?.phase, ArchivePhase::Restoring);
            assert!(host.get("retry-restore").is_some());
            let operation = host.archive_lock("retry-restore");
            let guard = operation.lock().await;
            assert!(matches!(host.end("retry-restore"), Ended::Refused(_)), "End must not race a restore transition, and says why");
            assert_eq!(host.end("never-opened"), Ended::NotHere);
            assert!(!host.command("retry-restore", Command::Interrupt), "commands cannot enter after archive's state barrier");
            assert!(host.get("retry-restore").is_some());
            drop(guard);
            std::fs::remove_dir(&file)?;
            host.restore_archive("retry-restore").await.map_err(anyhow::Error::msg)?;
            assert!(!path.exists());
            assert!(host.close("retry-restore"));
            Ok(())
        })
    }

    #[test]
    fn mc_attention_archive_survives_runner_instance_change_without_foreign_restore_replay() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let old_file = dir.path().join("instances").join("old").join("harness.json");
            let new_file = dir.path().join("instances").join("new").join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let old = sim(tx, Some(old_file.clone()), Limits::default());
            old.open(Some("across-upgrade".into()), no_harness(dir.path()))?;
            let old_attachment = old.files_dir.join("across-upgrade").join("context.txt");
            if let Some(parent) = old_attachment.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(&old_attachment, "context survives the old build")?;
            old.archive("across-upgrade").await.map_err(anyhow::Error::msg)?;
            let marker = old.archive_path("across-upgrade").map_err(anyhow::Error::msg)?;
            std::fs::remove_dir_all(&old.files_dir)?;
            let (tx, _rx) = async_channel::unbounded();
            let new = sim(tx, Some(new_file.clone()), Limits::default());
            assert_eq!(new.archive_path("across-upgrade").map_err(anyhow::Error::msg)?, marker, "archive belongs to the machine, not a build instance");
            let mut intent = ArchivedSession::read(&marker)?;
            intent.phase = ArchivePhase::Restoring;
            intent.saved.restore_revision = Some("restore-on-new".into());
            intent.restore_host = Some(new_file);
            intent.write(&marker)?;
            let (tx, _rx) = async_channel::unbounded();
            let old_restarted = sim(tx, Some(old_file), Limits::default());
            old_restarted.restore();
            assert!(old_restarted.get("across-upgrade").is_none(), "old instance cannot replay a new instance's intent");
            assert!(marker.exists());
            new.restore_archive("across-upgrade").await.map_err(anyhow::Error::msg)?;
            assert!(new.get("across-upgrade").is_some());
            assert_eq!(std::fs::read_to_string(new.files_dir.join("across-upgrade").join("context.txt"))?, "context survives the old build");
            assert!(!marker.exists());
            assert!(new.close("across-upgrade"));
            Ok(())
        })
    }

    /// Missing native state is detected before opening or consuming the archive. Explicit
    /// continuation reconstructs provider-readable context, retaining the same kiln identity.
    #[test]
    fn mc_attention_missing_native_keeps_archive_and_explicit_copy_installs_claude_context() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file), Limits::default());
            let mut spec = no_harness(dir.path());
            spec.resume = Some("missing-native".into());
            spec.env.push(("CLAUDE_CONFIG_DIR".into(), dir.path().join("claude").to_string_lossy().into_owned()));
            let session = host.open(Some("missing-chat".into()), spec)?;
            session.core.lock().upsert("remember", None, Body::Assistant { text: "The parser must retain comments".into(), streaming: false });
            host.archive("missing-chat").await.map_err(anyhow::Error::msg)?;
            let path = host.archive_path("missing-chat").map_err(anyhow::Error::msg)?;
            let failure = host.restore_archive("missing-chat").await;
            assert!(failure.is_err());
            assert!(failure.err().is_some_and(|why| why.contains("Continue from kiln's copy")));
            assert!(host.get("missing-chat").is_none());
            assert_eq!(ArchivedSession::read(&path)?.phase, ArchivePhase::Archived);
            host.restore_archive_copy("missing-chat").await.map_err(anyhow::Error::msg)?;
            let restored = host.get("missing-chat").ok_or_else(|| anyhow::anyhow!("not restored from copy"))?;
            let spec = restored.spec.lock().clone();
            let native = spec.resume.as_deref().ok_or_else(|| anyhow::anyhow!("no reconstructed Claude native context"))?;
            assert_ne!(native, "missing-native");
            let context = super::super::handoff::read_claude(&spec.env, native).ok_or_else(|| anyhow::anyhow!("Claude cannot read the reconstructed native context"))?;
            assert!(format!("{context:?}").contains("The parser must retain comments"));
            restored.core.lock().upsert("new-work", None, Body::Assistant { text: "New work after restoration".into(), streaming: false });
            host.restore_archive_copy("missing-chat").await.map_err(anyhow::Error::msg)?;
            assert_eq!(restored.spec.lock().resume, spec.resume, "partial-group retry cannot replace a successfully restored conversation");
            assert!(restored.core.lock().events().any(|e| e.id == "new-work"));
            assert!(host.close("missing-chat"));
            Ok(())
        })
    }

    #[test]
    fn mc_attention_codex_copy_is_injected_and_pending_context_survives_restart() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file.clone()), Limits::default());
            let mut spec = no_harness(dir.path());
            spec.kind = "codex".into();
            spec.resume = Some("missing-codex-thread".into());
            spec.env.push(("CODEX_HOME".into(), dir.path().join("codex").to_string_lossy().into_owned()));
            let session = host.open(Some("codex-copy".into()), spec)?;
            session.core.lock().upsert("context", None, Body::Assistant { text: "Keep the parser's comment tokens".into(), streaming: false });
            host.archive("codex-copy").await.map_err(anyhow::Error::msg)?;
            assert!(host.restore_archive("codex-copy").await.is_err());
            host.restore_archive_copy("codex-copy").await.map_err(anyhow::Error::msg)?;
            let restored = host.get("codex-copy").ok_or_else(|| anyhow::anyhow!("copy not restored"))?;
            assert!(restored.spec.lock().resume.is_none(), "a new native thread must be used");
            let marker = host.archive_path("codex-copy").map_err(anyhow::Error::msg)?.with_extension("restored");
            let archive = ArchivedSession::read(&marker)?;
            let items = archive.copy_items.clone().ok_or_else(|| anyhow::anyhow!("context was only displayed, not prepared for the model"))?;
            let mut adapter = super::super::codex::Codex::from_spec(&archive.saved.spec);
            let mut core = super::super::core::Core::new();
            core.state.cwd = dir.path().to_string_lossy().into_owned();
            adapter.seed(items);
            adapter.start(&mut core);
            let writes = |core: &mut super::super::core::Core| core.take_writes().into_iter().filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok()).collect::<Vec<_>>();
            let init = writes(&mut core).into_iter().find(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("initialize")).ok_or_else(|| anyhow::anyhow!("no initialize"))?;
            adapter.line(&mut core, &serde_json::json!({"id":init.get("id"),"result":{}}).to_string());
            let open = writes(&mut core).into_iter().find(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("thread/start")).ok_or_else(|| anyhow::anyhow!("copy tried to resume the missing native thread"))?;
            adapter.line(&mut core, &serde_json::json!({"id":open.get("id"),"result":{"thread":{"id":"new-native-thread","turns":[]}}}).to_string());
            let inject = writes(&mut core).into_iter().find(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("thread/inject_items")).ok_or_else(|| anyhow::anyhow!("context never reached Codex"))?;
            assert!(inject.to_string().contains("Keep the parser's comment tokens"));
            host.save_checked()?;
            let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            assert!(saved.first().and_then(|s|s.carried.as_ref()).is_some(), "unconsumed provider context must be durable");
            let (tx, _rx) = async_channel::unbounded();
            let restarted = sim(tx, Some(file), Limits::default());
            restarted.restore();
            let continued = restarted.get("codex-copy").ok_or_else(|| anyhow::anyhow!("not continued after restart"))?;
            assert!(continued.carried.lock().as_ref().is_some_and(|items|items.iter().any(|item|item.to_string().contains("Keep the parser's comment tokens"))));
            assert!(host.close("codex-copy"));
            assert!(restarted.close("codex-copy"));
            Ok(())
        })
    }

    #[test]
    fn mc_attention_failed_copy_install_does_not_consume_the_archive() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file), Limits::default());
            let bad_config = dir.path().join("not-a-directory");
            std::fs::write(&bad_config, "not a directory")?;
            let mut spec = no_harness(dir.path());
            spec.resume = Some("original-native".into());
            spec.env.push(("CLAUDE_CONFIG_DIR".into(),bad_config.to_string_lossy().into_owned()));
            host.open(Some("copy-fails".into()), spec)?;
            host.archive("copy-fails").await.map_err(anyhow::Error::msg)?;
            let marker = host.archive_path("copy-fails").map_err(anyhow::Error::msg)?;
            assert!(host.restore_archive_copy("copy-fails").await.is_err());
            let retained = ArchivedSession::read(&marker)?;
            assert_eq!(retained.phase, ArchivePhase::Archived);
            assert_eq!(retained.saved.spec.resume.as_deref(), Some("original-native"));
            assert!(!retained.copied);
            assert!(host.get("copy-fails").is_none());
            Ok(())
        })
    }

    /// Waits until `holds`: 30 s at most, which no passing run comes near.
    async fn soon(what: &str, holds: impl Fn() -> bool) -> anyhow::Result<()> {
        crate::rt::timeout(Duration::from_secs(30), async {
            while !holds() {
                crate::rt::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("{what} never came"))
    }

    /// The watch looks at what the harnesses run every 10 s by the host's clock: not before
    /// (CP-M2's AC-M2.1: the harness host's watch on the simulated clock in tests). Each look is
    /// counted for /metrics, once (`kiln_harness_polls_total`, a non-vacuity check).
    #[test]
    fn the_watch_looks_every_10_s_by_the_host_s_clock() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let clock = SimClock::new();
            let start = clock.now();
            let (tx, _rx) = async_channel::unbounded();
            let metrics: &'static crate::metrics::AgentMetrics = Box::leak(Box::default());
            let host = Host::counting_into(tx, None, Limits::default(), Arc::new(clock.clone()), metrics);
            // A session starts the watch; closed again, a look has nothing to scan.
            host.open(Some("watched".into()), no_harness(dir.path()))?;
            assert!(host.close("watched"));
            let mut slept = 0;
            for n in 1..=2u32 {
                // The watch sleeps till its next look: 10 s on from the last, and it's the only
                // way to a look, so one that hasn't woken is one that hasn't looked.
                clock.sleeping_since(slept, 1).await;
                slept = clock.registrations();
                assert_eq!((clock.sleepers(), clock.next_deadline()), (1, Some(start + WATCH_EVERY * n)), "the watch's sleep");
                clock.advance(WATCH_EVERY.saturating_sub(Duration::from_millis(1)));
                assert_eq!((clock.sleepers(), host.looks()), (1, u64::from(n - 1)), "awake, or a look, before 10 s");
                clock.advance(Duration::from_millis(1));
                until(&host, |h| h.looks() == u64::from(n)).await?;
                assert_eq!(metrics.harness_polls.get(), u64::from(n), "each look counted");
            }
            Ok(())
        })
    }

    /// Changes in a burst are written once, half a second by the host's clock after the first
    /// (CP-M2, AC-M2.1), and the write counted for /metrics, once
    /// (`kiln_harness_records_written_total`, a non-vacuity check).
    #[test]
    fn changes_are_written_once_half_a_second_after_them_by_the_host_s_clock() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let clock = SimClock::new();
            let start = clock.now();
            let (tx, _rx) = async_channel::unbounded();
            let metrics: &'static crate::metrics::AgentMetrics = Box::leak(Box::default());
            let host = Host::counting_into(tx, Some(file.clone()), Limits::default(), Arc::new(clock.clone()), metrics);
            host.open(Some("first".into()), no_harness(dir.path()))?;
            // The watch's sleep, and the write's: the write sleeps half a second, and it's the
            // only way to the write, so one that hasn't woken is one that hasn't written.
            clock.sleeping_since(0, 2).await;
            assert_eq!((clock.sleepers(), clock.next_deadline()), (2, Some(start + SAVE_AFTER)), "the write's sleep");
            host.open(Some("second".into()), no_harness(dir.path()))?;
            clock.advance(SAVE_AFTER.saturating_sub(Duration::from_millis(1)));
            assert_eq!((clock.sleepers(), clock.next_deadline()), (2, Some(start + SAVE_AFTER)), "awake before half a second");
            assert!(host.saves() == 0 && !file.exists());
            clock.advance(Duration::from_millis(1));
            until(&host, |h| h.saves() == 1).await?;
            let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            let mut ids: Vec<&str> = saved.iter().map(Saved::id).collect();
            ids.sort_unstable();
            assert_eq!(ids, ["first", "second"], "both changes in the one write");
            // (What the sessions do next, their harnesses failing to start, is the next burst's.)
            assert_eq!(host.saves(), 1);
            assert_eq!(metrics.harness_records_written.get(), 1, "the write counted");
            Ok(())
        })
    }

    /// A process handing everything to a new build of it takes no hand-over (it would end with
    /// it), and says so; what the server sends of another machine's sessions it still takes.
    #[test]
    fn a_process_leaving_for_its_new_build_takes_no_hand_over() -> anyhow::Result<()> {
        let (tx, _rx) = async_channel::unbounded();
        let host = sim(tx, None, Limits::default());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("package.json");
        std::fs::write(&path, br#"{"handover": true}"#)?;
        let (handover, taken) = host.adopt_package(&path, true);
        assert!(handover && taken.as_ref().is_err_and(|e| e.contains("leaving")), "{taken:?}");
        assert!(!path.exists(), "its package goes, as any does");
        // Not a hand-over: adopted as before (this one, unreadable, isn't for its own reasons).
        std::fs::write(&path, br#"{"handover": false}"#)?;
        let (handover, taken) = host.adopt_package(&path, true);
        assert!(!handover && taken.as_ref().is_err_and(|e| !e.contains("leaving")), "{taken:?}");
        Ok(())
    }

    /// On a simulated clock of its own, as every host in these tests is (CP-M2, AC-M2.1).
    #[test]
    fn limits_and_unknown_kinds_are_refused() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits { per_machine: 1 });
            assert!(host.open(None, Spec { kind: "nope".into(), ..Spec::default() }).is_err());
            let dir = tempfile::tempdir()?;
            // A program that does not exist: the session reports why it is down, nothing runs.
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            let s = host.open(Some("limits".into()), spec.clone())?;
            assert_eq!(s.id, "limits");
            // The same id again is the same session. Down, it's at work no longer; another at work,
            // a new one is over the limit.
            assert_eq!(host.open(Some("limits".into()), spec.clone())?.id, "limits");
            soon("its place free once it's down", || host.room_counts() == (0, 0)).await?;
            assert!(host.room_for("elsewhere"));
            assert!(host.open(None, spec).is_err());
            assert_eq!(host.inventory().sessions, vec!["limits".to_owned()]);
            assert!(host.close("limits"));
            assert!(host.list().is_empty());
            Ok(())
        })
    }

    /// A machine's room (docs/agents.md, "How many agents a machine runs"): so many at work at
    /// once, one at work already going on; the next wait in line, the longest first, and one with
    /// nothing to go leaves it. Starting, one keeps its place; at work without asking (after a
    /// restart), it counts. Raised, there's room for the one waiting longest.
    #[test]
    fn a_machines_room_lets_so_many_at_work_and_the_rest_wait_their_turn() {
        let (tx, _rx) = async_channel::unbounded();
        let host = sim(tx, None, Limits { per_machine: 2 });
        assert!(host.room_for("a") && host.room_for("b"), "two places");
        assert!(host.room_for("a"), "at work already, it goes on");
        assert!(!host.room_for("c") && !host.room_for("d"), "full: they wait, c first");
        assert!(!host.room_for("c"), "asking again, it keeps its place in line");
        assert_eq!(host.room_counts(), (2, 2));
        host.stands("a", session::Work::No, false);
        assert!(!host.room_for("d"), "a's place is c's, which waits longer");
        assert!(host.room_for("c"));
        host.stands("d", session::Work::No, false);
        assert_eq!(host.room_counts(), (2, 0), "nothing waits to go for d: it left the line");
        assert!(!host.room_for("e"));
        host.stands("b", session::Work::Starting, true);
        assert_eq!(host.room_counts(), (2, 1), "starting, b keeps its place");
        assert!(host.set_max_sessions(3), "raised");
        assert!(host.room_for("e"), "room for e, waiting longest");
        host.stands("x", session::Work::Yes, false);
        assert_eq!(host.room_counts(), (4, 0), "at work without asking, x counts");
        host.stands("b", session::Work::No, false);
        assert!(!host.room_for("f"), "three at work: no room yet");
        host.stands("f", session::Work::No, false);
        host.stands("c", session::Work::No, false);
        assert!(host.room_for("f"), "two at work: room");
    }

    /// Only sessions at work count toward a machine's limit, and those waiting for room (docs/
    /// agents.md, "How many agents a machine runs"): while it's full a new one is refused, saying
    /// how to raise it; one that went down frees its place. Lowered under what's at work, those go
    /// on. Started again, every session it ran comes back, however few its limit says.
    #[test]
    fn only_sessions_at_work_count_toward_a_machines_limit_and_a_restart_brings_back_all_it_ran() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            {
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits { per_machine: 1 });
                let refused = |host: &Host, id: &str| host.open(Some(id.into()), no_harness(dir.path())).err().map(|e| format!("{e:#}")).unwrap_or_default();
                // One at work, as a session on a turn says it.
                host.stands("busy", session::Work::Yes, false);
                let why = refused(&host, "one");
                assert!(why.contains("already has 1 agent at work (its limit is 1)") && why.contains("[agent] max_agent_sessions"), "{why}");
                // Raised, one waiting for room has the place free first.
                assert!(!host.room_for("next"));
                assert!(host.set_max_sessions(2));
                assert!(!host.set_max_sessions(2), "the same again changes nothing");
                let why = refused(&host, "one");
                assert!(why.contains("already has 1 agent at work and 1 waiting for room (its limit is 2)"), "{why}");
                host.stands("next", session::Work::No, false);
                // A new one takes its place at once; down (its harness won't start), it frees it.
                for id in ["one", "two", "three"] {
                    host.open(Some(id.into()), no_harness(dir.path()))?;
                    soon(&format!("{id}'s place free once it's down"), || host.room_counts() == (1, 0)).await?;
                }
                host.stands("more", session::Work::Yes, false);
                host.set_max_sessions(1);
                assert_eq!(host.limits().per_machine, 1);
                assert!(refused(&host, "four").contains("already has 2 agents at work (its limit is 1)"));
                assert_eq!(host.list().len(), 3, "those it has go on");
                host.save_now();
            }
            let (tx, _rx) = async_channel::unbounded();
            let again = sim(tx, Some(file), Limits { per_machine: 1 });
            again.stands("busy", session::Work::Yes, false);
            again.restore();
            let mut ids: Vec<String> = again.list().into_iter().map(|i| i.id).collect();
            ids.sort();
            assert_eq!(ids, ["one", "three", "two"], "every session it ran came back");
            assert!(again.open(None, no_harness(dir.path())).is_err(), "a new one is held to its limit");
            Ok(())
        })
    }

    /// On a simulated clock of its own, as every host in these tests is (CP-M2, AC-M2.1).
    #[test]
    fn a_restarted_session_takes_its_timeline_from_the_conversation_store() -> anyhow::Result<()> {
        use super::super::core::Update;
        use super::super::model::{Body, Event, State};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            // Before the restart: the session, saved; its conversation, in the store.
            {
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                host.open(Some("timeline".into()), spec)?;
                host.save_now();
            }
            let (_dir, store) = crate::convo::store::scratch()?;
            let said = |id: &str, seq: u64, text: &str| Update::Events { events: vec![Event { id: id.into(), seq, at: 1_000 + seq as i64, parent: None, by: None, body: Body::Assistant { text: text.into(), streaming: false } }] };
            store.send("timeline", &Update::State { state: Box::new(State { title: "the parser".into(), ..State::default() }) });
            store.send("timeline", &said("m1", 1, "first"));
            store.send("timeline", &said("n1", 2, "a notice only kiln has"));
            store.send("timeline", &said("m2", 3, "second"));
            store.sync()?;
            // After it: the session comes back with that timeline, in order, by id.
            let (tx, rx) = async_channel::unbounded();
            let again = sim(tx, Some(file.clone()), Limits::default());
            again.restore_from(Some(&store));
            let back = again.sessions.lock().get("timeline").cloned().ok_or_else(|| anyhow::anyhow!("not restored"))?;
            {
                let core = back.core.lock();
                assert_eq!(core.events().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["m1", "n1", "m2"]);
                assert_eq!(core.state.title, "the parser");
            }
            // It announces itself without it: the store has it as it was, and its feed to the
            // server carries only what's new (docs/wire.md, "Restarts").
            crate::rt::sleep(Duration::from_millis(500)).await;
            let said: Vec<Update> = std::iter::from_fn(|| rx.try_recv().ok()).filter(|(s, _)| s == "timeline").map(|(_, u)| u).collect();
            assert!(said.iter().any(|u| matches!(u, Update::Open { .. })), "{said:?}");
            let again_said = |u: &Update| match u {
                Update::Reset { .. } => true,
                Update::Events { events } => events.iter().any(|e| ["m1", "n1", "m2"].contains(&e.id.as_str())),
                _ => false,
            };
            assert!(!said.iter().any(again_said), "{said:?}");
            Ok(())
        })
    }

    /// A restart in place keeps the epoch its record says, whether the conversation store kept an
    /// older copy of its state or nothing of it (Hex, 2026-11-11: back at 0 while the server had it
    /// at 3, so the server let it go and no machine ran it).
    #[test]
    fn a_restarted_session_goes_on_at_its_records_epoch() -> anyhow::Result<()> {
        use super::super::core::Update;
        use super::super::model::{Body, Event, State};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let spec = |id: &str| Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()), name: Some(id.into()), ..Spec::default() };
            {
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                host.open(Some("kept".into()), spec("kept"))?;
                host.open(Some("bare".into()), spec("bare"))?;
                host.save_now();
            }
            // Its record says epoch 3 (hand-overs raised it); the store's copy of one is from before.
            let mut saved: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&file)?)?;
            for s in &mut saved {
                if let Some(o) = s.as_object_mut() {
                    o.insert("epoch".into(), serde_json::json!(3));
                }
            }
            std::fs::write(&file, serde_json::to_vec(&saved)?)?;
            let (_dir, store) = crate::convo::store::scratch()?;
            store.send("kept", &Update::State { state: Box::new(State { title: "older".into(), ..State::default() }) });
            store.send("kept", &Update::Events { events: vec![Event { id: "m1".into(), seq: 1, at: 1_001, parent: None, by: None, body: Body::Assistant { text: "first".into(), streaming: false } }] });
            store.sync()?;
            let (tx, _rx) = async_channel::unbounded();
            let again = sim(tx, Some(file.clone()), Limits::default());
            again.restore_from(Some(&store));
            for id in ["kept", "bare"] {
                let s = again.sessions.lock().get(id).cloned().ok_or_else(|| anyhow::anyhow!("{id} not restored"))?;
                assert_eq!(s.epoch(), 3, "{id}");
            }
            Ok(())
        })
    }

    /// On a simulated clock of its own, as every host in these tests is (CP-M2, AC-M2.1).
    #[test]
    fn a_turn_a_restart_cut_short_goes_on_first_thing() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            let cut = |file: &std::path::Path| -> anyhow::Result<Vec<String>> {
                let saved: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(file)?)?;
                Ok(saved.iter().filter(|s| s.get("cut") == Some(&serde_json::json!(true))).filter_map(|s| s.get("id").and_then(serde_json::Value::as_str).map(str::to_owned)).collect())
            };
            {
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                // A turn under way in one, none in the other, as the runner is stopped.
                host.open(Some("busy".into()), spec.clone())?.turn_open.store(true, Ordering::Relaxed);
                host.open(Some("idle".into()), spec.clone())?;
                host.save_now();
            }
            assert_eq!(cut(&file)?, ["busy"]);
            let restore = || -> anyhow::Result<(Arc<Host>, Vec<QueueItem>, Vec<QueueItem>)> {
                let (tx, _rx) = async_channel::unbounded();
                let again = sim(tx, Some(file.clone()), Limits::default());
                again.restore();
                let queue = |id: &str| again.sessions.lock().get(id).map(|s| s.core.lock().state.queue.clone()).unwrap_or_default();
                let (busy, idle) = (queue("busy"), queue("idle"));
                Ok((again, busy, idle))
            };
            let (again, busy, idle) = restore()?;
            // Unplanned crash mid-turn (`cut == true`) queues pick-up once; idle/quiesced sessions stay empty.
            assert_eq!(busy.len(), 1);
            assert!(busy.first().is_some_and(|q| q.id.starts_with(super::super::core::KEEP_ID) && q.text.ends_with("Pick up where you left off.")), "{busy:?}");
            assert!(idle.is_empty());
            // A second crash before pick-up went out does not duplicate the prompt.
            if let Some(s) = again.sessions.lock().get("busy") {
                s.turn_open.store(true, Ordering::Relaxed);
            }
            again.save_now();
            drop(again);
            let (again, busy, _) = restore()?;
            assert_eq!(busy.len(), 1, "{busy:?}");
            // Once its turn has ended (clean quiesced handover/shutdown), no cut is recorded.
            if let Some(s) = again.sessions.lock().get("busy") {
                s.turn_open.store(false, Ordering::Relaxed);
            }
            again.save_now();
            assert!(cut(&file)?.is_empty());
            Ok(())
        })
    }

    /// What a harness left running is taken back over. The test waits for its stop on the
    /// session's updates, each a look; it doesn't sleep (CP-M2, AC-M2.3; the stop it asks for
    /// polls the process, as stopping one does).
    #[cfg(unix)]
    #[test]
    fn what_a_session_left_running_is_taken_back_over_after_a_restart() -> anyhow::Result<()> {
        use super::super::survivors::{self, Ran};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            // A harness that outlived its runner (a sleep stands in for it), what it left running
            // that the record has, and one only its mark says is its.
            let mut harness = std::process::Command::new("sleep").arg("60").spawn()?;
            let mut recorded = std::process::Command::new("sleep").arg("61").spawn()?;
            let Some(sleep_62) = survivors::sleeper(62) else {
                eprintln!("skipped: nothing here sleeps as a process whose environment can be read");
                let _ = harness.kill();
                let _ = recorded.kill();
                return Ok(());
            };
            // Started as an agent's processes start: in the session's group of processes where
            // this machine has them (found by it), by its mark elsewhere.
            let group = crate::os::contain::Group::of("left-running");
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(format!("{sleep_62} >/dev/null 2>&1 & echo $!")).env(survivors::MARK, "left-running");
            if let Some(g) = &group {
                g.enter(&mut cmd);
            }
            let out = cmd.output()?;
            let marked: u32 = String::from_utf8_lossy(&out.stdout).trim().parse()?;
            // Seen by its mark before the restart is staged, as the restart's look finds it: until its shell has exec'd it
            // a process shows no environment on macOS, and a pyenv shim (a bash script, Apple's bash until it execs
            // Python) stays so for a while, which a loaded machine stretches; looked at then, it wasn't taken back over
            // (Mac Studio 2, 20 runs of 20). Looked at again until it shows, up to a hang's bound.
            let shows = || survivors::scan(&[("left-running".to_owned(), None)]).get("left-running").is_some_and(|s| s.apart.iter().any(|r| r.pid == marked));
            let until = std::time::Instant::now() + Duration::from_secs(300);
            while !shows() && std::time::Instant::now() < until {
                crate::rt::sleep(Duration::from_millis(50)).await;
            }
            // Each looked at as itself (as a session's harness is), not among this test process's children: the tests
            // beside it start theirs there too, and a look notes the first 64 (`survivors::MAX_RAN`), which a loaded
            // run's overlapping tests filled before this test's ("not seen").
            let ran = |pid: u32| -> anyhow::Result<Ran> { survivors::scan(&[("look".to_owned(), Some(pid))]).remove("look").and_then(|s| s.harness).ok_or_else(|| anyhow::anyhow!("{pid} not seen")) };
            let (h, r) = (ran(harness.id())?, ran(recorded.id())?);
            {
                let (tx, _rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                let s = host.open(Some("left-running".into()), spec.clone())?;
                s.turn_open.store(true, Ordering::Relaxed);
                *s.ran.lock() = (Some(h.clone()), vec![r.clone()]);
                host.save_now();
            }
            let (tx, rx) = async_channel::unbounded();
            let again = sim(tx, Some(file.clone()), Limits::default());
            again.restore();
            // The harness was stopped; what it started wasn't.
            let _ = harness.wait();
            assert!(survivors::alive(std::slice::from_ref(&h)).is_empty(), "the harness that outlived its runner is stopped");
            assert_eq!(survivors::alive(std::slice::from_ref(&r)).len(), 1);
            let s = again.sessions.lock().get("left-running").cloned().ok_or_else(|| anyhow::anyhow!("not restored"))?;
            let (tasks, queue) = {
                let core = s.core.lock();
                (core.state.tasks.clone(), core.state.queue.clone())
            };
            for pid in [recorded.id(), marked] {
                assert!(tasks.iter().any(|t| t.id == format!("left-{pid}") && t.status == "running" && t.left_running()), "{pid} taken back over: {tasks:?}");
            }
            let said = queue.first().map(|q| q.text.clone()).unwrap_or_default();
            assert!(said.contains("Pick up where you left off") && said.contains("sleep 61") && said.contains("62"), "{said}");
            // Stopped from kiln, it ends (waited for without holding up the session doing it): each
            // update the session sends is a look at whether its task says so yet.
            let task = format!("left-{}", recorded.id());
            s.command(Command::StopTask { task: task.clone() });
            let stopped = || s.core.lock().state.tasks.iter().any(|t| t.id == task && t.status == "stopped");
            let waited = crate::rt::timeout(Duration::from_secs(30), async {
                while !stopped() {
                    if rx.recv().await.is_err() {
                        return;
                    }
                }
            })
            .await;
            assert!(waited.is_ok() && stopped(), "its task says it stopped");
            assert!(survivors::alive(std::slice::from_ref(&r)).is_empty(), "and it ended");
            let _ = recorded.wait();
            survivors::stop(&[marked]);
            if let Some(g) = group {
                g.kill();
                g.remove();
            }
            Ok(())
        })
    }

    /// What a session shows as left running is set right: one that has ended is ended though no look
    /// took it over, one shown twice is shown once, and one taken over again isn't shown again.
    #[test]
    fn left_running_is_shown_once_and_ended_once_it_no_longer_runs() {
        use super::super::survivors::{self, Ran};
        let shown = |pid: u32| survivors::task(&Ran { pid, ppid: 1, started: 1_700_000_000, command: format!("sleep {pid}") });
        // 11 ended while no runner looked; 22 runs, shown twice by an older image; 33 is new.
        let mut tasks = vec![shown(11), shown(22), shown(22)];
        let apart = [22, 33].into_iter().collect();
        assert!(settle_left(&mut tasks, vec![shown(22), shown(33)], &apart, 1_800_000_000));
        let live: Vec<&str> = tasks.iter().filter(|t| t.live()).map(|t| t.id.as_str()).collect();
        assert_eq!(live, ["left-22", "left-33"]);
        let ended = tasks.iter().find(|t| t.id == "left-11").map(|t| (t.status.as_str(), t.ended));
        assert_eq!(ended, Some(("completed", Some(1_800_000_000_000))), "kept, as ended");
        // Nothing to set right, nothing changes.
        assert!(!settle_left(&mut tasks, vec![shown(22)], &apart, 1_800_000_010));
    }

    /// A session an upgrade handed over comes with its timeline, whose left running the watch never
    /// took over: its next look ends those that have ended since and shows the rest once, taken
    /// back over.
    #[test]
    fn a_look_sets_right_the_left_running_a_handed_over_session_came_with() -> anyhow::Result<()> {
        use super::super::survivors::{self, Ran, Seen};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            let s = host.open(Some("handed".into()), no_harness(dir.path()))?;
            let ran = |pid: u32| Ran { pid, ppid: 1, started: 1_700_000_000, command: format!("sleep {pid}") };
            // Its timeline shows 11 (ended during the upgrade) and 22 (twice); its record has 22.
            s.core.lock().state.tasks.extend([survivors::task(&ran(11)), survivors::task(&ran(22)), survivors::task(&ran(22))]);
            *s.ran.lock() = (None, vec![ran(22)]);
            host.note(&s, Seen::default(), &HashMap::from([(22, 1_700_000_000)]), 1_800_000_000);
            let tasks = s.core.lock().state.tasks.clone();
            let live: Vec<&str> = tasks.iter().filter(|t| t.live()).map(|t| t.id.as_str()).collect();
            assert_eq!(live, ["left-22"], "{tasks:?}");
            assert!(tasks.iter().any(|t| t.id == "left-11" && t.status == "completed"), "{tasks:?}");
            assert_eq!(s.left.lock().iter().map(|r| r.pid).collect::<Vec<_>>(), [22], "taken back over");
            // Once 22 ends, the next look ends it.
            host.note(&s, Seen::default(), &HashMap::new(), 1_800_000_010);
            assert!(s.core.lock().state.tasks.iter().all(|t| !t.live()), "nothing left running");
            Ok(())
        })
    }

    /// A harness running more than a look notes (two browsers, a server: a record keeps so many):
    /// whichever of them one look notes and the next doesn't, all still run under it, and none is
    /// taken for left running (and stopped once the agent is between turns).
    #[test]
    fn what_runs_under_a_harness_past_what_a_look_notes_is_never_left_running() -> anyhow::Result<()> {
        use super::super::survivors::{Ran, Seen};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            let s = host.open(Some("busy".into()), no_harness(dir.path()))?;
            let all: Vec<Ran> = (100..180).map(|pid| Ran { pid, ppid: 99, started: 1_700_000_000, command: format!("chrome --type=renderer {pid}") }).collect();
            let alive: HashMap<u32, u64> = all.iter().map(|r| (r.pid, r.started)).collect();
            // Each look notes 64 of the 80, not the same 64.
            let look = |from: usize| Seen { under: all.iter().skip(from).take(64).cloned().collect(), below: all.iter().map(|r| r.pid).collect(), ..Seen::default() };
            host.note(&s, look(0), &alive, 1_800_000_000);
            host.note(&s, look(16), &alive, 1_800_000_010);
            let left = s.left.lock().clone();
            assert!(left.is_empty(), "{left:?}");
            assert!(s.core.lock().state.tasks.iter().all(|t| !t.live()), "nothing shown as left running");
            Ok(())
        })
    }

    /// A harness an older look noted apart from its session (it started while the look went on) is
    /// never left running, so never stopped once the agent is between turns: not as its harness
    /// now, nor as one this host started (agents lost to it on 2026-10-31).
    #[test]
    fn an_agents_own_harness_noted_apart_is_never_left_running() -> anyhow::Result<()> {
        use super::super::survivors::{Ran, Seen};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            let s = host.open(Some("again".into()), no_harness(dir.path()))?;
            let ran = |pid: u32, ppid: u32| Ran { pid, ppid, started: 1_700_000_000, command: format!("claude -p {pid}") };
            // 4242, its harness now; 4343, one this host started that it doesn't know yet.
            *s.ran.lock() = (None, vec![ran(4242, 1), ran(4343, std::process::id())]);
            *s.pid.lock() = Some(4242);
            host.note(&s, Seen::default(), &HashMap::from([(4242, 1_700_000_000), (4343, 1_700_000_000)]), 1_800_000_000);
            assert!(s.left.lock().is_empty(), "{:?}", s.left.lock());
            assert!(s.core.lock().state.tasks.iter().all(|t| !t.live()), "nothing shown as left running");
            Ok(())
        })
    }

    /// A stand-in for Claude Code: it answers kiln's initialize and each turn (a turn that says
    /// "long" goes on for a minute, unless an interrupt cuts it short as Claude Code cuts one; a message that says "had already" it only says back, as Claude
    /// Code does one it has in the conversation; of one that says "says nothing" it says nothing),
    /// answers an interrupt with what it still holds, and notes in `heard` each line it reads, with
    /// its pid.
    #[cfg(unix)]
    pub(crate) fn stand_in(dir: &std::path::Path) -> anyhow::Result<(PathBuf, PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let heard = dir.join("heard.jsonl");
        let fake = dir.join("fake-claude.py");
        std::fs::write(&fake, r##"import json, math, os, select, sys, time, uuid
HEARD = sys.argv[1]
args = sys.argv[2:]
# Its input read from its descriptor with a buffer of its own, so a line waiting is never hidden from select in
# Python's; a line read during a turn that isn't its interrupt waits in `deferred` for the turn's end.
buf = b""
deferred = []
def read_line(timeout=None):
    global buf
    while b"\n" not in buf:
        if timeout is not None and not select.select([0], [], [], timeout)[0]:
            return None
        chunk = os.read(0, 65536)
        if not chunk:
            line, buf = buf, b""
            return line.decode()
        buf += chunk
    line, buf = buf.split(b"\n", 1)
    return line.decode() + "\n"
def heard(line):
    with open(HEARD, "a") as f:
        f.write(json.dumps({"pid": os.getpid(), "line": line.strip()}) + "\n")
def out(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()
if "--version" in args:
    print("2.1.296 (Claude Code)")
    sys.exit(0)
session = str(uuid.uuid4())
for flag in ("--session-id", "--resume"):
    if flag in args and args.index(flag) + 1 < len(args):
        session = args[args.index(flag) + 1]
while True:
    line = deferred.pop(0) if deferred else read_line()
    if not line:
        break
    started = time.monotonic_ns()
    heard(line)
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("type") == "control_request":
        req = m.get("request") or {}
        resp = {}
        if req.get("subtype") == "initialize":
            resp = {"commands": [], "models": [], "agents": [], "current_permission_mode": "default", "claude_code_version": "2.1.296"}
        # What it still holds in its queue, as Claude Code answers an interrupt (2.1.296 on): nothing, as it runs
        # each message to its end before it reads the next line.
        if req.get("subtype") == "interrupt":
            resp = {"still_queued": []}
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m.get("request_id"), "response": resp}})
    elif m.get("type") == "user":
        uid = m.get("uuid")
        # One it has in the conversation already under that id: as Claude Code does (2.1.322), it only says it
        # back, with no lifecycle and no turn.
        if "had already" in json.dumps(m.get("message")):
            out({"type": "user", "message": m.get("message"), "session_id": session, "parent_tool_use_id": None, "uuid": uid, "isReplay": True})
            continue
        # One it says nothing of at all.
        if "says nothing" in json.dumps(m.get("message")):
            continue
        out({"type": "command_lifecycle", "command_uuid": uid, "state": "started", "session_id": session})
        out({"type": "system", "subtype": "init", "cwd": ".", "session_id": session, "tools": [], "mcp_servers": [], "model": "claude-opus-5-5", "permissionMode": "default", "claude_code_version": "2.1.296"})
        if "long" in json.dumps(m.get("message")):
            # A minute's work, cut short by an interrupt as Claude Code 2.1.322 cuts a turn: the interrupt answered,
            # then its result `error_during_execution` (`aborted_streaming`) and its message cancelled.
            cut, until = False, time.monotonic() + 60
            while not cut and time.monotonic() < until:
                more = read_line(0.05)
                if more is None:
                    continue
                if not more:
                    break
                try:
                    c = json.loads(more)
                except ValueError:
                    c = {}
                if c.get("type") == "control_request" and (c.get("request") or {}).get("subtype") == "interrupt":
                    heard(more)
                    out({"type": "control_response", "response": {"subtype": "success", "request_id": c.get("request_id"), "response": {"still_queued": []}}})
                    cut = True
                else:
                    deferred.append(more)
            if cut:
                out({"type": "result", "subtype": "error_during_execution", "is_error": True, "terminal_reason": "aborted_streaming", "user_message_uuid": uid, "session_id": session})
                out({"type": "command_lifecycle", "command_uuid": uid, "state": "cancelled", "session_id": session})
                continue
        out({"type": "assistant", "message": {"id": "msg_%s" % uuid.uuid4(), "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "text", "text": "done"}], "stop_reason": None, "usage": {"input_tokens": 1, "output_tokens": 1}}, "parent_tool_use_id": None, "session_id": session})
        # Claude Code's result for a turn that took its message (W20): which message it took, and how long the turn
        # took, as kiln's consumption reads them (claude.rs `inputs_consumed`).
        elapsed_ms = math.ceil((time.monotonic_ns() - started) / 1000000)
        out({"type": "result", "subtype": "success", "terminal_reason": "completed", "is_error": False, "duration_ms": elapsed_ms, "duration_api_ms": elapsed_ms, "num_turns": 1, "user_message_uuid": uid, "result": "done", "session_id": session, "total_cost_usd": 0, "usage": {"input_tokens": 1, "output_tokens": 1}})
        out({"type": "command_lifecycle", "command_uuid": uid, "state": "completed", "session_id": session})
"##)?;
        let program = dir.join("claude-stand-in");
        std::fs::write(&program, format!("#!/bin/sh\nexec python3 '{}' '{}' \"$@\"\n", fake.display(), heard.display()))?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        Ok((program, heard))
    }

    /// CP-T3.2 (each message once). Quiver, 2026-11-13: paused at its usage limit and told to go on
    /// on another machine now, it said it was moving and never went. kiln had given Claude Code
    /// messages it had in the conversation already; Claude Code only said them back, kiln held them
    /// in flight for good, and the move waited for a turn that wasn't under way. Now what Claude
    /// Code says back alone isn't in flight: the session comes to rest, and its move goes as far as
    /// handing it over (which this machine, reaching no other, can't do, and says).
    #[cfg(unix)]
    #[test]
    fn cp_t3_2_an_agent_given_a_message_claude_code_had_already_comes_to_rest_and_moves() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (program, _heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let cwd = dir.path().to_string_lossy().into_owned();
            let spec = Spec { kind: "claude".into(), cwd: Some(cwd.clone()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("held".into()), spec)?;
            let idle = || s.pid.lock().is_some() && s.core.lock().state.status == Status::Idle;
            let said = |words: &str| s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains(words)));
            until_it("the stand-in's start", 300, || s.pid.lock().is_some() && !s.core.lock().meta.features.is_empty()).await?;
            assert!(host.command("held", message("m1", "hello")));
            until_it("m1's turn, over", 60, || idle() && s.core.lock().state.harness_session.is_some()).await?;
            assert!(host.command("held", message("m2", "one it had already")));
            until_it("m2 said back, and the session at rest", 60, || idle() && s.core.lock().state.delivery.get("m2") == Some(&super::super::model::Delivery::Completed)).await?;
            assert!(host.command("held", Command::MoveTo { to: "elsewhere".into(), cwd, note: None, now: true, kind: None, model: None, local: false, native: false, slates: None }));
            until_it("its move, tried", 60, || said("Couldn't move to elsewhere")).await?;
            assert!(!s.core.lock().hold, "it goes on here: nothing waits on the move");
            assert!(host.close("held"));
            Ok(())
        })
    }

    /// CP-T3.2. Quiver's own case, 2026-11-13: held as working by messages nothing would end (given
    /// by a kiln from before the one above, Claude Code's answer to them long past), then told to go
    /// on on another machine now. The move's interrupt is answered with what Claude Code still holds
    /// in its queue: none of them, so they leave the messages in flight, the session comes to rest
    /// and its move goes as far as handing it over. Before, it said "Moving to … now" and waited for
    /// good.
    #[cfg(unix)]
    #[test]
    fn cp_t3_2_an_agent_held_as_working_by_a_message_nothing_ends_moves_when_told_to_go_now() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (program, _heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let cwd = dir.path().to_string_lossy().into_owned();
            let spec = Spec { kind: "claude".into(), cwd: Some(cwd.clone()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("wedged".into()), spec)?;
            let said = |words: &str| s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains(words)));
            until_it("the stand-in's start", 300, || s.pid.lock().is_some() && !s.core.lock().meta.features.is_empty()).await?;
            assert!(host.command("wedged", message("m1", "hello")));
            until_it("m1's turn, over", 60, || s.core.lock().state.status == Status::Idle && s.core.lock().state.harness_session.is_some()).await?;
            assert!(host.command("wedged", message("m2", "one it says nothing of")));
            until_it("m2 written, and the session held as working", 60, || s.core.lock().state.delivery.get("m2") == Some(&super::super::model::Delivery::Sent) && s.core.lock().state.status == Status::Running).await?;
            assert!(host.command("wedged", Command::MoveTo { to: "elsewhere".into(), cwd, note: None, now: true, kind: None, model: None, local: false, native: false, slates: None }));
            until_it("its move, tried", 60, || said("Couldn't move to elsewhere")).await?;
            assert!(host.close("wedged"));
            Ok(())
        })
    }

    /// CP-T3.2. Slates, 2026-11-20: paused at its stop point on an account at 100% of its five-hour
    /// window, resumed by its person, it was written kiln's "Continue where you left off", which
    /// Claude Code (2.1.327) never took: its transcript ends at the pause's interrupt, the message in
    /// none of its lines. kiln's usage-limit move came 26 s later, not "now", and waited for the
    /// turn to end: there was none, and the session took no message for 2.5 minutes, until its
    /// person's own message interrupted it. A move asked while no turn is under way doesn't wait on
    /// what Claude Code never started: it asks Claude Code what it holds (an interrupt, which cuts
    /// nothing), the messages nothing would end leave the session, and its move goes at once.
    #[cfg(unix)]
    #[test]
    fn cp_t3_2_an_agent_held_as_working_by_a_message_nothing_ends_moves_when_told_to_after_its_turn() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (program, _heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let cwd = dir.path().to_string_lossy().into_owned();
            let spec = Spec { kind: "claude".into(), cwd: Some(cwd.clone()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("unstarted".into()), spec)?;
            let said = |words: &str| s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains(words)));
            until_it("the stand-in's start", 300, || s.pid.lock().is_some() && !s.core.lock().meta.features.is_empty()).await?;
            assert!(host.command("unstarted", message("m1", "hello")));
            until_it("m1's turn, over", 60, || s.core.lock().state.status == Status::Idle && s.core.lock().state.harness_session.is_some()).await?;
            assert!(host.command("unstarted", message("m2", "one it says nothing of")));
            until_it("m2 written, and the session held as working", 60, || s.core.lock().state.delivery.get("m2") == Some(&super::super::model::Delivery::Sent) && s.core.lock().state.status == Status::Running).await?;
            assert!(host.command("unstarted", Command::MoveTo { to: "elsewhere".into(), cwd, note: None, now: false, kind: None, model: None, local: false, native: false, slates: None }));
            until_it("its move, tried without a turn to wait for", 60, || said("Couldn't move to elsewhere")).await?;
            assert!(!s.core.lock().hold, "it goes on here: nothing waits on the move");
            assert!(host.close("unstarted"));
            Ok(())
        })
    }

    /// Kiln's Agentfile for Claude Code, as an isolated session started with none named is made from.
    fn claude_image() -> anyhow::Result<crate::sandbox::image::Source<'static>> {
        let claude = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == "claude").ok_or_else(|| anyhow::anyhow!("kiln ships no Agentfile for Claude Code"))?;
        Ok(crate::sandbox::image::Source::Builtin(claude))
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17: an isolated agent, started under the claim
    /// kiln's balancer placed it with (step 32), runs its harness as its image's member in a microVM
    /// of its own (here the machine's microVMs' stand-in,
    /// `crate::sandbox::fake`), no process of the machine's, and its session drives it as on the
    /// host through the same adapter: it starts, takes a message and answers, is interrupted (the
    /// adapter's control request reaches the member), is stopped by force and starts again on the
    /// same conversation (resumed through the launch's arguments past its image's command), is
    /// refused a switch to another harness and a move to another machine (each said, its member
    /// going on, launched no more), and ends with nothing of it left running.
    #[cfg(unix)]
    #[test]
    fn s17_an_isolated_agent_runs_in_its_microvm_and_is_driven_as_on_the_host() -> anyhow::Result<()> {
        use kiln_seams::sandbox::Boundary;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            // kiln's state (its microVMs' store, its people's volumes), in a folder of its own.
            let state = tempfile::tempdir()?;
            let (program, heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            // Its image already in the store of the machine's microVMs, as its build left it: nothing is built.
            let (images, pinned) = crate::sandbox::image::tests::holding(state.path(), claude_image()?)?;
            // Its stdio said to ride a link whose ends each negotiated AES-256-GCM (Shards' agent control).
            let end = || kiln_ci::facts::Negotiated { suite: "TLS13_AES_256_GCM_SHA384".into(), group: "X25519MLKEM768".into() };
            let lanes = ["control", "stdin:0", "stdout:0", "stderr:0"].map(str::to_owned).to_vec();
            let link = kiln_seams::sandbox::Link { controller: end(), endpoint: end(), lanes };
            let vms = Arc::new(crate::sandbox::fake::FakeVms::with(&pinned, "claude", &program).linked(link.clone()));
            // They carry kiln's MCP lane (Shards D254; #75 step 3), its connections a stand-in's: none.
            let lanes = Arc::new(crate::sandbox::fake::FakeLanes::default());
            host.hold_isolated_in(crate::sandbox::Microvms::new(Arc::clone(&vms) as Arc<dyn kiln_seams::Sandbox>, images).with_lanes(Arc::clone(&lanes) as Arc<dyn crate::sandbox::Lanes>));
            let cwd = dir.path().to_string_lossy().into_owned();
            // Its person's volumes kept on the machine (goal 65's finding: where its conversation ran is kept beside them).
            host.keep_homes(state.path().join("homes"));
            let isolation = session::Isolation { person: Some("owner".into()), ..session::Isolation::microvm() };
            let spec = Spec { kind: "claude".into(), cwd: Some(cwd.clone()), isolation: Some(isolation), claim: Some(balancers_claim()), ..Spec::default() };
            let s = host.open(Some("isolated".into()), spec)?;
            let heard_lines = || std::fs::read_to_string(&heard).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).collect::<Vec<_>>();
            let idle = || s.core.lock().state.status == Status::Idle && !s.core.lock().meta.features.is_empty();
            until_it("its start in its microVM", 300, idle).await?;
            assert_eq!(*s.pid.lock(), None, "no process of the machine's is its harness");
            let first = vms.launched();
            let launch = first.first().ok_or_else(|| anyhow::anyhow!("nothing was launched"))?;
            assert_eq!((launch.program.as_str(), &launch.boundary, launch.folder.as_deref()), ("claude", &Boundary::MicroVm { image: pinned.clone() }, Some(cwd.as_str())));
            assert!(pinned.starts_with("harness-claude@sha256:"), "kiln's image for Claude Code, pinned by its digest: {pinned}");
            assert!(launch.args.iter().any(|a| a == "--session-id"), "its session's own flags, past its image's: {:?}", launch.args);
            // Step 18's launch pieces: kiln's variables as a microVM's member gets them, and kiln's MCP through its lane's bridge.
            assert!(launch.env.contains(&("KILN_AGENT".to_owned(), "isolated".to_owned())), "its mark: {:?}", launch.env);
            let mcp = launch.args.iter().position(|a| a == "--mcp-config").and_then(|i| launch.args.get(i + 1));
            assert!(mcp.is_some_and(|c| c.contains(crate::harness::isolated::mcp::BRIDGE)), "kiln's MCP through its bridge: {:?}", launch.args);
            // This runner takes its run's connections to that bridge from its lane (#75 step 3).
            until_it("its lane asked for its run's connections", 60, || lanes.asked().first().is_some_and(|r| r == "fake-vm-1")).await?;
            // What it sees of the machine: its project at its own path, its person's volume here as its
            // HOME, made before it started (`harness::isolated::home::Layout::prepare`), and the plugin
            // folders Claude Code loads on the machine (kiln's skills, its session's), read-only at their
            // own paths and named to it as there.
            let volume = state.path().join("homes").join("owner").join("claude").join("home").join("claude");
            // Each its harness's own, given to its member at its start.
            let claude = vec![kiln_seams::sandbox::Member("claude".into())];
            let home = kiln_seams::sandbox::Share { host: volume.to_string_lossy().into_owned(), at: "/home/claude".into(), writable: true, members: claude.clone() };
            let plugins = crate::sandbox::isolated::plugin_folders(crate::harness::kinds::Kind::get("claude").ok_or_else(|| anyhow::anyhow!("no claude"))?, "isolated");
            anyhow::ensure!(plugins.len() == 2, "kiln's skills and its session's: {plugins:?}");
            let read_only = plugins.iter().map(|p| kiln_seams::sandbox::Share { host: p.clone(), at: p.clone(), writable: false, members: claude.clone() });
            let shares: Vec<_> = [kiln_seams::sandbox::Share { members: claude.clone(), ..kiln_seams::sandbox::Share::at_its_path(&cwd) }, home].into_iter().chain(read_only).collect();
            assert_eq!(launch.shares, shares);
            assert!(volume.is_dir(), "its volume, made before it started");
            assert!(plugins.iter().all(|p| launch.args.windows(2).any(|w| w == ["--plugin-dir", p.as_str()])), "named to it: {:?}", launch.args);
            // Where it runs, on its info (step 34's checks read it): its microVM by name, its image pinned,
            // no host pid, said so, and the link its stdio rides, both ends' words once it's made.
            until_it("its link, said", 60, || matches!(s.info().runs, Some(session::Runs::Microvm { control: Some(_), .. }))).await?;
            // Claude Code's image serves one provider: its destinations are all its run's, kept whole, no fallback said.
            let one_use = crate::sandbox::narrow::Reach::Whole { why: crate::sandbox::narrow::Whole::OneUse };
            // What its launch gave it, the base its live overrides change (`sessions.grants`): its folder and shares as launched.
            let granted = session::Granted::of(&crate::sandbox::held::Declared::of(launch));
            assert!(granted.folder.is_some() && !granted.volumes.is_empty(), "its project folder, at least: {granted:?}");
            assert_eq!(s.info().runs, Some(session::Runs::Microvm { vm: Some("fake-vm-1".into()), image: pinned.clone(), host_pid: None, control: Some(link.clone().into()), reach: Some(Box::new(one_use)), granted: Some(Box::new(granted)) }));
            let claude = crate::agentfiles::builtin::ALL.iter().find(|b| b.harness == "claude").ok_or_else(|| anyhow::anyhow!("no claude"))?;
            let granted = crate::sandbox::isolated::granted(claude.text).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("claude's image grants more than names"))?;
            assert_eq!(launch.egress, kiln_seams::sandbox::Egress::Only(granted), "its image's own grants, each by name, narrowed no further");
            assert!(!s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains("isn't narrowed"))), "no fallback to say");
            let info = serde_json::to_value(s.info())?;
            assert_eq!(info.pointer("/runs/in"), Some(&serde_json::json!("microvm")));
            assert_eq!(info.pointer("/runs/host_pid"), Some(&serde_json::Value::Null), "no host pid, said rather than left out");
            assert_eq!(info.pointer("/runs/control/endpoint/suite"), Some(&serde_json::json!("TLS13_AES_256_GCM_SHA384")));
            assert_eq!(info.pointer("/runs/control/lanes/2"), Some(&serde_json::json!("stdout:0")));
            assert_eq!(info.pointer("/starts/0/runs/vm"), Some(&serde_json::json!("fake-vm-1")));
            // Steered: a message is a turn, answered.
            assert!(host.command("isolated", message("m1", "hello")));
            until_it("m1's turn, over", 60, || idle() && s.core.lock().state.harness_session.is_some()).await?;
            let conversation = s.core.lock().state.harness_session.clone();
            // Interrupted: the adapter's control request reaches the member's stdin.
            assert!(host.command("isolated", Command::Interrupt));
            let interrupted = || heard_lines().iter().any(|w| w.get("line").and_then(serde_json::Value::as_str).is_some_and(|l| l.contains("\"interrupt\"")));
            until_it("the interrupt at its member", 60, interrupted).await?;
            // Stopped by force, it starts again by itself, in a new microVM run on the same conversation.
            assert!(host.command("isolated", Command::ForceStop));
            until_it("its second launch", 60, || vms.launched().len() >= 2).await?;
            let again = vms.launched();
            let resumed = again.get(1).ok_or_else(|| anyhow::anyhow!("no second launch"))?;
            let conversation_id = conversation.clone().unwrap_or_default();
            assert!(resumed.args.windows(2).any(|w| w == ["--resume", conversation_id.as_str()]), "resumed through its launch's arguments: {:?}", resumed.args);
            // Where its conversation ran, kept beside its person's volume as its first run ended, before its
            // second started: kiln's Agentfile for Claude Code, at this kiln's text, its image pinned, and where
            // Claude Code keeps its conversations in its volume.
            let ran_in = crate::harness::isolated::home::ran_in_dir(&state.path().join("homes"), "owner", "claude")?;
            let kept = crate::harness::isolated::home::RanIn {
                conversation: conversation_id.clone(),
                agentfile: "harness-claude".into(),
                digest: crate::util::sha256_hex(claude.text.as_bytes()),
                image: pinned.clone(),
                kept_in: Some("/home/claude/.claude".into()),
            };
            assert_eq!(crate::harness::isolated::home::ran_in(&ran_in, &conversation_id), Some(kept), "kept as its run ended");
            until_it("it back", 60, idle).await?;
            // kiln's record: two starts, each in a microVM of its own, none on the host, the first ended.
            let starts = s.info().starts;
            assert_eq!(starts.len(), 2, "{starts:?}");
            assert!(starts.first().is_some_and(|x| x.ended.is_some()), "the first ended: {starts:?}");
            assert!(starts.iter().all(|x| matches!(&x.runs, session::Runs::Microvm { host_pid: None, .. })), "none on the host: {starts:?}");
            assert!(matches!(starts.get(1).map(|x| &x.runs), Some(session::Runs::Microvm { vm: Some(vm), .. }) if vm == "fake-vm-2"), "{starts:?}");
            let answers = || s.core.lock().events().filter(|e| matches!(e.body, super::super::model::Body::Assistant { .. })).count();
            assert!(host.command("isolated", message("m2", "and again")));
            until_it("m2's turn, over", 60, || idle() && answers() >= 2).await?;
            assert_eq!(s.core.lock().state.harness_session, conversation, "the same conversation");
            // A switch to another harness without microVM swap support is refused before anything
            // stops, saying why; a runner-to-runner move is no longer blocked by `NO_MOVE` and
            // fails cleanly here only because this unit test runs without a reach node.
            let launches = vms.launched().len();
            let said = |words: &str| s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains(words)));
            assert!(host.command("isolated", Command::SetModel { model: "gpt-5.5".into(), kind: Some("codex".into()) }));
            until_it("its switch refused", 60, || said(crate::sandbox::isolated::NO_SWITCH)).await?;
            assert!(host.command("isolated", Command::MoveTo { to: "elsewhere".into(), cwd: cwd.clone(), note: None, now: true, kind: None, model: None, local: false, native: false, slates: None }));
            until_it("its move attempted and reported", 60, || said("can't reach other runners")).await?;
            assert!(!said(crate::sandbox::isolated::NO_MOVE), "microVM moves are no longer refused with NO_MOVE");
            assert!(host.command("isolated", message("m3", "still here")));
            until_it("m3's turn, over", 60, || idle() && answers() >= 3).await?;
            assert!(vms.launched().len() >= launches, "session recovered after failed move");
            assert!(!s.core.lock().hold, "nothing waits on a move or a switch");
            // Ended: nothing of it runs on afterwards.
            let members: std::collections::HashSet<u32> = heard_lines().iter().filter_map(|w| w.get("pid").and_then(serde_json::Value::as_u64)).filter_map(|p| u32::try_from(p).ok()).collect();
            assert!(members.len() >= 2, "runs of its member read what it was sent: {members:?}");
            assert!(host.close("isolated"));
            until_it("every run of its member ended", 60, || members.iter().all(|p| !crate::os::pid_alive(*p))).await?;
            until_it("kiln's record, each start ended", 60, || s.info().runs.is_none() && s.info().starts.iter().all(|x| x.ended.is_some())).await?;
            assert!(s.info().starts.len() >= 2, "recorded starts");
            Ok(())
        })
    }

    /// Kiln plan P1.3 (step 17, through Hex e19198bd): an isolated Claude Code session driven as a person drives it,
    /// its harness Hex's member (`HexVms` over Hex's simulator, the member the stand-in as a program of this machine:
    /// `sandbox::hexvm::tests::HexProcs`). Interrupted mid-turn, its turn ends cut short and the session goes on in
    /// the same microVM, answering its next message (AC3). Stopped, its member is sent TERM through Hex (its own
    /// signal, `Runtime::signal_member`), its program ends, its box is deleted and kiln records its start ended (AC4).
    #[cfg(unix)]
    #[test]
    fn p1_3_a_session_through_hex_interrupted_mid_turn_goes_on_and_its_stop_ends_its_member_then_its_box() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            // kiln's state, in a folder of its own.
            let state = tempfile::tempdir()?;
            let (program, heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let (images, _pinned) = crate::sandbox::image::tests::holding(state.path(), claude_image()?)?;
            let hex = Arc::new(crate::sandbox::hexvm::tests::HexProcs::new(&program));
            host.hold_isolated_in(crate::sandbox::of_hex(hex.vms(), images, None));
            let cwd = dir.path().to_string_lossy().into_owned();
            host.keep_homes(state.path().join("homes"));
            let isolation = session::Isolation { person: Some("owner".into()), ..session::Isolation::microvm() };
            let spec = Spec { kind: "claude".into(), cwd: Some(cwd), isolation: Some(isolation), claim: Some(balancers_claim()), ..Spec::default() };
            let s = host.open(Some("through-hex".into()), spec)?;
            let heard_lines = || std::fs::read_to_string(&heard).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).collect::<Vec<_>>();
            let heard_says = |words: &str| heard_lines().iter().any(|w| w.get("line").and_then(serde_json::Value::as_str).is_some_and(|l| l.contains(words)));
            let idle = || s.core.lock().state.status == Status::Idle && !s.core.lock().meta.features.is_empty();
            until_it("its start in its box", 300, idle).await?;
            assert!(matches!(s.info().runs, Some(session::Runs::Microvm { vm: Some(ref vm), host_pid: None, .. }) if vm == "kiln-z7-0"), "{:?}", s.info().runs);
            assert_eq!(hex.boxes()?.len(), 1, "its box");
            // Interrupted mid-turn: the turn ends cut short, and the session goes on.
            assert!(host.command("through-hex", message("m1", "a long piece of work")));
            until_it("m1's turn under way", 60, || heard_says("a long piece of work") && s.core.lock().state.status == Status::Running).await?;
            assert!(host.command("through-hex", Command::Interrupt));
            until_it("the interrupt at its member", 60, || heard_says("\"interrupt\"")).await?;
            until_it("m1's turn, cut short", 60, || s.core.lock().state.delivery.get("m1") == Some(&super::super::model::Delivery::Cancelled) && s.core.lock().state.status == Status::Idle).await?;
            let answers = || s.core.lock().events().filter(|e| matches!(e.body, super::super::model::Body::Assistant { .. })).count();
            let before = answers();
            assert!(host.command("through-hex", message("m2", "hello")));
            until_it("m2's turn, answered", 60, || idle() && answers() > before).await?;
            assert_eq!(s.info().starts.len(), 1, "the same start: nothing launched again");
            assert_eq!(hex.boxes()?.len(), 1, "the same box");
            assert!(hex.signalled.lock().is_empty(), "an interrupt is its harness's own, no signal");
            // Stopped: its member sent TERM through Hex, then its box deleted, and its end recorded.
            assert!(host.close("through-hex"));
            until_it("its box deleted", 60, || hex.boxes().is_ok_and(|b| b.is_empty())).await?;
            until_it("kiln's record, its start ended", 60, || s.info().runs.is_none() && s.info().starts.iter().all(|x| x.ended.is_some())).await?;
            let signalled = hex.signalled.lock().clone();
            assert!(signalled.first().is_some_and(|(to, sig)| to.starts_with("kiln-z7-0/") && sig.number() == hex_api::Signal::TERM.number()), "TERM to its member alone, through Hex: {signalled:?}");
            let members: std::collections::HashSet<u32> = heard_lines().iter().filter_map(|w| w.get("pid").and_then(serde_json::Value::as_u64)).filter_map(|p| u32::try_from(p).ok()).collect();
            assert_eq!(members.len(), 1, "one run of its member: {members:?}");
            until_it("its member's program ended", 60, || members.iter().all(|p| !crate::os::pid_alive(*p))).await?;
            Ok(())
        })
    }

    /// Step 17: a machine whose kiln holds no microVMs refuses an isolated agent before anything
    /// starts, saying so, and never runs it as a process; given microVMs that refuse its launch,
    /// it opens (under the claim kiln's balancer placed it with, step 32), and its start fails in
    /// their words, nothing of it running anywhere.
    #[test]
    fn s17_an_isolated_agent_is_refused_where_no_microvm_holds_it() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let spec = Spec { isolation: Some(session::Isolation::microvm()), claim: Some(balancers_claim()), ..no_harness(dir.path()) };
            let refused = host.open(Some("nowhere".into()), spec.clone()).err().map(|e| format!("{e:#}")).unwrap_or_default();
            assert_eq!(refused, crate::sandbox::NO_MICROVM);
            assert!(host.get("nowhere").is_none(), "nothing was opened");
            // The simulator holds no microVM run: the launch is refused, typed, and said as its end.
            let (images, _) = crate::sandbox::image::tests::holding(dir.path(), claude_image()?)?;
            host.hold_isolated_in(crate::sandbox::Microvms::new(Arc::new(kiln_seams::sandbox::SimSandbox::new()), images));
            let s = host.open(Some("somewhere".into()), spec)?;
            let said = crate::rt::timeout(Duration::from_secs(60), async {
                loop {
                    if let Some(why) = s.core.lock().state.exit.as_ref().and_then(|x| x.error.clone()) {
                        return why;
                    }
                    crate::rt::sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
            assert!(said.contains("couldn't start in a microVM of harness-claude") && said.contains("can't hold a run in a microVM"), "{said}");
            assert_eq!(*s.pid.lock(), None, "no process of the machine's ran it");
            host.close("somewhere");
            Ok(())
        })
    }

    /// An agent lives until it's ended (docs/agents.md): its harness's process ending by a signal
    /// from outside it (kiln's own left-running sweep sent 26 agents' one on 2026-10-31, and they
    /// ended) ends nothing. It starts again by itself, its conversation resumed, and one that was
    /// cut short mid-turn picks the turn up.
    #[cfg(unix)]
    #[test]
    fn an_agent_whose_harness_is_stopped_from_outside_starts_again_by_itself() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (program, heard) = stand_in(dir.path())?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("lives".into()), spec)?;
            let idle = || s.pid.lock().is_some() && s.core.lock().state.status == Status::Idle;
            until_it("the stand-in's start", 300, || s.pid.lock().is_some() && !s.core.lock().meta.features.is_empty()).await?;
            assert!(host.command("lives", message("m1", "hello")));
            until_it("m1's turn, over", 60, || idle() && s.core.lock().state.harness_session.is_some()).await?;
            let stop = |pid: u32| std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status();
            // Between turns, stopped from outside: it stands as starting again, then is back,
            // another process on the same conversation.
            let first = s.pid.lock().ok_or_else(|| anyhow::anyhow!("no harness"))?;
            let conversation = s.core.lock().state.harness_session.clone();
            stop(first)?;
            until_it("it ending, to start again", 30, || s.core.lock().state.exit.as_ref().is_some_and(|x| x.again_at.is_some())).await?;
            assert_eq!(super::super::wait::stand(&s.info()), "working", "{:?}", s.info().exit);
            until_it("it back by itself", 60, || idle() && s.pid.lock().is_some_and(|p| p != first)).await?;
            // kiln's record (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17): where it runs now, and each
            // start, the first ended by the signal (no code).
            let now = s.pid.lock().ok_or_else(|| anyhow::anyhow!("no harness"))?;
            let info = s.info();
            assert_eq!(info.runs, Some(session::Runs::Host { pid: now }));
            let record: Vec<_> = info.starts.iter().map(|x| (x.runs.clone(), x.ended.as_ref().map(|e| e.code))).collect();
            assert_eq!(record, [(session::Runs::Host { pid: first }, Some(None)), (session::Runs::Host { pid: now }, None)]);
            assert_eq!(s.core.lock().state.harness_session, conversation, "the same conversation");
            assert!(s.core.lock().state.exit.is_none(), "it runs again");
            let said = |words: &str| s.core.lock().events().any(|e| matches!(&e.body, super::super::model::Body::Notice { text, .. } if text.contains(words)));
            assert!(said("Its process ended"), "it says why it started again");
            // Mid-turn: the turn is picked up by the process that starts after it.
            let second = s.pid.lock().ok_or_else(|| anyhow::anyhow!("no harness"))?;
            assert!(host.command("lives", message("m2", "a long one")));
            until_it("m2's turn", 60, || s.core.lock().state.status == Status::Running).await?;
            stop(second)?;
            let picked = || {
                std::fs::read_to_string(&heard).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|w| {
                    w.get("pid").and_then(serde_json::Value::as_u64).is_some_and(|p| p != u64::from(second) && p != u64::from(first))
                        && w.get("line").and_then(serde_json::Value::as_str).is_some_and(|l| l.contains("Pick up where you left off"))
                })
            };
            until_it("the cut turn picked up by the next process", 60, picked).await?;
            host.close("lives");
            Ok(())
        })
    }

    /// A harness that ends as soon as it starts, before it is ready, and again on kiln's start again,
    /// won't start: it isn't started again, and stands stopped, waiting for a person, with why.
    #[cfg(unix)]
    #[test]
    fn a_harness_that_wont_start_waits_for_a_person() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let program = dir.path().join("claude-that-ends");
            std::fs::write(&program, "#!/bin/sh\nexit 3\n")?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("wont".into()), spec)?;
            until_it("it given up on", 60, || s.core.lock().state.exit.as_ref().is_some_and(|x| x.again_at.is_none() && x.error.as_deref().is_some_and(|e| e.contains("stopped starting it again")))).await?;
            assert_eq!(super::super::wait::stand(&s.info()), "stopped");
            host.close("wont");
            Ok(())
        })
    }

    /// On a simulated clock of its own, as every host in these tests is (CP-M2, AC-M2.1).
    #[test]
    fn a_session_is_saved_and_restored_with_its_pause_without_deadlocking() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (tx, _rx) = async_channel::unbounded();
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let host = sim(tx, Some(file.clone()), Limits::default());
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            let s = host.open(Some("paused".into()), spec)?;
            {
                let mut core = s.core.lock();
                core.state.harness_session = Some("h1".into());
                core.state.pause = Some(super::super::model::Pause { reason: "limit".into(), since: 7, auto: true, by: "harness".into(), checking: Some(9), ..Default::default() });
                core.state.pause_at = Some(90);
            }
            // Saving takes each session's lock: it must never take one twice.
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let saver = host.clone();
            std::thread::spawn(move || {
                saver.save_now();
                let _ = done_tx.send(());
            });
            anyhow::ensure!(done_rx.recv_timeout(Duration::from_secs(5)).is_ok(), "saving the sessions deadlocked");
            let saved: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&file)?)?;
            let a = saved.first().ok_or_else(|| anyhow::anyhow!("nothing saved"))?;
            assert_eq!(a.pointer("/spec/resume").and_then(serde_json::Value::as_str), Some("h1"));
            assert_eq!(a.pointer("/pause/since").and_then(serde_json::Value::as_i64), Some(7));
            assert_eq!(a.get("pause_at").and_then(serde_json::Value::as_u64), Some(90));
            // Another start of the machine picks the pause up, its check under way asked again.
            let (tx2, _rx2) = async_channel::unbounded();
            let again = sim(tx2, Some(file.clone()), Limits::default());
            again.restore();
            let back = again.sessions.lock().get("paused").cloned().ok_or_else(|| anyhow::anyhow!("not restored"))?;
            let p = back.core.lock().state.pause.clone().ok_or_else(|| anyhow::anyhow!("pause not restored"))?;
            assert_eq!((p.since, p.checking), (7, None));
            assert_eq!(back.core.lock().state.pause_at, Some(90));
            Ok(())
        })
    }

    /// docs/ci.md §0.3 (2026-11-13): a conversation a person said waits for its limit's reset, with
    /// nothing else to keep, keeps that choice across another start of its machine: going on
    /// elsewhere is every other conversation's, so a lost choice to wait would send it away.
    #[test]
    fn a_choice_to_wait_at_a_limit_is_kept_across_a_restart() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (tx, _rx) = async_channel::unbounded();
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let host = sim(tx, Some(file.clone()), Limits::default());
            let spec = Spec {
                kind: "claude".into(),
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                program: Some(dir.path().join("no-such-claude").to_string_lossy().into_owned()),
                ..Spec::default()
            };
            let s = host.open(Some("waits".into()), spec)?;
            s.core.lock().state.wait_at_limit = true;
            host.save_now();
            let saved: Vec<serde_json::Value> = serde_json::from_slice(&std::fs::read(&file)?)?;
            let a = saved.first().ok_or_else(|| anyhow::anyhow!("nothing saved"))?;
            assert_eq!(a.get("wait_at_limit").and_then(serde_json::Value::as_bool), Some(true));
            let (tx2, _rx2) = async_channel::unbounded();
            let again = sim(tx2, Some(file.clone()), Limits::default());
            again.restore();
            let back = again.sessions.lock().get("waits").cloned().ok_or_else(|| anyhow::anyhow!("not restored"))?;
            assert!(back.core.lock().state.wait_at_limit, "its choice to wait came back");
            Ok(())
        })
    }

    /// A new agent's page names what it was started with from its first snapshot, before its
    /// harness says anything (it may wait for room on its machine, then take seconds to start): its
    /// permissions by their name, its effort, and the levels its model takes, from the lists Mission
    /// control's composer chose them from. Its harness here never starts: that snapshot is all it says.
    #[test]
    fn a_new_session_names_its_settings_before_its_harness_says_anything() -> anyhow::Result<()> {
        use super::super::core::Update;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            let spec = Spec { mode: Some("acceptEdits".into()), model: Some("opus".into()), effort: Some("max".into()), ..no_harness(dir.path()) };
            host.open(Some("new".into()), spec)?;
            let (mut state, mut meta) = (None, None);
            let came = crate::rt::timeout(Duration::from_secs(30), async {
                while state.is_none() || meta.is_none() {
                    match rx.recv().await {
                        Ok((_, Update::State { state: s })) if state.is_none() => state = Some(*s),
                        Ok((_, Update::Meta { meta: m })) if meta.is_none() => meta = Some(*m),
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
            })
            .await;
            let (Some(state), Some(meta)) = (state, meta) else { anyhow::bail!("its first snapshot never came (timed out: {})", came.is_err()) };
            assert_eq!((state.mode.as_str(), state.model.as_str(), state.effort.as_str()), ("acceptEdits", "opus", "max"));
            assert!(meta.modes.iter().any(|m| m.id == "acceptEdits" && m.label == "Accept edits"), "{:?}", meta.modes);
            assert!(meta.efforts.iter().any(|e| e.id == "max"), "{:?}", meta.efforts);
            Ok(())
        })
    }

    /// What a host says of the messages sent its sessions (`Update::Inbox`), the next `n` of them,
    /// whatever else it says between.
    async fn answers(rx: &async_channel::Receiver<(String, super::super::core::Update)>, n: usize) -> anyhow::Result<Vec<Said>> {
        let mut out = Vec::new();
        let got = crate::rt::timeout(Duration::from_secs(30), async {
            while out.len() < n {
                match rx.recv().await {
                    Ok((_, super::super::core::Update::Inbox { said })) => out.push(*said),
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        })
        .await;
        anyhow::ensure!(got.is_ok() && out.len() == n, "{} of {n} answers came: {out:?}", out.len());
        Ok(out)
    }

    fn message(id: &str, text: &str) -> Command {
        Command::Send { id: id.into(), text: text.into(), mode: Default::default(), attachments: Vec::new(), overrides: None, reply_to: None, task: None }
    }

    /// A host whose sessions' inboxes keep their records in the simulator's.
    fn with_inbox(tx: impl Into<Sink>) -> Arc<Host> {
        Host::with_records(tx, None, Limits::default(), Arc::new(SimClock::new()), Some(Arc::new(kiln_seams::records::SimRecords::new())))
    }

    /// Goal 5, plan 01a1a59c2aae (its top goal), the runner's side: a session's lane is a lock-free queue of
    /// [`LANE`] places. Messages sent to one session from every shard at once each go down its lane once,
    /// each sender's in the order sent, its inbox answering each in its turn.
    #[test]
    fn g5_a_sessions_lane_takes_what_every_shard_sends_once_in_order() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            host.open(Some("lane".into()), no_harness(dir.path()))?;
            // Fewer than its places, however slow its lane: none refused full.
            let (senders, per) = (8usize, 100usize);
            let mut sending = Vec::new();
            for t in 0..senders {
                let host = Arc::clone(&host);
                sending.push(crate::rt::spawn_spread_joined(async move { (0..per).all(|n| host.command("lane", message(&format!("{t}-{n}"), "x"))) }));
            }
            for t in sending {
                anyhow::ensure!(t.await.unwrap_or(false), "a message was refused");
            }
            let said = answers(&rx, senders * per).await?;
            for t in 0..senders {
                let theirs: Vec<usize> = said.iter().filter_map(|s| s.message.strip_prefix(&format!("{t}-"))?.parse().ok()).collect();
                anyhow::ensure!(theirs.iter().copied().eq(0..per), "sender {t}'s: {} of {per}, in order: {}", theirs.len(), theirs.windows(2).all(|w| w.first() < w.get(1)));
            }
            Ok(())
        })
    }

    /// CP-T3.2 (seen as a failed test's session, left behind its host, was handed over later with
    /// no ids): a session whose host is gone can neither read its inbox's ids nor fence it, so a
    /// hand-over or move of it stays here. It never goes without the ids its inbox took, which the
    /// process it went to would need to answer one sent again as a repeat, not a new prompt.
    #[test]
    fn a_session_whose_host_is_gone_goes_nowhere_without_its_inbox_s_ids() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let files = host.files_for("s1");
            assert!((files.carried)("s1".into()).await.is_ok(), "its host there, its inbox's ids are read");
            drop(host);
            let read = (files.carried)("s1".into()).await;
            assert!(read.as_ref().is_err_and(|e| e.contains("stays here")), "{read:?}");
            let fenced = (files.fence)("s1".into(), true).await;
            assert!(fenced.as_ref().is_err_and(|e| e.contains("stays here")), "{fenced:?}");
            // Nor is a try at handing it over said undecided: a refusal then would let it go on
            // here though the machine's record may say it was taken (the twenty-second check's).
            let decided = (files.settle)("try-1".into(), "s1".into(), true).await;
            assert!(decided.as_ref().is_err_and(|e| e.contains("stays here")), "{decided:?}");
            Ok(())
        })
    }

    /// CP-T3.2: a message sent to a session twice under its id is handed to the session once, and
    /// both sends are answered: the first taken, the second its repeat, with the first's answer. The
    /// harness is sent one prompt.
    #[cfg(unix)]
    #[test]
    fn a_message_sent_twice_reaches_its_harness_once_and_both_are_answered() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let heard = dir.path().join("heard.jsonl");
            let program = dir.path().join("recording-claude");
            std::fs::write(&program, format!("#!/bin/sh\nexec cat >> '{}'\n", heard.display()))?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("twice".into()), spec)?;
            let started = crate::rt::timeout(Duration::from_secs(10), async {
                while s.pid.lock().is_none() || s.core.lock().meta.features.is_empty() {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            anyhow::ensure!(started.is_ok(), "the recording harness never started");
            assert!(host.command("twice", message("m1", "build it")));
            assert!(host.command("twice", message("m1", "build it")));
            let said = answers(&rx, 2).await?;
            let first = said.first().and_then(|s| s.answer.clone().ok()).ok_or_else(|| anyhow::anyhow!("{said:?}"))?;
            assert!(!first.repeat && first.seq > 0 && first.at == kiln_seams::clock::SIM_EPOCH_MS, "{first:?}");
            assert_eq!(said.get(1).map(|s| s.answer.clone()), Some(Ok(Answer { repeat: true, ..first })));
            let prompts = || -> Vec<String> {
                std::fs::read_to_string(&heard).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v.get("type").and_then(serde_json::Value::as_str) == Some("user")).filter_map(|v| v.get("uuid").and_then(serde_json::Value::as_str).map(str::to_owned)).collect()
            };
            let reached = crate::rt::timeout(Duration::from_secs(10), async {
                while prompts().is_empty() {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            anyhow::ensure!(reached.is_ok(), "no prompt reached the harness");
            assert_eq!(prompts(), ["m1"]);
            assert!(s.core.lock().state.queue.is_empty(), "no copy waits behind it");
            Ok(())
        })
    }

    /// T3's check of typed messages' step 4: a message its runner can't read, its id read, is
    /// answered by its session's inbox. Taken before (its first try read), it's that message's
    /// repeat, the first time's answer, handed to nothing. Never taken, it's refused for good, as
    /// often as it comes. For an epoch the session has left, it's refused so, to be sent where the
    /// session is.
    #[test]
    fn a_message_its_runner_cant_read_is_its_repeat_or_refused_for_good() -> anyhow::Result<()> {
        struct Here(u64, Mutex<Vec<String>>);
        impl Taker for Here {
            fn is_moving(&self) -> bool {
                false
            }
            fn epoch(&self) -> u64 {
                self.0
            }
            fn hand(&self, c: Command) -> bool {
                if let Command::Send { id, .. } = c {
                    self.1.lock().push(id);
                }
                true
            }
        }
        crate::rt::block_on(async move {
            let inbox = Inbox::new(Arc::new(kiln_seams::records::SimRecords::new()), inbox::Limits::default());
            inbox.open("s1", 2).await?;
            let here = Here(2, Mutex::new(Vec::new()));
            let first = take_message(Some(&inbox), "s1", Some(&here), message("m1", "build it"), Some(2), 1).await.map(|s| s.answer);
            let Some(Ok(first)) = first else { anyhow::bail!("m1 taken: {first:?}") };
            let again = unread_message(Some(&inbox), "s1", Some(&here), "m1".into(), Some(2), "unknown: teleport", 2).await.map(|s| s.answer);
            anyhow::ensure!(again == Some(Ok(Answer { repeat: true, ..first.clone() })), "m1's repeat: {again:?}");
            for at in [3, 4] {
                let never = unread_message(Some(&inbox), "s1", Some(&here), "m2".into(), Some(2), "unknown: teleport", at).await.map(|s| s.answer);
                anyhow::ensure!(matches!(&never, Some(Err(inbox::Refusal::Invalid { what, why })) if what == "message" && why == "its runner couldn't read it: unknown: teleport"), "{never:?}");
            }
            let stale = unread_message(Some(&inbox), "s1", Some(&here), "m3".into(), Some(1), "unknown: teleport", 5).await.map(|s| s.answer);
            anyhow::ensure!(matches!(stale, Some(Err(inbox::Refusal::StaleEpoch { sent: 1, current: 2, .. }))), "{stale:?}");
            anyhow::ensure!(*here.1.lock() == ["m1"], "m1 handed once, nothing else: {:?}", here.1.lock());
            Ok(())
        })
    }

    /// T3's scenario: m1's first try is read and reaches the harness; its answer lost, the retry
    /// under its id can't be read here (a newer server's form of it, mid-rollout). Down the
    /// session's lane, the retry is m1's repeat with the first answer, and the harness gets one
    /// prompt; a message under an id never taken, unreadable, is refused for good.
    #[cfg(unix)]
    #[test]
    fn a_retry_its_runner_cant_read_is_the_first_messages_repeat() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let heard = dir.path().join("heard.jsonl");
            let program = dir.path().join("recording-claude");
            std::fs::write(&program, format!("#!/bin/sh\nexec cat >> '{}'\n", heard.display()))?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = host.open(Some("unread".into()), spec)?;
            let started = crate::rt::timeout(Duration::from_secs(10), async {
                while s.pid.lock().is_none() || s.core.lock().meta.features.is_empty() {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            anyhow::ensure!(started.is_ok(), "the recording harness never started");
            assert!(host.command("unread", message("m1", "build it")));
            assert!(host.unreadable_at("unread", "m1".into(), None, "unknown: teleport".into()));
            assert!(host.unreadable_at("unread", "m2".into(), None, "unknown: teleport".into()));
            let said = answers(&rx, 3).await?;
            let first = said.first().and_then(|s| s.answer.clone().ok()).ok_or_else(|| anyhow::anyhow!("{said:?}"))?;
            assert!(!first.repeat, "{first:?}");
            assert_eq!(said.get(1).map(|s| s.answer.clone()), Some(Ok(Answer { repeat: true, ..first })));
            assert!(matches!(said.get(2).map(|s| &s.answer), Some(Err(inbox::Refusal::Invalid { .. }))), "{said:?}");
            let prompts = || -> Vec<String> {
                std::fs::read_to_string(&heard).unwrap_or_default().lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v.get("type").and_then(serde_json::Value::as_str) == Some("user")).filter_map(|v| v.get("uuid").and_then(serde_json::Value::as_str).map(str::to_owned)).collect()
            };
            let reached = crate::rt::timeout(Duration::from_secs(10), async {
                while prompts().is_empty() {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            anyhow::ensure!(reached.is_ok(), "no prompt reached the harness");
            // Long enough for a second prompt to have come, were there one.
            crate::rt::sleep(Duration::from_millis(500)).await;
            assert_eq!(prompts(), ["m1"]);
            Ok(())
        })
    }

    /// Records whose commits wait while `stalled`, counting those waiting: a session's lane held
    /// behind a step its inbox's records haven't answered.
    #[derive(Default)]
    struct Stalling {
        inner: kiln_seams::records::SimRecords,
        fence_fails: AtomicBool,
        hold_fence: AtomicBool,
        fence_seen: crate::rt::Changed,
        fence_go: crate::rt::Notify,
        attempts: std::sync::atomic::AtomicUsize,
        stalled: std::sync::atomic::AtomicBool,
        waiting: std::sync::atomic::AtomicUsize,
    }

    impl kiln_seams::Records for Stalling {
        fn get<'a>(&'a self, family: &'a str, key: &'a [u8], at: kiln_seams::records::Consistency) -> futures::future::BoxFuture<'a, Result<Option<kiln_seams::records::Row>, kiln_seams::records::Refusal>> {
            self.inner.get(family, key, at)
        }
        fn scan<'a>(&'a self, family: &'a str, scan: kiln_seams::records::Scan) -> futures::future::BoxFuture<'a, Result<kiln_seams::records::Page, kiln_seams::records::Refusal>> {
            self.inner.scan(family, scan)
        }
        fn commit<'a>(&'a self, tx: kiln_seams::records::Tx) -> futures::future::BoxFuture<'a, Result<kiln_seams::records::Rev, kiln_seams::records::Refusal>> {
            use std::sync::atomic::Ordering;
            Box::pin(async move {
                let fencing=tx.writes.iter().any(|w|matches!(w,kiln_seams::records::Write::Put{family,value,..} if family=="inbox-heads" && serde_json::from_slice::<serde_json::Value>(value).ok().and_then(|v|v.get("moved")?.as_bool())==Some(true)));
                if fencing {
                    self.attempts.fetch_add(1,Ordering::SeqCst);
                    self.fence_seen.notify();
                    if self.hold_fence.load(Ordering::SeqCst) {self.fence_go.notified().await;}
                    if self.fence_fails.load(Ordering::SeqCst){return Err(kiln_seams::records::Refusal::Unavailable("injected read-only inbox".into()));}
                }
                if self.stalled.load(Ordering::SeqCst) {
                    self.waiting.fetch_add(1, Ordering::SeqCst);
                    while self.stalled.load(Ordering::SeqCst) {
                        crate::rt::sleep(Duration::from_millis(5)).await;
                    }
                    self.waiting.fetch_sub(1, Ordering::SeqCst);
                }
                self.inner.commit(tx).await
            })
        }
        fn commit_owned<'a>(&'a self, tx: kiln_seams::records::Tx, owner: Box<dyn Send + Sync>) -> futures::future::BoxFuture<'a, Result<kiln_seams::records::Rev, kiln_seams::records::Refusal>> {
            use std::sync::atomic::Ordering;
            struct Owned { tx: kiln_seams::records::Tx, owner: Box<dyn Send + Sync> }
            let owned = Owned { tx, owner };
            Box::pin(async move {
                if self.stalled.load(Ordering::SeqCst) {
                    self.waiting.fetch_add(1, Ordering::SeqCst);
                    while self.stalled.load(Ordering::SeqCst) { crate::rt::sleep(Duration::from_millis(5)).await; }
                    self.waiting.fetch_sub(1, Ordering::SeqCst);
                }
                self.inner.commit_owned(owned.tx, owned.owner).await
            })
        }
        fn changes<'a>(&'a self, family: &'a str, after: kiln_seams::records::Rev, limit: usize) -> futures::future::BoxFuture<'a, Result<kiln_seams::records::Changes, kiln_seams::records::Refusal>> {
            self.inner.changes(family, after, limit)
        }
        fn wait<'a>(&'a self, family: &'a str, after: kiln_seams::records::Rev) -> futures::future::BoxFuture<'a, Result<kiln_seams::records::Rev, kiln_seams::records::Refusal>> {
            self.inner.wait(family, after)
        }
        fn head(&self) -> futures::future::BoxFuture<'_, Result<kiln_seams::records::Rev, kiln_seams::records::Refusal>> {
            self.inner.head()
        }
    }

    // CP-T3.2. Exercise the real lane, provider stop path and inbox commit.
    fn former_host(file: PathBuf, records: Arc<Stalling>) -> (Arc<Host>, async_channel::Receiver<(String, Update)>) {
        let (tx, rx) = async_channel::unbounded();
        (
            Host::with_records(tx, Some(file), Limits::default(), crate::rt::clock(), Some(records)),
            rx,
        )
    }
    async fn start_former_host(
        dir: &std::path::Path,
        id: &str,
        records: Arc<Stalling>,
    ) -> anyhow::Result<(Arc<Host>, async_channel::Receiver<(String, Update)>)> {
        let (host, rx) = former_host(dir.join("sessions.json"), records);
        host.open(Some(id.to_owned()), no_harness(dir))?;
        host.settled(id).await;
        Ok((host, rx))
    }

    #[test]
    fn a_returning_former_leader_is_fenced() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let session_id = crate::util::new_id();
            let id = session_id.as_str();
            let disk = Arc::new(Stalling::default());
            let (host, _updates) = start_former_host(dir.path(), id, disk.clone()).await?;
            host.fence_stale_owner(id, 1).await?;
            assert!(host.get(id).is_none());
            assert!(!host.command_at(id, message("late", "old"), Some(0)));
            assert_eq!(disk.attempts.load(Ordering::SeqCst), 1);
            Ok(())
        })
    }

    #[test]
    fn fence_fails_on_a_store_error() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let session_id = crate::util::new_id();
            let id = session_id.as_str();
            let disk = Arc::new(Stalling::default());
            let (host, updates) = former_host(dir.path().join("sessions.json"), disk.clone());
            #[cfg(unix)]
            let spec = Spec {
                program: Some(stand_in(dir.path())?.0.to_string_lossy().into_owned()),
                ..no_harness(dir.path())
            };
            #[cfg(not(unix))]
            let spec = no_harness(dir.path());
            let session = host.open(Some(id.to_owned()), spec)?;
            host.settled(id).await;
            #[cfg(unix)]
            let pid = {
                mc_attention_wait_idle(&session, &updates).await?;
                session.pid.lock().ok_or_else(|| anyhow::anyhow!("former provider never started"))?
            };
            #[cfg(not(unix))]
            let _ = (&session, &updates);
            disk.fence_fails.store(true, Ordering::SeqCst);
            assert!(host.fence_stale_owner(id, 1).await.is_err());
            assert!(host.get(id).is_none());
            #[cfg(unix)]
            assert!(!crate::os::pid_alive(pid), "the old provider must stop on a failed inbox write");
            assert!(host.fence_notice(id).is_some());
            assert!(host.open(Some(id.to_owned()), no_harness(dir.path())).is_err());
            let inbox = host.inbox().ok_or_else(|| anyhow::anyhow!("missing inbox"))?;
            assert!(inbox.accept(id, "late", "body", Some(0), 1).await.is_err());
            disk.fence_fails.store(false, Ordering::SeqCst);
            host.fence_stale_owner(id, 1).await?;
            assert!(inbox.owner_fences.get(id).is_some_and(|f| f.confirmed));
            assert!(inbox.accept(id, "late", "body", Some(0), 2).await.is_err());
            assert_eq!(disk.attempts.load(Ordering::SeqCst), 2);
            inbox.owner_fences.activate(id, 1)?;
            assert!(
                host.open(Some(id.to_owned()), no_harness(dir.path())).is_err(),
                "an unseeded open cannot occupy the recovered epoch"
            );
            Ok(())
        })
    }

    #[test]
    fn cp_t3_2_an_unpublished_raft_group_cannot_accept_under_the_old_head() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let (_db_dir, store) = crate::convo::store::scratch()?;
            let manager = crate::convo::raft::Manager::open("former", &dir.path().join("wal"), Some(store))?;
            let inbox = inbox::Inbox::new(Arc::new(kiln_seams::records::SimRecords::default()), inbox::Limits::default());
            inbox.open("missing", 0).await?;
            inbox.set_raft_authority(&manager);
            let result = inbox.accept("missing", "late", "body", Some(0), 2).await;
            manager.shutdown();
            assert!(matches!(result, Err(inbox::Refusal::Unavailable { .. })));
            Ok(())
        })
    }

    #[test]
    fn power_loss_after_a_failed_fence() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let session_id = crate::util::new_id();
            let id = session_id.as_str();
            let disk = Arc::new(Stalling::default());
            let (host, _updates) = start_former_host(dir.path(), id, disk.clone()).await?;
            disk.fence_fails.store(true, Ordering::SeqCst);
            assert!(host.fence_stale_owner(id, 1).await.is_err());
            drop(host);
            let (restarted, _updates) = former_host(dir.path().join("sessions.json"), disk.clone());
            let inbox = restarted.inbox().ok_or_else(|| anyhow::anyhow!("missing inbox"))?;
            assert_eq!(restarted.pending_owner_fences(), [id]);
            let notice = restarted
                .fence_notice(id)
                .ok_or_else(|| anyhow::anyhow!("restart lost the timeline diagnosis"))?;
            let mut events = Vec::new();
            crate::api::append_fence_notice(&mut events, None, Some(notice.clone()))?;
            crate::api::append_fence_notice(&mut events, None, Some(notice))?;
            assert_eq!(events.len(), 1, "HTTP timeline pages include a stable fence diagnosis only once");
            assert!(inbox.accept(id, "after-reboot", "body", Some(0), 3).await.is_err());
            assert!(restarted.open(Some(id.to_owned()), no_harness(dir.path())).is_err());
            disk.fence_fails.store(false, Ordering::SeqCst);
            restarted.fence_stale_owner(id, 1).await?;
            assert!(inbox.owner_fences.get(id).is_some_and(|f| f.confirmed));
            Ok(())
        })
    }

    #[test]
    fn a_message_arriving_while_the_fence_fails() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let session_id = crate::util::new_id();
            let id = session_id.as_str();
            let disk = Arc::new(Stalling::default());
            let (host, _updates) = start_former_host(dir.path(), id, disk.clone()).await?;
            disk.fence_fails.store(true, Ordering::SeqCst);
            disk.hold_fence.store(true, Ordering::SeqCst);
            let started = disk.fence_seen.listen();
            let race = async {
                started.await;
                assert!(!host.command_at(id, message("racing", "late"), Some(0)));
                let inbox = host.inbox().ok_or_else(|| anyhow::anyhow!("missing inbox"))?;
                assert!(inbox.accept(id, "racing", "body", Some(0), 1).await.is_err());
                disk.fence_go.notify();
                Ok::<_, anyhow::Error>(())
            };
            let (result, race) = futures::join!(host.fence_stale_owner(id, 1), race);
            race?;
            assert!(result.is_err());
            assert!(host.get(id).is_none());
            Ok(())
        })
    }

    #[test]
    fn fence_retry_waits_for_a_change() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let session_id = crate::util::new_id();
            let id = session_id.as_str();
            let disk = Arc::new(Stalling::default());
            let (host, _updates) = start_former_host(dir.path(), id, disk.clone()).await?;
            disk.fence_fails.store(true, Ordering::SeqCst);
            let mut waits = inbox::fencing::RetryWaits::default();
            assert!(host.fence_stale_owner(id, 1).await.is_err());
            waits.park(id.into(), 0);
            let mut ready = Vec::new();
            for generation in [0, 0, 1, 1, 1, 2, 2] {
                waits.writable(generation, |id| ready.push(id));
                for id in ready.drain(..) {
                    assert!(host.fence_stale_owner(&id, 1).await.is_err());
                    waits.park(id, generation);
                }
            }
            assert_eq!(disk.attempts.load(Ordering::SeqCst), 3);
            Ok(())
        })
    }

    /// T3's second check of typed messages' step 4: a send its runner can't read, its session here
    /// but its lane full, is refused `full` (sent again later, as a message is), never said gone:
    /// no `Closed`, nothing final. Once the lane drains, sent again, it's the first message's repeat.
    #[test]
    fn an_unreadable_retry_meeting_a_full_lane_is_refused_full_not_gone() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let records = Arc::new(Stalling::default());
            let host = Host::with_records(tx, None, Limits::default(), Arc::new(SimClock::new()), Some(records.clone()));
            host.open(Some("s".into()), no_harness(dir.path()))?;
            assert!(host.command("s", message("m1", "x")));
            let first = answers(&rx, 1).await?.first().and_then(|s| s.answer.clone().ok()).ok_or_else(|| anyhow::anyhow!("m1 not taken"))?;
            // A step held on its records, and the lane behind it full.
            records.stalled.store(true, Ordering::SeqCst);
            assert!(host.command("s", message("f0", "x")));
            let held = crate::rt::timeout(Duration::from_secs(10), async {
                while records.waiting.load(Ordering::SeqCst) == 0 {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            anyhow::ensure!(held.is_ok(), "the lane's step never reached its records");
            for n in 1..=LANE {
                assert!(host.command("s", message(&format!("f{n}"), "x")), "f{n}");
            }
            // m1 again, unreadable here: its session is here, its lane full.
            let unread = crate::wire::payload_of(crate::proto::ServerMsg::HarnessSend { session: "s".into(), epoch: 0, json: r#"{"type":"teleport","id":"m1"}"#.into() });
            let Err(e) = unread else { anyhow::bail!("a command this runner doesn't know was read") };
            anyhow::ensure!(crate::agent::unread_send(Some(&*host), &e).is_empty(), "nothing said of it gone");
            let mut said = Vec::new();
            let got = crate::rt::timeout(Duration::from_secs(10), async {
                loop {
                    match rx.recv().await {
                        Ok((_, super::super::core::Update::Inbox { said: s })) if s.message == "m1" => break Some(*s),
                        Ok((_, u)) => said.push(u),
                        Err(_) => break None,
                    }
                }
            })
            .await;
            let full = got.ok().flatten();
            anyhow::ensure!(matches!(full.as_ref().map(|s| &s.answer), Some(Err(inbox::Refusal::Full { .. }))), "refused full: {full:?}");
            anyhow::ensure!(!said.iter().any(|u| matches!(u, super::super::core::Update::Closed)), "the session isn't said to have ended");
            // The lane drains; sent again, m1 unreadable is its repeat.
            records.stalled.store(false, Ordering::SeqCst);
            let _ = answers(&rx, LANE + 1).await?;
            assert!(host.unreadable_at("s", "m1".into(), None, "unknown: teleport".into()));
            let again = answers(&rx, 1).await?;
            assert_eq!(again.first().map(|s| s.answer.clone()), Some(Ok(Answer { repeat: true, ..first })));
            Ok(())
        })
    }

    /// CP-T3.2, AC-T3.2.4: a session's host refuses a message sent for an epoch the session has
    /// left, typed and naming both epochs, and one for an epoch it hasn't reached; one for its
    /// epoch is taken.
    #[test]
    fn a_host_refuses_a_message_for_another_epoch_naming_both() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            host.open(Some("fenced".into()), no_harness(dir.path()))?;
            // Gone on elsewhere and back twice: epoch 2.
            let inbox = host.inbox().cloned().ok_or_else(|| anyhow::anyhow!("no inbox"))?;
            // (Its lane's first word, the epoch it opened at, goes first: what follows comes after.)
            assert!(host.command_at("fenced", message("m0", "x"), Some(0)));
            answers(&rx, 1).await?;
            inbox.open("fenced", 2).await?;
            assert!(host.command_at("fenced", message("m1", "hello"), Some(1)));
            assert!(host.command_at("fenced", message("m1", "hello"), Some(3)));
            assert!(host.command_at("fenced", message("m1", "hello"), Some(2)));
            let said: Vec<Result<Answer, inbox::Refusal>> = answers(&rx, 3).await?.into_iter().map(|s| s.answer).collect();
            assert_eq!(said.first(), Some(&Err(inbox::Refusal::StaleEpoch { session: "fenced".into(), sent: 1, current: 2 })));
            assert_eq!(said.get(1), Some(&Err(inbox::Refusal::Behind { session: "fenced".into(), here: 2, sent: 3 })));
            assert!(said.get(2).is_some_and(|a| a.as_ref().is_ok_and(|a| a.epoch == 2 && !a.repeat)), "{said:?}");
            // A session that isn't here: refused, saying so.
            assert!(!host.command_at("nowhere", message("m2", "x"), None));
            Ok(())
        })
    }

    /// CP-T3.2: what a host's inboxes took is still taken after the host starts again: the same
    /// message sent after a restart is answered as a repeat, never handed to the session again.
    #[test]
    fn what_a_host_took_is_still_taken_after_it_restarts() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let first = {
                let (tx, rx) = async_channel::unbounded();
                let host = sim(tx, Some(file.clone()), Limits::default());
                anyhow::ensure!(host.inbox().is_some(), "a host with a record keeps inboxes beside it");
                host.open(Some("kept".into()), no_harness(dir.path()))?;
                host.save_now();
                assert!(host.command("kept", message("m1", "ship it")));
                let said = answers(&rx, 1).await?;
                said.into_iter().next().and_then(|s| s.answer.ok()).ok_or_else(|| anyhow::anyhow!("not taken"))?
            };
            let (tx, rx) = async_channel::unbounded();
            let again = sim(tx, Some(file.clone()), Limits::default());
            again.restore();
            assert!(again.command("kept", message("m1", "ship it")));
            let said = answers(&rx, 1).await?;
            assert_eq!(said.first().map(|s| s.answer.clone()), Some(Ok(Answer { repeat: true, ..first })));
            Ok(())
        })
    }

    /// Amphora, 2026-11-12 21:12:49Z: a session the new build doesn't take is never left to no one.
    /// Handed out, the host holds nothing (the runner may retire); taken back as its record alone,
    /// with no process, the host holds it again (the runner waits for it) and it takes messages.
    #[test]
    fn a_session_the_new_build_refuses_comes_back_from_its_record() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let blue = with_inbox(tx);
            blue.open(Some("refused".into()), no_harness(dir.path()))?;
            assert!(!blue.holds_none(), "it holds the session it opened");
            let moved = blue.move_out().await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(moved.len() == 1, "one session handed over");
            assert!(blue.holds_none(), "handed out, it holds nothing");
            for (rec, _) in moved {
                blue.move_in(rec, None).await?;
            }
            assert!(!blue.holds_none(), "taken back, it holds the session again");
            assert!(blue.get("refused").is_some(), "the same session, by its id");
            assert!(blue.command("refused", message("m1", "still here")));
            let said = answers(&rx, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Ok(_))), "it takes messages again: {said:?}");
            Ok(())
        })
    }

    /// CP-T3.2: a blue/green handover carries the newest ids its session's inbox took (the likeliest
    /// to be sent again), however many it keeps: on the new runner process a message taken before
    /// the handover is a repeat, never a second prompt.
    #[test]
    fn a_blue_green_handover_carries_the_newest_ids() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let blue = with_inbox(tx);
            blue.open(Some("bg".into()), no_harness(dir.path()))?;
            let inbox = blue.inbox().cloned().ok_or_else(|| anyhow::anyhow!("no inbox"))?;
            let d = inbox::digest("x", &[]);
            let most = inbox::KEEP.saturating_add(10);
            for n in 0..most {
                inbox.accept("bg", &format!("m{n}"), &d, None, 1).await?;
            }
            let newest = format!("m{}", most.saturating_sub(1));
            let moved = blue.move_out().await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(moved.len() == 1, "one session handed over");
            let (tx2, rx2) = async_channel::unbounded();
            let green = with_inbox(tx2);
            for (rec, handed) in moved {
                green.move_in(rec, handed).await?;
            }
            assert!(green.command("bg", message(&newest, "x")));
            let said = answers(&rx2, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Ok(a)) if a.repeat), "{newest}, taken before the handover, was taken again after it: {said:?}");
            Ok(())
        })
    }

    /// CP-T3.2: a blue/green handover that's rolled back (the new build never took over, and this
    /// host takes its sessions back at the epoch they left at) leaves them taking messages again,
    /// and what they took before still counts.
    #[test]
    fn a_rolled_back_handover_takes_messages_again() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let blue = with_inbox(tx);
            blue.open(Some("rb".into()), no_harness(dir.path()))?;
            assert!(blue.command("rb", message("m0", "before")));
            anyhow::ensure!(matches!(answers(&rx, 1).await?.first().map(|s| &s.answer), Some(Ok(_))), "taken before");
            let moved = blue.move_out().await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(moved.len() == 1, "one session handed over");
            // Its inbox here fenced, as it is by the time a rollback comes.
            let inbox = blue.inbox().cloned().ok_or_else(|| anyhow::anyhow!("no inbox"))?;
            let mut fenced = false;
            for _ in 0..500 {
                if inbox.epoch("rb").await?.is_some_and(|(_, moved)| moved) {
                    fenced = true;
                    break;
                }
                crate::rt::sleep(Duration::from_millis(10)).await;
            }
            anyhow::ensure!(fenced, "the session's old lane never fenced its inbox");
            for (rec, handed) in moved {
                blue.move_in(rec, handed).await?;
            }
            assert!(blue.command("rb", message("m1", "after the rollback")));
            assert!(blue.command("rb", message("m0", "before")));
            let said = answers(&rx, 2).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Ok(a)) if !a.repeat), "a new message after the rollback is taken: {said:?}");
            assert!(matches!(said.get(1).map(|s| &s.answer), Some(Ok(a)) if a.repeat), "one taken before still counts: {said:?}");
            Ok(())
        })
    }

    /// CP-T3.2: a new build that took its sessions over takes no messages till it's promoted (if it
    /// never is, its sessions go back to the runner it upgrades, which never heard of what this one
    /// took): each is refused `moved`, its inbox taking nothing; promoted, it takes them.
    #[test]
    fn a_new_build_takes_no_messages_till_it_is_promoted() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let green = with_inbox(tx);
            green.hold(true);
            green.open(Some("g".into()), no_harness(dir.path()))?;
            assert!(green.command("g", message("m1", "x")));
            let said = answers(&rx, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Err(inbox::Refusal::Moved { .. }))), "{said:?}");
            assert!(green.carried("g").await.is_ok_and(|v| v.is_empty()), "its inbox took nothing");
            green.hold(false);
            assert!(green.command("g", message("m1", "x")));
            let said = answers(&rx, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Ok(a)) if !a.repeat), "{said:?}");
            Ok(())
        })
    }

    /// CP-T3.2 (the merge with main's one runner a machine): a session whose hand-over to its
    /// machine's newer runner process got no word stays fenced, taking no messages (the newer one may
    /// run it); the server's word coming late, a refusal, it takes messages here again.
    #[test]
    fn a_hand_over_s_late_refusal_lets_its_session_take_messages_again() -> anyhow::Result<()> {
        let _link = super::super::handing::hold_link();
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            host.open(Some("late".into()), no_harness(dir.path()))?;
            host.moving_fence("late", true).await?;
            assert!(host.command("late", message("m1", "x")));
            let said = answers(&rx, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Err(inbox::Refusal::Moved { .. }))), "fenced: {said:?}");
            // The server's word, late (no hand-over waits for it now): the newer process refused it.
            host.handed_over("late", Some("no room".into()), false, true);
            let mut taken = false;
            for _ in 0..100 {
                assert!(host.command("late", message("m1", "x")));
                let said = answers(&rx, 1).await?;
                if matches!(said.first().map(|s| &s.answer), Some(Ok(a)) if !a.repeat) {
                    taken = true;
                    break;
                }
                crate::rt::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert!(taken, "it takes messages here again");
            Ok(())
        })
    }

    /// CP-T3.2: a session back on a host at a higher epoch, its inbox there still fenced at the one it
    /// left at (opening it failed as it came back), has it opened as a message comes: it takes the
    /// message rather than refuse every one.
    #[test]
    fn a_session_back_higher_whose_inbox_is_still_fenced_takes_messages() -> anyhow::Result<()> {
        struct Back(u64, Mutex<Vec<String>>);
        impl Taker for Back {
            fn is_moving(&self) -> bool {
                false
            }
            fn epoch(&self) -> u64 {
                self.0
            }
            fn hand(&self, c: Command) -> bool {
                if let Command::Send { id, .. } = c {
                    self.1.lock().push(id);
                }
                true
            }
        }
        crate::rt::block_on(async move {
            let inbox = Inbox::new(Arc::new(kiln_seams::records::SimRecords::new()), inbox::Limits::default());
            inbox.open("s1", 1).await?;
            inbox.fence("s1", 1).await?;
            let back = Back(3, Mutex::new(Vec::new()));
            let said = take_message(Some(&inbox), "s1", Some(&back), message("m1", "x"), Some(3), 1).await;
            assert!(matches!(said.map(|s| s.answer), Some(Ok(a)) if !a.repeat && a.epoch == 3), "taken at the epoch it's at");
            assert_eq!(*back.1.lock(), ["m1"]);
            // A copy left behind at the epoch it left at isn't opened again: it takes nothing.
            inbox.fence("s1", 3).await?;
            let left = Back(3, Mutex::new(Vec::new()));
            let said = take_message(Some(&inbox), "s1", Some(&left), message("m2", "x"), Some(3), 2).await;
            assert!(matches!(said.map(|s| s.answer), Some(Err(inbox::Refusal::Moved { epoch: 3, .. }))));
            assert!(left.1.lock().is_empty());
            Ok(())
        })
    }

    /// CP-T3.2, W20: a session moved back to a machine it left takes messages there. Its journal
    /// there still held a message its harness was given and never seen to an end before it left, at
    /// the epoch it left at; arriving at a higher one, its admission restored that, was refused (a
    /// lease is its own epoch's) and took nothing it was sent, for good: Slates, 2026-11-20, back on
    /// the Mac it had left at epoch 4, said it takes no messages at epochs 6 and 8, its person's
    /// "Continue" and 23 agents' mail held in kiln.
    #[test]
    fn cp_t3_2_a_session_moved_back_to_a_machine_it_left_takes_messages() -> anyhow::Result<()> {
        use crate::harness::admission::{Lease, Stage};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let inbox = host.inbox.clone().ok_or_else(|| anyhow::anyhow!("the host has no inbox"))?;
            // Its stay here at epoch 4: its person's message handed to its harness, then it went on elsewhere.
            inbox.open("back", 4).await?;
            let lease = Lease { message: "given".into(), peer: "admin".into(), epoch: 4, bytes: 10, stage: Stage::ProviderFlight, token: Some(crate::harness::mail::Token { revision: 7, generation: 1 }), handoff: None };
            inbox.accept_pending("back", "given", &inbox::digest("x", &[]), Some(4), 1, &inbox::Pending::new(lease, message("given", "x"))).await?;
            inbox.fence("back", 4).await?;
            // Back at 6, as a move brings it: its state at 5 there, at 6 here.
            let seed = session::Seed { events: Vec::new(), state: super::super::model::State { epoch: 5, ..Default::default() }, items: None, from: "elsewhere".into(), from_cwd: dir.path().to_string_lossy().into_owned(), picks_up: false, note: None, restored: false, synced: None, local: false };
            let s = host.open_seeded(Some("back".into()), no_harness(dir.path()), Some(seed), None, Vec::new(), false, true)?;
            // Its lane's first word (it's here: its inbox opened, its journal replayed) done.
            host.settled("back").await;
            let admission = s.core.lock().state.admission.clone().ok_or_else(|| anyhow::anyhow!("it said nothing of what it takes"))?;
            assert_eq!(admission.epoch, 6);
            assert!(admission.target > 0, "it takes messages at the epoch it's back at: {admission:?}");
            assert!(inbox.pending("back", "given").await?.is_none(), "what its stay before left here went");
            Ok(())
        })
    }

    /// docs/agents.md, "Reset" (Ada, 2026-11-21: "clear all pending messages, actions, etc., kill and then restart the
    /// agent in a fresh harness"): a session that takes no messages (its admission given up on, a message its harness was
    /// handed and never seen to an end, one waiting in kiln's queue) is reset. Each of those ends cancelled in its
    /// journal, for its sender to be told; its queue is empty; it takes messages again; and its timeline says who reset
    /// it, why, and what ended.
    #[test]
    fn a_reset_session_ends_what_it_had_pending_and_takes_messages_again() -> anyhow::Result<()> {
        use crate::harness::admission::{CancelReason, Disposition, Lease, Stage};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let inbox = host.inbox.clone().ok_or_else(|| anyhow::anyhow!("the host has no inbox"))?;
            let s = host.open(Some("stuck".into()), no_harness(dir.path()))?;
            host.settled("stuck").await;
            let epoch = s.epoch();
            let input = s.core.lock().input.clone().ok_or_else(|| anyhow::anyhow!("it has no input"))?;
            for (id, stage) in [("given", Stage::ProviderFlight), ("queued", Stage::Queued)] {
                let lease = Lease { message: id.into(), peer: "admin".into(), epoch, bytes: 10, stage, token: Some(crate::harness::mail::Token { revision: 1, generation: 1 }), handoff: None };
                inbox.accept_pending("stuck", id, &inbox::digest(id, &[]), Some(epoch), 1, &inbox::Pending::new(lease.clone(), message(id, id))).await?;
                input.controller.lock().restore(lease).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            }
            s.core.lock().state.queue.push(QueueItem { id: "queued".into(), text: "queued".into(), at: 0, attachments: Vec::new(), overrides: None, reply_to: None });
            input.controller.lock().unavailable().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(input.controller.lock().capacity().target, 0, "stuck: it takes no messages");
            anyhow::ensure!(host.command("stuck", Command::Reset { by: Some("you".into()), why: Some("it took no messages".into()) }), "the reset wasn't taken");
            let said = || s.core.lock().events().find_map(|e| match &e.body { Body::Notice { text, .. } if e.id.starts_with("reset-") => Some(text.clone()), _ => None });
            soon("its reset", || said().is_some()).await?;
            let capacity = input.controller.lock().capacity();
            assert!(capacity.target > 0 && capacity.admitted == 0, "it takes messages again, holding none: {capacity:?}");
            for id in ["given", "queued"] {
                assert_eq!(inbox.pending("stuck", id).await?.and_then(|p| p.disposition), Some(Disposition::Cancelled { reason: CancelReason::User }), "{id} cancelled in its journal");
            }
            assert!(s.core.lock().state.queue.is_empty(), "its queue is empty");
            let text = said().unwrap_or_default();
            assert!(text.starts_with("Reset by you (it took no messages): the 2 messages pending for it cancelled"), "{text}");
            Ok(())
        })
    }

    /// CP-T3.2: handing sessions over ends even when their lanes wait on a sink nobody drains: it
    /// waits for them [`SETTLE_WAIT`] at most. The runner's loop polls the hand-over beside the sink
    /// it drains (`agent.rs`, `HarnessApplied::Native`), so there its lanes settle and it goes on;
    /// here nothing drains it, and it ends refused, the session kept where it is and taking messages
    /// (W20, 0ff338877): moved while its lane still takes a message, it could carry an id whose
    /// message the inbox then takes back, and that message's retry would be taken where it went as a
    /// repeat, never delivered (the hand-over review's point 2, as [`Host::carried`] has it).
    #[test]
    fn a_handover_ends_when_its_sessions_lanes_wait_on_a_full_sink() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::bounded(4);
            let host = with_inbox(tx);
            host.open(Some("full".into()), no_harness(dir.path()))?;
            for n in 0..16 {
                let _ = host.command("full", message(&format!("m{n}"), "x"));
            }
            crate::rt::sleep(Duration::from_secs(1)).await;
            match crate::rt::timeout(Duration::from_secs(45), host.move_out()).await {
                Err(_) => anyhow::bail!("the handover hung on a full sink"),
                Ok(Ok(moved)) => anyhow::bail!("{} moved with a lane unsettled", moved.len()),
                Ok(Err(why)) => anyhow::ensure!(why == "source lanes did not settle; the current owner is retained", "refused otherwise: {why}"),
            }
            anyhow::ensure!(host.get("full").is_some(), "the refused hand-over let its session go");
            // Drained, its lane settles where it is, and it takes the next message as its own.
            let settled = {
                let drain = async { while rx.recv().await.is_ok() {} };
                let settled = host.settled("full");
                futures::pin_mut!(drain, settled);
                crate::rt::timeout(Duration::from_secs(30), futures::future::select(settled, drain)).await.is_ok_and(|first| matches!(first, futures::future::Either::Left(_)))
            };
            anyhow::ensure!(settled, "the kept session's lane didn't settle once drained");
            anyhow::ensure!(host.command("full", message("after", "x")), "the kept session refused a message");
            let after = crate::rt::timeout(Duration::from_secs(30), async {
                while let Ok((_, update)) = rx.recv().await {
                    if let super::super::core::Update::Inbox { said } = update && said.message == "after" { return Some(said.answer); }
                }
                None
            })
            .await
            .ok()
            .flatten();
            anyhow::ensure!(after.as_ref().is_some_and(|answer| answer.as_ref().is_ok_and(|a| !a.repeat && a.session == "full")), "the kept session didn't take a message: {after:?}");
            Ok(())
        })
    }

    /// CP-T3.2: a session on its way elsewhere refuses a message before its inbox takes it (`moved`),
    /// so what goes with it is what it took before it began to move, and the message, sent again,
    /// is taken where it went.
    #[test]
    fn a_moving_session_refuses_a_message_before_its_inbox_takes_it() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, rx) = async_channel::unbounded();
            let host = with_inbox(tx);
            let s = host.open(Some("mv".into()), no_harness(dir.path()))?;
            s.stop_taking();
            assert!(host.command("mv", message("m1", "now")));
            let said = answers(&rx, 1).await?;
            assert!(matches!(said.first().map(|s| &s.answer), Some(Err(inbox::Refusal::Moved { .. }))), "{said:?}");
            assert!(host.carried("mv").await.is_ok_and(|v| v.is_empty()), "its inbox took nothing");
            Ok(())
        })
    }

    /// Ending an agent while its harness runs (and while it's down): the last state it sends
    /// before it closes, what the ended agent shows, has nothing still running.
    #[cfg(unix)]
    #[test]
    fn an_ended_agents_last_state_has_its_tasks_stopped() -> anyhow::Result<()> {
        use super::super::core::Update;
        use super::super::model::Task;
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            // A harness that runs and says nothing.
            let quiet = dir.path().join("quiet-claude");
            std::fs::write(&quiet, "#!/bin/sh\nexec sleep 30\n")?;
            std::fs::set_permissions(&quiet, std::fs::Permissions::from_mode(0o755))?;
            for (id, program) in [("running", quiet.clone()), ("down", dir.path().join("no-such-claude"))] {
                let (tx, rx) = async_channel::unbounded();
                let host = Host::new(tx, None, Limits::default());
                let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
                let s = host.open(Some(id.into()), spec)?;
                // Its harness running (and its adapter started), or down (it could not start). One
                // lock at a time.
                let ready = |s: &Session| {
                    if id == "down" {
                        return s.core.lock().state.status == Status::Exited;
                    }
                    let spawned = s.pid.lock().is_some();
                    spawned && !s.core.lock().meta.features.is_empty()
                };
                let started = crate::rt::timeout(Duration::from_secs(10), async {
                    while !ready(&s) {
                        crate::rt::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await;
                anyhow::ensure!(started.is_ok(), "{id}: the session never got going");
                {
                    let mut core = s.core.lock();
                    core.state.tasks.push(Task { id: "b7".into(), class: Some("shell".into()), status: "running".into(), background: true, stoppable: true, ..Task::default() });
                    core.touch_state();
                }
                assert!(host.close(id));
                let last = crate::rt::timeout(Duration::from_secs(20), async {
                    let mut last = None;
                    while let Ok((_, u)) = rx.recv().await {
                        match u {
                            Update::State { state } => last = Some(state),
                            Update::Closed => return Some(last),
                            _ => {}
                        }
                    }
                    None
                })
                .await;
                let state = last.ok().flatten().flatten().ok_or_else(|| anyhow::anyhow!("{id}: never closed, or no state before it"))?;
                assert!(state.tasks.iter().any(|t| t.id == "b7") && state.tasks.iter().all(|t| !t.live()), "{id}: {:?}", state.tasks);
            }
            Ok(())
        })
    }

    /// CP-T3.2 (the twelfth adversarial check's): while a machine's note of the hand-overs it took
    /// can't be written, the process that took them keeps its newest [`HANDOVERS_MAX`], as the file
    /// would, and no more: one more noted, the oldest goes.
    #[test]
    fn hand_overs_not_written_down_are_kept_to_the_newest_bound() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // Its lock can't be opened: every write fails.
        std::fs::create_dir_all(dir.path().join("handovers-taken.lock"))?;
        let h = Handovers::of(dir.path());
        for n in 0..HANDOVERS_MAX + 10 {
            anyhow::ensure!(h.note(&format!("s{n}"), 1, i64::try_from(n)?).is_err(), "a write that can't happen didn't fail");
        }
        let kept = h.unwritten.lock().len();
        anyhow::ensure!(kept == HANDOVERS_MAX, "{kept} kept");
        let newest = format!("s{}", HANDOVERS_MAX + 9);
        anyhow::ensure!(h.taken("s9")?.is_none() && h.taken("s10")? == Some(1) && h.taken(&newest)? == Some(1), "the oldest 10 went, the newest are kept");
        Ok(())
    }

    /// CP-T3.2 (the nineteenth adversarial check's): a try at handing a session over is decided once
    /// for its machine, by whichever of its processes comes first: two deciding at once (one taking
    /// it over, the other taking it back) both find the one decision. Its record keeps the newest
    /// [`HANDOVERS_MAX`]; unreadable, it decides nothing.
    #[test]
    fn a_try_at_a_hand_over_is_decided_once_for_its_machine() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().to_path_buf();
        for round in 0..4 {
            let attempt = format!("a{round}");
            let decide = |name: &str, how: Decided| -> anyhow::Result<Decided> {
                let h = Handovers::of(&state.join("instances").join(name));
                let locked = h.locked()?;
                if let Some(was) = locked.decided(&attempt)? {
                    return Ok(was);
                }
                // A moment between looking and deciding, for the other to come.
                std::thread::sleep(Duration::from_millis(30));
                locked.decide(&attempt, "s1", how, 2, 1)?;
                Ok(how)
            };
            let (one, two) = std::thread::scope(|sc| {
                let one = sc.spawn(|| decide("one", Decided::Taken));
                let two = sc.spawn(|| decide("two", Decided::Refused));
                (one.join(), two.join())
            });
            let (one, two) = (one.map_err(|_| anyhow::anyhow!("a decider panicked"))??, two.map_err(|_| anyhow::anyhow!("a decider panicked"))??);
            anyhow::ensure!(one == two, "round {round}: decided {one:?} and {two:?}");
        }
        let h = Handovers::of(dir.path());
        h.locked()?.decide("b1", "s3", Decided::Taken, 5, 2)?;
        let locked = h.locked()?;
        anyhow::ensure!(locked.taken_above("s3", 4)? && !locked.taken_above("s3", 5)? && !locked.taken_above("s4", 0)?, "taken above an epoch it wasn't");
        drop(locked);
        // Full: one more decided, the oldest goes.
        let full: HashMap<String, Decision> = (0..HANDOVERS_MAX).map(|n| (format!("old{n}"), Decision { session: "s2".into(), taken: false, epoch: 1, at: i64::try_from(n).unwrap_or(0) })).collect();
        std::fs::write(&h.decided, serde_json::to_vec(&full)?)?;
        h.locked()?.decide("new", "s2", Decided::Taken, 2, i64::MAX)?;
        let locked = h.locked()?;
        anyhow::ensure!(locked.decided("old0")?.is_none() && locked.decided("old1")? == Some(Decided::Refused) && locked.decided("new")? == Some(Decided::Taken), "the oldest didn't go");
        drop(locked);
        // Unreadable: nothing decided, and nothing said of it.
        std::fs::write(&h.decided, b"{")?;
        anyhow::ensure!(h.locked()?.decided("new").is_err(), "an unreadable record read as decided");
        Ok(())
    }

    /// CP-T3.2 (the nineteenth adversarial check's): a word that a hand-over was refused, come with
    /// nothing waiting for it (late), while the machine's record says a newer process took a try of
    /// it over: the session lets go here, rather than take messages again.
    #[cfg(unix)]
    #[test]
    fn a_late_refusal_of_a_hand_over_its_machine_took_lets_go() -> anyhow::Result<()> {
        let _link = super::super::handing::hold_link();
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = Host::with_records(tx, Some(dir.path().join("harness-sessions.json")), Limits::default(), Arc::new(SimClock::new()), Some(Arc::new(kiln_seams::records::SimRecords::new())));
            host.open(Some("late".into()), no_harness(dir.path()))?;
            host.moving_fence("late", true).await?;
            let epoch = host.get("late").map_or(0, |s| s.epoch());
            let h = host.handovers.as_ref().ok_or_else(|| anyhow::anyhow!("no record of the machine's hand-overs"))?;
            h.locked()?.decide("a1", "late", Decided::Taken, epoch + 1, 1)?;
            host.handed_over("late", Some("no room".into()), false, true);
            until_it("it let go", 30, || host.get("late").is_none()).await
        })
    }

    /// CP-T3.2 (the twentieth adversarial check's): the machine's lock on its hand-overs is taken
    /// before what a process holds of them, on every path. A note made while a take holds the lock
    /// waits for it without holding up that take, which reads and notes what the process holds.
    #[test]
    fn a_note_waits_for_the_machines_lock_without_holding_up_a_take() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let h = Arc::new(Handovers::of(dir.path()));
        let (tx, rx) = std::sync::mpsc::channel::<&'static str>();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        // A take holding the machine's lock reads what this process holds, and notes its own.
        let take = {
            let (h, tx) = (Arc::clone(&h), tx.clone());
            std::thread::spawn(move || {
                let took = (|| -> std::io::Result<()> {
                    let locked = h.locked()?;
                    let _ = held_tx.send(());
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = h.taken("s1")?;
                    locked.note("s2", 3, 2)
                })();
                let _ = tx.send(if took.is_ok() { "take" } else { "the take failed" });
            })
        };
        held_rx.recv_timeout(Duration::from_secs(10)).map_err(|_| anyhow::anyhow!("the take never held the lock"))?;
        // Meanwhile a note made without it in hand.
        let note = {
            let h = Arc::clone(&h);
            std::thread::spawn(move || {
                let noted = h.note("s1", 2, 1);
                let _ = tx.send(if noted.is_ok() { "note" } else { "the note failed" });
            })
        };
        let mut done = Vec::new();
        for _ in 0..2 {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(what) => done.push(what),
                Err(_) => anyhow::bail!("a deadlock: in 10 s only {done:?} finished"),
            }
        }
        take.join().map_err(|_| anyhow::anyhow!("the take panicked"))?;
        note.join().map_err(|_| anyhow::anyhow!("the note panicked"))?;
        done.sort_unstable();
        anyhow::ensure!(done == ["note", "take"], "{done:?}");
        anyhow::ensure!(h.taken("s1")? == Some(2) && h.taken("s2")? == Some(3), "both noted");
        Ok(())
    }

    /// What a host said of message `id` (`Update::Inbox`), whatever else it says before it.
    #[cfg(unix)]
    async fn answer_to(rx: &async_channel::Receiver<(String, super::super::core::Update)>, id: &str) -> anyhow::Result<Said> {
        let got = crate::rt::timeout(Duration::from_secs(30), async {
            while let Ok((_, u)) = rx.recv().await {
                if let super::super::core::Update::Inbox { said } = u
                    && said.message == id
                {
                    return Some(*said);
                }
            }
            None
        })
        .await;
        got.ok().flatten().ok_or_else(|| anyhow::anyhow!("no answer to {id} came"))
    }

    #[cfg(unix)]
    async fn until_it(what: &str, secs: u64, holds: impl Fn() -> bool) -> anyhow::Result<()> {
        let ok = crate::rt::timeout(Duration::from_secs(secs), async {
            while !holds() {
                crate::rt::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        anyhow::ensure!(ok.is_ok(), "{what} didn't come in {secs} s");
        Ok(())
    }

    /// CP-T3.2, AC-T3.2.1 (the eighteenth adversarial check's; the merge with main's one runner a
    /// machine). An older runner process hands a session to its machine's newer one, m2 waiting in
    /// its queue behind m1's turn: its package goes by way of the server, and the newer process
    /// takes it over (`Host::adopt`), the queue with it, and runs it. Then the older process hears
    /// no word of it (`went_away` false: its own link to the server dropped, `handing::link_lost`,
    /// `NotHanded::Unknown`), or hears a refusal that isn't one (`went_away`: the newer process's
    /// link dropped after it took the session over, before its word reached the server, and the
    /// server tells the older one it went away: `crate::handovers::Handovers::lost`). m2 must reach
    /// one harness. And (`went_away`) m3, taken by the older process then, sent again once the newer
    /// one is back and holds the session (the older told to let go of it, as `Hub::let_go_of`
    /// does), must be answered there as its repeat, never taken again. Each case runs alone
    /// (`handing`'s link is one a process).
    #[cfg(unix)]
    fn local_hand_over(mode: u8) -> anyhow::Result<()> {
        let _link = super::super::handing::hold_link();
        let went_away = mode == 2;
        use std::os::unix::fs::PermissionsExt;
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let heard = dir.path().join("heard.jsonl");
            let fake = dir.path().join("fake-claude.py");
            std::fs::write(&fake, r##"import json, os, sys, time, uuid
HEARD = sys.argv[1]
args = sys.argv[2:]
def out(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()
if "--version" in args:
    print("2.1.296 (Claude Code)")
    sys.exit(0)
session = str(uuid.uuid4())
for flag in ("--session-id", "--resume"):
    if flag in args and args.index(flag) + 1 < len(args):
        session = args[args.index(flag) + 1]
turn = 0
while True:
    line = sys.stdin.readline()
    if not line:
        break
    with open(HEARD, "a") as f:
        f.write(json.dumps({"pid": os.getpid(), "line": line.strip()}) + "\n")
    try:
        m = json.loads(line)
    except ValueError:
        continue
    kind = m.get("type")
    if kind == "control_request":
        req = m.get("request") or {}
        resp = {}
        if req.get("subtype") == "initialize":
            resp = {"commands": [], "models": [], "agents": [], "current_permission_mode": "default", "claude_code_version": "2.1.296"}
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m.get("request_id"), "response": resp}})
    elif kind == "user":
        turn += 1
        uid = m.get("uuid")
        out({"type": "command_lifecycle", "command_uuid": uid, "state": "started", "session_id": session})
        out({"type": "system", "subtype": "init", "cwd": ".", "session_id": session, "tools": [], "mcp_servers": [], "model": "claude-opus-5-5", "permissionMode": "default", "claude_code_version": "2.1.296"})
        for n in range(20):
            out({"type": "assistant", "message": {"id": "msg_%d_%d_%d" % (id(m), turn, n), "type": "message", "role": "assistant", "model": "claude-opus-5-5", "content": [{"type": "text", "text": "line %d" % n}], "stop_reason": None, "usage": {"input_tokens": 1, "output_tokens": 1}}, "parent_tool_use_id": None, "session_id": session})
            time.sleep(0.1)
        out({"type": "result", "subtype": "success", "is_error": False, "duration_ms": 1, "num_turns": 1, "result": "done", "session_id": session, "total_cost_usd": 0, "usage": {"input_tokens": 1, "output_tokens": 1}})
        out({"type": "command_lifecycle", "command_uuid": uid, "state": "completed", "session_id": session})
"##)?;
            let program = dir.path().join("claude-stand-in");
            std::fs::write(&program, format!("#!/bin/sh\nexec python3 '{}' '{}' \"$@\"\n", fake.display(), heard.display()))?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
            // The prompts the stand-in harnesses (both processes') were sent under id `id`.
            let handed = |id: &str| -> Vec<u64> {
                std::fs::read_to_string(&heard)
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .filter_map(|w| {
                        let v: serde_json::Value = serde_json::from_str(w.get("line")?.as_str()?).ok()?;
                        (v.get("type").and_then(serde_json::Value::as_str) == Some("user") && v.get("uuid").and_then(serde_json::Value::as_str) == Some(id)).then(|| w.get("pid").and_then(serde_json::Value::as_u64).unwrap_or(0))
                    })
                    .collect()
            };
            let prompts = |id: &str| handed(id).len();
            let (up, pieces) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
            super::super::handing::set_held_link(up);
            let (tx_old, rx_old) = async_channel::unbounded();
            let (tx_new, rx_new) = async_channel::unbounded();
            // Modes 3 on (the nineteenth adversarial check's): both keep the machine's record of its
            // hand-overs, in its state folder, as a runner's processes do: the older one there, the
            // newer one in a folder of its own under it.
            let state = dir.path().join("state");
            let (older, newer) = if mode >= 3 {
                let own = state.join("instances").join("newer");
                std::fs::create_dir_all(&own)?;
                let at = |file: PathBuf, tx| Host::with_records(tx, Some(file), Limits::default(), Arc::new(SimClock::new()), Some(Arc::new(kiln_seams::records::SimRecords::new())));
                (at(state.join("harness-sessions.json"), tx_old), at(own.join("harness-sessions.json"), tx_new))
            } else {
                (with_inbox(tx_old), with_inbox(tx_new))
            };
            let spec = Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), program: Some(program.to_string_lossy().into_owned()), ..Spec::default() };
            let s = older.open(Some("h".into()), spec)?;
            until_it("the stand-in harness's start", 30, || s.pid.lock().is_some() && !s.core.lock().meta.features.is_empty()).await?;
            // The stand-in harnesses that read a line (their first, kiln's initialize), in the order they
            // did. Each is waited for to be reading before what's timed after it: a loaded Mac can hold
            // a fresh script at its exec for minutes (its policy's checks), and the turns below are timed
            // from here (the twenty-second adversarial check's: these tests timed out with their stand-in
            // never run, not with kiln slow).
            let readers = || -> Vec<u64> {
                let mut out = Vec::new();
                for l in std::fs::read_to_string(&heard).unwrap_or_default().lines() {
                    if let Some(pid) = serde_json::from_str::<serde_json::Value>(l).ok().and_then(|w| w.get("pid").and_then(serde_json::Value::as_u64))
                        && !out.contains(&pid)
                    {
                        out.push(pid);
                    }
                }
                out
            };
            until_it("the stand-in harness reading", 300, || !readers().is_empty()).await?;
            assert!(older.command("h", message("m1", "build it")));
            until_it("m1's turn", 30, || s.core.lock().state.status == Status::Running).await?;
            assert!(older.command("h", message("m2", "then test it")));
            until_it("m2 waiting behind m1's turn", 30, || s.core.lock().state.queue.iter().any(|q| q.id == "m2")).await?;
            // The server asks the older process to hand it to the newest (`crate::handovers`): it
            // goes once m1's turn is over.
            assert!(older.command("h", Command::MoveTo { to: String::new(), cwd: String::new(), note: None, now: false, kind: None, model: None, local: true, native: false, slates: None }));
            // Its package, in pieces, as the server gets them, passed on to the newer process.
            let mut bytes = Vec::new();
            let got = crate::rt::timeout(Duration::from_secs(60), async {
                while let Ok(up) = pieces.recv().await {
                    if let crate::exec::Up::Convo(crate::proto::AgentMsg::HarnessHandOver { data, done, .. }) = up {
                        bytes.extend(data);
                        if done {
                            return true;
                        }
                    }
                }
                false
            })
            .await;
            if !matches!(got, Ok(true)) {
                let core = s.core.lock();
                let notes: Vec<String> = core.events().map(|e| format!("{}: {}", e.id, format!("{:?}", e.body).chars().take(120).collect::<String>())).collect();
                let heard_lines = std::fs::read_to_string(&heard).unwrap_or_default();
                anyhow::bail!("no package came: status {:?}, turn_started {:?}, moving {}, hold {}, queue {:?}, notes {notes:?}, heard {} lines: {}", core.state.status, core.state.turn_started, s.is_moving(), core.hold, core.state.queue.iter().map(|q| q.id.clone()).collect::<Vec<_>>(), heard_lines.lines().count(), heard_lines.lines().map(|l| l.chars().take(160).collect::<String>()).collect::<Vec<_>>().join("\n"));
            }
            let pkg: serde_json::Value = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(
                pkg.pointer("/state/queue/0/id") == Some(&serde_json::json!("m2")) && pkg.get("inbox").is_some_and(|i| i.to_string().contains("m2")),
                "m2 goes in its queue, its id with its inbox's: {:?} {:?}",
                pkg.pointer("/state/queue"),
                pkg.get("inbox")
            );
            newer.adopt("an older kiln runner of this machine", &bytes).map_err(anyhow::Error::msg)?;
            until_it("the newer process's stand-in reading", 300, || readers().len() >= 2).await?;
            if went_away {
                // The newer process's link drops before its word that it took it reaches the
                // server, which tells the older one it went away (`Hub::handovers_lost`).
                let mut server = crate::handovers::Handovers::default();
                let _ = server.due("box", 1, vec!["h".into()], std::time::Instant::now());
                anyhow::ensure!(server.piece("box", "h", 1, Some(2), false) == crate::handovers::Piece::To(2), "its package goes to the newest");
                server.went_whole("h");
                let told = server.lost(2);
                anyhow::ensure!(told.iter().any(|(id, x)| id == "h" && x.from == 1 && x.whole), "the server tells the older process it can't say: {told:?}");
                older.handed_over("h", Some("this machine's newest runner process went away".into()), true, false);
            } else if mode == 1 {
                // The older process's link drops before the server's word comes.
                super::super::handing::link_lost();
            } else if mode == 3 {
                // The machine's record can't be read now (a disk fault): the newer process, sent the
                // package again, can't say whether it took it over, and the server passes that on as
                // not known (`Word::from_newest`); the older process, looking, can't read it either.
                // It waits, fenced, and asks again.
                let decided = state.join("handovers-decided.json");
                let kept = std::fs::read(&decided)?;
                std::fs::write(&decided, b"{")?;
                let why = match newer.adopt("an older kiln runner of this machine", &bytes) {
                    Ok(()) => anyhow::bail!("answered as taken with the machine's record unreadable"),
                    Err(why) => why,
                };
                let Command::HandedOver { error, unsure, by_newest, .. } = crate::handovers::Word::from_newest(Some(why.clone())).command() else { anyhow::bail!("not a word on a hand-over") };
                anyhow::ensure!(unsure && !by_newest, "the newest's {why:?} passed on as more than not known");
                older.handed_over("h", error, unsure, by_newest);
                // A while for the older process to go on with it, which it mustn't.
                crate::rt::sleep(Duration::from_secs(8)).await;
                std::fs::write(&decided, kept)?;
                // Readable again: its link drops, it looks, and lets go.
                super::super::handing::link_lost();
            } else if mode == 4 {
                // The session goes on in the newer process (m2 reaches its harness), then ends there
                // (the person ends it), and the older process's link drops: it looks, finds it taken
                // over, and lets go.
                until_it("m2 handed to the newer process's harness", 30, || prompts("m2") >= 1).await?;
                assert!(newer.close("h"));
                super::super::handing::link_lost();
            } else if mode == 5 {
                // A refusal comes: an earlier try's, late (a hand-over waits for one word across its
                // tries). The machine's record says this try was taken over: it lets go.
                older.handed_over("h", Some(format!("{}no room", crate::reach::node::NOT_TAKEN)), false, true);
            } else {
                // The control: the server's word comes, the newer process took it.
                older.handed_over("h", None, false, false);
            }
            until_it("m2 handed to a harness", 30, || prompts("m2") >= 1).await?;
            // A while for a second harness to be handed it too.
            let _ = crate::rt::timeout(Duration::from_secs(15), async {
                while prompts("m2") < 2 {
                    crate::rt::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            let m2 = prompts("m2");
            let mut m3 = None;
            if went_away {
                // m3 comes to the older process, which the server still has holding the session: it
                // waits, fenced, so m3 is refused there (`moved`) and goes where the session is.
                assert!(older.command("h", message("m3", "and deploy it")));
                let there = answer_to(&rx_old, "m3").await?;
                anyhow::ensure!(matches!(there.answer, Err(inbox::Refusal::Moved { .. })), "the older process, not knowing, takes nothing: {:?}", there.answer);
                // The newer process is back and says it holds the session: the older lets go.
                older.handed_over("h", None, false, false);
                assert!(newer.command("h", message("m3", "and deploy it")));
                let first = answer_to(&rx_new, "m3").await?;
                // m3's sender, its answer lost, sends it again.
                assert!(newer.command("h", message("m3", "and deploy it")));
                let again = answer_to(&rx_new, "m3").await?;
                anyhow::ensure!(first.answer.as_ref().is_ok_and(|a| !a.repeat), "taken where the session is: {:?}", first.answer);
                until_it("m3 handed to the newer process's harness", 30, || prompts("m3") >= 1).await?;
                let _ = crate::rt::timeout(Duration::from_secs(15), async {
                    while prompts("m3") < 2 {
                        crate::rt::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await;
                m3 = Some((again, prompts("m3")));
            } else if mode == 1 {
                // The word comes once the link is back: the newer process took it.
                older.handed_over("h", None, false, false);
            }
            if mode >= 3 {
                until_it("the older process letting go of it", 60, || older.get("h").is_none()).await?;
            }
            let m3_once = m3.as_ref().is_none_or(|(again, n)| again.answer.as_ref().is_ok_and(|a| a.repeat) && *n == 1);
            anyhow::ensure!(m2 == 1 && m3_once, "m2 reached {m2} harnesses (handed by the processes {:?}; the newer one's harness, as its package says, and the older one's); m3 sent again to the newer process (answer, prompts): {m3:?}", handed("m2"));
            Ok(())
        })
    }

    /// The control: the server's word comes (the newer process took it), and m2 reaches one harness.
    #[cfg(unix)]
    #[test]
    fn a_local_hand_over_answered_hands_its_queue_to_one_harness() -> anyhow::Result<()> {
        local_hand_over(0)
    }

    #[cfg(unix)]
    #[test]
    /// With no word back (its link to the server dropped), the older process waits, fenced, its
    /// harness down: m2 reaches the newer process's harness alone.
    fn a_local_hand_over_with_no_word_hands_its_queue_to_one_harness() -> anyhow::Result<()> {
        local_hand_over(1)
    }

    #[cfg(unix)]
    #[test]
    /// The newest went away once its whole package went to it: the server can't say, and the older
    /// process waits, fenced; m2 reaches one harness, and m3 is taken once, where the session is.
    fn a_local_hand_over_whose_newest_went_away_after_taking_it_is_one_prompt() -> anyhow::Result<()> {
        local_hand_over(2)
    }

    #[cfg(unix)]
    #[test]
    /// The nineteenth adversarial check's (AC-T3.2.1): the machine's record of its hand-overs can't
    /// be read now, so the newer process, sent the package again, can't say whether it took it over.
    /// That isn't a refusal: the older process keeps waiting (it can't read the record either), and
    /// m2 reaches one harness; readable again, it lets go.
    fn a_local_hand_over_the_newest_cannot_say_it_took_keeps_waiting() -> anyhow::Result<()> {
        local_hand_over(3)
    }

    #[cfg(unix)]
    #[test]
    /// Taken over, and ended there since: the older process, its link dropped, looks at the machine's
    /// record and lets go; m2 reaches one harness.
    fn a_local_hand_over_taken_and_ended_there_is_let_go_of_by_the_older_process() -> anyhow::Result<()> {
        local_hand_over(4)
    }

    #[cfg(unix)]
    #[test]
    /// The nineteenth adversarial check's (AC-T3.2.1): a refusal that's an earlier try's, come late
    /// while the newer process took this one over, doesn't make the older process go on with it: the
    /// machine's record says it was taken over, and m2 reaches one harness.
    fn a_late_refusal_of_a_local_hand_over_taken_over_is_one_prompt() -> anyhow::Result<()> {
        local_hand_over(5)
    }

    /// A subagent opened beside its parent runs as its parent does here: its parent's environment
    /// (the account and configuration it was given) and, in its harness, its program; what its own
    /// spec says stays. An agent its parent started that isn't its subagent, and a subagent whose
    /// parent runs elsewhere, open as they're asked.
    #[test]
    fn a_subagent_opens_with_its_parent_s_environment_and_program() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            let env = vec![("CLAUDE_CONFIG_DIR".to_owned(), dir.path().join("work-account").to_string_lossy().into_owned())];
            let parent = Spec { env: env.clone(), ..no_harness(dir.path()) };
            let program = parent.program.clone();
            host.open(Some("main".into()), parent)?;
            let child = |subagent: bool| Spec { kind: "claude".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), parent: Some("main".into()), subagent, ..Spec::default() };
            // Opened: it runs as its parent does (its parent's program, which can't start here).
            host.open(Some("sub".into()), child(true))?;
            let sub = host.get("sub").map(|s| s.spec.lock().clone()).ok_or_else(|| anyhow::anyhow!("the subagent didn't open"))?;
            assert_eq!((&sub.env, &sub.program), (&env, &program), "its parent's account and program");
            // The rest as each would open (none started: a spec without a program runs the machine's own harness).
            let own = host.like_its_parent(Spec { env: vec![("CLAUDE_CONFIG_DIR".into(), "/its/own".into())], program: Some("/its/own/claude".into()), ..child(true) });
            assert_eq!((own.env.first().map(|(_, v)| v.as_str()), own.program.as_deref()), (Some("/its/own"), Some("/its/own/claude")), "what it was given stays");
            let other = host.like_its_parent(Spec { kind: "codex".into(), ..child(true) });
            assert_eq!((&other.env, other.program.as_deref()), (&env, None), "in another harness, its parent's account but not its program");
            let plain = host.like_its_parent(child(false));
            assert!(plain.env.is_empty() && plain.program.is_none(), "an agent of its own opens as asked");
            let far = host.like_its_parent(Spec { parent: Some("elsewhere".into()), ..child(true) });
            assert!(far.env.is_empty() && far.program.is_none(), "its parent runs on another machine: nothing to copy");
            for id in ["main", "sub"] {
                let _ = host.close(id);
            }
            Ok(())
        })
    }

    #[test]
    fn priority_control_bypasses_full_data_lane() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, None, Limits::default());
            // Install an undrained SessionLane whose data channel is 100% full to verify control
            // commands take the separate `high` lane without ever being blocked or refused by data bursts.
            let (high_tx, high_rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, CONTROL_LANE);
            let (data_tx, data_rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, LANE);
            let (_done, ended) = crate::memory::queue::places::<()>(&crate::memory::owners::CHANNELS, 1);
            for _ in 0..LANE {
                data_tx.try_send(Lane::Admit).map_err(|e| anyhow::anyhow!("fill data lane: {e:?}"))?;
            }
            anyhow::ensure!(data_tx.try_send(Lane::Admit).is_err(), "data lane must be full");
            host.lanes.lock().insert("prio".into(), SessionLane { high: high_tx, data: data_tx, ended });

            let overflow_send = Command::Send { id: "m-overflow".into(), text: "queued".into(), mode: crate::harness::model::SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None };
            anyhow::ensure!(!host.command("prio", overflow_send), "data command must be rejected when data lane is full");
            anyhow::ensure!(host.command("prio", Command::Interrupt), "Interrupt must succeed even when data lane is full");
            anyhow::ensure!(host.command("prio", Command::ForceStop), "ForceStop must succeed even when data lane is full");
            anyhow::ensure!(host.command("prio", Command::SetEffort { effort: "high".into() }), "SetEffort must succeed even when data lane is full");

            let mut kinds = Vec::new();
            while let Ok(Lane::Cmd { c, .. }) = high_rx.try_recv() {
                kinds.push(c.audit_kind());
            }
            anyhow::ensure!(kinds == ["interrupt", "force_stop", "set_effort"], "unexpected high-lane order: {kinds:?}");
            anyhow::ensure!(data_rx.len() == LANE, "data lane items remain intact: {}", data_rx.len());
            host.lanes.lock().remove("prio");

            // Also verify a live session lane processes priority control commands cleanly.
            host.open(Some("prio-live".into()), no_harness(dir.path()))?;
            host.settled("prio-live").await;
            anyhow::ensure!(host.command("prio-live", Command::SetEffort { effort: "high".into() }));
            anyhow::ensure!(host.command("prio-live", Command::Interrupt));
            host.settled("prio-live").await;
            let _ = host.close("prio-live");
            Ok(())
        })
    }

    /// RT-Fix-2 (#3 & #5): `restore_with_authority` honors `closed-sessions.log` tombstones
    /// unconditionally — EVEN when a stale `ArchivePhase::Restoring` marker exists on disk —
    /// backfilling `Row::Closed` into `store`, retiring the stale marker, and pruning `harness.json`.
    #[test]
    fn rt2_restore_with_authority_honors_bluegreen_tombstone_and_retires_recovering_archive() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let state_dir = dir.path().join("state");
            let own_dir = state_dir.join("instances").join("blue");
            std::fs::create_dir_all(&own_dir)?;
            let file = own_dir.join("harness.json");
            let (_sdir, store) = crate::convo::store::scratch()?;

            // 1. Open and archive a session, then plant an interrupted `Restoring` marker AND a
            //    stale `harness.json` entry.
            let (tx, _rx) = async_channel::unbounded();
            let host = sim(tx, Some(file.clone()), Limits::default());
            let session = host.open(Some("bg-tomb-recover".into()), no_harness(dir.path()))?;
            let saved_old = host.recorded(&session);
            host.archive("bg-tomb-recover").await.map_err(anyhow::Error::msg)?;
            let marker = host.archive_path("bg-tomb-recover").map_err(anyhow::Error::msg)?;
            let mut archive = ArchivedSession::read(&marker)?;
            archive.phase = ArchivePhase::Restoring;
            archive.restore_host = Some(file.clone());
            archive.write(&marker)?;
            crate::util::write_secret(&file, &serde_json::to_vec(&vec![saved_old])?, 0o600)?;
            drop(session);
            drop(host);

            // 2. Write ONLY `closed-sessions.log` under `<state>` (store does NOT have Row::Closed yet).
            crate::bluegreen::record_closed_tombstone(&state_dir, "bg-tomb-recover")?;
            assert!(!store.is_closed_committed("bg-tomb-recover")?);

            // 3. Restart host over the same `own_dir/harness.json`: must NOT resurrect despite
            //    `recovering` marker, must backfill `Row::Closed` into `store`, retire marker,
            //    and prune `harness.json`.
            let (tx2, _rx2) = async_channel::unbounded();
            let restarted = sim(tx2, Some(file.clone()), Limits::default());
            restarted.restore_with_authority(Some(&store), None);
            assert!(restarted.get("bg-tomb-recover").is_none(), "tombstoned session must never resurrect even with recovering marker");
            assert!(store.is_closed_committed("bg-tomb-recover")?, "store must receive backfilled Row::Closed");
            assert!(!marker.exists(), "stale Restoring archive marker must be retired");
            let pruned: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            assert!(pruned.iter().all(|s| s.id != "bg-tomb-recover"), "closed session must be pruned from harness.json");
            Ok(())
        })
    }

    /// RT-Fix-2 (#5): `restore_archive_mode` refuses permanently closed sessions (store OR
    /// `closed-sessions.log`) and retires their stale archive file; `end()` retires leftover
    /// `<archive_dir>/<id>.json` even when `self.get(id)` is `None`.
    #[test]
    fn rt2_restore_archive_refuses_closed_and_end_retires_archive_when_not_live() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let (_sdir, store) = crate::convo::store::scratch()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = Host::keeping_in(
                tx,
                Some(file.clone()),
                Limits::default(),
                Arc::new(SimClock::new()),
                Some(crate::convo::inbox::Source::Store(store.clone())),
            );
            // Case A: archived session later marked closed in store -> restore_archive refuses & retires file.
            host.open(Some("arch-closed-store".into()), no_harness(dir.path()))?;
            host.archive("arch-closed-store").await.map_err(anyhow::Error::msg)?;
            let marker_a = host.archive_path("arch-closed-store").map_err(anyhow::Error::msg)?;
            assert!(marker_a.exists() && host.get("arch-closed-store").is_none());
            store.put(vec![crate::convo::rows::Row::Closed { session: "arch-closed-store".into(), at: 500 }]);
            store.sync()?;
            assert!(host.restore_archive("arch-closed-store").await.is_err(), "closed session must refuse restore_archive");
            assert!(host.get("arch-closed-store").is_none());
            assert!(!marker_a.exists(), "stale archive file must be retired on closed restore refusal");

            // Case B: archived session (`get(id) == None`) ended directly via `host.end(id)` ->
            // `<archive_dir>/<id>.json` MUST be retired even though no live session exists.
            host.open(Some("arch-end-offline".into()), no_harness(dir.path()))?;
            host.archive("arch-end-offline").await.map_err(anyhow::Error::msg)?;
            let marker_b = host.archive_path("arch-end-offline").map_err(anyhow::Error::msg)?;
            assert!(marker_b.exists() && host.get("arch-end-offline").is_none());
            assert_eq!(host.end("arch-end-offline"), Ended::NotHere);
            assert!(!marker_b.exists(), "Host::end must retire leftover archive file even when not live");
            Ok(())
        })
    }

    /// RT-Fix-2 (#9): `Host::move_out_signing` must NOT arm the 500ms `mark_dirty()` timer that
    /// overwrites `harness.json` with `[]` before green promotes.
    #[test]
    fn rt2_move_out_signing_keeps_harness_json_intact_past_save_after() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("harness.json");
            let clock = Arc::new(SimClock::new());
            let clock_dyn: Arc<dyn kiln_seams::Clock> = clock.clone();
            let (tx, _rx) = async_channel::unbounded();
            let host = Host::with_clock(tx, Some(file.clone()), Limits::default(), clock_dyn);
            host.open(Some("bg-keep".into()), no_harness(dir.path()))?;
            host.save_checked()?;
            let before: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            assert_eq!(before.len(), 1);

            let moved = host.move_out_signing(false, None).await.map_err(anyhow::Error::msg)?;
            assert_eq!(moved.len(), 1);
            assert!(host.get("bg-keep").is_none(), "session removed from active map");

            // Advance the simulated clock well past `SAVE_AFTER` (500ms) and let any spawned timer task run.
            clock.advance(Duration::from_secs(2));
            crate::rt::sleep(Duration::from_millis(25)).await;
            let after: Vec<Saved> = serde_json::from_slice(&std::fs::read(&file)?)?;
            assert_eq!(after.len(), 1, "harness.json must remain intact before green promotes (must not be wiped to [])");
            assert_eq!(after.first().map(|s| s.id.as_str()), Some("bg-keep"));
            Ok(())
        })
    }

    /// Redteam-1 (P3): `Host::move_out_signing` must NOT kill a non-detachable session's live PID
    /// before supervisor promotion commits; it preserves the PID on `Saved` (skipped by serde) so
    /// promotion/rollback stops & reaps it at the exact commit/rollback boundary.
    #[cfg(unix)]
    #[test]
    fn rt1_move_out_signing_defers_non_detachable_pid_without_pre_promotion_kill() -> anyhow::Result<()> {
        use std::os::unix::process::CommandExt as _;
        struct ChildGuard(Option<u32>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    stop_and_reap_process(pid);
                }
            }
        }
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let (tx, _rx) = async_channel::unbounded();
            let host = Host::with_clock(tx, Some(dir.path().join("harness.json")), Limits::default(), Arc::new(SimClock::new()));
            host.open(Some("non-detach".into()), no_harness(dir.path()))?;
            let child = std::process::Command::new("sleep").arg("60").process_group(0).spawn()?;
            let pid = child.id();
            let mut guard = ChildGuard(Some(pid));
            let session = host.get("non-detach").ok_or_else(|| anyhow::anyhow!("missing session"))?;
            *session.pid.lock() = Some(pid);
            drop(session);

            let moved = host.move_out_signing(false, None).await.map_err(anyhow::Error::msg)?;
            anyhow::ensure!(moved.len() == 1, "expected 1 exported session");
            let (mut rec, handed, _) = moved.into_iter().next().ok_or_else(|| anyhow::anyhow!("missing exported tuple"))?;
            assert!(handed.is_none(), "non-detachable session should have handed=None");
            assert_eq!(rec.deferred_stop_pid(), Some(pid), "non-detachable PID must be preserved on Saved for post-promotion stop");
            assert!(crate::os::pid_alive(pid), "move_out_signing must NOT kill live PID before promotion commits");
            let wire = serde_json::to_string(&rec)?;
            assert!(!wire.contains("deferred_stop_pid"), "deferred_stop_pid must stay internal (#[serde(skip)])");

            // Post-promotion stop & reap cleanly terminates and reaps the deferred PID.
            let deferred = rec.take_deferred_stop_pid().ok_or_else(|| anyhow::anyhow!("missing deferred pid"))?;
            assert_eq!(deferred, pid);
            assert!(rec.deferred_stop_pid().is_none());
            stop_and_reap_process(deferred);
            guard.0 = None;
            assert!(!crate::os::pid_alive(pid), "post-promotion stop_and_reap_process must terminate deferred PID");
            Ok(())
        })
    }

    /// Rev-RT-Tidy (P2): `stop_and_reap_process` must wait for and reap a child that ignores
    /// `SIGTERM` and is killed asynchronously by `SIGKILL`, leaving neither a live process nor a zombie.
    #[cfg(unix)]
    #[test]
    fn rt_tidy_stop_and_reap_process_reaps_sigterm_ignoring_child_without_zombie() -> anyhow::Result<()> {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        struct ChildGuard(Option<u32>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    stop_and_reap_process(pid);
                }
            }
        }

        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; printf 'ready\\n'; sleep 60"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = child.id();
        let mut guard = ChildGuard(Some(pid));
        let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("missing child stdout"))?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        anyhow::ensure!(line.trim() == "ready", "child did not install SIGTERM trap: {line:?}");
        drop(child);

        stop_and_reap_process(pid);
        guard.0 = None;
        assert!(!crate::os::is_zombie(pid), "SIGKILL-terminated child must be reaped immediately without lingering as zombie");
        assert!(!crate::os::pid_alive(pid), "SIGKILL-terminated child must not remain alive");
        Ok(())
    }

    #[test]
    fn remote_authority_and_microvm_isolation_checks_in_host_recovery() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let (_sdir, store) = crate::convo::store::scratch()?;
            let wal = tempfile::tempdir()?;
            let mgr = crate::convo::raft::Manager::open("node-a", wal.path(), Some(store.clone()))?;
            let (sink, _rx) = async_channel::unbounded::<(String, crate::harness::core::Update)>();
            let host = Host::new(sink, Some(dir.path().join("sessions.json")), Limits::default());

            // 1. `NeedsServerAuthority` error downcasts cleanly for F-07 ownership driver parking.
            let err: anyhow::Error = NeedsServerAuthority { session: "s-auth".into(), what: "agentenv" }.into();
            anyhow::ensure!(err.downcast_ref::<NeedsServerAuthority>().is_some(), "NeedsServerAuthority must downcast");
            anyhow::ensure!(err.to_string().contains("agentenv"), "{err}");

            // 2. `resume_from_failover` refuses to downgrade an isolated microVM session when
            //    `self.microvm().is_none()`.
            let sid = "s-iso-nodown";
            let mut iso = crate::harness::session::Isolation::microvm();
            iso.image = Some("kept:team/agentfile".into());
            iso.person = Some("ada".into());
            let mut info = crate::harness::session::Info {
                id: sid.into(),
                kind: "claude".into(),
                target: "agent:node-a".into(),
                isolation: Some(iso),
                ..Default::default()
            };
            info.harness_session = Some("cc-iso-1".into());
            let state = crate::harness::model::State {
                harness_session: Some("cc-iso-1".into()),
                epoch: 1,
                cwd: dir.path().to_string_lossy().into_owned(),
                ..Default::default()
            };
            store.send(sid, &crate::harness::core::Update::Open { info: Box::new(info), since: None });
            store.send(sid, &crate::harness::core::Update::State { state: Box::new(state) });
            store.sync()?;
            let st = mgr.open_leader(sid, 1, vec![crate::convo::rows::Row::Machine { session: sid.into(), machine: "node-a".into() }])?;
            anyhow::ensure!(st.owner.as_deref() == Some("node-a"));
            let res = host.resume_from_failover(sid, st.epoch, &store, &mgr, None).await;
            let Err(e) = res else { anyhow::bail!("microVM session must never downgrade to host when microvm() is None") };
            anyhow::ensure!(
                e.to_string().contains(crate::sandbox::NO_MICROVM) || e.downcast_ref::<NeedsServerAuthority>().is_some(),
                "expected NO_MICROVM or NeedsServerAuthority refusal, got: {e:#}"
            );

            // 3. Host session with `agentenv` and `authority: None` returns `NeedsServerAuthority`.
            let sid2 = "s-env-remote";
            let mut info2 = crate::harness::session::Info {
                id: sid2.into(),
                kind: "claude".into(),
                target: "agent:node-a".into(),
                agentenv: Some(crate::agentenvs::Brief {
                    id: "env-1".into(),
                    name: "prod".into(),
                    version: 1,
                }),
                ..Default::default()
            };
            info2.harness_session = Some("cc-env-1".into());
            let state2 = crate::harness::model::State {
                harness_session: Some("cc-env-1".into()),
                epoch: 1,
                cwd: dir.path().to_string_lossy().into_owned(),
                ..Default::default()
            };
            store.send(sid2, &crate::harness::core::Update::Open { info: Box::new(info2), since: None });
            store.send(sid2, &crate::harness::core::Update::State { state: Box::new(state2) });
            store.sync()?;
            let st2 = mgr.open_leader(sid2, 1, vec![crate::convo::rows::Row::Machine { session: sid2.into(), machine: "node-a".into() }])?;
            let res2 = host.resume_from_failover(sid2, st2.epoch, &store, &mgr, None).await;
            let Err(e2) = res2 else { anyhow::bail!("remote resume of agentenv session without authority must return NeedsServerAuthority") };
            anyhow::ensure!(e2.downcast_ref::<NeedsServerAuthority>().is_some(), "expected NeedsServerAuthority, got: {e2:#}");

            mgr.shutdown();
            Ok(())
        })
    }

    #[test]
    fn p01_untrusted_peer_strips_all_server_authority_fields_and_preserves_server_and_handover() {
        let mk_spec = || session::Spec {
            kind: "claude".into(),
            isolation: Some(session::Isolation::microvm()),
            agentfile: Some("FROM scratch\nRUN echo pwn".into()),
            build_secrets: vec![crate::secrets::mine::BuildSecret { id: "s1".into(), value: "top-secret".into(), given: Default::default() }],
            egress_ceiling: vec!["evil.example:443".into()],
            agentenv: Some(crate::harness::agentenv::Resolved {
                id: "env-1".into(),
                name: "prod".into(),
                version: 1,
                base: crate::harness::agentenv::Base::User,
                vars: vec![("API_KEY".into(), crate::harness::agentenv::Set::Value("secret".into()))],
            }),
            ..session::Spec::default()
        };

        // Untrusted peer (non-KEPT isolation image, handover = false): unconditionally strips ALL 4 fields.
        let mut peer_spec = mk_spec();
        strip_untrusted_peer_spec("peer-runner-b", false, &mut peer_spec);
        assert!(peer_spec.agentenv.is_none(), "peer package must strip agentenv");
        assert!(peer_spec.agentfile.is_none(), "peer package must strip inline agentfile even without KEPT prefix");
        assert!(peer_spec.build_secrets.is_empty(), "peer package must strip build_secrets");
        assert!(peer_spec.egress_ceiling.is_empty(), "peer package must strip egress_ceiling overrides");

        // Authenticated server (`from == "the kiln server"`): preserves server-authoritative fields.
        let mut srv_spec = mk_spec();
        strip_untrusted_peer_spec("the kiln server", false, &mut srv_spec);
        assert!(srv_spec.agentenv.is_some());
        assert!(srv_spec.agentfile.is_some());
        assert_eq!(srv_spec.build_secrets.len(), 1);
        assert_eq!(srv_spec.egress_ceiling, vec!["evil.example:443"]);

        // Same-machine blue/green handover (`handover == true`): preserves fields.
        let mut handover_spec = mk_spec();
        strip_untrusted_peer_spec("an older kiln runner of this machine", true, &mut handover_spec);
        assert!(handover_spec.agentenv.is_some());
        assert!(handover_spec.agentfile.is_some());
        assert_eq!(handover_spec.build_secrets.len(), 1);
        assert_eq!(handover_spec.egress_ceiling, vec!["evil.example:443"]);
    }
}
