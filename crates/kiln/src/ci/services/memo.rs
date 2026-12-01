//! The work ledger's endpoints for runners (docs/ci.md W24-R07, R02, R04): steps looked up before
//! they run and their successes kept, at `/_kiln/work/v1/`, with a leg's runtime token, as
//! `kiln/cache@v1` reaches `/_kiln/cache` (`chunks`). Entries are the ledger's (`crate::ci::work`),
//! in the leg's scope `owner/repo|domain|`: its repository, and its run's trust as the server has
//! it (`runs.trust`, what its assignment's `trusted` says), never as a request says it, so an
//! untrusted leg's results never reach a trusted one (W24-R21).
//!
//! - `POST lookup` `{ unit, step, max_age }`: the step's unit (`kiln_ci::work::key::Unit`), its
//!   trust the leg's as the server has it, keyed and found on the ledger's one path
//!   (`work::lookup`, W24-R30). 204 when nothing stands for it; else 200 with the strong key it was
//!   found under, the step's recorded outputs (`kiln_ci::work::memo::Replay`, encoded) and its
//!   source (run, its number, leg, step, runner, when, how long it took). The leg's step takes the
//!   source step's log, summary, annotations and test reports over, as a reused leg takes its
//!   source's (W08-R10). Only a success stands: one within `max_age`, whose leg is still kept and
//!   whose files are still kept.
//!   With `flight: true` (W28-R72 to R75), a miss is a turn in the table of steps in flight
//!   (`kiln_ci::work::flight`, [`Flights`]): 201 `{ lease }` (execute it, renewing the lease) or
//!   202 `{ in_flight }` (another leg's step executes it: wait).
//! - `POST wait` `{ unit, step, max_age }`: a waiter asks again, held up to 20 s until the ledger
//!   has the result (200, as `lookup`), its turn comes (201) or still 202.
//! - `POST renew` `{ lease }` → `{ held }`; `POST release` `{ lease }`: a lease let go without a
//!   success (a failure, a cancel), so the next waiter takes it.
//! - `POST record` `{ unit, step, ms, max_age, outputs, lease? }`: a step's success, kept on the
//!   same path (`work::record`): 201 `{ key }`; its lease, if it held one, let go after.
//!   Its files' tree (`outputs.files`) and every file in it must be in the store already; they're
//!   kept while a lookup could reuse it (`work.object`, until its `max_age` is up), then
//!   [`sweep`] lets them go and the store collects them.
//! - `POST missing` `{ digests }`: those to upload: all but what the scope's entries hold already
//!   (what other repositories or domains hold is never said).
//! - `PUT blobs/<sha256>`: an object, checked against its digest.
//! - `GET blobs/<sha256>`: an object the scope's entries refer to.
//! - `POST tests/select` `{ binaries, context, files, affected? }`: which of a build's test
//!   binaries run and which replay a recorded pass, each saying why (W24-R10); `files` are the
//!   files they may have read, as they are now.
//! - `POST tests/record` `{ binary, context, reads, ran }`: a test binary's run, a pass kept for
//!   the runs after it, every run counted in its key's flaky marks (W24-R10).
//! - `POST ops/lookup` `{ op, inputs }` and `POST ops/record` `{ op, inputs, outputs, ms? }`: a
//!   container operation (`work::ops`, its JSON in `docs/work-ops.schema.json`), its inputs by role
//!   as their outputs' digests, looked up and recorded on the ledger's one path, in the leg's own
//!   trust domain whatever the request says (W24-R29, R21; W25's engine).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use http::{Method, StatusCode, header};
use kiln_ci::work::eclass::TrustDomain;
use kiln_ci::work::flight;
use kiln_ci::work::key::{Key, PathSet, Read, Unit};
use kiln_ci::work::memo::{self, Digest, Replay};
use kiln_ci::work::tests::{self as test_results, Choice};
use parking_lot::Mutex;
use rusqlite::{OptionalExtension as _, params};
use serde::Deserialize;
use serde_json::json;

use super::{blob, cas};
use crate::ci::work::{self, Family, Provenance, Recorded};
use crate::ci::{Fail, token};
use crate::http::server::{self as srv, Request, Response};
use crate::hub::Hub;

/// The largest tree a step's files make.
const MAX_TREE: u64 = 64 << 20;
/// The most digests one `missing` asks about.
const MAX_ASKED: usize = 200_000;
/// How long a newly uploaded blob stays staged under its uploader's scope before `record()`
/// upgrades its TTL (24 h; swept by [`sweep`] if never referenced).
const STAGING_TTL: i64 = 86_400;
/// Marker stored in `work_records.value` for blobs uploaded via `PUT /blobs/<d>` before a step
/// commits them via `POST /record` or `POST /ops/record`.
const STAGED_MARKER: &[u8] = b"staged";

fn msg(status: StatusCode, message: &str) -> Response {
    srv::json(status, &json!({ "message": message }))
}

fn internal(e: anyhow::Error) -> Fail {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

fn bad(e: impl std::fmt::Display) -> Fail {
    (StatusCode::BAD_REQUEST, e.to_string())
}

/// A SHA-256 as hex, lowercase.
fn is_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The leg a token is for, as the server has it.
struct LegOf {
    id: String,
    run: String,
    repo: String,
    /// Its scope in the ledger: `owner/repo|<trust_domain_label>|` (e.g. `trusted:main`, `pr:43`).
    scope: String,
    /// Canonical scoped trust domain label matching `trust_domain.label()` (AD-2 Blocker #6).
    domain_label: String,
    /// Scoped trust domain (`trusted:<branch>`, `pr:<num>`, `trusted`, `untrusted`; AD-2).
    trust_domain: TrustDomain,
    /// Whether this leg runs on a pull request / diff event (reads trusted via throwaway clone).
    is_pr: bool,
    attempt: u32,
    runner: String,
    sha: String,
    key: String,
    branch: String,
    run_attempt: i64,
    /// The run's number and workflow, as a waiter is told of the step it waits on (W28-R75).
    number: i64,
    workflow: String,
}

impl LegOf {
    /// A unit a request sends, in this leg's scoped trust domain as the server has it, whatever
    /// the request says (W24-R21, AD-2 Blocker #6): what the ledger keys (W24-R30).
    fn unit(&self, sent: Unit) -> Unit {
        Unit { trust: self.domain_label.clone(), ..sent }
    }
}

/// Opens the server's [`work::Seal`] (P-256 countersigning key + known runner fingerprints),
/// failing closed with 500 if the attestation signer cannot be initialized (W24-R22, AD-2 Blocker #11).
fn open_seal(hub: &Hub) -> Result<(&'static crate::ci::attest::Signer, BTreeMap<String, String>), Fail> {
    let signer = crate::ci::attest::signer(hub).map_err(|e| internal(anyhow::anyhow!("work ledger signer unavailable: {e:#}")))?;
    Ok((signer, work::runner_keys(hub)))
}

/// Phase-2 strong-key probe over recorded `PathSet`: never treats an omitted or empty `reads` map
/// as a wildcard match against a non-empty recorded `PathSet` (AD-2 Blocker #6).
fn probe_reads(reads: Option<&PathSet>, recorded: &PathSet) -> PathSet {
    let empty = PathSet::new();
    let provided = reads.unwrap_or(&empty);
    recorded.keys().map(|p| (p.clone(), provided.get(p).cloned().unwrap_or(Read::Absent))).collect()
}

async fn leg_of(hub: &Hub, claims: &token::Claims) -> anyhow::Result<Option<LegOf>> {
    let (leg, run) = (claims.sub.clone(), claims.run.clone());
    let row: Option<(String, String, String, String, i64, String, String, String, String, i64, String, i64, String)> = hub
        .store
        .call(move |c| {
            Ok(c.query_row(
                "SELECT j.id, j.run_id, p.name, r.trust, j.attempt, COALESCE(j.agent, ''), r.sha, COALESCE(j.key, j.id), r.branch, COALESCE(j.run_attempt, 1), COALESCE(r.event, ''),
                        COALESCE(r.number, 0), COALESCE(r.workflow_id, '')
                 FROM jobs j JOIN runs r ON r.id = j.run_id JOIN repos p ON p.id = r.repo_id WHERE j.id = ?1 AND j.run_id = ?2",
                params![leg, run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?)),
            )
            .optional()?)
        })
        .await?;
    Ok(row.map(|(id, run, repo, trust, attempt, runner, sha, key, branch, run_attempt, event, number, workflow)| {
        // A diff's own work, as it's reviewed, is untrusted: the land queue never takes it (W24-R20).
        let is_pr = matches!(event.as_str(), "diff" | "pull_request" | "pull_request_target");
        let work_ok = crate::ci::reuse::work_trusted(trust == "trusted", &event);
        let trust_domain = if work_ok {
            TrustDomain::trusted(&branch).unwrap_or_else(|_| TrustDomain::Trusted(String::new()))
        } else if is_pr && number > 0 {
            TrustDomain::untrusted(number.to_string()).unwrap_or_else(|_| TrustDomain::Untrusted(String::new()))
        } else {
            TrustDomain::Untrusted(String::new())
        };
        let domain_label = trust_domain.label();
        let scope = work::scope(&repo, &domain_label);
        LegOf { scope, id, run, repo, domain_label, trust_domain, is_pr, attempt: u32::try_from(attempt).unwrap_or(0), runner, sha, key, branch, run_attempt, number, workflow }
    }))
}

/// `/_kiln/work/v1/<rest>`, for a leg's token.
pub async fn route(hub: &Arc<Hub>, rest: &[&str], req: Request) -> Result<Response, Fail> {
    let Some(claims) = token::of_request(hub, req.headers()) else {
        return Ok(msg(StatusCode::UNAUTHORIZED, "a leg's ACTIONS_RUNTIME_TOKEN is needed"));
    };
    let Some(leg) = leg_of(hub, &claims).await.map_err(internal)? else { return Ok(msg(StatusCode::NOT_FOUND, "the leg is gone")) };
    let method = req.method().clone();
    match (method, rest) {
        (Method::POST, ["lookup"]) => lookup(hub, &leg, req).await,
        (Method::POST, ["record"]) => record(hub, &leg, req).await,
        (Method::POST, ["audit"]) => audit_reexec(hub, &leg, req).await,
        (Method::POST, ["wait"]) => wait(hub, &leg, req).await,
        (Method::POST, ["renew"]) => renew(hub, req).await,
        (Method::POST, ["release"]) => release(hub, req).await,
        (Method::POST, ["missing"]) => missing(hub, &leg, req).await,
        (Method::POST, ["tests", "select"]) => tests_select(hub, &leg, req).await,
        (Method::POST, ["tests", "record"]) => tests_record(hub, &leg, req).await,
        (Method::POST, ["ops", "lookup"]) => ops_lookup(hub, &leg, req).await,
        (Method::POST, ["ops", "record"]) => ops_record(hub, &leg, req).await,
        (Method::PUT, ["blobs", digest]) => put_blob(hub, &leg, digest, req).await,
        (Method::GET, ["blobs", digest]) => get_blob(hub, &leg, digest).await,
        _ => Ok(msg(StatusCode::NOT_FOUND, "not found")),
    }
}

#[derive(Deserialize)]
struct TestsSelectIn {
    binaries: Vec<test_results::Binary>,
    context: test_results::Context,
    /// The files the binaries may have read, as they are now, by path from the workspace.
    #[serde(default)]
    files: BTreeMap<String, Read>,
    /// The packages the change can affect (W24-R17); every binary's when none.
    #[serde(default)]
    affected: Option<BTreeSet<String>>,
}

/// Which of a build's test binaries run and which replay a recorded pass (W24-R10), each saying
/// why: what the binaries read checked against `files`, a path not among them counting as gone.
async fn tests_select(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let t: TestsSelectIn = srv::body_json(req.into_body(), 64 << 20).await.map_err(bad)?;
    let cx = test_results::Context { trust: leg.domain_label.clone(), ..t.context };
    let affected = t.affected.unwrap_or_else(|| t.binaries.iter().map(|b| b.package.clone()).collect());
    let (scope, binaries, files) = (leg.scope.clone(), t.binaries, t.files);
    let out: Vec<serde_json::Value> = hub
        .store
        .call(move |c| {
            let now = |p: &PathSet| p.keys().map(|path| (path.clone(), files.get(path).cloned().unwrap_or(Read::Absent))).collect::<PathSet>();
            let mut out = Vec::new();
            for (b, choice) in work::select_tests(c, &scope, &binaries, &cx, &affected, &now)? {
                out.push(match choice {
                    Choice::Run { why } => json!({ "package": b.package, "name": b.name, "run": true, "why": why }),
                    Choice::Replay { from, why } => {
                        let number: Option<i64> = c.query_row("SELECT number FROM runs WHERE id = ?1", [&from.run], |r| r.get(0)).optional()?;
                        json!({ "package": b.package, "name": b.name, "run": false, "why": why, "from": { "run": from.run, "number": number, "leg": from.leg, "ran": from.ran, "flaky": from.flaky } })
                    }
                });
            }
            Ok(out)
        })
        .await
        .map_err(internal)?;
    Ok(srv::json(StatusCode::OK, &json!({ "binaries": out })))
}

#[derive(Deserialize)]
struct OpIn {
    op: kiln_ci::work::ops::Op,
    /// Its inputs by role, each its output's digest.
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    /// For `record`: what it made, by name (`tree`, `config`, …), each a stored object's digest.
    #[serde(default)]
    outputs: BTreeMap<String, String>,
    #[serde(default)]
    ms: u64,
}

/// A container operation's result, if one stands for it in the leg's domain (W24-R29, W25).
async fn ops_lookup(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let o: OpIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    let unit = leg.unit(kiln_ci::work::ops::unit_of(&o.op, o.inputs));
    let (repo, reader_td, branch, is_pr) = (leg.repo.clone(), leg.trust_domain.clone(), leg.branch.clone(), leg.is_pr);
    let (signer, runners) = open_seal(hub)?;
    let found = hub
        .store
        .call(move |c| {
            let seal = work::Seal::new(signer, &runners)?;
            let same = |p: &PathSet| p.clone();
            let trusted_branch = is_pr.then_some(branch.as_str());
            let dl = work::lookup_domain(c, Some(&seal), &repo, &reader_td, trusted_branch, &unit, &same)?;
            let Some(work::Hit { key, recorded, .. }) = dl.hit else { return Ok(None) };
            let number: Option<i64> = c.query_row("SELECT number FROM runs WHERE id = ?1", [&recorded.provenance.run], |r| r.get(0)).optional()?;
            Ok(Some(json!({ "hit": true, "key": key.hex(), "outputs": recorded.outputs, "throwaway_clone": dl.throwaway_clone, "warning": dl.warning, "source": { "run": recorded.provenance.run, "number": number, "leg": recorded.provenance.leg } })))
        })
        .await
        .map_err(internal)?;
    Ok(srv::json(StatusCode::OK, &found.unwrap_or_else(|| json!({ "hit": false }))))
}

/// A container operation's result, kept for the operations after it: each output a stored object
/// already owned by `leg.scope` (never probing or adopting cross-tenant `cas_index` blobs).
async fn ops_record(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let o: OpIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    ops_record_core(hub, leg, o).await
}

async fn ops_record_core(hub: &Arc<Hub>, leg: &LegOf, o: OpIn) -> Result<Response, Fail> {
    if o.outputs.is_empty() {
        return Ok(msg(StatusCode::BAD_REQUEST, "an operation's result names what it made (`outputs`)"));
    }
    let unit = leg.unit(kiln_ci::work::ops::unit_of(&o.op, o.inputs));
    let now = crate::util::now_unix();
    let until = now.saturating_add(i64::try_from(memo::MAX_AGE).unwrap_or(i64::MAX));
    let mut objects: Vec<String> = o.outputs.values().filter_map(|d| d.strip_prefix("sha256:").map(str::to_owned)).collect();
    objects.sort();
    objects.dedup();
    let result = Recorded {
        outcome: "success".into(),
        exit: Some(0),
        outputs: o.outputs,
        provenance: Provenance { repo: leg.repo.clone(), run: leg.run.clone(), leg: leg.id.clone(), attempt: leg.attempt, runner: leg.runner.clone(), commit: leg.sha.clone(), ms: o.ms, finished_at: now, ..Provenance::default() },
        domain: leg.domain_label.clone(),
        ..Recorded::default()
    };
    let scope = leg.scope.clone();
    let (signer, runners) = open_seal(hub)?;
    let kept: Result<Key, String> = hub
        .store
        .call(move |c| {
            let seal = work::Seal::new(signer, &runners)?;
            let tx = crate::store::tx(c)?;
            for d in &objects {
                let owned: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM work_records WHERE family = ?1 AND key = ?2 AND at >= ?3)
                        AND EXISTS(SELECT 1 FROM cas_index WHERE digest = ?4)",
                    params![Family::Object.name(), format!("{scope}{d}"), now, d],
                    |r| r.get(0),
                )?;
                if !owned {
                    return Ok(Err(format!("sha256:{d} isn't stored: upload it first")));
                }
            }
            let key = match work::write(&tx, Some(&seal), &scope, &unit, &PathSet::new(), &result)? {
                work::Written::New(k) | work::Written::Reproduced { strong: k, .. } => k,
                work::Written::Conflict { strong, comparison, verdict } => {
                    return Ok(Err(format!("{strong} already holds another result ({comparison:?}): {}", verdict.why())));
                }
                work::Written::Refused(why) => return Ok(Err(why)),
            };
            for d in &objects {
                keep_object(&tx, &scope, d, &key, until)?;
            }
            tx.commit()?;
            Ok(Ok(key))
        })
        .await
        .map_err(internal)?;
    match kept {
        Ok(key) => Ok(srv::json(StatusCode::CREATED, &json!({ "key": key.hex() }))),
        Err(e) => Ok(msg(StatusCode::BAD_REQUEST, &e)),
    }
}

#[derive(Deserialize)]
struct TestsRecordIn {
    binary: test_results::Binary,
    context: test_results::Context,
    #[serde(default)]
    reads: PathSet,
    ran: test_results::Ran,
}

/// A test binary's run (W24-R10): a pass kept for the runs after it; every run counted in its
/// key's flaky marks. The leg's own domain, whatever the runner sent.
async fn tests_record(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let t: TestsRecordIn = srv::body_json(req.into_body(), 64 << 20).await.map_err(bad)?;
    let cx = test_results::Context { trust: leg.domain_label.clone(), ..t.context };
    let provenance = Provenance { repo: leg.repo.clone(), run: leg.run.clone(), leg: leg.id.clone(), attempt: leg.attempt, runner: leg.runner.clone(), commit: leg.sha.clone(), ms: t.ran.ms, finished_at: crate::util::now_unix(), ..Provenance::default() };
    let scope = leg.scope.clone();
    let kept = hub.store.call(move |c| work::record_test(c, &scope, &t.binary, &cx, &t.reads, &t.ran, &provenance)).await.map_err(internal)?;
    Ok(srv::json(StatusCode::CREATED, &json!({ "kept": kept.map(|k| k.hex()) })))
}

#[derive(Deserialize)]
struct LookupIn {
    /// The step's unit (W24-R01): the ledger keys it (W24-R30).
    unit: Unit,
    step: u32,
    #[serde(default)]
    max_age: Option<u64>,
    /// A miss is a turn in the table of steps in flight (W28-R72): 201 or 202 rather than 204.
    #[serde(default)]
    flight: bool,
    /// Observed path-set (including `.gitignore`d files) for phase-2 strong-key lookup (AD-2).
    #[serde(default)]
    reads: Option<PathSet>,
    /// Explicitly request read-down from trusted domain via throwaway clone for untrusted legs.
    #[serde(default)]
    read_trusted: bool,
}

struct FoundHit {
    key: Key,
    rec: Recorded,
    number: i64,
    class: Option<String>,
    throwaway_clone: bool,
    source_domain: String,
    warning: Option<String>,
    nondeterministic: Option<Vec<String>>,
}

/// What stands for a step's unit: the newest success in the scope, within `max_age`, its leg still
/// kept (a pruned run takes its logs with it), and its files still kept: its tree's `work.object`
/// not yet due (each file in it is kept at least as long, [`keep_object`]) and in the store.
async fn lookup(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let l: LookupIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    let unit = leg.unit(l.unit);
    if let Some(found) = found(hub, leg, &unit, l.max_age, l.reads.as_ref(), l.read_trusted).await? {
        return hit(hub, leg, l.step, found).await;
    }
    if !l.flight {
        return Ok(srv::status(StatusCode::NO_CONTENT));
    }
    turn(hub, leg, &unit, l.step).await
}

/// A waiter asks again (W28-R75; AD-2): event-driven wait on [`crate::rt::Changed`] (zero SQLite
/// polling!) held until the holder records or releases its lease, its turn comes, or 20 s pass.
async fn wait(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let l: LookupIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    let unit = leg.unit(l.unit);
    let fk = flight_key(leg, &unit);
    let sig = hub.flight.subscribe(&fk);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        // Arm the event-driven listener BEFORE checking the ledger/flight table so no wakeup
        // between check and wait can ever be missed.
        let listen = sig.listen();
        if let Some(found) = found(hub, leg, &unit, l.max_age, l.reads.as_ref(), l.read_trusted).await? {
            return hit(hub, leg, l.step, found).await;
        }
        let answer = turn(hub, leg, &unit, l.step).await?;
        let now = std::time::Instant::now();
        if answer.status() != StatusCode::ACCEPTED || now >= until {
            return Ok(answer);
        }
        let remaining = until.saturating_duration_since(now);
        if crate::rt::timeout(remaining, listen).await.is_err() {
            // Re-check once at deadline expiry before returning 202.
            if let Some(found) = found(hub, leg, &unit, l.max_age, l.reads.as_ref(), l.read_trusted).await? {
                return hit(hub, leg, l.step, found).await;
            }
            return Ok(answer);
        }
    }
}

/// What stands for a step's unit: the newest success in the leg's scoped domain (or trusted
/// read-down for PR legs / `read_trusted`), verified with [`work::Seal`], within `max_age`, its
/// leg still kept, and its files still kept and in the store.
async fn found(hub: &Arc<Hub>, leg: &LegOf, unit: &Unit, max_age: Option<u64>, reads: Option<&PathSet>, read_trusted: bool) -> Result<Option<FoundHit>, Fail> {
    let now = crate::util::now_unix();
    let since = now.saturating_sub(i64::try_from(max_age.unwrap_or(memo::MAX_AGE)).unwrap_or(i64::MAX));
    let (repo, scope, domain_label, reader_td, branch, is_pr, unit, reads) = (
        leg.repo.clone(),
        leg.scope.clone(),
        leg.domain_label.clone(),
        leg.trust_domain.clone(),
        leg.branch.clone(),
        leg.is_pr,
        unit.clone(),
        reads.cloned(),
    );
    let allow_read_down = is_pr || read_trusted;
    let (signer, runners) = open_seal(hub)?;
    hub.store
        .call(move |c| {
            let seal = work::Seal::new(signer, &runners)?;
            let probe = |recorded: &PathSet| probe_reads(reads.as_ref(), recorded);
            let (hit, source_scope, source_domain, throwaway_clone, warning) = if allow_read_down {
                let dl = work::lookup_domain(c, Some(&seal), &repo, &reader_td, Some(&branch), &unit, &probe)?;
                let Some(h) = dl.hit else { return Ok(None) };
                let src_lbl = dl.source_domain.as_ref().map_or_else(|| domain_label.clone(), TrustDomain::label);
                let src_sc = work::scope(&repo, &src_lbl);
                (h, src_sc, src_lbl, dl.throwaway_clone, dl.warning)
            } else {
                // Strictly stay in the leg's own scoped domain when `allow_read_down` is false.
                let dl = work::lookup_domain(c, Some(&seal), &repo, &reader_td, None, &unit, &probe)?;
                let Some(h) = dl.hit else { return Ok(None) };
                if dl.source_domain.as_ref().is_some_and(|s| s != &reader_td) {
                    return Ok(None);
                }
                (h, scope.clone(), domain_label.clone(), false, dl.warning)
            };
            let work::Hit { key, recorded: rec, class, nondeterministic, .. } = hit;
            if rec.outcome != "success" || rec.provenance.finished_at < since {
                return Ok(None);
            }
            if let Some(tree) = rec.outputs.get("files") {
                let Some(d) = Digest::parse(tree) else { return Ok(None) };
                let due: Option<i64> = c.query_row("SELECT at FROM work_records WHERE family = ?1 AND key = ?2", params![Family::Object.name(), format!("{source_scope}{}", d.hash)], |r| r.get(0)).optional()?;
                let stored: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM cas_index WHERE digest = ?1)", [&d.hash], |r| r.get(0))?;
                if !due.is_some_and(|at| at >= now) || !stored {
                    return Ok(None);
                }
            }
            let number: Option<i64> = c.query_row("SELECT r.number FROM jobs j JOIN runs r ON r.id = j.run_id WHERE j.id = ?1", [&rec.provenance.leg], |r| r.get(0)).optional()?;
            Ok(number.map(|n| FoundHit {
                key,
                rec,
                number: n,
                class: class.map(|b| b.class.rep()),
                throwaway_clone,
                source_domain,
                warning,
                nondeterministic,
            }))
        })
        .await
        .map_err(internal)
}

/// A hit: the leg's step takes its source's log over, evaluates the 2% stochastic background audit
/// draw (AD-2), surfaces any nondeterminism warning, and tells the runner what it left and where
/// from, plus through which class when equivalence found it (W24-R30, R28).
async fn hit(hub: &Arc<Hub>, leg: &LegOf, step: u32, found: FoundHit) -> Result<Response, Fail> {
    let FoundHit { key, rec, number, class, throwaway_clone, source_domain, warning, nondeterministic } = found;
    // A hit through equivalence says so, and counts by layer (W24-R30, R28).
    crate::metrics::global().work_lookups.inc(&["step", if class.is_some() { "class" } else { "hit" }]);
    if class.is_some() {
        crate::metrics::global().work_classes.inc(&["step", "hit"]);
    }
    take_over(hub, leg, step, &rec).await.map_err(internal)?;
    let p = &rec.provenance;
    let workflow: Option<String> = {
        let run = p.run.clone();
        hub.store.call(move |c| Ok(c.query_row("SELECT workflow_id FROM runs WHERE id = ?1", [&run], |r| r.get::<_, Option<String>>(0)).optional()?.flatten())).await.map_err(internal)?
    };
    let audit_cfg = match hub.cfg.ci.work.audit_config() {
        Ok(cfg) => cfg,
        Err(why) => {
            tracing::warn!(audit_rate = %hub.cfg.ci.work.audit_rate, error = %why, "invalid [ci.work] audit_rate; falling back to default 2%");
            kiln_ci::work::verify::AuditConfig::default()
        }
    };
    let seed = crate::util::hmac_hex(hub.admin_token.as_bytes(), b"kiln-work-audit-v1");
    let audit_sample = work::audit_sampled(audit_cfg, seed.as_bytes(), &key, &format!("{}:{}:{}", leg.id, step, leg.attempt), None, None);
    Ok(srv::json(
        StatusCode::OK,
        &json!({
            "key": key.hex(),
            "outputs": rec.outputs,
            "class": class,
            "throwaway_clone": throwaway_clone,
            "source_domain": source_domain,
            "audit_sample": audit_sample,
            "warning": warning,
            "nondeterministic": nondeterministic,
            "source": { "run": p.run, "number": number, "workflow": workflow, "leg": p.leg, "step": p.step, "attempt": p.attempt, "runner": p.runner, "commit": p.commit, "finished_at": p.finished_at, "ms": p.ms },
        }),
    ))
}

/// The unit's key in the table of steps in flight: its weak key whatever its domain, so a leg may
/// wait on an execution of a domain it reads, within its repository.
fn flight_key(leg: &LegOf, unit: &Unit) -> String {
    format!("{}|{}", leg.repo, kiln_ci::work::key::weak(&Unit { trust: String::new(), ..unit.clone() }).hex())
}

fn holder(leg: &LegOf, step: u32) -> flight::Holder {
    flight::Holder { run: leg.run.clone(), number: leg.number, workflow: leg.workflow.clone(), leg: leg.id.clone(), step, attempt: leg.attempt, runner: leg.runner.clone() }
}

/// A miss, as a turn in the table of steps in flight (W28-R72 to R74; scoped by `TrustDomain`).
async fn turn(hub: &Arc<Hub>, leg: &LegOf, unit: &Unit, step: u32) -> Result<Response, Fail> {
    let trust = leg.trust_domain.clone();
    let (key, who) = (flight_key(leg, unit), holder(leg, step));
    let answer = hub.flight.with(hub, move |f, now| f.ask_scoped(&key, &trust, &who, now)).await.map_err(internal)?;
    Ok(match answer {
        flight::Answer::Execute { lease } => srv::json(StatusCode::CREATED, &json!({ "lease": lease })),
        flight::Answer::Alone => srv::status(StatusCode::NO_CONTENT),
        flight::Answer::Wait { holder, domain, since, ahead, turn } => {
            // What the waiter's log says of it: its runner by the name people see (`holder` keeps the
            // name it's known by).
            let said = flight::Holder { runner: hub.shown(&holder.runner), ..holder.clone() }.said();
            srv::json(StatusCode::ACCEPTED, &json!({ "in_flight": { "holder": holder, "said": said, "domain": domain, "since": since, "ahead": ahead, "turn": turn } }))
        }
    })
}

#[derive(Deserialize)]
struct LeaseIn {
    lease: String,
}

/// The holder of a lease is still at it.
async fn renew(hub: &Arc<Hub>, req: Request) -> Result<Response, Fail> {
    let l: LeaseIn = srv::body_json(req.into_body(), 1 << 16).await.map_err(bad)?;
    let held = hub.flight.with(hub, move |f, now| f.renew(&l.lease, now)).await.map_err(internal)?;
    Ok(srv::json(StatusCode::OK, &json!({ "held": held })))
}

/// A lease let go without a success: wakes waiters immediately via [`crate::rt::Changed`] (AD-2).
async fn release(hub: &Arc<Hub>, req: Request) -> Result<Response, Fail> {
    let l: LeaseIn = srv::body_json(req.into_body(), 1 << 16).await.map_err(bad)?;
    let gone = hub.flight.end_and_notify(hub, l.lease).await.map_err(internal)?.is_some();
    Ok(srv::json(StatusCode::OK, &json!({ "released": gone })))
}

/// The table of steps in flight (W28-R72 to R74; AD-2), kept in memory and its leases in SQLite
/// (`work_flight`), with weak-referenced per-key event-driven [`crate::rt::Changed`] signals that
/// wake waiters in microseconds and prune automatically when waiters drop (AD-2 Blocker #11).
#[derive(Default)]
pub struct Flights {
    table: crate::turn::Baton<Option<flight::Flight>>,
    /// Per-key weak signal + active subscriber count so `FlightSub::drop` removes the exact
    /// matching entry (`Weak::ptr_eq`) as soon as the last subscriber exits, even if a concurrent
    /// `notify()` still holds a strong `Arc` outside the mutex (AD-2 Round-2 P3 #7).
    waiters: Mutex<HashMap<String, (std::sync::Weak<crate::rt::Changed>, usize)>>,
}

/// RAII subscription to a flight key's [`crate::rt::Changed`] signal; drops the map entry as soon
/// as the last live waiter exits (even on timeout, cancellation, or concurrent `notify()`).
pub struct FlightSub<'a> {
    flights: &'a Flights,
    key: String,
    sig: Arc<crate::rt::Changed>,
}

impl FlightSub<'_> {
    pub fn listen(&self) -> crate::rt::Listen<'_> {
        self.sig.listen()
    }
}

impl Drop for FlightSub<'_> {
    fn drop(&mut self) {
        let mut guard = self.flights.waiters.lock();
        let mine = Arc::downgrade(&self.sig);
        let remove = if let Some((w, count)) = guard.get_mut(&self.key) {
            if std::sync::Weak::ptr_eq(w, &mine) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            }
        } else {
            false
        };
        if remove {
            guard.remove(&self.key);
        }
    }
}

impl Flights {
    /// Subscribes to the event-driven [`crate::rt::Changed`] signal for `key`.
    pub fn subscribe(&self, key: &str) -> FlightSub<'_> {
        let mut guard = self.waiters.lock();
        let sig = if let Some((w, count)) = guard.get_mut(key)
            && let Some(s) = w.upgrade()
        {
            *count = count.saturating_add(1);
            s
        } else {
            let s = Arc::new(crate::rt::Changed::new());
            guard.insert(key.to_owned(), (Arc::downgrade(&s), 1));
            s
        };
        FlightSub { flights: self, key: key.to_owned(), sig }
    }

    /// Wakes every live waiter subscribed to `key` and prunes dead weak entries.
    pub fn notify(&self, key: &str) {
        let sig = {
            let mut guard = self.waiters.lock();
            match guard.get(key).and_then(|(w, _)| w.upgrade()) {
                Some(s) => Some(s),
                None => {
                    guard.remove(key);
                    None
                }
            }
        };
        if let Some(s) = sig {
            s.notify();
        }
    }

    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.waiters.lock().len()
    }

    /// Ends `lease`, computes its [`flight::Wakeup`], persists lease state, and immediately wakes
    /// every event-driven waiter on the flight key.
    async fn end_and_notify(&self, hub: &Hub, lease: String) -> anyhow::Result<Option<flight::Wakeup>> {
        let wakeup = self.with(hub, move |f, now| f.end_and_wake(&lease, now).map(|(_, w)| w)).await?;
        if let Some(w) = &wakeup {
            self.notify(&w.key);
        }
        Ok(wakeup)
    }

    /// Runs `op` on the table (loaded once from SQLite), then keeps its leases as they stand.
    async fn with<T>(&self, hub: &Hub, op: impl FnOnce(&mut flight::Flight, i64) -> T) -> anyhow::Result<T> {
        let mut table = self.table.turn().await;
        if table.is_none() {
            let rows: Vec<String> = hub.store.call(|c| Ok(c.prepare("SELECT lease FROM work_flight")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).await?;
            let mut f = flight::Flight::new();
            for json in rows {
                match serde_json::from_str::<flight::Lease>(&json) {
                    Ok(l) => f.restore(l),
                    Err(e) => tracing::warn!(error = %e, "a kept lease of a step in flight doesn't read; it's let go"),
                }
            }
            *table = Some(f);
        }
        let Some(f) = table.as_mut() else { anyhow::bail!("the table of steps in flight isn't loaded") };
        let now = crate::util::now_ms();
        let before: BTreeMap<String, flight::Lease> = f.leases().map(|l| (l.id.clone(), l.clone())).collect();
        let out = op(f, now);
        let after: BTreeMap<String, flight::Lease> = f.leases().filter(|l| now.saturating_sub(l.renewed) <= flight::LEASE_TTL_MS).map(|l| (l.id.clone(), l.clone())).collect();
        if before != after {
            let gone: Vec<String> = before.keys().filter(|k| !after.contains_key(*k)).cloned().collect();
            let put: Vec<(String, String)> = after.iter().filter(|(k, l)| before.get(*k) != Some(*l)).map(|(k, l)| (k.clone(), serde_json::to_string(l).unwrap_or_default())).collect();
            hub.store
                .call(move |c| {
                    let tx = crate::store::tx(c)?;
                    for id in &gone {
                        tx.execute("DELETE FROM work_flight WHERE id = ?1", [id])?;
                    }
                    for (id, json) in &put {
                        tx.execute("INSERT INTO work_flight (id, lease) VALUES (?1, ?2) ON CONFLICT (id) DO UPDATE SET lease = excluded.lease", params![id, json])?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
        }
        Ok(out)
    }
}

/// The leg's step `idx` takes its source's over: its log, summary, annotations and test reports.
async fn take_over(hub: &Arc<Hub>, leg: &LegOf, idx: u32, rec: &Recorded) -> anyhow::Result<()> {
    let (source, from) = (rec.provenance.leg.clone(), rec.provenance.step.unwrap_or(0));
    let log = hub.logs.read(&source, from).await;
    if !log.is_empty() {
        let (logs, id) = (hub.logs.clone(), leg.id.clone());
        // The source leg's, copied: no chunk this leg sent, which signs only its own (W27-R05).
        crate::rt::blocking(move || {
            for piece in log.chunks(crate::proto::LOG_CHUNK) {
                logs.append_copy(&id, idx, piece);
            }
        })
        .await?;
    }
    let (id, run, key, attempt, branch, sha) = (leg.id.clone(), leg.run.clone(), leg.key.clone(), leg.run_attempt, leg.branch.clone(), leg.sha.clone());
    hub.store
        .call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            tx.execute("INSERT OR REPLACE INTO ci_summaries (leg_id, step_idx, markdown) SELECT ?1, ?2, markdown FROM ci_summaries WHERE leg_id = ?3 AND step_idx = ?4", params![id, idx, source, from])?;
            tx.execute(
                "INSERT INTO ci_annotations (leg_id, step_idx, level, title, message, file, line, end_line, col, end_col, log_offset)
                 SELECT ?1, ?2, level, title, message, file, line, end_line, col, end_col, log_offset FROM ci_annotations WHERE leg_id = ?3 AND step_idx = ?4 ORDER BY id",
                params![id, idx, source, from],
            )?;
            let reports: Vec<i64> = {
                let mut q = tx.prepare("SELECT id FROM test_reports WHERE leg = ?1 AND step_idx = ?2 ORDER BY id")?;
                q.query_map(params![source, from], |r| r.get(0))?.collect::<Result<_, _>>()?
            };
            for report in reports {
                tx.execute("INSERT INTO test_reports (leg, step_idx, path, format, object, cases, failed, ts) SELECT ?1, ?2, path, format, object, cases, failed, ?3 FROM test_reports WHERE id = ?4", params![id, idx, now, report])?;
                let copy = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO test_results (repo_id, case_id, run_id, leg, leg_key, attempt, branch, sha, report, outcome, duration_ms, message, trace, line, retried, quarantined, ts)
                     SELECT repo_id, case_id, ?1, ?2, ?3, ?4, ?5, ?6, ?7, outcome, duration_ms, message, trace, line, retried, quarantined, ?8 FROM test_results WHERE report = ?9 ORDER BY id",
                    params![run, id, key, attempt, branch, sha, copy, now, report],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    hub.emit_job(&leg.id).await;
    Ok(())
}

#[derive(Deserialize)]
struct RecordIn {
    /// The step's unit (W24-R01): the ledger keys it (W24-R30).
    unit: Unit,
    step: u32,
    #[serde(default)]
    ms: u64,
    /// How long the result stays reusable (the step's `memo.max-age`): its files are kept as long.
    #[serde(default)]
    max_age: Option<u64>,
    #[serde(default)]
    outputs: BTreeMap<String, String>,
    /// Observed files read (including `.gitignore`d files) bound into the strong key (AD-2).
    #[serde(default)]
    reads: PathSet,
    /// Optional runner signature list (W24-R22); server countersigns with `Seal`.
    #[serde(default)]
    signatures: Vec<String>,
    /// The lease it executed under (W28-R72), let go once its result is kept.
    #[serde(default)]
    lease: Option<String>,
}

#[derive(Deserialize)]
struct AuditIn {
    unit: Unit,
    step: u32,
    #[serde(default)]
    ms: u64,
    #[serde(default)]
    outputs: BTreeMap<String, String>,
    #[serde(default)]
    reads: PathSet,
    #[serde(default)]
    signatures: Vec<String>,
}

/// Stages an uploaded object under `scope` until `until`, without overwriting a committed
/// entry's `key` value or shortening an already longer `at` (P0 #1).
fn stage_object(c: &rusqlite::Connection, scope: &str, digest: &str, until: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO work_records (family, key, value, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (family, key) DO UPDATE SET at = MAX(at, excluded.at)",
        params![Family::Object.name(), format!("{scope}{digest}"), STAGED_MARKER, until],
    )?;
    Ok(())
}

/// An object an entry refers to, kept in the scope until `until` at least: of every result that
/// refers to it, the one reusable longest says (so a tree's files are kept as long as it is).
/// Upgrades a `STAGED_MARKER` entry to the committed `until` so staging TTL never pins short-lived
/// `max_age` entries past their intended expiry.
fn keep_object(c: &rusqlite::Connection, scope: &str, digest: &str, key: &Key, until: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO work_records (family, key, value, at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (family, key) DO UPDATE SET
            value = excluded.value,
            at = CASE WHEN value = ?5 THEN excluded.at ELSE MAX(at, excluded.at) END",
        params![Family::Object.name(), format!("{scope}{digest}"), key.hex().as_bytes(), until, STAGED_MARKER],
    )?;
    Ok(())
}

/// Lets go of the objects no step's result can be reused for any more (their `at` has passed):
/// the content store collects each once nothing else refers to it (`cas::collect`). How many.
pub async fn sweep(hub: &Hub) -> anyhow::Result<usize> {
    let now = crate::util::now_unix();
    let n = hub.store.call(move |c| Ok(c.execute("DELETE FROM work_records WHERE family = ?1 AND at < ?2", params![Family::Object.name(), now])?)).await?;
    if n > 0 {
        tracing::debug!(objects = n, "steps' kept files let go: no result of theirs is reusable any more");
    }
    Ok(n)
}

/// The bytes of a stored object up to `max`, when it's there.
async fn read_object(hub: &Hub, digest: &str, max: u64) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(obj) = cas::object(hub, digest).await? else { return Ok(None) };
    anyhow::ensure!(obj.size <= max, "{digest} is {} bytes, more than {max}", obj.size);
    let rx = cas::read(hub, &obj, 0, obj.size);
    let mut out = Vec::with_capacity(usize::try_from(obj.size).unwrap_or(0));
    while let Ok(b) = rx.recv().await {
        out.extend_from_slice(&b);
    }
    anyhow::ensure!(out.len() as u64 == obj.size, "{digest} read back short");
    Ok(Some(out))
}

/// Keeps a step's success (W24-R07: only successes are recorded, so this is all it takes). Its
/// files, the tree and each file in it, must already be owned by `leg.scope` in `work_records`
/// (`Family::Object`) with exact verified `size_bytes` in `cas_index` (never probing or adopting
/// cross-tenant or untrusted `cas_index` blobs; P0 #1).
async fn record(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let r: RecordIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    record_core(hub, leg, r).await
}

async fn record_core(hub: &Arc<Hub>, leg: &LegOf, r: RecordIn) -> Result<Response, Fail> {
    let unit = leg.unit(r.unit);
    let replay = Replay::decode(&r.outputs).map_err(bad)?;
    let now = crate::util::now_unix();
    let mut file_digests: Vec<(String, u64)> = Vec::new();
    if let Some(d) = &replay.files {
        if !is_digest(&d.hash) {
            return Ok(msg(StatusCode::BAD_REQUEST, &format!("the tree {} isn't stored: upload it first", d.hash)));
        }
        // Verify scope ownership BEFORE reading tree bytes from CAS so cross-tenant callers get
        // zero existence, size, or JSON parse oracles (P0 #1).
        let (sc, dh) = (leg.scope.clone(), d.hash.clone());
        let tree_size: Option<u64> = hub
            .store
            .call(move |c| {
                let sz: Option<i64> = c
                    .query_row(
                        "SELECT ci.size FROM work_records wr JOIN cas_index ci ON ci.digest = ?1
                         WHERE wr.family = ?2 AND wr.key = ?3 AND wr.at >= ?4",
                        params![dh, Family::Object.name(), format!("{sc}{dh}"), now],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(sz.and_then(|s| u64::try_from(s).ok()))
            })
            .await
            .map_err(internal)?;
        let Some(actual_tree_size) = tree_size else {
            return Ok(msg(StatusCode::BAD_REQUEST, &format!("the tree {} isn't stored: upload it first", d.hash)));
        };
        if actual_tree_size != d.size_bytes {
            return Ok(msg(StatusCode::BAD_REQUEST, &format!("the tree {} is {actual_tree_size} bytes, not {}", d.hash, d.size_bytes)));
        }
        let Some(bytes) = read_object(hub, &d.hash, MAX_TREE).await.map_err(|e| bad(format!("{e:#}")))? else {
            return Ok(msg(StatusCode::BAD_REQUEST, &format!("the tree {} isn't stored: upload it first", d.hash)));
        };
        if Digest::of(&bytes) != *d {
            return Ok(msg(StatusCode::BAD_REQUEST, &format!("the tree {} is {} bytes, not {}", d.hash, bytes.len(), d.size_bytes)));
        }
        let tree: memo::Tree = serde_json::from_slice(&bytes).map_err(|e| bad(format!("the tree {}: {e}", d.hash)))?;
        file_digests.push((d.hash.clone(), d.size_bytes));
        for e in memo::entries(&tree).map_err(bad)? {
            if let memo::Entry::File { digest, .. } = e {
                if !is_digest(&digest.hash) {
                    return Ok(msg(StatusCode::BAD_REQUEST, &format!("{} isn't a valid SHA-256 digest", digest.hash)));
                }
                file_digests.push((digest.hash, digest.size_bytes));
            }
        }
    }
    let until = now.saturating_add(i64::try_from(r.max_age.unwrap_or(memo::MAX_AGE)).unwrap_or(i64::MAX));
    let result = Recorded {
        outcome: "success".into(),
        exit: Some(0),
        outputs: r.outputs,
        provenance: Provenance { repo: leg.repo.clone(), run: leg.run.clone(), leg: leg.id.clone(), step: Some(r.step), attempt: leg.attempt, runner: leg.runner.clone(), commit: leg.sha.clone(), ms: r.ms, finished_at: now, ..Provenance::default() },
        domain: leg.domain_label.clone(),
        signatures: r.signatures,
        ..Recorded::default()
    };
    let fk = flight_key(leg, &unit);
    let scope = leg.scope.clone();
    let reads = r.reads;
    let (signer, runners) = open_seal(hub)?;
    let kept: Result<Key, String> = hub
        .store
        .call(move |c| {
            let seal = work::Seal::new(signer, &runners)?;
            let tx = crate::store::tx(c)?;
            for (o, want_size) in &file_digests {
                let actual: Option<i64> = tx
                    .query_row(
                        "SELECT ci.size FROM work_records wr JOIN cas_index ci ON ci.digest = ?1
                         WHERE wr.family = ?2 AND wr.key = ?3 AND wr.at >= ?4",
                        params![o, Family::Object.name(), format!("{scope}{o}"), now],
                        |r| r.get(0),
                    )
                    .optional()?;
                match actual.and_then(|s| u64::try_from(s).ok()) {
                    None => return Ok(Err(format!("{o} isn't stored: upload it first"))),
                    Some(actual_size) if actual_size != *want_size => {
                        return Ok(Err(format!("{o} is {actual_size} bytes, not {want_size}")));
                    }
                    Some(_) => {}
                }
            }
            let key = match work::write(&tx, Some(&seal), &scope, &unit, &reads, &result)? {
                work::Written::New(k) | work::Written::Reproduced { strong: k, .. } => k,
                work::Written::Conflict { strong, comparison, verdict } => {
                    return Ok(Err(format!("{strong} already holds another result ({comparison:?}): {}", verdict.why())));
                }
                work::Written::Refused(why) => return Ok(Err(why)),
            };
            let mut objects: Vec<&str> = file_digests.iter().map(|(o, _)| o.as_str()).collect();
            objects.sort_unstable();
            objects.dedup();
            for o in objects {
                keep_object(&tx, &scope, o, &key, until)?;
            }
            tx.commit()?;
            Ok(Ok(key))
        })
        .await
        .map_err(internal)?;
    let key = match kept {
        Ok(k) => k,
        Err(e) => return Ok(msg(StatusCode::BAD_REQUEST, &e)),
    };
    // Kept first, then the lease goes and event-driven waiters wake immediately (W28-R72; AD-2).
    if let Some(lease) = r.lease {
        hub.flight.end_and_notify(hub, lease).await.map_err(internal)?;
    } else {
        hub.flight.notify(&fk);
    }
    tracing::debug!(leg = %leg.id, step = r.step, key = %key, "a step's result kept for reuse");
    Ok(srv::json(StatusCode::CREATED, &json!({ "key": key.hex() })))
}

/// Records the outcome of a sampled 2% stochastic background re-execution (AD-2, W24-R23):
/// looks up the hit via [`work::lookup_domain`] with [`work::Seal`] verification, restricts audit
/// mutation strictly to the leg's writable domain, and quarantines / surfaces warnings on mismatch.
async fn audit_reexec(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let a: AuditIn = srv::body_json(req.into_body(), 16 << 20).await.map_err(bad)?;
    let unit = leg.unit(a.unit);
    let now = crate::util::now_unix();
    let observed = Recorded {
        outcome: "success".into(),
        exit: Some(0),
        outputs: a.outputs,
        provenance: Provenance {
            repo: leg.repo.clone(),
            run: leg.run.clone(),
            leg: leg.id.clone(),
            step: Some(a.step),
            attempt: leg.attempt,
            runner: leg.runner.clone(),
            commit: leg.sha.clone(),
            ms: a.ms,
            finished_at: now,
            ..Provenance::default()
        },
        domain: leg.domain_label.clone(),
        signatures: a.signatures,
        ..Recorded::default()
    };
    let (repo, scope, reader_td, reads) = (leg.repo.clone(), leg.scope.clone(), leg.trust_domain.clone(), a.reads);
    let (signer, runners) = open_seal(hub)?;
    let outcome = hub
        .store
        .call(move |c| {
            let seal = work::Seal::new(signer, &runners)?;
            let probe = |recorded: &PathSet| probe_reads(Some(&reads), recorded);
            let dl = work::lookup_domain(c, Some(&seal), &repo, &reader_td, None, &unit, &probe)?;
            let Some(hit) = dl.hit else {
                return Ok(None);
            };
            if dl.source_domain.as_ref().is_some_and(|s| s != &reader_td) {
                return Ok(None);
            }
            let res = work::record_audit(c, Some(&seal), &scope, &unit, &reads, &hit, &observed)?;
            Ok(Some(res))
        })
        .await
        .map_err(internal)?;
    match outcome {
        Some(o) => Ok(srv::json(
            StatusCode::OK,
            &json!({
                "quarantined": o.transition.state.is_quarantined(),
                "warning": o.warning,
                "quarantined_classes": o.quarantined_classes.iter().map(Key::hex).collect::<Vec<_>>(),
            }),
        )),
        None => Ok(srv::status(StatusCode::NO_CONTENT)),
    }
}

#[derive(Deserialize)]
struct MissingIn {
    digests: Vec<String>,
}

/// Which of `digests` to send: all but those the store has and the scope's entries keep (not yet
/// due to go: one that is goes as soon as the next upkeep, so it's sent again).
async fn missing(hub: &Arc<Hub>, leg: &LegOf, req: Request) -> Result<Response, Fail> {
    let m: MissingIn = srv::body_json(req.into_body(), 32 << 20).await.map_err(bad)?;
    if m.digests.len() > MAX_ASKED || !m.digests.iter().all(|d| is_digest(d)) {
        return Ok(msg(StatusCode::BAD_REQUEST, &format!("`digests` lists at most {MAX_ASKED} SHA-256s, as hex")));
    }
    let (scope, asked, now) = (leg.scope.clone(), m.digests, crate::util::now_unix());
    let mut need: Vec<String> = hub
        .store
        .call(move |c| {
            let mut q = c.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM work_records WHERE family = ?1 AND key = ?2 AND at >= ?3) AND EXISTS(SELECT 1 FROM cas_index WHERE digest = ?4)",
            )?;
            let mut need = Vec::new();
            for d in asked {
                let held: bool = q.query_row(params![Family::Object.name(), format!("{scope}{d}"), now, d], |r| r.get(0))?;
                if !held {
                    need.push(d);
                }
            }
            Ok(need)
        })
        .await
        .map_err(internal)?;
    need.sort();
    need.dedup();
    Ok(srv::json(StatusCode::OK, &json!({ "missing": need })))
}

async fn remove_staged(path: std::path::PathBuf) {
    let _ = crate::rt::blocking(move || std::fs::remove_file(path)).await;
}

/// Verifies `staged` against `digest`, puts it in CAS, and records per-scope staging ownership
/// under `leg.scope` (P0 #1). Always removes `staged` via `crate::rt::blocking`.
async fn put_blob_file(hub: &Arc<Hub>, leg: &LegOf, digest: &str, staged: std::path::PathBuf) -> Result<Response, Fail> {
    let p = staged.clone();
    let hashed = crate::rt::blocking(move || crate::sync::blobs::hash_file(&p)).await.map_err(internal)?.map_err(|e| internal(e.into()));
    let got = match hashed {
        Ok(h) => h,
        Err(e) => {
            remove_staged(staged).await;
            return Err(e);
        }
    };
    if got != digest {
        remove_staged(staged).await;
        return Ok(msg(StatusCode::BAD_REQUEST, &format!("the body hashes to {got}, not {digest}")));
    }
    let kept = cas::put_file(hub, &staged).await;
    remove_staged(staged).await;
    let obj = kept.map_err(internal)?;
    let (scope, d_owned) = (leg.scope.clone(), digest.to_owned());
    let until = crate::util::now_unix().saturating_add(STAGING_TTL);
    hub.store
        .call(move |c| Ok(stage_object(c, &scope, &d_owned, until)?))
        .await
        .map_err(internal)?;
    Ok(srv::json(StatusCode::OK, &json!({ "size": obj.size })))
}

/// An object, taken only when it is what its digest says, then staged under `leg.scope` (P0 #1).
async fn put_blob(hub: &Arc<Hub>, leg: &LegOf, digest: &str, req: Request) -> Result<Response, Fail> {
    if !is_digest(digest) {
        return Ok(msg(StatusCode::BAD_REQUEST, "an object is named by its SHA-256, as hex"));
    }
    let staged = cas::staging(hub).join(format!("work-{}", crate::util::new_id()));
    if let Some(dir) = staged.parent().map(std::path::Path::to_path_buf) {
        crate::rt::blocking(move || std::fs::create_dir_all(dir))
            .await
            .map_err(internal)?
            .map_err(|e| internal(e.into()))?;
    }
    let max = hub.cfg.ci.cache.max_entry_gb.saturating_mul(1 << 30);
    if let Err(e) = blob::receive(req, &staged, max).await {
        remove_staged(staged).await;
        return Ok(msg(StatusCode::BAD_REQUEST, &format!("the object: {e:#}")));
    }
    put_blob_file(hub, leg, digest, staged).await
}

/// An object the scope's entries refer to (or a committed trusted entry readable via throwaway
/// clone for PR legs); anything else isn't there, as far as the leg is told (P0 #1).
async fn get_blob(hub: &Arc<Hub>, leg: &LegOf, digest: &str) -> Result<Response, Fail> {
    if !is_digest(digest) {
        return Ok(msg(StatusCode::NOT_FOUND, "no such object"));
    }
    let own_key = format!("{}{digest}", leg.scope);
    let mut read_down_keys = Vec::new();
    if leg.is_pr {
        let trusted_branch = TrustDomain::trusted(&leg.branch).ok();
        if let Some(tb) = trusted_branch
            && leg.trust_domain.may_read(&tb)
        {
            read_down_keys.push(format!("{}{digest}", work::scope(&leg.repo, &tb.label())));
        }
        let global_trusted = TrustDomain::Trusted(String::new());
        if leg.trust_domain.may_read(&global_trusted) {
            read_down_keys.push(format!("{}{digest}", work::scope(&leg.repo, &global_trusted.label())));
        }
    }
    let now = crate::util::now_unix();
    let referred = hub
        .store
        .call(move |c| {
            let own_ok: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_records WHERE family = ?1 AND key = ?2 AND at >= ?3)",
                params![Family::Object.name(), own_key, now],
                |r| r.get(0),
            )?;
            if own_ok {
                return Ok(true);
            }
            for k in &read_down_keys {
                let down_ok: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM work_records WHERE family = ?1 AND key = ?2 AND at >= ?3 AND value != ?4)",
                    params![Family::Object.name(), k, now, STAGED_MARKER],
                    |r| r.get(0),
                )?;
                if down_ok {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
        .map_err(internal)?;
    if !referred {
        return Ok(msg(StatusCode::NOT_FOUND, "no such object"));
    }
    let Some(obj) = cas::object(hub, digest).await.map_err(internal)? else { return Ok(msg(StatusCode::NOT_FOUND, "the object is gone")) };
    let r = srv::response(StatusCode::OK, "application/octet-stream", srv::channel_body(cas::read(hub, &obj, 0, obj.size)));
    Ok(srv::with_header(r, header::CONTENT_LENGTH, &obj.size.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    /// A repository, a run of it (`trust`) and a leg of the run in `hub`'s store, and the leg's
    /// token: what the endpoints need of a leg.
    pub(crate) async fn leg(hub: &Hub, repo: &str, run: &str, leg: &str, trusted: bool) -> anyhow::Result<String> {
        let r = crate::store::Repo { id: format!("r-{repo}"), name: repo.into(), clone_url: format!("https://example.com/{repo}.git"), branches: Vec::new(), poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None };
        let repo_id = hub.store.upsert_repo(r).await?.id;
        let (rid, run_id, leg_id) = (repo_id.clone(), run.to_owned(), leg.to_owned());
        hub.store
            .call(move |c| {
                let number: i64 = c.query_row("SELECT COALESCE(MAX(number), 0) + 1 FROM runs WHERE repo_id = ?1", [&rid], |r| r.get(0))?;
                c.execute(
                    "INSERT OR IGNORE INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at, workflow_id, trust) VALUES (?1, ?2, ?3, 'ci', 'push', 'main', 'abc123', 'running', 1, '.kiln/ci.yaml', ?4)",
                    params![run_id, rid, number, if trusted { "trusted" } else { "untrusted" }],
                )?;
                c.execute("INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent, attempt, job_id) VALUES (?1, ?2, 'build', 'build', 'running', '[]', '[]', '{}', 'runner-a', 1, 'build')", params![leg_id, run_id])?;
                Ok(())
            })
            .await?;
        Ok(token::mint(hub, &token::Leg { leg, run, repo: &repo_id, cache: Vec::new(), cache_mode: "write", ttl: 3600, grant: None }))
    }

    /// The endpoints for `hub` on a port of their own, as the runner reaches the server: its base URL.
    pub(crate) fn serve(hub: Arc<Hub>) -> anyhow::Result<String> {
        struct Work(Arc<Hub>);
        impl srv::Handler for Work {
            async fn handle(self: Arc<Self>, req: Request) -> Response {
                let path = req.uri().path().to_owned();
                let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
                let r = match seg.as_slice() {
                    ["_kiln", "work", "v1", rest @ ..] => route(&self.0, rest, req).await,
                    _ => Ok(msg(StatusCode::NOT_FOUND, "not found")),
                };
                r.unwrap_or_else(|(s, m)| msg(s, &m))
            }
        }
        crate::ci::integrations::alibaba::tests::serve(Arc::new(Work(hub)))
    }

    /// A step's unit as a runner sends it (W24-R30), told apart by its definition. It says it's
    /// trusted: the server keys it in its leg's domain whatever it says (W24-R21).
    fn step_unit(definition: &str) -> Value {
        use kiln_ci::work::key::{Kind, Platform};
        let u = Unit { kind: Kind::Step, definition: definition.into(), secrets: Default::default(), env: BTreeMap::new(), platform: Platform::default(), inputs: BTreeMap::new(), upstream: BTreeMap::new(), trust: "trusted".into() };
        serde_json::to_value(u).unwrap_or_default()
    }

    async fn post(base: &str, token: &str, what: &str, body: &Value) -> anyhow::Result<(u16, Value)> {
        let c = crate::http::client::Client::public()?;
        let resp = c.post(&format!("{base}/_kiln/work/v1/{what}")).bearer(token).json(body).timeout(std::time::Duration::from_secs(30)).send().await?;
        let status = resp.status();
        Ok((status, resp.json(1 << 20).await.unwrap_or(Value::Null)))
    }

    /// W24-R07, R21: a step's success is kept in its leg's scope and found for the same unit;
    /// another domain, another repository or another unit finds nothing; a lookup takes the source
    /// step's log over; an untrusted leg can't say it's trusted, nor can its unit.
    #[test]
    fn w24_r07_steps_are_kept_and_found_in_their_scope() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let first = leg(&hub, "acme/app", "run1", "leg1", true).await?;
            let second = leg(&hub, "acme/app", "run2", "leg2", true).await?;
            let untrusted = leg(&hub, "acme/app", "run3", "leg3", false).await?;
            let other = leg(&hub, "acme/other", "run4", "leg4", true).await?;
            let base = serve(Arc::clone(&hub))?;
            hub.logs.append("leg1", 2, b"built 1\r\n");
            let unit = step_unit("ab");
            let outputs = Replay { outputs: BTreeMap::from([("v".to_owned(), "1".to_owned())]), ..Replay::default() }.encode();
            let (st, v) = post(&base, &first, "lookup", &json!({ "unit": unit, "step": 2 })).await?;
            anyhow::ensure!(st == 204, "nothing yet: {st} {v}");
            let (st, v) = post(&base, &first, "record", &json!({ "unit": unit, "step": 2, "ms": 1500, "outputs": outputs })).await?;
            anyhow::ensure!(st == 201 && v.get("key").and_then(Value::as_str).is_some_and(|k| k.len() == 64), "{st} {v}");
            let (st, v) = post(&base, &second, "lookup", &json!({ "unit": unit, "step": 0 })).await?;
            anyhow::ensure!(st == 200, "{st} {v}");
            anyhow::ensure!(v.pointer("/source/run") == Some(&json!("run1")) && v.pointer("/source/number") == Some(&json!(1)) && v.pointer("/source/step") == Some(&json!(2)) && v.pointer("/source/ms") == Some(&json!(1500)), "{v}");
            anyhow::ensure!(v.pointer("/outputs/output.v") == Some(&json!("1")), "{v}");
            let log = hub.logs.read("leg2", 0).await;
            anyhow::ensure!(log == b"built 1\r\n", "the source's log: {}", String::from_utf8_lossy(&log));
            for (who, t) in [("an untrusted leg", &untrusted), ("another repository", &other)] {
                let (st, v) = post(&base, t, "lookup", &json!({ "unit": unit, "step": 0 })).await?;
                anyhow::ensure!(st == 204, "{who}: {st} {v}");
            }
            let (st, _) = post(&base, &second, "lookup", &json!({ "unit": step_unit("cd"), "step": 0 })).await?;
            anyhow::ensure!(st == 204, "another key");
            // An untrusted leg's record lands in its own domain, whatever it says.
            let (st, v) = post(&base, &untrusted, "record", &json!({ "unit": step_unit("ef"), "step": 0, "outputs": {}, "trusted": true })).await?;
            anyhow::ensure!(st == 201, "{st} {v}");
            let (st, _) = post(&base, &second, "lookup", &json!({ "unit": step_unit("ef"), "step": 0 })).await?;
            anyhow::ensure!(st == 204, "a trusted leg never reads an untrusted result");
            let (st, _) = post(&base, &untrusted, "lookup", &json!({ "unit": step_unit("ef"), "step": 1 })).await?;
            anyhow::ensure!(st == 200, "an untrusted leg reads its own domain's");
            // A tree that isn't stored can't be recorded; a bad token gets nothing at all.
            let files = Replay { files: Some(memo::Digest::of(b"no such tree")), ..Replay::default() }.encode();
            let (st, v) = post(&base, &first, "record", &json!({ "unit": step_unit("12"), "step": 1, "outputs": files })).await?;
            anyhow::ensure!(st == 400, "{st} {v}");
            let (st, _) = post(&base, "not-a-token", "lookup", &json!({ "unit": unit, "step": 0 })).await?;
            anyhow::ensure!(st == 401, "{st}");
            Ok(())
        })
    }

    async fn put(base: &str, token: &str, digest: &str, body: Vec<u8>) -> anyhow::Result<u16> {
        let c = crate::http::client::Client::public()?;
        Ok(c.put(&format!("{base}/_kiln/work/v1/blobs/{digest}")).bearer(token).body(body).timeout(Duration::from_secs(30)).send().await?.status())
    }

    async fn get(base: &str, token: &str, digest: &str) -> anyhow::Result<(u16, Vec<u8>)> {
        let c = crate::http::client::Client::public()?;
        let resp = c.get(&format!("{base}/_kiln/work/v1/blobs/{digest}")).bearer(token).timeout(Duration::from_secs(30)).send().await?;
        let status = resp.status();
        Ok((status, resp.bytes(1 << 20).await?.to_vec()))
    }

    /// W24-R07: a step's files go up as a tree and the files in it, only what its scope lacks, each
    /// checked against its digest; its result is kept once they're all there, and they read back in
    /// that scope alone. They're kept as long as the result is reusable (the longest `max_age` of
    /// those that refer to them); then a lookup no longer finds it and the upkeep lets them go.
    #[test]
    fn w24_r07_a_steps_files_are_kept_while_its_result_is_reusable() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let first = leg(&hub, "acme/app", "run1", "leg1", true).await?;
            let second = leg(&hub, "acme/app", "run2", "leg2", true).await?;
            let other = leg(&hub, "acme/other", "run3", "leg3", true).await?;
            let base = serve(Arc::clone(&hub))?;
            let (bin, script) = (b"built\n".to_vec(), b"#!/bin/sh\n".to_vec());
            let entries = [memo::Entry::File { path: "out/bin".into(), digest: Digest::of(&bin), executable: false }, memo::Entry::File { path: "out/run.sh".into(), digest: Digest::of(&script), executable: true }];
            let tree = serde_json::to_vec(&memo::tree(&entries).map_err(anyhow::Error::msg)?)?;
            let td = Digest::of(&tree);
            let objects = [(Digest::of(&bin), bin), (Digest::of(&script), script), (td.clone(), tree.clone())];
            let digests: Vec<&String> = objects.iter().map(|(d, _)| &d.hash).collect();
            let missing = |v: &Value| v.get("missing").and_then(Value::as_array).map_or(0, Vec::len);
            let (st, v) = post(&base, &first, "missing", &json!({ "digests": digests })).await?;
            anyhow::ensure!(st == 200 && missing(&v) == 3, "all three to send: {st} {v}");
            let files = Replay { outputs: BTreeMap::from([("made".to_owned(), "yes".to_owned())]), files: Some(td.clone()), ..Replay::default() }.encode();
            let (unit, step) = (step_unit("ab"), json!(0));
            let (st, v) = post(&base, &first, "record", &json!({ "unit": unit, "step": step, "outputs": files })).await?;
            anyhow::ensure!(st == 400, "its files aren't there yet: {st} {v}");
            anyhow::ensure!(put(&base, &first, &td.hash, b"not the tree".to_vec()).await? == 400, "a body that isn't its digest's");
            for (d, body) in &objects {
                anyhow::ensure!(put(&base, &first, &d.hash, body.clone()).await? == 200, "{}", d.hash);
            }
            let (st, v) = post(&base, &first, "record", &json!({ "unit": unit, "step": step, "max_age": 3600, "outputs": files })).await?;
            anyhow::ensure!(st == 201, "{st} {v}");
            // Kept in its scope: nothing more to send there; everything elsewhere, as if never seen.
            let (_, v) = post(&base, &second, "missing", &json!({ "digests": digests })).await?;
            anyhow::ensure!(missing(&v) == 0, "{v}");
            let (_, v) = post(&base, &other, "missing", &json!({ "digests": digests })).await?;
            anyhow::ensure!(missing(&v) == 3, "another repository is never told: {v}");
            anyhow::ensure!(get(&base, &second, &td.hash).await? == (200, tree.clone()), "its tree reads back in its scope");
            anyhow::ensure!(get(&base, &other, &td.hash).await?.0 == 404, "and nowhere else");
            let (st, v) = post(&base, &second, "lookup", &json!({ "unit": unit, "step": 0, "max_age": 3600 })).await?;
            anyhow::ensure!(st == 200 && v.pointer("/outputs/files") == Some(&json!(td.to_string())) && v.pointer("/outputs/output.made") == Some(&json!("yes")), "{st} {v}");
            // The longest `max_age` of the results that refer to a file keeps it.
            let (st, _) = post(&base, &first, "record", &json!({ "unit": step_unit("cd"), "step": 1, "max_age": 30 * 86_400, "outputs": files })).await?;
            anyhow::ensure!(st == 201, "{st}");
            let (st, _) = post(&base, &first, "record", &json!({ "unit": step_unit("ef"), "step": 2, "max_age": 60, "outputs": files })).await?;
            anyhow::ensure!(st == 201, "{st}");
            let due: Option<i64> = hub.store.call(|c| Ok(c.query_row("SELECT MIN(at) FROM work_records WHERE family = 'work.object'", [], |r| r.get(0))?)).await?;
            anyhow::ensure!(due.is_some_and(|at| at > crate::util::now_unix() + 29 * 86_400), "kept for the longest: {due:?}");
            // Once no result can be reused, the lookup finds nothing and the upkeep lets the files go.
            hub.store.call(|c| Ok(c.execute("UPDATE work_records SET at = 0 WHERE family = 'work.object'", [])?)).await?;
            let (st, _) = post(&base, &second, "lookup", &json!({ "unit": unit, "step": 0 })).await?;
            anyhow::ensure!(st == 204, "its files are due to go: {st}");
            anyhow::ensure!(sweep(&hub).await? == 3, "the tree and its two files");
            let (_, v) = post(&base, &second, "missing", &json!({ "digests": digests })).await?;
            anyhow::ensure!(missing(&v) == 3, "{v}");
            anyhow::ensure!(get(&base, &second, &td.hash).await?.0 == 404, "no longer the scope's");
            Ok(())
        })
    }

    /// AD-2: Event-driven `Changed` single-flight wakeup eliminates the 500 ms SQLite poll — a
    /// waiter wakes immediately upon holder notification AND `Flights.waiters` prunes to 0 entries
    /// once waiters drop (even when no notification arrives; AD-2 Blocker #11).
    #[test]
    fn ad2_event_driven_flight_wakeup_eliminates_poll() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let flights = Arc::new(Flights::default());
            {
                let sub = flights.subscribe("acme/app|deadbeef");
                assert_eq!(flights.waiter_count(), 1);
                let listen = sub.listen();
                let f2 = Arc::clone(&flights);
                let notified_at = Arc::new(Mutex::new(None::<std::time::Instant>));
                let stamp = Arc::clone(&notified_at);
                crate::rt::spawn(async move {
                    crate::rt::sleep(Duration::from_millis(10)).await;
                    *stamp.lock() = Some(std::time::Instant::now());
                    f2.notify("acme/app|deadbeef");
                });
                crate::rt::timeout(Duration::from_secs(5), listen).await.map_err(|_| anyhow::anyhow!("event-driven flight waiter did not wake"))?;
                let woke_at = std::time::Instant::now();
                let sent = notified_at.lock().ok_or_else(|| anyhow::anyhow!("notifier timestamp missing"))?;
                let wake_latency = woke_at.saturating_duration_since(sent);
                anyhow::ensure!(wake_latency < Duration::from_millis(250), "woke {wake_latency:?} after notify, expected immediate event-driven wakeup");
            }
            assert_eq!(flights.waiter_count(), 0, "Flights.waiters must prune to 0 after notified waiter drops");

            // Un-notified waiter (e.g. timed out or disconnected) also prunes cleanly to 0 on drop,
            // EVEN when an external strong `Arc` clone (simulating concurrent `notify()`) is held!
            {
                let sub = flights.subscribe("acme/app|never-notified");
                let held_by_notify = Arc::clone(&sub.sig);
                assert_eq!(flights.waiter_count(), 1);
                drop(sub);
                assert_eq!(flights.waiter_count(), 0, "entry must prune immediately even while notify() still holds strong Arc");
                drop(held_by_notify);
            }
            // Two concurrent waiters on the same key: dropping one keeps the entry until the second drops.
            {
                let sub1 = flights.subscribe("acme/app|shared");
                let sub2 = flights.subscribe("acme/app|shared");
                assert_eq!(flights.waiter_count(), 1);
                drop(sub1);
                assert_eq!(flights.waiter_count(), 1, "remaining waiter must still be reachable by notify()");
                drop(sub2);
                assert_eq!(flights.waiter_count(), 0);
            }
            Ok(())
        })
    }

    /// AD-2 Blocker #6: Scoped `TrustDomain` consistency (`pr:43` self-hits, `pr:43` vs `pr:44`
    /// isolation, `pr:43` read-down from `trusted:main` with `throwaway_clone=true`) AND strict
    /// Phase-2 `probe_reads` rejecting empty/omitted `reads` against non-empty recorded `PathSet`.
    #[test]
    fn ad2_pr_scoped_self_hit_cross_pr_isolation_and_empty_reads_rejection() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let signer = crate::ci::attest::Signer::open(dir.path())?;
            let runners = BTreeMap::new();
            let store = crate::store::Store::in_memory()?;
            store
                .call(move |c| {
                    let seal = work::Seal::new(&signer, &runners)?;
                    let pr43 = TrustDomain::untrusted("43").map_err(anyhow::Error::msg)?;
                    let pr44 = TrustDomain::untrusted("44").map_err(anyhow::Error::msg)?;
                    let main_td = TrustDomain::trusted("main").map_err(anyhow::Error::msg)?;

                    let mk_unit = |td: &TrustDomain, def: &str| Unit {
                        kind: kiln_ci::work::key::Kind::Step,
                        definition: def.into(),
                        secrets: BTreeSet::new(),
                        env: BTreeMap::new(),
                        platform: kiln_ci::work::key::Platform::default(),
                        inputs: BTreeMap::new(),
                        upstream: BTreeMap::new(),
                        trust: td.label(),
                    };
                    let reads_v1 = PathSet::from([("src/gen.gen".to_owned(), Read::File("sha256:aaa".into()))]);
                    let reads_v2 = PathSet::from([("src/gen.gen".to_owned(), Read::File("sha256:bbb".into()))]);
                    let pr43_rec = Recorded {
                        outcome: "success".into(),
                        exit: Some(0),
                        outputs: BTreeMap::from([("out".into(), "from-pr43".into())]),
                        domain: pr43.label(),
                        ..Recorded::default()
                    };

                    // PR #43 records under `acme/app|pr:43|` with non-empty `reads_v1`.
                    let sc43 = work::scope("acme/app", &pr43.label());
                    work::write(c, Some(&seal), &sc43, &mk_unit(&pr43, "step-pr"), &reads_v1, &pr43_rec)?;

                    // PR #43 self-hits when matching `reads_v1` is supplied (`throwaway_clone=false`).
                    let hit43 = work::lookup_domain(c, Some(&seal), "acme/app", &pr43, Some("main"), &mk_unit(&pr43, "step-pr"), &|rec| probe_reads(Some(&reads_v1), rec))?;
                    assert!(hit43.hit.is_some() && !hit43.throwaway_clone, "PR #43 must self-hit in pr:43");

                    // Empty or omitted `reads` MUST NOT bypass Phase-2 strong-key verification!
                    let bypass_empty = work::lookup_domain(c, Some(&seal), "acme/app", &pr43, Some("main"), &mk_unit(&pr43, "step-pr"), &|rec| probe_reads(Some(&PathSet::new()), rec))?;
                    assert!(bypass_empty.hit.is_none(), "empty reads must NOT match non-empty recorded PathSet");
                    let bypass_none = work::lookup_domain(c, Some(&seal), "acme/app", &pr43, Some("main"), &mk_unit(&pr43, "step-pr"), &|rec| probe_reads(None, rec))?;
                    assert!(bypass_none.hit.is_none(), "omitted reads must NOT match non-empty recorded PathSet");
                    let mutated = work::lookup_domain(c, Some(&seal), "acme/app", &pr43, Some("main"), &mk_unit(&pr43, "step-pr"), &|rec| probe_reads(Some(&reads_v2), rec))?;
                    assert!(mutated.hit.is_none(), "changed file digest must miss");

                    // PR #44 MUST NOT read PR #43's entry!
                    let hit44 = work::lookup_domain(c, Some(&seal), "acme/app", &pr44, Some("main"), &mk_unit(&pr44, "step-pr"), &|rec| probe_reads(Some(&reads_v1), rec))?;
                    assert!(hit44.hit.is_none(), "PR #44 must be strictly isolated from PR #43");

                    // Trusted `main` records `step-shared` -> PR #44 reads down with `throwaway_clone = true`.
                    let sc_main = work::scope("acme/app", &main_td.label());
                    let main_rec = Recorded {
                        outcome: "success".into(),
                        exit: Some(0),
                        outputs: BTreeMap::from([("out".into(), "from-main".into())]),
                        domain: main_td.label(),
                        ..Recorded::default()
                    };
                    work::write(c, Some(&seal), &sc_main, &mk_unit(&main_td, "step-shared"), &reads_v1, &main_rec)?;
                    let dl = work::lookup_domain(c, Some(&seal), "acme/app", &pr44, Some("main"), &mk_unit(&pr44, "step-shared"), &|rec| probe_reads(Some(&reads_v1), rec))?;
                    assert!(dl.hit.is_some() && dl.throwaway_clone && dl.source_domain == Some(main_td), "PR #44 reads trusted:main via throwaway clone");
                    Ok(())
                })
                .await
        })
    }

    /// AD-2: `Seal` server countersigning rejects tampered ledger rows on lookup (zero sockets).
    #[test]
    fn ad2_seal_countersign_rejects_tampered_row() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let signer = crate::ci::attest::Signer::open(dir.path())?;
            let runners = BTreeMap::new();
            let store = crate::store::Store::in_memory()?;
            let sc = work::scope("acme/app", "trusted");
            let u = Unit {
                kind: kiln_ci::work::key::Kind::Step,
                definition: "cargo check".into(),
                secrets: BTreeSet::new(),
                env: BTreeMap::new(),
                platform: kiln_ci::work::key::Platform::default(),
                inputs: BTreeMap::new(),
                upstream: BTreeMap::new(),
                trust: "trusted".into(),
            };
            let rec = Recorded {
                outcome: "success".into(),
                exit: Some(0),
                outputs: BTreeMap::from([("ok".into(), "true".into())]),
                domain: "trusted".into(),
                ..Recorded::default()
            };
            let _strong = store
                .call(move |c| {
                    let s = work::Seal::new(&signer, &runners)?;
                    let strong = match work::write(c, Some(&s), &sc, &u, &PathSet::new(), &rec)? {
                        work::Written::New(k) => k,
                        other => anyhow::bail!("expected New, got {other:?}"),
                    };
                    let same = |p: &PathSet| p.clone();
                    let dl = work::lookup_domain(c, Some(&s), "acme/app", &TrustDomain::Trusted(String::new()), None, &u, &same)?;
                    anyhow::ensure!(dl.hit.is_some(), "countersigned entry must hit");

                    // Tamper with stored output JSON directly in SQLite -> Seal verification MUST pass over it.
                    let row_key = format!("{sc}{}", strong.hex());
                    let raw = work::get(c, Family::Result, &row_key)?.ok_or_else(|| anyhow::anyhow!("missing row"))?;
                    let mut tampered: Recorded = serde_json::from_slice(&raw)?;
                    tampered.outputs.insert("ok".into(), "forged".into());
                    work::put(c, Family::Result, &row_key, &serde_json::to_vec(&tampered)?, 2)?;
                    let dl2 = work::lookup_domain(c, Some(&s), "acme/app", &TrustDomain::Trusted(String::new()), None, &u, &same)?;
                    anyhow::ensure!(dl2.hit.is_none(), "tampered entry must be rejected by Seal verification");
                    Ok(strong)
                })
                .await?;
            Ok(())
        })
    }

    /// P0 #1: Cross-tenant arbitrary CAS exfiltration, existence/size oracle, untrusted PR adoption,
    /// and forged `Entry::File.digest.size_bytes` are ALL rejected across `put_blob`, `record`,
    /// `ops_record`, and `get_blob` (zero sockets).
    #[test]
    fn ad2_cross_tenant_and_untrusted_pr_cas_exfiltration_and_forged_size_rejected() -> anyhow::Result<()> {
        use http_body_util::BodyExt as _;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let dir = tempfile::tempdir()?;

            let mk_leg = |hub: Arc<Hub>, repo: &'static str, run: &'static str, leg_id: &'static str, event: &'static str, number: i64, trusted: bool| async move {
                let r = crate::store::Repo {
                    id: format!("r-{repo}"),
                    name: repo.into(),
                    clone_url: format!("https://example.com/{repo}.git"),
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 0,
                    last_polled_at: None,
                    last_error: None,
                    mode: "upstream".into(),
                    default_branch: None,
                    mirror: None,
                };
                let repo_id = hub.store.upsert_repo(r).await?.id;
                hub.store
                    .call(move |c| {
                        c.execute(
                            "INSERT OR IGNORE INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at, workflow_id, trust) VALUES (?1, ?2, ?3, 'ci', ?4, 'main', 'abc123', 'running', 1, '.kiln/ci.yaml', ?5)",
                            params![run, repo_id, number, event, if trusted { "trusted" } else { "untrusted" }],
                        )?;
                        c.execute(
                            "INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent, attempt, job_id) VALUES (?1, ?2, 'build', 'build', 'running', '[]', '[]', '{}', 'runner-a', 1, 'build')",
                            params![leg_id, run],
                        )?;
                        Ok(())
                    })
                    .await?;
                let tok = token::mint(&hub, &token::Leg { leg: leg_id, run, repo: &format!("r-{repo}"), cache: Vec::new(), cache_mode: "write", ttl: 3600, grant: None });
                let claims = token::verify(&hub, &tok).ok_or_else(|| anyhow::anyhow!("verify minted token"))?;
                leg_of(&hub, &claims).await?.ok_or_else(|| anyhow::anyhow!("missing leg_of"))
            };

            let repo_a = mk_leg(Arc::clone(&hub), "acme/alpha", "run-a", "leg-a", "push", 1, true).await?;
            let pr_42 = mk_leg(Arc::clone(&hub), "acme/alpha", "run-pr42", "leg-pr42", "pull_request", 42, false).await?;
            let repo_b = mk_leg(Arc::clone(&hub), "evil/beta", "run-b", "leg-b", "push", 1, true).await?;

            let mk_unit = |def: &str| Unit {
                kind: kiln_ci::work::key::Kind::Step,
                definition: def.into(),
                secrets: BTreeSet::new(),
                env: BTreeMap::new(),
                platform: kiln_ci::work::key::Platform::default(),
                inputs: BTreeMap::new(),
                upstream: BTreeMap::new(),
                trust: "trusted".into(),
            };
            async fn stage_put(hub: &Arc<Hub>, dir: &std::path::Path, l: &LegOf, bytes: &[u8]) -> anyhow::Result<Digest> {
                let path = dir.join(format!("up-{}", crate::util::new_id()));
                let digest = crate::util::sha256_hex(bytes);
                std::fs::write(&path, bytes)?;
                let resp = put_blob_file(hub, l, &digest, path).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
                anyhow::ensure!(resp.status() == StatusCode::OK, "put_blob_file failed: {}", resp.status());
                Ok(Digest::of(bytes))
            }
            let body_str = |resp: Response| async move {
                let st = resp.status();
                let bytes = resp.into_body().collect().await.map_err(|e| anyhow::anyhow!("{e}"))?.to_bytes();
                Ok::<(StatusCode, String), anyhow::Error>((st, String::from_utf8_lossy(&bytes).into_owned()))
            };

            // 1. Seed a Repo A global `cas_index` blob (e.g. CI artifact — never in work_records)
            //    AND a Repo A `trusted:main` staged-only blob AND a committed `trusted:main` blob.
            let artifact_bytes = b"repo-a-secret-ci-artifact-payload";
            let art_path = dir.path().join("artifact.bin");
            std::fs::write(&art_path, artifact_bytes)?;
            let art_obj = cas::put_file(&hub, &art_path).await?;
            let art_dig = Digest { hash: art_obj.digest.clone(), size_bytes: art_obj.size };

            let staged_bytes = b"repo-a-trusted-main-staged-only";
            let staged_dig = stage_put(&hub, dir.path(), &repo_a, staged_bytes).await?;

            let committed_bytes = b"repo-a-trusted-main-committed-file";
            let committed_dig = stage_put(&hub, dir.path(), &repo_a, committed_bytes).await?;
            let committed_tree_bytes = serde_json::to_vec(
                &memo::tree(&[memo::Entry::File { path: "out/a.bin".into(), digest: committed_dig.clone(), executable: false }]).map_err(anyhow::Error::msg)?,
            )?;
            let committed_tree_dig = stage_put(&hub, dir.path(), &repo_a, &committed_tree_bytes).await?;
            let rec_a = record_core(
                &hub,
                &repo_a,
                RecordIn {
                    unit: mk_unit("a-commit"),
                    step: 0,
                    ms: 10,
                    max_age: Some(3600),
                    outputs: Replay { files: Some(committed_tree_dig.clone()), ..Replay::default() }.encode(),
                    reads: PathSet::new(),
                    signatures: Vec::new(),
                    lease: None,
                },
            )
            .await
            .map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(rec_a.status(), StatusCode::CREATED);

            let nonexistent_dig = Digest::of(b"definitely-never-uploaded-anywhere");

            // 2. Both Repo B and Untrusted PR #42 MUST fail identically (zero existence/size oracle)
            //    trying to probe/adopt/exfiltrate Repo A's `cas_index` artifact or `trusted:main` blobs!
            for (who, attacker) in [("repo_b", &repo_b), ("pr_42", &pr_42)] {
                // 2a. Probe via `/record` with `replay.files = Some(victim)` using wrong size (1 byte):
                //     MUST return identical 400 "isn't stored" as a nonexistent hash (no size/JSON oracle).
                let probe_real = body_str(
                    record_core(
                        &hub,
                        attacker,
                        RecordIn {
                            unit: mk_unit(&format!("{who}-probe-real")),
                            step: 0,
                            ms: 1,
                            max_age: Some(3600),
                            outputs: Replay { files: Some(Digest { hash: art_dig.hash.clone(), size_bytes: 1 }), ..Replay::default() }.encode(),
                            reads: PathSet::new(),
                            signatures: Vec::new(),
                            lease: None,
                        },
                    )
                    .await
                    .map_err(|(_, m)| anyhow::anyhow!(m))?,
                )
                .await?;
                let probe_missing = body_str(
                    record_core(
                        &hub,
                        attacker,
                        RecordIn {
                            unit: mk_unit(&format!("{who}-probe-miss")),
                            step: 0,
                            ms: 1,
                            max_age: Some(3600),
                            outputs: Replay { files: Some(Digest { hash: nonexistent_dig.hash.clone(), size_bytes: 1 }), ..Replay::default() }.encode(),
                            reads: PathSet::new(),
                            signatures: Vec::new(),
                            lease: None,
                        },
                    )
                    .await
                    .map_err(|(_, m)| anyhow::anyhow!(m))?,
                )
                .await?;
                assert_eq!(probe_real.0, StatusCode::BAD_REQUEST, "{who}: {probe_real:?}");
                assert_eq!(probe_missing.0, StatusCode::BAD_REQUEST, "{who}: {probe_missing:?}");
                assert!(probe_real.1.contains("isn't stored: upload it first"), "{who} leaked existence/size: {}", probe_real.1);

                // 2b. Upload attacker's own tree referencing Repo A's artifact, staged, and committed blobs:
                //     `/record` MUST reject EVERY ONE without adopting into attacker's scope!
                for (label, victim) in [("artifact", &art_dig), ("staged", &staged_dig), ("committed", &committed_dig)] {
                    let evil_tree = serde_json::to_vec(
                        &memo::tree(&[memo::Entry::File { path: "stolen.bin".into(), digest: victim.clone(), executable: false }]).map_err(anyhow::Error::msg)?,
                    )?;
                    let evil_tree_dig = stage_put(&hub, dir.path(), attacker, &evil_tree).await?;
                    let (st, txt) = body_str(
                        record_core(
                            &hub,
                            attacker,
                            RecordIn {
                                unit: mk_unit(&format!("{who}-adopt-{label}")),
                                step: 0,
                                ms: 1,
                                max_age: Some(3600),
                                outputs: Replay { files: Some(evil_tree_dig), ..Replay::default() }.encode(),
                                reads: PathSet::new(),
                                signatures: Vec::new(),
                                lease: None,
                            },
                        )
                        .await
                        .map_err(|(_, m)| anyhow::anyhow!(m))?,
                    )
                    .await?;
                    assert_eq!(st, StatusCode::BAD_REQUEST, "{who} adopted {label}: {txt}");
                    assert!(txt.contains("isn't stored: upload it first"), "{who}/{label}: {txt}");

                    // 2c. `/ops/record` MUST also reject adopting victim's blob!
                    let (op_st, op_txt) = body_str(
                        ops_record_core(
                            &hub,
                            attacker,
                            OpIn {
                                op: kiln_ci::work::ops::Op::Merge,
                                inputs: BTreeMap::new(),
                                outputs: BTreeMap::from([("tree".into(), format!("sha256:{}", victim.hash))]),
                                ms: 1,
                            },
                        )
                        .await
                        .map_err(|(_, m)| anyhow::anyhow!(m))?,
                    )
                    .await?;
                    assert_eq!(op_st, StatusCode::BAD_REQUEST, "{who} ops_record adopted {label}: {op_txt}");
                    assert!(op_txt.contains("isn't stored: upload it first"), "{who}/ops/{label}: {op_txt}");
                }

                // 2d. `/blobs/<d>` MUST 404 on Repo A's `cas_index` artifact and staged-only blob!
                assert_eq!(get_blob(&hub, attacker, &art_dig.hash).await.map_err(|(_, m)| anyhow::anyhow!(m))?.status(), StatusCode::NOT_FOUND, "{who} exfiltrated artifact");
                assert_eq!(get_blob(&hub, attacker, &staged_dig.hash).await.map_err(|(_, m)| anyhow::anyhow!(m))?.status(), StatusCode::NOT_FOUND, "{who} exfiltrated staged blob");
            }
            // Repo B ALSO gets 404 on Repo A's committed memo blob!
            assert_eq!(get_blob(&hub, &repo_b, &committed_dig.hash).await.map_err(|(_, m)| anyhow::anyhow!(m))?.status(), StatusCode::NOT_FOUND);

            // 3. Forged `Entry::File.digest.size_bytes` MUST be rejected even by Repo A (owner)!
            let honest_bytes = b"exact-12byte";
            let honest_dig = stage_put(&hub, dir.path(), &repo_a, honest_bytes).await?;
            let forged_file = Digest { hash: honest_dig.hash.clone(), size_bytes: honest_dig.size_bytes + 999 };
            let forged_tree = serde_json::to_vec(
                &memo::tree(&[memo::Entry::File { path: "out/lie.bin".into(), digest: forged_file, executable: false }]).map_err(anyhow::Error::msg)?,
            )?;
            let forged_tree_dig = stage_put(&hub, dir.path(), &repo_a, &forged_tree).await?;
            let (st, txt) = body_str(
                record_core(
                    &hub,
                    &repo_a,
                    RecordIn {
                        unit: mk_unit("forged-file-size"),
                        step: 0,
                        ms: 1,
                        max_age: Some(3600),
                        outputs: Replay { files: Some(forged_tree_dig), ..Replay::default() }.encode(),
                        reads: PathSet::new(),
                        signatures: Vec::new(),
                        lease: None,
                    },
                )
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?,
            )
            .await?;
            assert_eq!(st, StatusCode::BAD_REQUEST, "forged Entry::File size_bytes must be rejected: {txt}");
            assert!(txt.contains("bytes, not"), "expected size mismatch error, got: {txt}");

            // 4. Honest Repo A `ops_record_core` on its own staged blob succeeds!
            let op_ok = ops_record_core(
                &hub,
                &repo_a,
                OpIn {
                    op: kiln_ci::work::ops::Op::Merge,
                    inputs: BTreeMap::new(),
                    outputs: BTreeMap::from([("tree".into(), format!("sha256:{}", honest_dig.hash))]),
                    ms: 5,
                },
            )
            .await
            .map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(op_ok.status(), StatusCode::CREATED);
            Ok(())
        })
    }
}
