//! A session going on on another machine from the server's store (`docs/conversations.md`,
//! "Resuming on another machine"): its machine is gone, so the package a move makes there
//! (`harness::moving`) is made here instead, from what the store kept: what the session is, its
//! state, its timeline, and its harness's own record of the conversation.

use super::store::Store;
use crate::harness::core::MAX_EVENTS;
use crate::harness::kinds::{Kind, Protocol};
use crate::harness::model::{Body, Event, State};
use crate::harness::moving::{self, Carry, Package};
use crate::harness::session::{Info, Spec};

/// Lines of a record read from the store at once.
const PAGE: usize = 4096;
/// Events read at once looking for the ids of the messages a session was sent.
const IDS_PAGE: usize = 1000;
/// Most events looked at for them (a session sent few messages among very many events carries
/// fewer).
const IDS_LOOK_MAX: usize = 200_000;

/// Every line the store has of `session`'s record from `source`, in order.
fn lines_of(store: &Store, session: &str, source: &str) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    loop {
        let from = out.len() as u64;
        let page = store.record_committed(session, source, from, PAGE)?;
        let n = page.len();
        for (i, (num, line)) in page.into_iter().enumerate() {
            // Numbered from 0 without gaps: a gap is a line the store never got.
            if num != from + i as u64 {
                anyhow::bail!("the store's copy of {source} is missing line {}", from + i as u64);
            }
            out.push(line);
        }
        if n < PAGE {
            return Ok(out);
        }
    }
}

/// The ids of the newest messages `session` was sent, as the store's timeline of it shows them (at
/// most [`crate::harness::inbox::KEEP`]), the oldest of them first: what its inbox took, as near as
/// the server knows (the machine it was on is gone, and its inbox with it). Blocking.
fn sent_ids(store: &Store, session: &str) -> anyhow::Result<Vec<String>> {
    let most = usize::try_from(crate::harness::inbox::KEEP).unwrap_or(usize::MAX);
    let (mut ids, mut before, mut looked) = (Vec::new(), None, 0usize);
    while ids.len() < most && looked < IDS_LOOK_MAX {
        let page = store.events_committed(session, before, IDS_PAGE)?;
        let Some(first) = page.first() else { break };
        before = Some(first.seq);
        looked = looked.saturating_add(page.len());
        for row in page.iter().rev().filter(|r| r.kind == "user") {
            if ids.len() >= most {
                break;
            }
            if let Ok(Event { body: Body::User { client_id: Some(id), .. }, .. }) = serde_json::from_str::<Event>(&row.body) {
                ids.push(id);
            }
        }
        if page.len() < IDS_PAGE {
            break;
        }
    }
    ids.reverse();
    Ok(ids)
}

/// The harness's record of `session` as the harness on the machine it goes to takes it; `events`,
/// kiln's timeline, for a harness whose own record kiln doesn't keep.
fn carry(store: &Store, session: &str, kind: &Kind, harness_session: Option<&str>, events: &[Event], note: &str, in_place: bool) -> anyhow::Result<Carry> {
    // Resumed in place (a crashed session, on its own machine): the harness's own record of the
    // conversation is there, so every harness that keeps one goes on natively by its id; an ACP
    // agent has the words too, for when it turns out not to load sessions (Ada, 2026-11-13).
    if in_place
        && let Some(own) = harness_session.filter(|h| !h.is_empty())
        && kind.protocol != Protocol::Terminal
    {
        let words = match (kind.protocol, moving::words(events, note)) {
            (Protocol::Acp(_), Carry::Words { text }) => Some(text),
            _ => None,
        };
        return Ok(Carry::Native { session: own.to_owned(), words });
    }
    if matches!(kind.protocol, Protocol::Acp(_) | Protocol::PiRpc) {
        return Ok(moving::words(events, note));
    }
    let Some(own) = harness_session.filter(|h| !h.is_empty()) else {
        anyhow::ensure!(kind.protocol != Protocol::Terminal, "{} has no recoverable provider session", kind.name);
        return Ok(Carry::Nothing);
    };
    match kind.protocol {
        Protocol::ClaudeStreamJson => {
            let lines = lines_of(store, session, own)?;
            if lines.is_empty() {
                anyhow::bail!("the server has no copy of Claude Code's record of this conversation (its machine never sent it)");
            }
            Ok(Carry::ClaudeLines { session: own.to_owned(), lines })
        }
        Protocol::CodexAppServer => {
            let mut files = Vec::new();
            for m in store.marks_committed(session)? {
                files.push(lines_of(store, session, &m.source)?);
            }
            let conv = crate::harness::handoff::codex_of_lines(&files, own).ok_or_else(|| anyhow::anyhow!("the server has no copy of Codex's record of this thread (its machine never sent it)"))?;
            Ok(Carry::Seed { items: crate::harness::handoff::to_codex(&conv, Some(&format!("<kiln_handoff>\n{note}\n</kiln_handoff>"))) })
        }
        Protocol::Acp(_) | Protocol::PiRpc => Ok(moving::words(events, note)),
        Protocol::Terminal => anyhow::bail!("{}'s sessions can't go on on another machine yet", kind.name),
    }
}

/// The package for session `id`, to go on on another machine, in folder `cwd` (the one it worked in
/// when None), made from what `store` kept. `from` names the machine it was on; `shown`, the names
/// people see of that machine and the one it goes to, for what the conversation is told. Blocking.
pub fn package(store: &Store, id: &str, from: &str, cwd: Option<&str>, shown: (&str, &str)) -> anyhow::Result<Package> {
    package_for(store, id, from, cwd, shown, false)
}

/// [`package`], `in_place` when it goes on on the machine it was on (a crashed session resumed
/// there): natively, from its harness's own record there ([`Carry::Native`]).
pub fn package_for(store: &Store, id: &str, from: &str, cwd: Option<&str>, shown: (&str, &str), in_place: bool) -> anyhow::Result<Package> {
    package_for_in(store, None, id, from, cwd, shown, in_place)
}

#[derive(Clone, Copy)]
enum ResumeMode {
    Carry { in_place: bool },
    Elected { in_place: bool },
}

/// [`package_for`], additionally checking `state_dir`'s durable close tombstones
/// (`closed-sessions.log`, `convo-raft/archive/<gid>.json`, `convo-raft/pending-closes.json`)
/// so crash recovery and manual restarts can never resurrect a closed session.
pub(crate) fn package_for_in(
    store: &Store,
    state_dir: Option<&std::path::Path>,
    id: &str,
    from: &str,
    cwd: Option<&str>,
    shown: (&str, &str),
    in_place: bool,
) -> anyhow::Result<Package> {
    build_package(store, state_dir, id, from, cwd, shown, ResumeMode::Carry { in_place })?.map(|(p, _)| p).ok_or_else(|| anyhow::anyhow!("session was closed"))
}

/// The inbox already lives at the destination. Recover the provider without re-importing messages.
/// Preserves `in_place = true` when resuming on the same machine so `Carry::Native` succeeds cleanly.
#[cfg(test)]
pub(crate) fn after_election(store: &Store, state_dir: Option<&std::path::Path>, id: &str, node: &str) -> anyhow::Result<Option<(Package, Option<String>)>> {
    after_election_for(store, state_dir, id, node, false)
}

/// [`after_election`], accepting an explicit same-machine hint (e.g. from Raft `previous_owner`)
/// alongside `Info::target` so native same-machine recovery works even before `Info::target` was rewritten.
pub(crate) fn after_election_for(store: &Store, state_dir: Option<&std::path::Path>, id: &str, node: &str, hint_in_place: bool) -> anyhow::Result<Option<(Package, Option<String>)>> {
    build_package(store, state_dir, id, node, None, (node, node), ResumeMode::Elected { in_place: hint_in_place })
}

/// Fast read-only check of file-based anti-resurrection layers under `state_dir`:
/// `closed-sessions.log`, `convo-raft/archive/<gid>.json`, `convo-raft/pending-closes.json`,
/// and direct `archive/` / `pending-closes.json` when `state_dir` is itself a WAL directory.
pub(crate) fn has_disk_tombstone_files(state_dir: &std::path::Path, id: &str) -> bool {
    crate::bluegreen::is_closed_tombstone(state_dir, id)
        || crate::convo::raft::has_durable_close_on_disk(&state_dir.join("convo-raft"), id)
        || crate::convo::raft::has_durable_close_on_disk(state_dir, id)
}

/// Bulk-load session IDs from `closed-sessions.log` and `pending-closes.json` under `state_dir`
/// in a single pass (used for startup tombstone cache warmup and batch inventory filtering).
pub(crate) fn load_disk_tombstone_ids(state_dir: &std::path::Path) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    let log_path = state_dir.join("closed-sessions.log");
    if log_path.exists() {
        let _shared_lock = std::fs::File::open(state_dir.join("closed-sessions.lock")).ok().inspect(|lf| {
            let _ = lf.lock_shared();
        });
        if let Ok(text) = std::fs::read_to_string(&log_path) {
            for line in text.lines() {
                if let Some(id) = line.split_whitespace().next().filter(|s| !s.is_empty()) {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    for pending in [state_dir.join("convo-raft").join("pending-closes.json"), state_dir.join("pending-closes.json")] {
        if let Ok(bytes) = std::fs::read(&pending)
            && let Ok(map) = serde_json::from_slice::<std::collections::BTreeMap<String, i64>>(&bytes)
        {
            ids.extend(map.into_keys());
        }
    }
    ids
}

/// Batch 4-layer anti-resurrection check for `HarnessInventory`: syncs `store` at most ONCE,
/// parses `closed-sessions.log` and `pending-closes.json` at most ONCE, checks `archive/<gid>.json`
/// and `store.is_closed_committed`, and queues any missing `Row::Closed` backfills in a single put
/// without N× `store.sync()` WAL amplification (Blocker #11).
pub(crate) fn filter_durably_closed_batch(
    store: Option<&Store>,
    state_dir: &std::path::Path,
    ids: &[String],
) -> anyhow::Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let bulk_disk = load_disk_tombstone_ids(state_dir);
    let raft_archive = state_dir.join("convo-raft").join("archive");
    let direct_archive = state_dir.join("archive");
    let synced = store.map(|st| st.sync()).transpose().is_ok();
    let mut closed = Vec::new();
    let mut backfill = Vec::new();
    let now = crate::util::now_ms();
    for id in ids {
        let gid = crate::convo::raft::group_id(id);
        let archive_name = format!("{gid:032x}.json");
        let on_disk = bulk_disk.contains(id)
            || raft_archive.join(&archive_name).is_file()
            || direct_archive.join(&archive_name).is_file();
        if on_disk {
            closed.push(id.clone());
            if let Some(st) = store
                && !st.is_closed_committed(id).unwrap_or(false)
            {
                backfill.push(super::rows::Row::Closed { session: id.clone(), at: now });
            }
            continue;
        }
        if let Some(st) = store {
            let in_store = if synced {
                st.is_closed_committed(id)?
            } else {
                st.is_closed_committed(id)? || st.is_closed(id)?
            };
            if in_store {
                closed.push(id.clone());
            }
        }
    }
    if !backfill.is_empty()
        && let Some(st) = store
    {
        st.put(backfill);
    }
    Ok(closed)
}

/// 4-layer anti-resurrection tombstone check for `id` given `store` and optional `state_dir`:
/// (1) Turso `closed_sessions`, (2) `archive/<gid>.json`, (3) `pending-closes.json`, (4) `closed-sessions.log`.
/// Never fails open: any file tombstone returns `Ok(true)` even if best-effort `store.sync()` fails;
/// store read errors propagate as `Err` so callers fail closed.
pub(crate) fn is_durably_closed_on_disk(store: &Store, state_dir: Option<&std::path::Path>, id: &str) -> anyhow::Result<bool> {
    if let Some(dir) = state_dir
        && has_disk_tombstone_files(dir, id)
    {
        if !store.is_closed_committed(id).unwrap_or(false) {
            store.put(vec![super::rows::Row::Closed { session: id.to_owned(), at: crate::util::now_ms() }]);
            if let Err(e) = store.sync() {
                tracing::warn!(session = %id, error = %format!("{e:#}"), "failed to backfill Row::Closed into conversation store; treating session as durably closed from disk tombstone");
            }
        }
        return Ok(true);
    }
    Ok(store.is_closed_committed(id)? || store.is_closed(id)?)
}

fn build_package(
    store: &Store,
    state_dir: Option<&std::path::Path>,
    id: &str,
    from: &str,
    cwd: Option<&str>,
    shown: (&str, &str),
    mode: ResumeMode,
) -> anyhow::Result<Option<(Package, Option<String>)>> {
    let elected = matches!(mode, ResumeMode::Elected { .. });
    // Check file-based tombstones before syncing so disk-tombstoned sessions are refused even if
    // the store writer is transiently busy, then sync once and fail closed on any store error.
    if let Some(dir) = state_dir
        && has_disk_tombstone_files(dir, id)
    {
        let _ = is_durably_closed_on_disk(store, Some(dir), id);
        return Ok(None);
    }
    // Ensure queued writes are committed once, then run all large transcript/event reads on the
    // concurrent `TursoRead` thread so resuming a huge conversation never stalls the writer.
    store.sync()?;
    if is_durably_closed_on_disk(store, state_dir, id)? {
        return Ok(None);
    }
    let kept = store.kept_committed(id, MAX_EVENTS)?.ok_or_else(|| anyhow::anyhow!("the server's store has nothing of this session"))?;
    if kept.closed_at.is_some() { return Ok(None); }
    let info: Info = serde_json::from_str(kept.info.as_deref().ok_or_else(|| anyhow::anyhow!("missing session information"))?)?;
    let in_place = match mode {
        ResumeMode::Carry { in_place } => in_place,
        ResumeMode::Elected { in_place: hint } => {
            let origin = info.target.trim();
            let target_machine = origin.strip_prefix("agent:").unwrap_or(origin);
            let same_by_target = !target_machine.is_empty() && target_machine == from;
            hint || same_by_target
        }
    };
    let state: State = match kept.state.as_deref() {
        Some(raw) => serde_json::from_str(raw)?,
        None if !elected => State::default(),
        None => anyhow::bail!("the session has no committed provider state"),
    };
    anyhow::ensure!(
        !state.view.as_ref().is_some_and(|view| !view.deferred.is_empty()),
        "the server's store has an incomplete state view; resuming requires the owner's full state record"
    );
    let events: Vec<Event> = kept.events.iter().map(|e| serde_json::from_str(&e.body)).collect::<Result<_,_>>()?;
    let kind = Kind::get(&info.kind).ok_or_else(|| anyhow::anyhow!("an unknown harness: {}", info.kind))?;
    let from_cwd = if state.cwd.is_empty() { info.cwd.clone() } else { state.cwd.clone() };
    let goes_on_in = cwd.map(str::trim).filter(|c| !c.is_empty()).map_or_else(|| from_cwd.clone(), str::to_owned);
    let own = state.harness_session.clone().or_else(|| info.harness_session.clone());
    let (from_shown, to_shown) = shown;
    let note = if in_place {
        format!("This conversation went on on {to_shown} after its agent's process there was lost: it was kept on the kiln server.")
    } else {
        format!("This conversation went on from {from_shown} (where it worked in {from_cwd}), which is gone, to {to_shown} (it works in {goes_on_in} now). It was kept on the kiln server.")
    };
    if elected && own.is_none() && matches!(kind.protocol, Protocol::ClaudeStreamJson | Protocol::CodexAppServer) {
        anyhow::ensure!(!events.iter().any(|e| matches!(e.body, Body::User { .. } | Body::Assistant { .. })),
            "the committed conversation has provider turns but no native session identity");
    }
    let carry = carry(store, id, kind, own.as_deref(), &events, &note, in_place)?;
    // What starts it there: its settings as last chosen. Its environment, where its person chose one, is kiln's
    // to open again for it (`registry::resume_on`, docs/agents.md "Environments"); else it's the machine's it goes
    // to, as it was the machine's it ran on.
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    let restrictions = info.recovery.as_deref().cloned().unwrap_or_default();
    let spec = Spec {
        start_request: info.start_request.clone(),
        egress_ceiling: restrictions.egress_ceiling,
        volumes: restrictions.volumes,
        opener: restrictions.opener,
        kind: kind.id.to_owned(),
        name: non_empty(&info.name),
        model: non_empty(&state.model),
        mode: non_empty(&state.mode),
        effort: non_empty(&state.effort),
        reach: state.reach.clone(),
        // Who started it, and the plan run it works for, go along; so does a ceiling it had.
        parent: info.parent.clone(),
        plan_run: info.plan_run.clone(),
        allow_bypass: !info.no_bypass,
        // How much its launcher let it do goes along as given, never the mode it works in now: an agent never raises its
        // own permission by moving (the person's rule, 2026-11-18; docs/agentic.md W6).
        launched: Some(crate::harness::lineage::launched(&info)),
        // Held as it was: one in a microVM goes on in a microVM of its own, from its image and for its
        // person, never as a process on its machine (kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5).
        // Its Agentfile's text, a person's own, is kiln's to read again (`registry::resume_on`).
        isolation: info.isolation.clone(),
        container: info.container.clone(),
        workspace: info.workspace.clone(),
        helper: info.helper.clone(),
        experiment: info.experiment.clone(),
        variant_of: info.variant_of.clone(),
        subagent: info.subagent,
        speed: non_empty(&state.speed),
        max_subagents: state.max_subagents,

        ..Spec::default()
    };
    let mut pkg = moving::pack(id, spec, &goes_on_in, from, &from_cwd, carry, events, state);
    if elected { return Ok(Some((pkg, info.agentenv.map(|e| e.id)))); }
    // The messages it was sent go with it, so one sent again after it goes on is answered there.
    let timeline = sent_ids(store, id).unwrap_or_else(|e| {
        tracing::warn!(target: "kiln.sends", event = "carry_failed", session = %id, error = %format!("{e:#}"), "the ids of the messages a session was sent couldn't be read from the store: those its timeline shows go with it");
        Vec::new()
    });
    // What its inbox took and still held, as the store's copy of it has them (each runner's inbox is fed with its
    // conversation, Ada, 2026-11-20): its ids beside the timeline's, digests and all, so a message its machine took that
    // never reached the timeline is still its repeat where it goes; and what waited in its journal goes again there.
    let (kept, waiting) = crate::harness::inbox::carried_from(store, id).unwrap_or_else(|e| {
        tracing::warn!(target: "kiln.sends", event = "carry_inbox_failed", session = %id, error = %format!("{e:#}"), "a session's inbox couldn't be read from the store's copy: the ids its timeline shows go with it, and nothing that waited");
        (Vec::new(), Vec::new())
    });
    let held: std::collections::HashSet<&str> = waiting.iter().map(|p| p.lease.message.as_str()).collect();
    let mut ids: Vec<(String, String)> = timeline.into_iter().filter(|m| !held.contains(m.as_str())).map(|m| (m, String::new())).collect();
    for (message, digest) in kept {
        match ids.iter_mut().find(|(m, _)| *m == message) {
            Some(known) => known.1 = digest,
            None => ids.push((message, digest)),
        }
    }
    let past = ids.len().saturating_sub(usize::try_from(crate::harness::inbox::KEEP).unwrap_or(usize::MAX));
    let ids: Vec<(String, String)> = ids.into_iter().skip(past).collect();
    (pkg.inbox, pkg.inbox_digests) = crate::harness::host::split_kept(ids);
    pkg.waiting = waiting.into_iter().filter_map(|p| Some(moving::Waiting { command: p.current_command()?.clone(), sender: p.lease.peer.clone(), status: p.status.clone() })).collect();
    Ok(Some((pkg, None)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convo::rows::{RecordRow, Row};
    use crate::harness::core::Update;
    use crate::harness::model::Body;

    /// What a session is, as kiln makes it from a spec.
    fn info(kind: &str, own: Option<&str>) -> anyhow::Result<Info> {
        let spec = crate::harness::session::Spec { kind: kind.into(), cwd: Some("/work/parser".into()), name: Some("the parser".into()), ..Default::default() };
        let mut i = crate::harness::host::refusal("s1", &spec, "").into_iter().find_map(|u| if let Update::Open { info, .. } = u { Some(*info) } else { None }).ok_or_else(|| anyhow::anyhow!("no info"))?;
        i.harness_session = own.map(str::to_owned);
        i.exit = None;
        Ok(i)
    }

    #[test]
    fn a_claude_session_is_packed_from_the_store_with_its_transcript_and_timeline() -> anyhow::Result<()> {
        let (_d, store) = crate::convo::store::scratch()?;
        store.send("s1", &Update::Open { info: Box::new(info("claude", Some("cc-1"))?), since: None });
        store.send("s1", &Update::State { state: Box::new(State { harness_session: Some("cc-1".into()), model: "opus".into(), epoch: 2, ..State::default() }) });
        store.send("s1", &Update::Events { events: vec![Event { id: "m1".into(), seq: 1, at: 5, parent: None, by: None, body: Body::Assistant { text: "done".into(), streaming: false } }] });
        let line = |n: u64, l: &str| Row::Record(Box::new(RecordRow { session: "s1".into(), source: "cc-1".into(), n, end: (n + 1) * 10, line: l.into(), kept: None }));
        store.put(vec![line(0, "{\"a\":1}"), line(1, "{\"b\":2}")]);
        store.sync()?;
        let pkg = package(&store, "s1", "gone-box", None, ("gone-box", "here"))?;
        assert_eq!(pkg.id, "s1");
        assert_eq!(pkg.spec.kind, "claude");
        assert_eq!(pkg.spec.cwd.as_deref(), Some("/work/parser"));
        assert_eq!(pkg.spec.resume.as_deref(), Some("cc-1"));
        assert_eq!(pkg.spec.model.as_deref(), Some("opus"));
        assert_eq!(pkg.carry, Carry::ClaudeLines { session: "cc-1".into(), lines: vec!["{\"a\":1}".into(), "{\"b\":2}".into()] });
        assert_eq!(pkg.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["m1"]);
        // Its epoch as it was: the machine it goes to counts one more as it takes it.
        assert_eq!(pkg.state.epoch, 2);
        // Another folder there, if asked.
        assert_eq!(package(&store, "s1", "gone-box", Some("/elsewhere"), ("gone-box", "here"))?.spec.cwd.as_deref(), Some("/elsewhere"));
        Ok(())
    }

    /// Ada, 2026-11-20: a session resumed from the server's store carries the store's copy of its inbox (each runner's
    /// is fed with its conversation): the ids its machine took, digests and all, beside its timeline's; and what still
    /// waited in its journal, which goes again where it goes, its id left out of the ids so it's taken there.
    #[test]
    fn a_resumed_session_carries_the_stores_copy_of_its_inbox() -> anyhow::Result<()> {
        use kiln_seams::records::{Records, Tx, Write};
        crate::rt::block_on(async {
            let (_d, store) = crate::convo::store::scratch()?;
            store.send("s1", &Update::Open { info: Box::new(info("claude", Some("cc-1"))?), since: None });
            store.send("s1", &Update::State { state: Box::new(State { harness_session: Some("cc-1".into()), epoch: 2, ..State::default() }) });
            // Claude Code's record of it, as its machine sent it: what a resume from the store goes on from.
            store.put(vec![Row::Record(Box::new(RecordRow { session: "s1".into(), source: "cc-1".into(), n: 0, end: 10, line: "{\"a\":1}".into(), kept: None }))]);
            store.sync()?;
            let inbox = crate::convo::inbox::InboxRecords::new(crate::convo::inbox::Source::Store(store.clone()), crate::harness::inbox::FAMILIES, None);
            let put = |family: &str, key: &str, value: Vec<u8>| Write::Put { family: family.into(), key: key.as_bytes().to_vec(), value };
            let kept = serde_json::to_vec(&serde_json::json!({"epoch": 2, "at": 5, "digest": "d-took"}))?;
            let mut held = crate::harness::inbox::Pending::new(
                crate::harness::admission::Lease { message: "w1".into(), peer: "agent:a1".into(), epoch: 2, bytes: 10, stage: crate::harness::admission::Stage::Waiting, token: None, handoff: None },
                crate::harness::model::Command::Send { id: "w1".into(), text: "still waiting".into(), mode: crate::harness::model::SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: None },
            );
            held.origin = crate::harness::inbox::Origin::Routed;
            inbox.commit(Tx { conds: Vec::new(), writes: vec![put("inbox", "s1/took", kept.clone()), put("inbox", "s1/w1", kept), put("inbox-pending", "s1/w1", serde_json::to_vec(&held)?)] }).await?;
            let pkg = package(&store, "s1", "gone-box", None, ("gone-box", "here"))?;
            let ids: Vec<(String, String)> = pkg.inbox.iter().cloned().zip(pkg.inbox_digests.iter().cloned().chain(std::iter::repeat(String::new()))).collect();
            anyhow::ensure!(ids.contains(&("took".to_owned(), "d-took".to_owned())), "the id its machine took goes, its digest with it: {ids:?}");
            anyhow::ensure!(!pkg.inbox.iter().any(|m| m == "w1"), "what still waited isn't among the ids: it's taken where it goes");
            anyhow::ensure!(pkg.waiting.len() == 1 && pkg.waiting.first().is_some_and(|w| w.sender == "agent:a1" && matches!(&w.command, crate::harness::model::Command::Send { text, .. } if text == "still waiting")), "{:?}", pkg.waiting);
            Ok(())
        })
    }

    /// Ada, 2026-11-13: a crashed session resumed in place goes on natively, by its harness's own
    /// id, for every harness kiln supports: the package names the id it resumes (`spec.resume`)
    /// and writes nothing of the record (it's there); an ACP agent has the words too, for one that
    /// can't load sessions. Off its machine, as before.
    #[test]
    fn resume_in_place_every_harness_goes_on_natively_by_its_own_id() -> anyhow::Result<()> {
        use crate::harness::kinds::{Kind, Protocol};
        for k in Kind::all() {
            let (_d, store) = crate::convo::store::scratch()?;
            let own = format!("own-{}", k.id);
            store.send("s1", &Update::Open { info: Box::new(info(k.id, Some(&own))?), since: None });
            store.send("s1", &Update::State { state: Box::new(State { harness_session: Some(own.clone()), ..State::default() }) });
            store.send("s1", &Update::Events { events: vec![Event { id: "m1".into(), seq: 1, at: 5, parent: None, by: None, body: Body::Assistant { text: "half way there".into(), streaming: false } }] });
            store.sync()?;
            let pkg = package_for(&store, "s1", "box", None, ("box", "box"), true)?;
            assert_eq!(pkg.spec.resume.as_deref(), Some(own.as_str()), "{}: resumes its own", k.id);
            assert_eq!(pkg.version, 5, "{}", k.id);
            match (&pkg.carry, k.protocol) {
                (Carry::Native { session, words: Some(w) }, Protocol::Acp(_)) => anyhow::ensure!(*session == own && w.contains("half way there"), "{}: {w}", k.id),
                (Carry::Native { session, words: None }, Protocol::ClaudeStreamJson | Protocol::CodexAppServer | Protocol::PiRpc) => anyhow::ensure!(*session == own, "{}", k.id),
                (c, _) => anyhow::bail!("{}: {c:?}", k.id),
            }
            let seeded = crate::harness::moving::install(&pkg, "/work/parser").map_err(anyhow::Error::msg)?;
            anyhow::ensure!(seeded.is_some() == matches!(k.protocol, Protocol::Acp(_)), "{}: words only for ACP: {seeded:?}", k.id);
        }
        Ok(())
    }

    /// Kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5: a crashed agent that ran in a microVM, resumed
    /// in place from the server's copy, goes on in one again, from its image and for its person, never
    /// as a process on its machine; one that ran as a process stays one. Mutation: leaving `isolation`
    /// out of the package's spec fails it.
    #[test]
    fn s35_a_crashed_isolated_agent_resumed_in_place_stays_isolated() -> anyhow::Result<()> {
        use crate::harness::session::Isolation;
        let held = Isolation { image: Some("agentfile:0123456789abcdef0123456789abcdef".into()), person: Some("user:u1".into()), memory: Some(4 << 30), ..Isolation::microvm() };
        for isolation in [Some(held), None] {
            let (_d, store) = crate::convo::store::scratch()?;
            let mut i = info("codex", Some("thread-1"))?;
            i.isolation.clone_from(&isolation);
            store.send("s1", &Update::Open { info: Box::new(i), since: None });
            store.send("s1", &Update::State { state: Box::new(State { harness_session: Some("thread-1".into()), ..State::default() }) });
            store.sync()?;
            let pkg = package_for(&store, "s1", "box", None, ("box", "box"), true)?;
            assert_eq!((pkg.spec.isolation, pkg.spec.resume.as_deref()), (isolation, Some("thread-1")));
            assert_eq!(pkg.spec.agentfile, None, "its Agentfile's text is kiln's to read, as at its start");
        }
        Ok(())
    }

    #[test]
    fn a_record_with_a_line_missing_is_refused() -> anyhow::Result<()> {
        let (_d, store) = crate::convo::store::scratch()?;
        store.send("s1", &Update::Open { info: Box::new(info("claude", Some("cc-1"))?), since: None });
        store.put(vec![Row::Record(Box::new(RecordRow { session: "s1".into(), source: "cc-1".into(), n: 1, end: 20, line: "{}".into(), kept: None }))]);
        store.sync()?;
        let err = package(&store, "s1", "gone-box", None, ("gone-box", "here")).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("missing line 0"), "{err}");
        // And nothing at all of it: refused too, saying why.
        let (_d2, empty) = crate::convo::store::scratch()?;
        empty.send("s2", &Update::Open { info: Box::new(info("claude", Some("cc-2"))?), since: None });
        empty.sync()?;
        assert!(package(&empty, "s2", "gone-box", None, ("gone-box", "here")).is_err());
        Ok(())
    }

    #[test]
    fn a_projected_state_is_not_resumed_until_the_full_owner_state_is_kept() -> anyhow::Result<()> {
        use crate::harness::model::QueueItem;
        use crate::harness::state_view;
        let (_d, store) = crate::convo::store::scratch()?;
        let queue = vec![QueueItem {
            id: "retained-message".into(), text: "kept body".repeat(state_view::FRAME / 8), at: 1,
            attachments: Vec::new(), overrides: None, reply_to: None,
        }];
        let full = State { harness_session: Some("cc-1".into()), queue: queue.clone(), ..State::default() };
        let projected: State = serde_json::from_value(state_view::view(&full, state_view::FRAME)?.into_state()?)?;
        assert!(projected.view.as_ref().is_some_and(|view| view.deferred.contains_key("queue")));
        assert!(projected.queue.is_empty());
        store.send("s1", &Update::Open { info: Box::new(info("claude", Some("cc-1"))?), since: None });
        store.send("s1", &Update::State { state: Box::new(projected) });
        let body = "{\"type\":\"assistant\",\"message\":\"retained transcript\"}";
        store.put(vec![Row::Record(Box::new(RecordRow {
            session: "s1".into(), source: "cc-1".into(), n: 0, end: 10, line: body.into(), kept: None,
        }))]);
        store.sync()?;
        let before = store.kept("s1", MAX_EVENTS)?.and_then(|kept| kept.state);
        let error = package(&store, "s1", "gone-box", None, ("gone-box", "here")).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(error.contains("full state record"), "{error}");
        assert_eq!(store.kept("s1", MAX_EVENTS)?.and_then(|kept| kept.state), before);
        assert_eq!(store.record("s1", "cc-1", 0, 1)?, vec![(0, body.to_owned())]);
        store.send("s1", &Update::State { state: Box::new(full) });
        store.sync()?;
        assert_eq!(package(&store, "s1", "gone-box", None, ("gone-box", "here"))?.state.queue, queue);
        Ok(())
    }

    #[test]
    fn rt2_bluegreen_closed_tombstone_blocks_resume_and_backfills_store() -> anyhow::Result<()> {
        let (_d, store) = crate::convo::store::scratch()?;
        let state_dir = tempfile::tempdir()?;
        store.send("s-bg-closed", &Update::Open { info: Box::new(info("claude", Some("cc-bg"))?), since: None });
        store.send("s-bg-closed", &Update::State { state: Box::new(State { harness_session: Some("cc-bg".into()), epoch: 1, ..State::default() }) });
        store.put(vec![Row::Record(Box::new(RecordRow {
            session: "s-bg-closed".into(), source: "cc-bg".into(), n: 0, end: 10, line: r#"{"a":1}"#.into(), kept: None,
        }))]);
        store.sync()?;

        // Record durable blue/green close tombstone without yet having Row::Closed in store.
        crate::bluegreen::record_closed_tombstone(state_dir.path(), "s-bg-closed")?;
        assert!(!store.is_closed_committed("s-bg-closed")?);

        // `after_election` must refuse resumption (None) AND backfill Row::Closed into store.
        assert!(after_election(&store, Some(state_dir.path()), "s-bg-closed", "box")?.is_none());
        assert!(store.is_closed_committed("s-bg-closed")?, "bluegreen tombstone must backfill Row::Closed into store");

        // `package_for_in` must likewise return an error.
        let err = package_for_in(&store, Some(state_dir.path()), "s-bg-closed", "box", None, ("box", "box"), true);
        assert!(err.is_err(), "package_for_in must refuse closed tombstone");
        Ok(())
    }

    #[test]
    fn elected_same_machine_preserves_in_place_carry_native() -> anyhow::Result<()> {
        let (_d, store) = crate::convo::store::scratch()?;
        let mut i = info("claude", Some("cc-native-1"))?;
        i.target = "agent:box-a".into();
        store.send("s-same", &Update::Open { info: Box::new(i), since: None });
        store.send("s-same", &Update::State { state: Box::new(State { harness_session: Some("cc-native-1".into()), epoch: 1, ..State::default() }) });
        store.put(vec![Row::Record(Box::new(RecordRow {
            session: "s-same".into(),
            source: "cc-native-1".into(),
            n: 0,
            end: 10,
            line: r#"{"type":"assistant","message":"hi"}"#.into(),
            kept: None,
        }))]);
        store.sync()?;

        // Same machine via info.target == "agent:box-a": must preserve `in_place = true` -> `Carry::Native`.
        let (same_pkg, _) = after_election(&store, None, "s-same", "box-a")?.ok_or_else(|| anyhow::anyhow!("expected same-machine package"))?;
        anyhow::ensure!(
            matches!(&same_pkg.carry, Carry::Native { session, .. } if session == "cc-native-1"),
            "same-machine elected resume must use Carry::Native, got {:?}",
            same_pkg.carry
        );

        // Explicit `hint_in_place = true` also preserves `Carry::Native`.
        let (hint_pkg, _) = after_election_for(&store, None, "s-same", "box-other", true)?.ok_or_else(|| anyhow::anyhow!("expected hinted in-place package"))?;
        anyhow::ensure!(
            matches!(&hint_pkg.carry, Carry::Native { session, .. } if session == "cc-native-1"),
            "hint_in_place elected resume must use Carry::Native, got {:?}",
            hint_pkg.carry
        );

        // Different machine with no hint: carries transcript (`Carry::Claude`), NOT `Carry::Native`.
        let (other_pkg, _) = after_election(&store, None, "s-same", "box-other")?.ok_or_else(|| anyhow::anyhow!("expected cross-machine package"))?;
        anyhow::ensure!(
            !matches!(other_pkg.carry, Carry::Native { .. }),
            "cross-machine elected resume must not use Carry::Native, got {:?}",
            other_pkg.carry
        );
        Ok(())
    }

    #[test]
    fn four_layer_anti_resurrection_blocks_resume_across_all_tombstone_layers() -> anyhow::Result<()> {
        // Layer 1: Turso `closed_sessions`
        {
            let (_d, store) = crate::convo::store::scratch()?;
            store.send("s-l1", &Update::Open { info: Box::new(info("claude", Some("c1"))?), since: None });
            store.put(vec![Row::Closed { session: "s-l1".into(), at: 1 }]);
            store.sync()?;
            anyhow::ensure!(is_durably_closed_on_disk(&store, None, "s-l1")?);
            anyhow::ensure!(after_election(&store, None, "s-l1", "box")?.is_none());
        }
        // Layer 2: `convo-raft/archive/<gid>.json`
        {
            let (_d, store) = crate::convo::store::scratch()?;
            let state = tempfile::tempdir()?;
            store.send("s-l2", &Update::Open { info: Box::new(info("claude", Some("c2"))?), since: None });
            store.sync()?;
            let arch = state.path().join("convo-raft").join("archive");
            std::fs::create_dir_all(&arch)?;
            let gid = crate::convo::raft::group_id("s-l2");
            std::fs::write(arch.join(format!("{gid:032x}.json")), b"{}")?;
            anyhow::ensure!(is_durably_closed_on_disk(&store, Some(state.path()), "s-l2")?);
            anyhow::ensure!(after_election(&store, Some(state.path()), "s-l2", "box")?.is_none());
        }
        // Layer 3: `convo-raft/pending-closes.json`
        {
            let (_d, store) = crate::convo::store::scratch()?;
            let state = tempfile::tempdir()?;
            store.send("s-l3", &Update::Open { info: Box::new(info("claude", Some("c3"))?), since: None });
            store.sync()?;
            let raft_dir = state.path().join("convo-raft");
            std::fs::create_dir_all(&raft_dir)?;
            std::fs::write(raft_dir.join("pending-closes.json"), r#"{"s-l3": 99}"#)?;
            anyhow::ensure!(is_durably_closed_on_disk(&store, Some(state.path()), "s-l3")?);
            anyhow::ensure!(after_election(&store, Some(state.path()), "s-l3", "box")?.is_none());
        }
        // Layer 4: `closed-sessions.log`
        {
            let (_d, store) = crate::convo::store::scratch()?;
            let state = tempfile::tempdir()?;
            store.send("s-l4", &Update::Open { info: Box::new(info("claude", Some("c4"))?), since: None });
            store.sync()?;
            crate::bluegreen::record_closed_tombstone(state.path(), "s-l4")?;
            anyhow::ensure!(is_durably_closed_on_disk(&store, Some(state.path()), "s-l4")?);
            anyhow::ensure!(after_election(&store, Some(state.path()), "s-l4", "box")?.is_none());
        }
        // Batch filter (Blocker #11): single sync + single file read catches all 4 layers and skips live IDs.
        {
            let (_d, store) = crate::convo::store::scratch()?;
            let state = tempfile::tempdir()?;
            store.put(vec![Row::Closed { session: "b-l1".into(), at: 1 }]);
            let arch = state.path().join("convo-raft").join("archive");
            std::fs::create_dir_all(&arch)?;
            std::fs::write(arch.join(format!("{:032x}.json", crate::convo::raft::group_id("b-l2"))), b"{}")?;
            std::fs::write(state.path().join("convo-raft").join("pending-closes.json"), r#"{"b-l3": 99}"#)?;
            crate::bluegreen::record_closed_tombstone(state.path(), "b-l4")?;
            let ids = vec!["b-l1".into(), "b-l2".into(), "b-l3".into(), "b-l4".into(), "b-live".into()];
            let found = filter_durably_closed_batch(Some(&store), state.path(), &ids)?;
            anyhow::ensure!(
                found == vec!["b-l1".to_owned(), "b-l2".to_owned(), "b-l3".to_owned(), "b-l4".to_owned()],
                "batch filter must catch all 4 layers without flagging live session: {found:?}"
            );
        }
        Ok(())
    }
}
