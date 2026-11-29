//! This machine's Antigravity account (agy-t3code A11, A26-A30, A35, A46): signed in and out, whether it's signed in,
//! and its models. `kiln_ci::agy::account` decides what a sign-in does and `kiln_ci::agy::helper` what a helper process
//! is told; this is their edge, in the process that runs the machine's sessions (its runner, or the server for
//! `local`): agy's processes, the loopback a pasted redirect goes to, and the files. Nothing but a sign-in, a sign-out
//! and a read of the models starts agy here. The short names of upstream's files are the contract's
//! (docs/research/agy-t3code/README.md).

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use http::{Method as Verb, StatusCode};
use kiln_ci::agy::account::{self, Account, Begun, Callback, Errand, Gone, Kept, Reply, Said, Seen, Shown, SignedIn, Since, Standing, Step};
use kiln_ci::agy::helper::{self, Event, Failure, Helper, Model, Task};
use kiln_ci::agy::launch::Stop;
use kiln_ci::agy::session_files::{self, Entry, Read, SessionFiles};
use kiln_ci::agy::wire::link::Kind;
use kiln_ci::agy::{Method, Profile, wire};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::agy_launch::{self, RunDir};
use super::session::{Spec, ended_within, pipe, whole_lines};
use crate::memory::queue;
use crate::ops::{Cx, Input, Op, Out, path, text};
use crate::proc::Duplex;
use crate::rt;
use crate::util::now_ms;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The account, in this process.
#[derive(Default)]
struct State {
    account: Account,
    /// The sign-in under way.
    signing: Option<Signing>,
    /// The account's processes.
    running: Vec<Weak<Place>>,
    /// Whether it's signed in.
    standing: Standing,
    /// What it does, or did last, is a sign-in ([`goes_on`]).
    goes_on: bool,
}

/// The sign-in under way, as its person reaches it.
struct Signing {
    id: String,
    stop: rt::Shutdown,
    /// The code for `--login`.
    codes: queue::Sender<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

/// The account changed, or a process of its own ended.
static NEWS: LazyLock<rt::Changed> = LazyLock::new(rt::Changed::new);

impl State {
    fn place(&mut self, stop: rt::Shutdown) -> Running {
        let since = self.standing.since();
        self.hold(Place { stop, since })
    }

    fn hold(&mut self, place: Place) -> Running {
        let place = Arc::new(place);
        self.running.retain(|p| p.strong_count() > 0);
        self.running.push(Arc::downgrade(&place));
        Running(place)
    }

    fn stop_signing(&self) {
        if let Some(signing) = &self.signing {
            signing.stop.cancel();
        }
    }
}

/// `f` of the account, whose followers then look again.
fn change<T>(f: impl FnOnce(&mut Account) -> T) -> T {
    let out = f(&mut STATE.lock().account);
    NEWS.notify();
    out
}

// --------------------------------------------------------------------------------- its processes

/// A place among the account's processes, held until its process has ended: a sign-in and a sign-out stop every one
/// and start nothing until none is left, and none starts meanwhile (A26, A30; AUTH:230-266).
#[derive(Clone)]
pub struct Running(Arc<Place>);

struct Place {
    stop: rt::Shutdown,
    since: Since,
}

impl Drop for Place {
    fn drop(&mut self) {
        NEWS.notify();
    }
}

impl Running {
    /// For a process about to start, or why it may not.
    pub fn enter() -> Result<Running, &'static str> {
        let mut s = STATE.lock();
        s.account.admits()?;
        Ok(s.place(rt::Shutdown::new()))
    }

    /// For a process taken over from this process's image before (an upgrade).
    pub fn adopted() -> Running {
        STATE.lock().hold(Place { stop: rt::Shutdown::new(), since: Since::default() })
    }
}

/// Once a sign-in or a sign-out stops the process `running` is held for; never for none.
pub async fn stopped(running: Option<&Running>) {
    match running {
        Some(Running(place)) => place.stop.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Whether a session it stopped goes on by itself once that is over, with something waiting to go to agy: after a
/// sign-in, as kiln's agents do. After a sign-out it starts at its next message, as t3code's sessions do.
pub fn goes_on() -> bool {
    STATE.lock().goes_on
}

/// Once the sign-in that stopped a session which goes on is over; never where a sign-out came over it.
pub async fn reopened() {
    loop {
        let news = NEWS.listen();
        let (open, goes_on) = {
            let s = STATE.lock();
            (s.account.admits().is_ok(), s.goes_on)
        };
        match (open, goes_on) {
            (true, true) => return,
            (_, false) => break,
            (false, true) => news.await,
        }
    }
    std::future::pending().await
}

fn alive() -> Vec<Arc<Place>> {
    STATE.lock().running.iter().filter_map(Weak::upgrade).collect()
}

/// Stops the account's processes, each as a close stops it (A59), and waits for the last one's end.
async fn stop_all() {
    for place in alive() {
        place.stop.cancel();
    }
    loop {
        let news = NEWS.listen();
        if alive().is_empty() {
            return;
        }
        news.await;
    }
}

// ------------------------------------------------------------------------------- what kiln keeps

/// kiln's own folder for the account, outside its profile, which holds only what t3code puts there (Decisions).
fn kept_in() -> PathBuf {
    crate::os::state_home().join("kiln").join("antigravity-account")
}

/// How the account signs in, its key with it: its user's alone (A28).
const KEPT: &str = "sign-in.json";
/// Whether it's signed in, kept past a restart (A29).
const RECORD: &str = "signed-in.json";

/// Where kilns before kept a Gemini API key, beneath the home folder: read until a sign-in or a sign-out, then gone.
const BEFORE: &str = ".gemini/antigravity-cli/kiln";

/// How the account signs in on this machine: a Google account until a sign-in says otherwise (A5, A28). Blocking.
pub fn kept() -> Kept {
    kept_at(&kept_in(), &crate::os::home_dir().join(BEFORE))
}

/// How an isolated person's Antigravity signs in, read strictly from that person's isolated volume
/// state directory (`<state_dir>/kiln/antigravity-account/sign-in.json`) — NEVER from the host
/// machine's shared account store (P1-10). Blocking.
pub(super) fn kept_in_state(state_dir: &Path) -> Kept {
    let path = state_dir.join("kiln").join("antigravity-account").join(KEPT);
    match std::fs::read_to_string(path).ok() {
        Some(text) => Kept::read(Some(text.as_str())),
        None => Kept::default(),
    }
}

fn kept_at(dir: &Path, before: &Path) -> Kept {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    if let Some(text) = read(dir.join(KEPT)) {
        return Kept::read(Some(text.as_str()));
    }
    let key = read(before.join("method")).filter(|m| m.trim() == Method::GeminiApiKey.id()).and_then(|_| read(before.join("gemini-api-key")));
    key.map(|key| Kept::new(Method::GeminiApiKey, &key, "", "")).unwrap_or_default()
}

fn keep_at(dir: &Path, before: &Path, kept: &Kept) -> anyhow::Result<()> {
    write_in(dir, KEPT, &kept.text())?;
    match std::fs::remove_dir_all(before) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn write_in(dir: &Path, name: &str, text: &str) -> anyhow::Result<()> {
    agy_launch::private_dirs(dir)?;
    Ok(crate::util::write_secret(&dir.join(name), text.as_bytes(), 0o600)?)
}

async fn keep(kept: &Kept) -> Result<(), Failure> {
    let kept = kept.clone();
    let written = rt::blocking(move || keep_at(&kept_in(), &crate::os::home_dir().join(BEFORE), &kept)).await.and_then(|w| w);
    written.map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "how Antigravity signs in couldn't be kept on this machine");
        Failure::Said("kiln couldn't keep the Antigravity sign-in on this machine.".to_owned())
    })
}

/// The ACP method session `spec` signs in with (A23): for isolated microVM sessions, read
/// strictly from that person's isolated volume state directory under `homes` (defaulting to
/// `Kept::default()` when absent, NEVER falling back to this machine's host `kept()`); for
/// bare-metal host sessions, this machine's account's. Blocking.
pub fn method_of_in(spec: &Spec, homes: Option<&Path>) -> Option<String> {
    if spec.container.is_some() {
        return None;
    }
    if spec.isolation.is_some() {
        let state_dir = homes
            .and_then(|root| super::isolated::home::host_env_for(root, spec))
            .and_then(|env| env.into_iter().rev().find(|(k, _)| k == "XDG_STATE_HOME").map(|(_, v)| PathBuf::from(v)));
        let kept = state_dir.map_or_else(Kept::default, |dir| kept_in_state(&dir));
        return Some(kept.method.id().to_owned());
    }
    Some(kept().method.id().to_owned())
}

/// [`method_of_in`] with no isolated `homes` root.
pub fn method_of(spec: &Spec) -> Option<String> {
    method_of_in(spec, None)
}

/// What agy's starts, sign-ins and sign-outs say of the account (A29, A30): known at once, and kept. The models and the
/// limits that go with it go from here, and from its sessions ([`gone`]).
fn said(what: Said) {
    let Some(gone) = STATE.lock().standing.hears(what) else { return };
    if gone.models {
        super::kinds::forget_models("antigravity");
    }
    if gone.limits {
        super::agy_quota::interrupt(&super::agy_quota::profile());
    }
    if gone != Gone::default() {
        NEWS.notify();
    }
    drop(rt::spawn(async {
        let _ = rt::blocking(keep_record).await;
    }));
}

/// The account as a session looks at it now ([`gone`]).
pub fn seen() -> Seen {
    STATE.lock().standing.seen()
}

/// Once its models or its limits have gone since a session on it (`here`) looked: what has, and the account as it is
/// then. Never for a session with a sign-in of its own.
pub async fn gone(here: bool, looked: Seen) -> (Gone, Seen) {
    if !here {
        return std::future::pending().await;
    }
    loop {
        let news = NEWS.listen();
        let (gone, now) = {
            let s = STATE.lock();
            (s.standing.gone(looked), s.standing.seen())
        };
        if gone != Gone::default() {
            return (gone, now);
        }
        news.await;
    }
}

/// Whether the models a session on it lists are its own (A29).
pub fn lists_models() -> bool {
    STATE.lock().standing.lists_models()
}

/// What's known as it's written: of two writes under way, the later says the latest.
fn keep_record() {
    static ONE: Mutex<()> = parking_lot::const_mutex(());
    let _one = ONE.lock();
    let Some(signed_in) = STATE.lock().standing.signed_in() else { return };
    if let Err(e) = record_at(&kept_in(), signed_in, kept().method) {
        tracing::warn!(error = %format!("{e:#}"), "whether Antigravity is signed in couldn't be kept on this machine");
    }
}

fn record_at(dir: &Path, signed_in: SignedIn, method: Method) -> anyhow::Result<()> {
    let text = signed_in.record(method);
    if std::fs::read_to_string(dir.join(RECORD)).is_ok_and(|was| was == text) {
        return Ok(());
    }
    write_in(dir, RECORD, &text)
}

/// Whether it's signed in, as its starts have said, before a restart too: agy is never started to ask (A11, A29).
/// Blocking.
fn signed_in() -> SignedIn {
    if let Some(known) = STATE.lock().standing.signed_in() {
        return known;
    }
    let installed = super::kinds::Kind::get("antigravity").is_some_and(super::kinds::Kind::available);
    let was = recorded_at(&kept_in(), kept().method, installed);
    STATE.lock().standing.restore(was)
}

fn recorded_at(dir: &Path, method: Method, installed: bool) -> SignedIn {
    SignedIn::recorded(std::fs::read_to_string(dir.join(RECORD)).ok().as_deref(), method, installed)
}

/// What a session's run has said of the account so far (A29).
pub struct Heard {
    since: Since,
    started: bool,
    refused: bool,
}

impl Heard {
    /// Of the run whose process `running` is held for.
    pub fn of(running: Option<&Running>) -> Heard {
        Heard { since: running.map(|r| r.0.since).unwrap_or_default(), started: false, refused: false }
    }

    /// Its session has opened (`ready`), and it has ended, or stays up, with the words `error`.
    pub fn look(&mut self, ready: bool, error: Option<&str>) {
        if ready && !self.started {
            self.started = true;
            said(Said::Started(self.since));
        }
        // A25: agy asked for a sign-in.
        if !self.refused && error == Some(wire::SIGN_IN_REQUIRED) {
            self.refused = true;
            said(Said::NeedsSignIn);
        }
    }
}

// ------------------------------------------------------------------------------------- operations

/// How long an operation may go on: until its time is over, or it's stopped.
struct Until {
    by: Instant,
    stop: rt::Shutdown,
}

/// Why one ended without what it was for.
enum Ended {
    /// Its person cancelled it, its redirect didn't reach agy, or another operation stopped it.
    Stopped,
    Failed(Failure),
}

impl Until {
    fn within(limit: Duration, stop: rt::Shutdown) -> Until {
        Until { by: kiln_seams::clock::later(Instant::now(), limit), stop }
    }

    async fn hold<T>(&self, work: impl Future<Output = T>) -> Result<T, Ended> {
        futures::select_biased! {
            () = self.stop.cancelled().fuse() => Err(Ended::Stopped),
            _ = rt::sleep_until(self.by).fuse() => Err(Ended::Failed(Failure::Late)),
            done = work.fuse() => Ok(done),
        }
    }
}

/// A sign-in, as its processes tell it what they come to.
struct SignIn<'a> {
    id: &'a str,
    kept: &'a Kept,
    codes: &'a queue::Receiver<String>,
}

impl SignIn<'_> {
    /// agy opened a session on the new sign-in: kiln keeps it from here on.
    async fn opened(&self) -> Result<(), Failure> {
        said(Said::SignedIn);
        keep(self.kept).await?;
        change(|a| a.opened(self.id));
        Ok(())
    }
}

/// Begins a sign-in, or joins the one under way: its id. It goes on by itself ([`follow`]).
fn sign_in(kept: Kept) -> Result<String, String> {
    if let Some(why) = kept.auth().issue() {
        return Err(why.to_owned());
    }
    let id = crate::util::new_id();
    let (codes, given) = queue::unbounded::<String>(&crate::memory::owners::CHANNELS);
    let stop = rt::Shutdown::new();
    {
        let mut s = STATE.lock();
        match s.account.begin(&id, kept.method, now_ms())? {
            Begun::Joined(under_way) => return Ok(under_way),
            Begun::New => {}
        }
        s.goes_on = true;
        s.signing = Some(Signing { id: id.clone(), stop: stop.clone(), codes });
    }
    NEWS.notify();
    let until = Until::within(account::SIGN_IN_TIMEOUT, stop);
    let flow = id.clone();
    drop(rt::spawn(async move {
        let done = signing_in(&SignIn { id: &flow, kept: &kept, codes: &given }, &until).await;
        let done = if until.stop.is_cancelled() { Err(Ended::Stopped) } else { done };
        if let Ok(models) = &done {
            note_models(models);
        }
        let mut s = STATE.lock();
        match &done {
            Ok(_) => s.account.finish(&flow, Ok(())),
            Err(Ended::Failed(why)) => s.account.finish(&flow, Err(why)),
            Err(Ended::Stopped) => {}
        }
        s.account.stopped();
        s.signing = None;
        drop(s);
        NEWS.notify();
    }));
    Ok(id)
}

/// What a sign-in runs (A26, A27; AUTH:331-372): the account's models, at its end.
async fn signing_in(sign_in: &SignIn<'_>, until: &Until) -> Result<Vec<Model>, Ended> {
    let mut place = None;
    for step in account::sign_in_steps(sign_in.kept.method) {
        match *step {
            Step::StopAll => {
                until.hold(stop_all()).await?;
                // Among the account's processes from here on: a sign-out over it waits for its end.
                let mut s = STATE.lock();
                if until.stop.is_cancelled() {
                    return Err(Ended::Stopped);
                }
                place = Some(s.place(until.stop.clone()));
            }
            Step::CodeLogin => {
                let Some(place) = &place else { continue };
                let mut own = Own::start(sign_in.kept, true, None, place).await.map_err(Ended::Failed)?;
                let done = code_login(&mut own, sign_in, until).await;
                own.close(false).await;
                done?;
            }
            Step::Helper { takes_links } => {
                let Some(place) = &place else { continue };
                let mut own = Own::start(sign_in.kept, false, None, place).await.map_err(Ended::Failed)?;
                change(|a| a.helper_started(sign_in.id, now_ms()));
                let mut helper = Helper::new(Task::Catalog { cwd: own.at() }, sign_in.kept.method, VERSION, takes_links);
                let (done, force) = drive(&mut own, &mut helper, until, Some(sign_in)).await;
                own.lost(Errand::SignIn { takes_links }, &done);
                own.close(force).await;
                return done;
            }
        }
    }
    Ok(Vec::new())
}

/// `agy acp --login` (A26; DRV:424-492): its link to the person, their code to it, and its exit.
async fn code_login(own: &mut Own, sign_in: &SignIn<'_>, until: &Until) -> Result<(), Ended> {
    let failed = |words: &str| Ended::Failed(Failure::Said(words.to_owned()));
    loop {
        match own.next(until, Some(sign_in.codes), None).await {
            Came::Lines(lines) => {
                for line in lines {
                    if let Some(url) = account::login_link(&String::from_utf8_lossy(&line)) {
                        change(|a| a.link(sign_in.id, url, Kind::Code)).map_err(|_| failed(account::BAD_LOGIN_LINK))?;
                    }
                }
            }
            Came::Code(code) => {
                let _ = own.p.stdin.send(format!("{code}\n").into_bytes()).await;
                own.p.stdin.close();
            }
            Came::Exit(Some(0)) => return Ok(()),
            Came::Exit(_) => return Err(failed(account::LOGIN_FAILED)),
            Came::Err(_) | Came::Due => {}
            Came::Over(ended) => return Err(ended),
        }
    }
}

/// A helper driven to its end: what it came to, and whether its process is stopped by force.
async fn drive(own: &mut Own, helper: &mut Helper, until: &Until, sign_in: Option<&SignIn<'_>>) -> (Result<Vec<Model>, Ended>, bool) {
    if until.stop.is_cancelled() {
        return (Err(Ended::Stopped), false);
    }
    let mut events = helper.start(now_ms());
    loop {
        for event in std::mem::take(&mut events) {
            match event {
                Event::Write(line) => {
                    let _ = own.p.stdin.send(line.into_bytes()).await;
                }
                Event::Initialized => {
                    if let Some(s) = sign_in {
                        change(|a| a.initialized(s.id, now_ms()));
                    }
                }
                Event::Link(url) => {
                    if let Some(s) = sign_in
                        && let Err(why) = change(|a| a.link(s.id, &url, Kind::Loopback))
                    {
                        return (Err(Ended::Failed(why)), false);
                    }
                }
                Event::Started { session } => {
                    own.session = Some(session);
                    if let Some(s) = sign_in
                        && let Err(why) = s.opened().await
                    {
                        return (Err(Ended::Failed(why)), false);
                    }
                    said(Said::Started(own.since));
                }
                Event::Done { result, force } => return (result.map_err(Ended::Failed), force),
            }
        }
        let hint = sign_in.and_then(|s| STATE.lock().account.hint_due(s.id));
        let due = [helper.due(), hint].into_iter().flatten().min().map(instant);
        events = match own.next(until, None, due).await {
            Came::Lines(lines) => {
                let now = now_ms();
                lines.iter().flat_map(|l| helper.stdout(&String::from_utf8_lossy(l), now)).collect()
            }
            Came::Err(chunk) => helper.stderr(&String::from_utf8_lossy(&chunk)),
            Came::Exit(code) => helper.ended(code),
            Came::Due => {
                let now = now_ms();
                if let Some(s) = sign_in {
                    change(|a| a.tick(s.id, now));
                }
                helper.tick(now)
            }
            Came::Code(_) => Vec::new(),
            Came::Over(ended) => return (Err(ended), false),
        };
    }
}

/// When Unix time `at_ms` is.
fn instant(at_ms: i64) -> Instant {
    let left = u64::try_from(at_ms.saturating_sub(now_ms())).unwrap_or_default();
    kiln_seams::clock::later(Instant::now(), Duration::from_millis(left))
}

/// Signs the account out (A30; AUTH:580-650), over a sign-in under way if there's one, or why it couldn't. Carried to
/// its end whether or not its asker waits for it.
pub async fn sign_out() -> Result<(), String> {
    {
        let mut s = STATE.lock();
        let over = s.account.sign_out()?;
        s.goes_on = false;
        if over.is_some() {
            s.stop_signing();
        }
    }
    NEWS.notify();
    let until = Until::within(account::SIGN_OUT_TIMEOUT, rt::Shutdown::new());
    let done = rt::spawn(async move {
        let done = signing_out(&until).await;
        change(Account::signed_out);
        done.map_err(|why| account::sign_out_words(&why))
    });
    done.await.unwrap_or_else(|_| Err(account::SIGN_OUT_FAILED.to_owned()))
}

async fn signing_out(until: &Until) -> Result<(), Failure> {
    let failure = |ended: Ended| match ended {
        Ended::Failed(why) => why,
        Ended::Stopped => Failure::Said(account::SIGN_OUT_FAILED.to_owned()),
    };
    until.hold(stop_all()).await.map_err(failure)?;
    let kept = rt::blocking(kept).await.unwrap_or_default();
    let place = STATE.lock().place(until.stop.clone());
    let mut own = Own::start(&kept, false, None, &place).await?;
    let mut helper = Helper::new(Task::Logout, kept.method, VERSION, false);
    let (done, force) = drive(&mut own, &mut helper, until, None).await;
    own.close(force).await;
    done.map_err(failure)?;
    // kiln's own key goes with it, or the next session would sign in again with it.
    let kept = keep(&Kept::default()).await;
    said(Said::SignedOut);
    kept
}

/// The account's models read anew, in a helper's session (A46): for a person who asked (DRV:663-711), and once kiln
/// has installed agy (PINST:139-185). One at a time, carried to its end whether or not its asker waits for it.
pub async fn refresh() -> Result<(), String> {
    refresh_with(None).await
}

/// [`refresh`] honoring an explicit `Spec::program` override when supplied (else falling back to the
/// last session's custom `Spec::program`, managed runtime, or `PATH`).
pub async fn refresh_with(program: Option<String>) -> Result<(), String> {
    static ONE: LazyLock<futures::lock::Mutex<()>> = LazyLock::new(Default::default);
    let done = rt::spawn(async move {
        let _one = ONE.lock().await;
        refreshing(program).await.map_err(|why| helper::refresh_words(&why))
    });
    done.await.unwrap_or_else(|_| Err(helper::refresh_words(&Failure::Late)))
}

async fn refreshing(program: Option<String>) -> Result<(), Failure> {
    let place = Running::enter().map_err(|why| Failure::Said(why.to_owned()))?;
    let until = Until::within(account::REFRESH_TIMEOUT, place.0.stop.clone());
    let kept = rt::blocking(kept).await.unwrap_or_default();
    let mut own = Own::start(&kept, false, program.as_deref(), &place).await?;
    let mut helper = Helper::new(Task::Catalog { cwd: own.at() }, kept.method, VERSION, false);
    let (done, force) = drive(&mut own, &mut helper, &until, None).await;
    own.lost(Errand::Refresh, &done);
    own.close(force).await;
    match done {
        Ok(models) => {
            note_models(&models);
            Ok(())
        }
        Err(Ended::Stopped) => Err(Failure::Said(account::IN_PROGRESS.to_owned())),
        Err(Ended::Failed(why)) => Err(why),
    }
}

fn note_models(models: &[Model]) {
    use super::model::ModelOption;
    if !lists_models() {
        return;
    }
    let listed: Vec<ModelOption> = models.iter().map(|m| ModelOption { id: m.id.clone(), label: m.name.clone(), efforts: m.levels.clone(), default: m.default, ..ModelOption::default() }).collect();
    super::kinds::note_models("antigravity", &listed);
}

// ------------------------------------------------------------------------------ one of its processes

/// One of the account's own processes: agy with no conversation, in a temp folder of its own.
struct Own {
    p: Duplex,
    run: RunDir,
    cwd: PathBuf,
    since: Since,
    /// The session a helper opened, whose files go after it (A35).
    session: Option<String>,
    out: Vec<u8>,
    scanned: usize,
    out_open: bool,
    err_open: bool,
    exit: Option<Option<i32>>,
}

/// How long what is left of its output is waited for once it has ended, as a session's is (`session`'s `Ev::Exit`).
const LAST_WORDS: Duration = Duration::from_millis(300);

/// What comes of one next.
enum Came {
    /// Whole lines of its stdout, their line breaks with them; the last it said may have none.
    Lines(Vec<Vec<u8>>),
    Err(Vec<u8>),
    /// It ended, and all it said has been read.
    Exit(Option<i32>),
    /// Its person's code for `--login`.
    Code(String),
    Due,
    Over(Ended),
}

impl Own {
    /// Started, in a new temp folder under `<state>/kiln/antigravity/tmp` (DRV:378-390, 424-454):
    /// `--login`, or its ACP server.
    async fn start(kept: &Kept, login: bool, program: Option<&str>, place: &Running) -> Result<Own, Failure> {
        let prefix = if login { account::LOGIN_CWD_PREFIX } else { account::SETUP_CWD_PREFIX };
        let made = rt::blocking(move || -> std::io::Result<PathBuf> {
            let root = agy_launch::tmp_root();
            agy_launch::private_dirs(&root).map_err(std::io::Error::other)?;
            agy_launch::temp_dir(&root, prefix)
        })
        .await;
        let cwd = made.ok().and_then(Result::ok).ok_or_else(|| Failure::Said(account::NO_WORKSPACE.to_owned()))?;
        match Own::spawn(kept, login, &cwd, program.map(str::to_owned), place).await {
            Ok((p, run)) => Ok(Own { p, run, cwd, since: place.0.since, session: None, out: Vec::new(), scanned: 0, out_open: true, err_open: true, exit: None }),
            Err(why) => {
                let _ = rt::blocking(move || std::fs::remove_dir_all(cwd)).await;
                Err(why)
            }
        }
    }

    async fn spawn(kept: &Kept, login: bool, cwd: &Path, program: Option<String>, place: &Running) -> Result<(Duplex, RunDir), Failure> {
        let ready = agy_launch::own(program, kept.clone(), login, cwd.to_string_lossy().into_owned(), place.clone()).await.map_err(|e| Failure::Said(format!("{e:#}")))?;
        let (mut command, run) = ready.process();
        crate::os::onto_work_cpus(&mut command);
        match crate::proc::spawn_duplex_in_pool(command, None).await {
            Ok(p) => Ok((p, run)),
            Err(e) => {
                run.remove().await;
                Err(if login { Failure::Said(account::LOGIN_UNSTARTED.to_owned()) } else { Failure::Transport(format!("{e:#}")) })
            }
        }
    }

    /// It ended so: its sign-in may be lost (A29).
    fn lost(&self, errand: Errand, done: &Result<Vec<Model>, Ended>) {
        if let Err(Ended::Failed(why)) = done
            && let Some(lost) = account::lost(errand, why, self.session.is_some())
        {
            said(lost);
        }
    }

    /// Its temp folder.
    fn at(&self) -> String {
        self.cwd.to_string_lossy().into_owned()
    }

    async fn next(&mut self, until: &Until, codes: Option<&queue::Receiver<String>>, due: Option<Instant>) -> Came {
        enum Ev {
            Over(Ended),
            Out(Option<Vec<u8>>),
            Err(Option<Vec<u8>>),
            Exit(Option<i32>),
            Code(String),
            Due,
        }
        loop {
            if !self.out_open
                && let Some(code) = self.exit
            {
                return Came::Exit(code);
            }
            let ev = futures::select_biased! {
                () = until.stop.cancelled().fuse() => Ev::Over(Ended::Stopped),
                _ = rt::sleep_until(until.by).fuse() => Ev::Over(Ended::Failed(Failure::Late)),
                chunk = pipe(&self.p.stdout, self.out_open).fuse() => Ev::Out(chunk),
                chunk = pipe(&self.p.stderr, self.err_open).fuse() => Ev::Err(chunk),
                code = exit_of(&mut self.p.exit, self.exit.is_none()).fuse() => Ev::Exit(code),
                code = given(codes).fuse() => Ev::Code(code),
                () = rt::due(due).fuse() => Ev::Due,
            };
            match ev {
                Ev::Over(ended) => return Came::Over(ended),
                Ev::Out(Some(chunk)) => {
                    self.out.extend_from_slice(&chunk);
                    let lines = whole_lines(&mut self.out, &mut self.scanned);
                    if !lines.is_empty() {
                        return Came::Lines(lines);
                    }
                }
                Ev::Out(None) => {
                    let last = self.last_lines();
                    if !last.is_empty() {
                        return Came::Lines(last);
                    }
                }
                Ev::Err(Some(chunk)) => return Came::Err(chunk),
                Ev::Err(None) => self.err_open = false,
                Ev::Exit(code) => {
                    self.exit = Some(code);
                    while let Ok(Ok(chunk)) = rt::timeout(LAST_WORDS, self.p.stdout.recv()).await {
                        self.out.extend_from_slice(&chunk);
                    }
                    let last = self.last_lines();
                    if !last.is_empty() {
                        return Came::Lines(last);
                    }
                }
                Ev::Code(code) => return Came::Code(code),
                Ev::Due => return Came::Due,
            }
        }
    }

    /// Its output is over: what is left of it, the last line's end missing or not.
    fn last_lines(&mut self) -> Vec<Vec<u8>> {
        self.out_open = false;
        let mut lines = whole_lines(&mut self.out, &mut self.scanned);
        self.scanned = 0;
        let rest = std::mem::take(&mut self.out);
        if !rest.is_empty() {
            lines.push(rest);
        }
        lines
    }

    /// Stopped where it hasn't ended, by force where A59 forces it; then its run folder, the files of the session it
    /// opened (A35) and its temp folder go (DRV:378-420).
    async fn close(mut self, force: bool) {
        if self.exit.is_none() {
            let why = if force { Stop::Forced } else { Stop::Close };
            agy_launch::stop(&mut self.p, why, ended_within(true)).await;
            let _ = rt::timeout(ended_within(false), &mut self.p.exit).await;
        }
        self.run.remove().await;
        let (cwd, session) = (self.cwd, self.session);
        let _ = rt::blocking(move || {
            if let Some(session) = session {
                forget_session(&agy_launch::profile(), &session, &cwd.to_string_lossy());
            }
            let _ = std::fs::remove_dir_all(cwd);
        })
        .await;
    }
}

async fn exit_of(exit: &mut futures::channel::oneshot::Receiver<Option<i32>>, running: bool) -> Option<i32> {
    if running { exit.await.ok().flatten() } else { std::future::pending().await }
}

async fn given(codes: Option<&queue::Receiver<String>>) -> String {
    if let Some(codes) = codes
        && let Ok(code) = codes.recv().await
    {
        return code;
    }
    std::future::pending().await
}

// ---------------------------------------------------------------------------- a helper's own files

/// Session `id`'s files under `profile`, deleted where the helper that ran in `cwd` provably owns them (A35; FILES:13-168).
/// Blocking.
fn forget_session(profile: &Profile, id: &str, cwd: &str) {
    let os = agy_launch::os();
    let Some(files) = SessionFiles::of(os, profile, id) else { return };
    let owned = match std::fs::read_to_string(files.meta()) {
        Ok(text) => files.owned(cwd, &Read::Meta(&text), real),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let root = real(&profile.dir);
            let database = root.and_then(|root| session_files::proven(os, &root, &files.database(), entry, real));
            let rows = database.and_then(|at| ownership(&at).ok()).unwrap_or_default();
            files.owned(cwd, &Read::Rows(&rows), real)
        }
        Err(_) => false,
    };
    if !owned {
        return;
    }
    for removal in files.removals() {
        let done = if removal.folder { std::fs::remove_dir_all(&removal.path) } else { std::fs::remove_file(&removal.path) };
        match done {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return,
            _ => {}
        }
    }
}

/// What agy's database at `at` says of whose the session is, read within A65's limits.
fn ownership(at: &str) -> rusqlite::Result<Vec<Vec<u8>>> {
    use rusqlite::{Connection, OpenFlags};
    let db = Connection::open_with_flags(at, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_millis(u64::from(session_files::BUSY_TIMEOUT_MS)))?;
    let mut rows = db.prepare(session_files::OWNERSHIP)?;
    rows.query_map([session_files::MAX_BLOB_BYTES], |row| row.get::<_, Vec<u8>>(0))?.collect()
}

fn real(path: &str) -> Option<String> {
    let real = std::fs::canonicalize(path).ok()?;
    Some(agy_launch::strip_windows_verbatim(&real.to_string_lossy()))
}

fn entry(path: &str) -> Entry {
    match std::fs::symlink_metadata(path) {
        Err(_) => Entry::Missing,
        Ok(m) if m.file_type().is_symlink() => Entry::Link,
        Ok(m) if m.is_file() => Entry::File,
        Ok(m) if m.is_dir() => Entry::Folder,
        Ok(_) => Entry::Other,
    }
}

// ------------------------------------------------------------------------------- a person's answer

/// A person's answer to sign-in `flow`'s link: a code goes to `--login`, a redirect to agy on the loopback (A26, A27).
fn respond(flow: &str, answer: &str) -> Result<(), String> {
    let reply = {
        let mut s = STATE.lock();
        let reply = s.account.answer(flow, answer, now_ms())?;
        if let (Reply::Code(code), Some(signing)) = (&reply, &s.signing)
            && signing.id == flow
        {
            let _ = signing.codes.try_send(code.clone());
        }
        reply
    };
    NEWS.notify();
    if let Reply::Forward(callback) = reply {
        let flow = flow.to_owned();
        drop(rt::spawn(async move {
            let taken = rt::blocking(move || forward(&callback)).await;
            if !matches!(taken, Ok(Ok(true))) {
                end(&flow, Account::undelivered);
            }
        }));
    }
    Ok(())
}

/// Ends sign-in `flow` as `how` does, where it's still under way: its processes stop.
fn end(flow: &str, how: impl FnOnce(&mut Account, &str) -> bool) {
    let mut s = STATE.lock();
    if how(&mut s.account, flow) {
        s.stop_signing();
    }
    drop(s);
    NEWS.notify();
}

fn cancel(flow: &str) -> Result<(), String> {
    let mut cancelled = Ok(());
    end(flow, |account, flow| {
        cancelled = account.cancel(flow);
        cancelled.is_ok()
    });
    cancelled.map_err(str::to_owned)
}

/// A pasted redirect forwarded to agy's listener on this machine: whether agy took it (A27; CB:64-113). One request on a
/// connection of its own, with no proxy, within its 10 s. Blocking.
fn forward(callback: &Callback) -> std::io::Result<bool> {
    use std::io::{Read as _, Write as _};
    let by = kiln_seams::clock::later(Instant::now(), account::FORWARD_TIMEOUT);
    let left = || by.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).ok_or(std::io::ErrorKind::TimedOut);
    let to = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, callback.port));
    let mut agy = std::net::TcpStream::connect_timeout(&to, left()?)?;
    agy.set_write_timeout(Some(left()?))?;
    agy.write_all(callback.request().as_bytes())?;
    let (mut answer, mut chunk) = (Vec::new(), [0u8; 4096]);
    loop {
        agy.set_read_timeout(Some(left()?))?;
        let n = agy.read(&mut chunk)?;
        answer.extend_from_slice(chunk.get(..n).unwrap_or_default());
        if let Some(taken) = account::taken(&answer, n == 0) {
            return Ok(taken);
        }
    }
}

/// Sign-in `flow` as it stands, once it has changed past `seen` or ended, or the asker's wait is half over.
async fn follow(flow: &str, seen: u64) -> Result<Shown, String> {
    let by = kiln_seams::clock::later(Instant::now(), crate::hub::COMMAND_WITHIN / 2);
    loop {
        let news = NEWS.listen();
        let shown = STATE.lock().account.shown(flow).ok_or(account::NOT_ACTIVE)?;
        if shown.revision > seen || shown.phase.ended() || Instant::now() >= by {
            return Ok(shown);
        }
        futures::select_biased! {
            () = news.fuse() => {}
            _ = rt::sleep_until(by).fuse() => {}
        }
    }
}

// ------------------------------------------------------------------------- asked, and the operations

/// What a machine is asked of its Antigravity account (`ServerMsg::HarnessAccount`, JSON). Never shown: it may carry a
/// key or a code.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    /// How it stands (A11, A29).
    Status,
    /// A sign-in begun, with `method` (agy's own id of it) and what that takes; or the one under way joined.
    SignIn {
        method: String,
        #[serde(default)]
        key: String,
        #[serde(default)]
        project: String,
        #[serde(default)]
        location: String,
    },
    /// Sign-in `flow`, once it has changed past `seen`.
    Follow { flow: String, seen: u64 },
    /// Its person's answer to its link.
    Answer { flow: String, text: String },
    Cancel { flow: String },
    SignOut,
    /// Its models read anew (A46).
    Refresh,
}

/// The answer (`AgentMsg::Answer`'s JSON): how the account or the sign-in stands, or why not.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Shown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// How the account stands.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    /// agy's own id of its sign-in method.
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub signed_in: SignedIn,
}

/// This machine's answer to `ask`, in the process that runs its sessions.
pub async fn answer(ask: Ask) -> Answer {
    let flow = |shown: Shown| Answer { flow: Some(shown), ..Answer::default() };
    let shown = |id: &str| STATE.lock().account.shown(id).ok_or_else(|| account::NOT_ACTIVE.to_owned());
    let done = match ask {
        Ask::Status => Ok(Answer { status: Some(status().await), ..Answer::default() }),
        Ask::SignIn { method, key, project, location } => match Method::parse(&method) {
            Some(method) => sign_in(Kept::new(method, &key, &project, &location)).and_then(|id| shown(&id)).map(flow),
            None => Err(format!("Antigravity has no sign-in method {method:?}")),
        },
        Ask::Follow { flow: id, seen } => follow(&id, seen).await.map(flow),
        Ask::Answer { flow: id, text } => respond(&id, &text).and_then(|()| shown(&id)).map(flow),
        Ask::Cancel { flow: id } => cancel(&id).and_then(|()| shown(&id)).map(flow),
        Ask::SignOut => sign_out().await.map(|()| Answer::default()),
        Ask::Refresh => refresh().await.map(|()| Answer::default()),
    };
    done.unwrap_or_else(|why| Answer { error: Some(why), ..Answer::default() })
}

async fn status() -> Status {
    let (kept, signed_in) = rt::blocking(|| (kept(), signed_in())).await.unwrap_or_default();
    Status { method: kept.method.id().to_owned(), project: kept.project().map(str::to_owned), signed_in }
}

/// `ask` of machine `target` (`local`, or `agent:<name>`), answered within `wait`; its error is the machine's own words.
pub async fn ask(hub: &crate::hub::Hub, target: &str, ask: Ask, wait: Duration) -> anyhow::Result<Answer> {
    let answered = match target.strip_prefix("agent:").unwrap_or(target) {
        "local" => answer(ask).await,
        machine => {
            let json = serde_json::to_string(&ask)?;
            let asked = hub.ask_speaking::<Answer>(machine, crate::proto::feature::HARNESS_ACCOUNT, wait, move |req| crate::proto::ServerMsg::HarnessAccount { req, json }).await?;
            let Some(answered) = asked else { anyhow::bail!("{}'s kiln doesn't sign Antigravity in yet: upgrade it (System → Updates)", hub.shown(machine)) };
            answered.ok_or_else(|| anyhow::anyhow!("{} answered nothing", hub.shown(machine)))?
        }
    };
    match answered.error {
        Some(why) => Err(anyhow::Error::msg(why)),
        None => Ok(answered),
    }
}

/// A machine's harness's models, read anew.
pub fn list_ops() -> Vec<Op> {
    vec![Op {
        name: "harnesses.models.refresh",
        summary: "Read a harness's models again on a machine: `harness` (antigravity: Google's agy CLI, started for it on its private profile with no conversation, so what its account may use and each model's thinking levels are learned as a session learns them), `target` (a machine's name, or local for the server). Answers once they're read, within 90 s; the machine's list is then the new one.",
        read_only: false,
        destructive: false,
        input: Input::of::<input::Models>(),
        route: |v| Ok((Verb::POST, path(&["api", "harness", "models", &text(v, "harness")?]))),
        run: |cx, v| Box::pin(async move { refresh_on(&cx, &text(&v, "harness")?, &text(&v, "target")?).await }),
    }]
}

async fn refresh_on(cx: &Cx, harness: &str, target: &str) -> Out {
    if harness != "antigravity" {
        return Err((StatusCode::CONFLICT, format!("kiln reads {harness}'s models from its sessions alone")));
    }
    let target = match target.strip_prefix("agent:").unwrap_or(target) {
        "local" => "local".to_owned(),
        m => format!("agent:{}", cx.hub.machine_named(m).unwrap_or_else(|| m.to_owned())),
    };
    super::lineage::may_run_on(&cx.caller, &target, "read its harnesses' models")?;
    let wait = account::REFRESH_TIMEOUT.saturating_add(crate::hub::COMMAND_WITHIN);
    match ask(&cx.hub, &target, Ask::Refresh, wait).await {
        Ok(_) => Ok(serde_json::json!({ "harness": harness, "target": target })),
        Err(why) => Err((StatusCode::CONFLICT, format!("{why:#}"))),
    }
}

pub mod input {
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct Models {
        /// The harness: `antigravity` (Google's agy CLI).
        pub harness: String,
        /// The machine: its name (`local` for the server).
        pub target: String,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use crate::harness::session::Isolation;

    #[test]
    fn rt3_method_of_in_isolates_per_person_and_never_falls_back_to_host_kept() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let homes = dir.path().join("homes");
        let u1_spec = Spec {
            kind: "antigravity".into(),
            isolation: Some(Isolation { person: Some("user:u1".into()), ..Isolation::microvm() }),
            ..Spec::default()
        };
        let u2_spec = Spec {
            kind: "antigravity".into(),
            isolation: Some(Isolation { person: Some("user:u2".into()), ..Isolation::microvm() }),
            ..Spec::default()
        };
        let u1_env = super::super::isolated::home::host_env_for(&homes, &u1_spec).ok_or_else(|| anyhow::anyhow!("u1 host_env_for"))?;
        let u1_state = u1_env.iter().rev().find(|(k, _)| k == "XDG_STATE_HOME").map(|(_, v)| PathBuf::from(v)).ok_or_else(|| anyhow::anyhow!("u1 XDG_STATE_HOME"))?;
        let u1_dir = u1_state.join("kiln").join("antigravity-account");
        write_in(&u1_dir, KEPT, &Kept::new(Method::OauthBusiness, "", "proj-u1", "us-central1").text())?;

        assert_eq!(method_of_in(&u1_spec, Some(&homes)).as_deref(), Some("oauth-business"));
        assert_eq!(method_of_in(&u2_spec, Some(&homes)).as_deref(), Some("oauth-personal"), "u2 without sign-in.json must use default, never u1 or host");
        assert_eq!(method_of_in(&u1_spec, None).as_deref(), Some("oauth-personal"), "isolated spec with no homes root must use default, never host kept()");

        let container_spec = Spec { kind: "antigravity".into(), container: Some(crate::harness::session::InContainer { image: "img".into() }), ..Spec::default() };
        assert_eq!(method_of_in(&container_spec, Some(&homes)), None);
        Ok(())
    }
}
