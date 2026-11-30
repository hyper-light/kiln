//! `kiln server`: wires every subsystem together under in-process supervision.
//!
//! ```text
//!  supervised children        restart on error/panic with backoff
//!  ├─ http          hyper on hyper-rt: UI, API, websockets, /metrics
//!  ├─ net           QUIC events → hub
//!  ├─ scheduler     queue → agents / pods, timeouts, lost agents
//!  ├─ gitops-*      discovery, polling, schedules
//!  ├─ k8s-reaper    pod lifecycle (Kubernetes mode)
//!  ├─ sampler       server host metrics
//!  ├─ retention     prune old runs + logs
//!  ├─ discovery     multicast DNS: announce `_kiln._tcp.local.`, browse for other kiln instances
//!  └─ peer-node     in-process unified peer node (shared convo::raft, convo::store, P2P reach)
//! ```

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use futures::FutureExt as _;

use crate::rt::Shutdown;

use crate::config::Config;
use crate::hub::Hub;
use crate::sup::{self, Registry};

/// A runner seen this recently before the server started counts as connected before it.
const RUNNERS_BEFORE_S: i64 = 900;

pub fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(Registry::default)
}

fn host_of(addr: &str) -> Option<String> {
    let s = addr.split("://").last()?.split('/').next()?;
    let host = s.rsplit_once(':').map_or(s, |(h, _)| h).trim_matches(|c| c == '[' || c == ']');
    (!host.is_empty()).then(|| host.to_owned())
}

pub fn admin_token(cfg: &Config) -> anyhow::Result<String> {
    if let Ok(t) = std::env::var("KILN_ADMIN_TOKEN")
        && !t.trim().is_empty() {
            return Ok(t.trim().to_owned());
        }
    let path = cfg.server.admin_token_file.clone().unwrap_or_else(|| cfg.data("admin.token"));
    crate::util::load_or_create_token(&path).with_context(|| format!("admin token at {}", path.display()))
}

pub fn token_path(cfg: &Config) -> PathBuf {
    cfg.server.admin_token_file.clone().unwrap_or_else(|| cfg.data("admin.token"))
}

pub async fn run(cfg: Config, shutdown: Shutdown) -> anyhow::Result<()> {
    // Keep `run`'s caller frame small (a single heap-pinned future pointer) so spawning or awaiting
    // `server::run` on a 2 MiB hyper-rt shard stack never overflows in debug builds.
    #[inline(never)]
    fn box_run(cfg: Config, shutdown: Shutdown) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
        Box::pin(run_inner(cfg, shutdown))
    }
    box_run(cfg, shutdown).await
}

#[allow(clippy::disallowed_methods)] // (b) accept failed: retried after a picked backoff
async fn run_inner(cfg: Config, shutdown: Shutdown) -> anyhow::Result<()> {
    // When this start began: how long it takes to answer runners is the restart expected while none is learned
    // (`crate::hub::admission`).
    let began = std::time::Instant::now();
    crate::os::start_reaper();
    // Each shard's health on /metrics: its delay, busy share and slow polls (goal 1, plan
    // 01a1a59c2a68 step 1).
    crate::shard_health::start(crate::shard_health::PERIOD);
    // Each shard's queueing delay by class, and what it sheds when it leaves its calm (goal 6, plan
    // 01a1a59c2abe step 4).
    crate::overload::start(cfg.server.shed);
    // jemalloc's dirty pages given back as the kernel says memory is short (join-burst, item 3).
    crate::os::pressure::start();
    // Its binary opened, none of it read: what asks for its build first reads it, off the startup path
    // (`updates::own_binary`).
    crate::updates::open_own();
    let cfg = Arc::new(cfg);
    std::fs::create_dir_all(&cfg.server.data_dir)
        .with_context(|| format!("create data dir {}", cfg.server.data_dir.display()))?;
    // Earlier builds' UI assets stay servable (pages loaded before this deploy); this build's are kept beside them once it
    // serves its UI.
    crate::ui::keep_in(&cfg.server.data_dir);
    crate::password::seed_from_env(&crate::password::path(&cfg));
    let store = if cfg.cluster.group { crate::store::Store::open_grouped(&cfg.data("kiln.db"), &cfg.data("cluster"))? } else { crate::store::Store::open(&cfg.data("kiln.db"))? };
    tracing::info!(group = store.grouped(), "the store's writes go through the cluster group (docs/p2p.md P1)");
    let runners_before = store.runners_named_before(RUNNERS_BEFORE_S).await.unwrap_or_default();
    let requeued = store.recover().await?;
    if requeued > 0 {
        tracing::warn!(jobs = requeued, "jobs were running at last shutdown; waiting for their agents to reclaim them");
    }
    let logs = crate::logs::Logs::new(cfg.data("logs"), cfg.retention.max_job_log_mb.saturating_mul(1 << 20));
    let pki = Arc::new(crate::pki::Pki::open(&cfg.data("pki"))?);
    let mut names = cfg.server.tls_names.clone();
    names.extend(host_of(&cfg.server.public_url));
    names.extend(host_of(&cfg.server.quic_advertise));
    if let Some(n) = &cfg.kubernetes.server_quic {
        names.extend(host_of(n));
    }
    names.retain(|n| n != "0.0.0.0");
    names.dedup();
    let leaf = pki.server_leaf(&names)?;
    let admin = admin_token(&cfg)?;
    let join = crate::util::load_or_create_token(&cfg.data("join.token"))?;

    let quic_bind: SocketAddr = cfg.server.quic_addr.parse().with_context(|| format!("quic_addr {}", cfg.server.quic_addr))?;
    // Revoked keys are refused from the first handshake on (W27-R01), and so are a holder's, a keeper's and a Slates fleet
    // node's, never a runner's, and a runner's certificate superseded in its role (docs/agentic.md W10).
    let refused = crate::identities::link_refusals(&store).await?;
    // What runners send, fanned out to the hub's loops on the net thread: a session's updates to the loop on the shard
    // that owns its copy, the rest to its control loop (goal 10, plan 01a1a87b2dae step 4; `crate::wire::fan`).
    // The hub loops' queues hold a share of what the server may hold, measured again as runners come and go and as
    // memory is short (join-burst, item 1).
    let (fan, net_events) = crate::wire::fan::Fan::new(crate::wire::fan::shards(), crate::memory::room::share());
    crate::memory::room::follow(fan.room());
    let net = crate::net::start_with(
        crate::net::Spec { bind: quic_bind, ca_der: pki.ca_der.clone(), leaf: leaf.clone(), server: true, dial_deadline: crate::net::DIAL_DEADLINE, revoked_keys: refused.keys, revoked_serials: refused.serials },
        crate::net::OUT_BYTES,
        Box::new(fan),
    )?;
    // A test build's faults (`KILN_CHAOS`): frames lost, sent twice or sent late below the channel,
    // which it makes up for.
    if let Some(c) = crate::runner::chaos::get() {
        net.command(crate::net::Out::Seed(c.seed)).await;
        for rule in c.faults.iter().copied() {
            net.command(crate::net::Out::Shed(rule.past(crate::wire::server_classes().len()))).await;
        }
    }
    // HTTPS on the HTTP port, when asked: the configured certificate, else the kiln CA's.
    let tls = if cfg.server.https { Some(server_tls(&cfg, &leaf)?) } else { None };
    let hub = Hub::new(cfg.clone(), store, logs, net, pki.clone(), admin, join, shutdown.clone())?;
    // The server's and CD's own signing identities (docs/ci.md W27-R01).
    if let Err(e) = crate::identities::own_identities(&hub.store, &pki).await {
        tracing::warn!(error = %format!("{e:#}"), "the server's and CD's identities weren't issued");
    }
    // The conversation feeds' batches signed for at the server's ends (docs/ci.md W27-R08).
    crate::custody::feeds::install(&hub);
    hub.runners_before.store(u64::try_from(runners_before.len()).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed);
    // As long as runners took to come back before this start (`crate::comeback`).
    hub.take_comebacks().await;
    // The names people see of the runners kiln knows by their machine ids, for the sentences that
    // name them (docs/machines.md).
    hub.load_labels().await;
    hub.load_topo().await;
    // Where kiln keeps its bytes (docs/blobs.md): what was kept before taken in, what's kept read.
    crate::blobs::start(&hub).await;
    // kiln's events, from their outbox to the bus's persisted topic, and the notification rules'
    // deliveries made from it (docs/bus.md, "kiln's events"); the outgoing webhooks' start with
    // the CI engine.
    crate::events::start(&hub, if cfg.ci.enabled { &["notify", "webhooks"] } else { &["notify"] });
    crate::ci::notify::spawn(&hub);
    // The CI engine (docs/ci.md), when turned on.
    crate::ci::dispatch::spawn(hub.clone());
    // What runners can take and what waits: told to the pages as it changes (docs/reach.md §2.2).
    crate::offers::spawn(hub.clone());
    // Terminal sessions' names, kept across restarts.
    hub.terminals.keep_names_in(cfg.server.data_dir.join("terminal-names.json"));
    // Runners' front doors: what the UI set, sent to each runner when it connects.
    hub.front_doors.load(&hub.store).await?;
    // How many agent sessions each machine runs at once, as the UI set it: sent to each runner as
    // it connects, and the server's own agents held to theirs from the start.
    hub.agent_limits.load(&hub.store).await?;
    crate::harness::limit::hold_local(&hub);
    // Which environment each agent session runs with: what its runner is given again as it announces one
    // without it (`crate::agentenvs::resolve::opened`).
    hub.agentenvs.load(&hub.store).await?;
    hub.headrooms.load(&hub.store).await?;
    // Peered clusters (docs/peers.md): forwarded to, and their ports open, from the start.
    crate::peers::start(&hub).await;
    // The tailnet's DNS for them: the Tailscale credential given in the UI, the routes kiln set.
    hub.tailnet.load(&hub.cfg, &hub.store).await;
    // Process restarts by the supervisor count as restarts too (generation 1 = first start).
    crate::metrics::global().supervisor_restarts.add(hub.generation.saturating_sub(1));

    // The copies of agent sessions its store has, rebuilt before any runner's message is taken
    // in: a runner that comes back after this server started again finds them, and sends only
    // what they lack (docs/wire.md, "Restarts").
    if !cfg.ci.local {
        crate::harness::registry::Registry::list_away(&hub).await;
    }

    // One record a machine (docs/machines.md): what was kept under names folds into machine ids,
    // its sessions' copies with it, before any runner's message is taken in.
    hub.one_record_a_machine().await;

    // What admissions and restarts taught before this start, and the restart it ends, learned as runners are answered
    // from here on (docs/resilience.md R5).
    hub.take_admission(began.elapsed()).await;
    // The run-lease broker over kiln's credential store (plan step 33, Shards' D242), opened before any runner is heard,
    // whether or not the server runs a runner of its own: every runner's microVMs are leased their credentials and
    // sign-ins from it over their links (`crate::secrets::lessor::answer`), and a runner is told the server answers them
    // only once it's open (`Hub::features`). Opened only with the server's own runner, a server with `[local_agent]` off
    // (production's) named it and refused every one, "its server's run-lease broker isn't open". A broker that doesn't
    // open leases no machine's microVMs anything: their harnesses sign in themselves.
    let lessors = match crate::secrets::lessor::open(&hub).await {
        Ok(lessors) => Some(lessors),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the run-lease broker didn't open: no machine's microVMs are leased credentials, and their harnesses sign in themselves");
            None
        }
    };
    // Runners are heard from here on, and charged their grace from now (`crate::comeback`). Until its agent sessions are
    // listed (`Registry::run_local`, below), and the runners connected before it are back or past their grace, an
    // attach to a session it has no copy of yet waits for it (`crate::harness::returning`; docs/wire.md, "Restarts"):
    // armed before any runner's message is taken in. `kiln workflow run`'s own server has no agent sessions.
    let hearing = std::time::Instant::now();
    hub.comeback.hearing(hearing);
    if !cfg.ci.local {
        hub.harness.returning.arm(runners_before, kiln_seams::clock::later(hearing, hub.comeback.grace()));
    }
    if !cfg.ci.local && !cfg.conversations.off {
        let store = hub.harness.convo.clone().context("the configured session store is unavailable")?;
        let wal = cfg.data("convo-raft");
        let wal_cfg = cfg.conversations.wal.to_wal_config()?;
        let db = store.clone();
        let state_dir = cfg.server.data_dir.clone();
        let executable = cfg.terminal.enabled;
        let enrolled_node = cfg.local_agent.enabled.then(|| cfg.local_agent_key());
        let reach_dir = cfg.data("local-agent").join("reach");
        let fleet_ca = hub.pki.ca_der.clone();
        let manager = crate::rt::blocking(move || -> anyhow::Result<_> {
            let configured = std::env::var("KILN_SERVER_RAFT_ID").ok();
            let name = match configured.as_deref().map(str::trim) {
                Some("unique") => crate::convo::raft::server_node_name(&wal)?,
                Some(id) if !id.is_empty() => id.to_owned(),
                _ if !wal.join("node-id").try_exists()? && wal.join("sessions.json").try_exists()? => "server".into(),
                _ if !wal.join("node-id").try_exists()? && enrolled_node.is_some() => {
                    let id = enrolled_node.unwrap_or_default();
                    std::fs::create_dir_all(&wal)?;
                    crate::util::write_secret(&wal.join("node-id"), id.as_bytes(), 0o600)?;
                    crate::blobs::chunks::sync_dir(&wal)?;
                    id
                }
                _ => crate::convo::raft::server_node_name(&wal)?,
            };
            db.enable_inbox_for(&name)?;
            let peers = crate::fleet::sessions::Routes::open(&reach_dir, &name, &fleet_ca)?;
            let manager = crate::convo::raft::Manager::open_for_host_with_wal(name, &wal, Some(db), crate::fleet::session_policy(&state_dir)?, executable, wal_cfg)?;
            peers.restore(&manager)?;
            Ok(manager)
        }).await??;
        crate::fleet::charter::initialize(&hub, &manager).await?;
        hub.harness.bind_session_consensus(&manager)?;
        if let Some(group)=hub.store.group() {group.bind_liveness(manager.node_name(),manager.node_name())?;}
        crate::convo::raft::set_global(Some(manager.clone()));
        let (out, h, sd) = (manager.outgoing(), hub.clone(), shutdown.clone());
        let (name, _) = manager.identity();
        crate::rt::spawn(async move {
            loop {
                futures::select_biased! {
                    () = sd.cancelled().fuse() => break,
                    m = out.recv().fuse() => {
                        let Ok(m) = m else { break };
                        // Unified PeerNode P2P transport FIRST: only send via `reach::node::global()`
                        // when its authenticated peer identity matches `manager.node_name()`. Upgraded
                        // servers retaining a legacy `"server"`/`"server-<uuid>"` WAL identity keep
                        // routing over `LANE_CONVO` so receiving peers match `msg.from == node_id(from)`.
                        let direct = crate::reach::node::global()
                            .filter(|r| r.name() == name)
                            .is_some_and(|r| r.send_convo_raft(&m.to_name, &m.session, m.bytes.clone(), m.is_snapshot));
                        let sent = if direct {
                            true
                        } else {
                            let json = crate::convo::feed::encode(&crate::convo::feed::Msg::Raft {
                                store: "server".into(), session: m.session.clone(), from: name.clone(),
                            });
                            let msg = crate::proto::ServerMsg::Convo { json, data: m.bytes };
                            h.send_to_agent(&m.to_name, crate::proto::LANE_CONVO, &msg).await
                        };
                        if m.is_snapshot && (!sent || m.snapshot_last) { manager.report_snapshot(&m.session, &m.to_name, sent); }
                    }
                }
            }
            crate::convo::raft::set_global(None);
            let _ = crate::rt::blocking(move || manager.shutdown()).await;
        });
    }
    // Transport events, on the hub's loops (goal 10, plan 01a1a87b2dae step 4; `crate::wire::fan`): the control loop placed
    // as the one loop was, and each shard's session loop on that shard, beside its owner of agent sessions' copies. Each
    // message is handled in isolation; the streams themselves never end while the net thread lives (it restarts its
    // endpoint internally). A loop that ends is said, and nothing waits for it any more (`Marks::ending`).
    hub.net_loops(net_events);

    let reg = registry();
    macro_rules! child {
        ($name:literal, $hub:ident => $body:expr) => {{
            let h = hub.clone();
            sup::spawn(reg, $name, shutdown.clone(), move || {
                let $hub = h.clone();
                async move { $body.await }
            });
        }};
    }
    child!("scheduler", h => h.scheduler_loop());
    child!("commands", h => h.commands_loop());
    child!("blobs", h => crate::blobs::run(h));
    child!("transcripts", h => crate::harness::archive::run(h));
    // `kiln workflow run`'s own server (docs/ci.md W17-R06) runs CI and nothing else: no polling
    // or schedules, terminals, agents, sync, fleet or UI.
    if !cfg.ci.local {
        // One supervised mail pump reads committed custody; blocked bodies never spawn tasks.
        child!("agent-mail", h => crate::harness::mail_delivery::run(h));
        // Agents kiln starts on this machine get its MCP server and skills (each agent a token of
        // its own: docs/agents.md, "Agents that run agents").
        let port = cfg.server.http_addr.rsplit_once(':').map(|(_, p)| p.to_owned()).unwrap_or_else(|| "7070".into());
        if let Err(e) = crate::mcp::init_kit(&hub, &format!("http://127.0.0.1:{port}")) {
            tracing::warn!(error = %format!("{e:#}"), "agents won't be given kiln's MCP server and skills");
        }
        child!("sampler", h => h.sampler_loop());
        child!("conversation-stores", h => crate::harness::stores::run(h));
        child!("retention", h => h.retention_loop());
        child!("terminals", h => h.terminal_loop());
        child!("agent-screens", h => crate::harness::screen::watch(h));
        child!("goal-stacks", h => crate::goals::run(h));
        // Sessions held to their agent definitions' limits: time, tokens and cost (kiln plan 01a1dd2e… P5.4).
        child!("agent-limits", h => crate::agentdefs::limits::run(h));
        child!("attention", h => crate::harness::attention::run(h));
        child!("plan-runs", h => crate::plans::agents::drive(h));
        child!("harness", h => crate::harness::registry::Registry::run_local(h));
        child!("push", h => crate::push::run(h));
        child!("gitops-discover", h => crate::gitops::discover_loop(h));
        child!("gitops-poll", h => crate::gitops::poll_loop(h));
        child!("gitops-schedule", h => crate::gitops::schedule_loop(h));
        child!("land-queue", h => crate::ci::land::run_loop(h));
        child!("conflict-ladder", h => crate::ci::ladder::run_loop(h));
        child!("review-fresh", h => crate::ci::fresh::run(h));
        child!("github-checks", h => crate::githost::github::checks_loop(h));
        child!("host-pulls-mirror", h => crate::githost::mirror::run(h));
        child!("host-statuses", h => crate::githost::statuses::statuses_loop(h));
        child!("ci-providers", h => crate::ci::providers::sync_loop(h));
        child!("pool-samples", h => crate::ci::pools::sample_loop(h));
        child!("diff-runs", h => crate::ci::review::runs_loop(h));
        child!("agent-changes", h => crate::workspace::follow::follow_loop(h));
        // W28-R59: each commit's verdict, worked out again as its lane's runs end.
        child!("ci-verdicts", h => crate::ci::verdict::verdict_loop(h));
        // W21-R15: Ship's rows go down the events sockets as they change, for its pages to take in place.
        child!("ship-rows", h => crate::ship::rows_loop(h));
        child!("attachments", h => crate::ci::attach::run(h));
        child!("previews", h => crate::ci::previews::run(h));
        child!("review-replies", h => crate::ci::replies::run(h));
        // Bisections and experiments this server was driving when it stopped stopped with it
        // (docs/ci.md W20).
        let h = hub.clone();
        crate::rt::spawn(async move {
            crate::ci::bisect::interrupted(&h).await;
            crate::ci::experiments::interrupted(&h).await;
        });
        child!("registry-collect", h => crate::ci::registry::collect_loop(h));
        // The server's and CD's own identities, renewed before they expire (docs/ci.md W27-R01).
        child!("identities", h => crate::identities::own_identities_loop(h));
        // The trail's checkpoints, signed as they come due (docs/ci.md W27-R09).
        child!("trail", h => crate::trail::checkpoints_loop(h));
        // Relays' records no receipt answered, once they lapse: each a break naming its relay
        // (docs/ci.md W27-R08's relays).
        child!("relays", h => crate::relays::relays_loop(h));
        // kiln's base chart in its own registry, for apps' charts to depend on (docs/deploy-api.md §3.4).
        child!("kiln-base", h => crate::deploy::init::publish_base(h));
        if cfg.cd.enabled {
            child!("cd", h => crate::cd::run(h));
            child!("deploy", h => crate::deploy::run(h));
        }
        child!("sync", h => h.sync_loop());
        child!("cluster", h => h.cluster_loop());
        // Checkpoints of the cluster group's log, to the learners that check them (docs/ci.md
        // W27-R08).
        child!("cluster-custody", h => crate::custody::cluster::checkpoints_loop(h));
        child!("tailnet-dns", h => crate::frontdoor::tailnet::run(h));
        child!("in-step", h => crate::updates::in_step_loop(h));
        child!("ui-server", h => crate::uiserver::run(h));
        child!("fleet", h => crate::fleet::follow_loop(h));
        // WebRTC to streams' viewers, on its own UDP port (docs/previews.md, "Streams").
        if cfg.server.webrtc_addr.as_deref().is_some_and(|a| !a.trim().is_empty()) {
            child!("webrtc", h => crate::harness::webrtc::run(h));
        }
        // The HTTP/3 WebTransport door, on its own UDP port, off until declared (goal 4 step 6).
        if cfg.server.h3_addr.as_deref().is_some_and(|a| !a.trim().is_empty()) {
            child!("h3-door", h => crate::h3door::run(h));
        }
    }
    // Observe (docs/observe.md): not in `kiln workflow run`'s own server, which runs CI alone.
    if cfg.observe.enabled && !cfg.ci.local {
        let days = |d: u32| std::time::Duration::from_secs(u64::from(d.max(1)) * 86_400);
        let obs = crate::observe::Observe::start(crate::observe::Settings {
            dir: cfg.data("observe"),
            role: crate::observe::Role::Server { key: hub.admin_token.clone() },
            metrics_retention: days(cfg.observe.metrics_retention_days),
            logs_retention: days(cfg.observe.logs_retention_days),
            spans_retention: days(cfg.observe.spans_retention_days),
            max_series: cfg.observe.max_series,
        });
        crate::observe::host::start(obs.clone(), crate::os::hostname(), "server", std::time::Duration::from_secs(u64::from(cfg.observe.host_seconds)));
        crate::observe::containers::start(obs.clone(), crate::os::hostname(), std::time::Duration::from_secs(u64::from(cfg.observe.host_seconds)));
        crate::observe::indexes::start_usage(obs.clone(), crate::os::hostname(), crate::observe::indexes::USAGE_EVERY);
        crate::observe::kiln::start_registry(obs.clone(), crate::os::hostname(), std::time::Duration::from_secs(u64::from(cfg.observe.host_seconds)), Some(hub.net.clone()));
        if let Some(n) = cfg.observe.query_helpers {
            kiln_obs::query::eval::set_helpers(n as usize);
        }
        // A query's helpers yield to the writes the server takes (§12.19).
        kiln_obs::query::eval::on_helper_start(crate::os::lower_thread_priority);
        crate::observe::api::set_global(obs);
        crate::observe::api::set_dashboards(std::sync::Arc::new(crate::observe::dashboards::Dashboards::open(&cfg.data("observe"))));
        crate::observe::api::set_slos(std::sync::Arc::new(crate::observe::slos::Slos::open(&cfg.data("observe"))));
        let log_metrics = crate::observe::logmetrics::LogMetrics::open(&cfg.data("observe"));
        crate::observe::api::set_log_metrics(log_metrics.clone());
        // Its loop holds nothing that panics (the crate's lints): run, not supervised.
        crate::rt::spawn(log_metrics.run(shutdown.clone()));
        // Metrics from spans, kiln's trace metrics among them (`kiln_obs::apm`): alike.
        let span_metrics = crate::observe::logmetrics::LogMetrics::open_spans(&cfg.data("observe"));
        crate::observe::api::set_span_metrics(span_metrics.clone());
        crate::rt::spawn(span_metrics.run(shutdown.clone()));
        // Error Tracking's issues, from the errors those count (`crate::observe::errors`).
        let issues = crate::observe::errors::Issues::open(&cfg.data("observe"));
        crate::observe::api::set_issues(issues.clone());
        crate::rt::spawn(issues.run(shutdown.clone()));
        child!("observe", h => crate::observe::hub::send_loop(h));
        // Profilers' uploads (`crate::observe::profiles`), kept here alone: opened on a thread of their
        // own (their headers read), taken once it has.
        crate::observe::profiles::start(
            cfg.data("observe").join("profiles"),
            i64::from(cfg.observe.profiles_retention_days.max(1)) * 86_400_000,
            cfg.observe.profiles_max_gb.map(|g| u64::from(g) << 30),
        );
        // Incidents (`crate::observe::incidents`), told to their handles through the monitors'
        // integrations.
        let incidents = crate::observe::incidents::Incidents::open(&cfg.data("observe"));
        crate::observe::incidents::set(incidents.clone());
        // Notebooks (`crate::observe::notebooks`), postmortems among them, linked at the server's
        // public URL.
        crate::observe::notebooks::set(crate::observe::notebooks::Notebooks::open(&cfg.data("observe"), &cfg.server.public_url));
        match crate::http::client::Client::public() {
            Ok(http) => {
                let ms = crate::observe::monitors::Monitors::open(&cfg.data("observe"), std::sync::Arc::new(http), &cfg.server.public_url);
                crate::observe::api::set_monitors(ms.clone());
                let told = ms.clone();
                incidents.on_change(move |t| told.tell_incident(&t));
                // Its loop holds nothing that panics (the crate's lints): run, not supervised.
                crate::rt::spawn(ms.run(shutdown.clone()));
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "monitors did not start: no HTTPS client"),
        }
        match crate::http::client::Client::public() {
            Ok(http) => {
                let http = std::sync::Arc::new(http);
                let clouds = crate::observe::cloud::Clouds::open(&cfg.data("observe"), &cfg.data("secrets").join("master.key"), http.clone(), shutdown.clone());
                crate::observe::api::set_clouds(clouds.clone());
                clouds.start();
                // Log archives, written with the cloud integrations' credentials. Its loop holds
                // nothing that panics (the crate's lints): run, not supervised.
                let archives = crate::observe::archives::Archives::open(&cfg.data("observe"), clouds, http);
                crate::observe::api::set_archives(archives.clone());
                crate::rt::spawn(archives.clone().run(shutdown.clone()));
                // Rehydrations from the archives, each read into a view of its own.
                let rehydrations = crate::observe::rehydrate::Rehydrations::open(&cfg.data("observe"), archives);
                crate::observe::api::set_rehydrations(rehydrations.clone());
                crate::rt::spawn(rehydrations.run(shutdown.clone()));
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "cloud integrations did not start: no HTTPS client"),
        }
        // Prometheus's scrapes: the targets kept here, the server's own read here, each runner told
        // its own.
        match crate::http::client::Client::public() {
            Ok(http) => {
                let targets = std::sync::Arc::new(crate::observe::scrape::Targets::open(&cfg.data("observe"), &cfg.data("secrets").join("master.key")));
                let all = targets.list();
                crate::observe::scrape::start(crate::observe::scrape::SERVER, &crate::os::hostname(), std::sync::Arc::new(http), shutdown.clone()).set(&all);
                if let Some(o) = crate::observe::api::get() {
                    o.set_scrapes(all);
                }
                crate::observe::api::set_scrape_targets(targets);
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "scrapes did not start: no HTTPS client"),
        }
        // Synthetic tests: kept here, the server's own run here, each runner told its own.
        let tests = std::sync::Arc::new(crate::observe::synthetics::Tests::open(&cfg.data("observe"), &cfg.data("secrets").join("master.key")));
        let all = tests.list();
        crate::observe::synthetics::start(crate::observe::synthetics::SERVER, shutdown.clone()).set(&all);
        if let Some(o) = crate::observe::api::get() {
            o.set_synthetics(all);
        }
        crate::observe::api::set_synthetics(tests);
        // DogStatsD listeners: kept here, the server's own opened here, each runner told its own.
        let listeners = std::sync::Arc::new(crate::observe::statsd::Listeners::open(&cfg.data("observe")));
        let all = listeners.list();
        crate::observe::statsd::start(crate::observe::statsd::SERVER, &crate::os::hostname(), shutdown.clone()).set(&all);
        if let Some(o) = crate::observe::api::get() {
            o.set_statsd(all);
        }
        crate::observe::api::set_statsd(listeners);
        // Log pipelines: kept here, applied here and by every runner.
        let pipelines = std::sync::Arc::new(crate::observe::pipeline::kept::Pipelines::open(&cfg.data("observe")));
        crate::observe::pipeline::kept::activate(&pipelines.defs());
        if let Some(o) = crate::observe::api::get() {
            o.set_pipelines(pipelines.defs());
        }
        crate::observe::api::set_pipelines(pipelines);
        // Log indexes: kept here, routed by here and by every runner; their quotas counted here.
        let indexes = std::sync::Arc::new(crate::observe::indexes::Indexes::open(&cfg.data("observe")));
        crate::observe::indexes::activate(&indexes.defs());
        if let Some(o) = crate::observe::api::get() {
            o.set_indexes(indexes.defs(), indexes.removed_parts());
        }
        crate::observe::indexes::http::set(indexes);
        // The sensitive data scanner's groups and key: kept here, run here and by every runner.
        let scanning = std::sync::Arc::new(crate::observe::scanner::kept::Groups::open(&cfg.data("observe")));
        let (groups, key) = scanning.defs();
        crate::observe::scanner::kept::activate(&groups, &key);
        if let Some(o) = crate::observe::api::get() {
            o.set_scanner(groups, key);
        }
        crate::observe::api::set_scanner(scanning);
        // DORA's ledger: kiln CD's deployments and those Datadog's API is sent, and failures.
        crate::observe::dora::set(crate::observe::dora::Dora::open(&cfg.data("observe"), Some(hub.clone())));
        // The Service Catalog: definitions kept here, the repositories' read every five minutes.
        let catalog = crate::observe::catalog::Catalog::open(&cfg.data("observe"), Some(hub.clone()));
        crate::observe::catalog::set(catalog.clone());
        crate::rt::spawn(catalog.run(shutdown.clone()));
        let infra = crate::observe::infra::Infra::open(&cfg.data("observe"), Some(hub.clone()));
        crate::observe::infra::set(infra.clone());
        crate::rt::spawn(infra.run(shutdown.clone()));
        // Logs collected: the sources kept here, the server's own read here, each runner told its
        // own.
        let sources = std::sync::Arc::new(crate::observe::collect::Sources::open(&cfg.data("observe")));
        let all = sources.list();
        crate::observe::collect::start(crate::observe::collect::SERVER, &crate::os::hostname(), &cfg.data("observe"), shutdown.clone()).set(&all);
        if let Some(o) = crate::observe::api::get() {
            o.set_log_sources(all);
        }
        crate::observe::api::set_log_sources(sources);
        match crate::util::load_or_create_token(&cfg.data("observe").join("ingest.token")) {
            Ok(t) => crate::observe::api::set_ingest_token(t),
            Err(e) => tracing::warn!(error = %e, "observe's ingest token could not be made: OTLP takes the admin token alone"),
        }
    }
    // Home-network discovery (multicast DNS): announce this server, list the kiln instances nearby.
    if cfg.discovery.enabled && (cfg.discovery.announce || cfg.discovery.browse) {
        child!("discovery", h => crate::discovery::Discovery::serve(h));
    }

    // Kubernetes executor: connect in the background so a slow API server never delays startup.
    if cfg.kubernetes.enabled {
        let h = hub.clone();
        sup::spawn(reg, "k8s", shutdown.clone(), move || {
            let hub = h.clone();
            async move {
                let k = match hub.k8s.get() {
                    Some(Some(k)) => k.clone(),
                    _ => {
                        let k = Arc::new(crate::k8s::K8s::connect(&hub.cfg.kubernetes).await?);
                        tracing::info!(namespace = %hub.cfg.kubernetes.namespace, "kubernetes executor ready");
                        let _ = hub.k8s.set(Some(k.clone()));
                        k
                    }
                };
                k.reap_loop(hub).await
            }
        });
        // The `k8s` pools' executor pods (docs/ci.md W13-R07).
        let h = hub.clone();
        sup::spawn(reg, "k8s-pods", shutdown.clone(), move || crate::ci::pools::reap_pods(h.clone()));
    } else {
        let _ = hub.k8s.set(None);
    }

    // The registry's own addresses (below) use the same TLS.
    let registry_tls = tls.clone();
    // HTTP (and HTTPS on the same port with `server.https`).
    {
        let h = hub.clone();
        let sd = shutdown.clone();
        sup::spawn(reg, "http", shutdown.clone(), move || {
            let hub = h.clone();
            let sd = sd.clone();
            let tls = tls.clone();
            async move {
                let addr: SocketAddr = hub.cfg.server.http_addr.parse().with_context(|| format!("http_addr {}", hub.cfg.server.http_addr))?;
                // Bound through std (SO_REUSEADDR: a restart rebinds at once despite TIME_WAIT,
                // and a second server on the same port fails loudly), then adopted by hyper-rt.
                let std_listener = std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
                let listener = hyper_rt::tcp::TcpListener::from_owned(hyper_rt::tcp::OwnedStream::from(std_listener), crate::net::TCP_BACKLOG)
                    .map_err(|e| anyhow::anyhow!("adopt listener {addr}: {e}"))?;
                tracing::info!(%addr, url = %hub.cfg.server.public_url, https = tls.is_some(), "HTTP listening (hyper-rt)");
                let api = Arc::new(crate::api::Api { hub });
                // Every request comes in through here: accepting is Critical, and costs little (goal 6,
                // plan 01a1a59c2abe step 3).
                let _ = hyper_rt::coop::set_class(crate::overload::Class::Critical);
                // Each connection taken is a piece of the listener's turn, which ends its poll once it's over: a burst
                // taken in one poll held the shard 0.3 to 0.44 ms on the CPU in rt9's rounds (goal 9, plan
                // 01a1a87b2cec step 3).
                let mut turns = crate::rt::Turns::new();
                loop {
                    let accepted = futures::select_biased! {
                        () = sd.cancelled().fuse() => return Ok(()),
                        r = listener.accept().fuse() => r,
                    };
                    match accepted {
                        Ok(stream) => {
                            // Connections are spread over every shard (past one the watchdog sees held);
                            // a fresh stream has no armed waits, so it can move. Each starts Critical, to
                            // read its first request's head before its class is known.
                            let api = api.clone();
                            let remote = stream.peer_addr().ok();
                            let tls = tls.clone();
                            crate::rt::spawn_connection(async move {
                                crate::http::server::serve_accepted(stream, api, remote, tls.as_ref()).await;
                            });
                            turns.end().await;
                        }
                        Err(e) => {
                            // e.g. EMFILE: back off briefly instead of spinning.
                            tracing::warn!(error = %format!("{e:#}"), "accept failed");
                            crate::rt::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        });
    }

    // The indexes opening the store left for after kiln serves (`crate::store::indexes`), built now that
    // it does: an index at a time, its table read ahead off the writer.
    child!("store-indexes", h => h.store.build_indexes());
    // The audit log's search, kept up with its rows (`crate::audit::keep_search`).
    child!("audit-search", h => crate::audit::keep_search(&h.store));

    // kiln's OCI registry on addresses of its own (docs/ci.md W12-R01, R02), beside the main
    // origin's: the registry, and each mirror Docker's `registry-mirrors` pulls from at the root.
    let mut registry_addresses: Vec<(String, Option<String>)> = if cfg.ci.enabled { cfg.ci.registry.listen.iter().map(|l| (l.clone(), None)).collect() } else { Vec::new() };
    if cfg.ci.enabled {
        registry_addresses.extend(cfg.ci.registry.mirrors.iter().filter_map(|m| m.listen.clone().map(|l| (l, Some(m.prefix())))));
    }
    for (listen, prefix) in registry_addresses {
        let h = hub.clone();
        let sd = shutdown.clone();
        let tls = registry_tls.clone();
        sup::spawn(reg, &format!("registry {listen}"), shutdown.clone(), move || {
            let (hub, sd, tls, listen, prefix) = (h.clone(), sd.clone(), tls.clone(), listen.clone(), prefix.clone());
            async move {
                let addr: SocketAddr = listen.parse().with_context(|| format!("the registry's listen {listen}"))?;
                let std_listener = std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
                let listener = hyper_rt::tcp::TcpListener::from_owned(hyper_rt::tcp::OwnedStream::from(std_listener), crate::net::TCP_BACKLOG).map_err(|e| anyhow::anyhow!("adopt listener {addr}: {e}"))?;
                tracing::info!(%addr, mirror = prefix.as_deref().unwrap_or("-"), "the registry listening");
                let only = Arc::new(crate::ci::registry::Only { hub, prefix });
                // A burst of connections taken in turns, as the main listener's (goal 9, plan 01a1a87b2cec step 3).
                let mut turns = crate::rt::Turns::new();
                loop {
                    let accepted = futures::select_biased! {
                        () = sd.cancelled().fuse() => return Ok(()),
                        r = listener.accept().fuse() => r,
                    };
                    match accepted {
                        Ok(stream) => {
                            let (only, remote, tls) = (only.clone(), stream.peer_addr().ok(), tls.clone());
                            crate::rt::spawn_spread(async move {
                                crate::http::server::serve_accepted(stream, only, remote, tls.as_ref()).await;
                            });
                            turns.end().await;
                        }
                        Err(e) => {
                            tracing::warn!(error = %format!("{e:#}"), "the registry's accept failed");
                            crate::rt::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        });
    }

    // kiln's OIDC issuer on addresses of its own (docs/ci.md W10-R12): its two documents and
    // nothing else, so they can face the internet without the rest of kiln.
    let issuer_tls = match (&cfg.ci.oidc.listen_cert, &cfg.ci.oidc.listen_key) {
        (Some(c), Some(k)) => {
            let cert = std::fs::read_to_string(c).with_context(|| format!("[ci.oidc] listen_cert {}", c.display()))?;
            let key = std::fs::read_to_string(k).with_context(|| format!("[ci.oidc] listen_key {}", k.display()))?;
            Some(crate::http::tls::ServerTls::from_pem(&cert, &key).context("[ci.oidc] listen_cert and listen_key")?)
        }
        (None, None) => registry_tls.clone(),
        _ => anyhow::bail!("[ci.oidc] listen_cert and listen_key go together"),
    };
    for listen in cfg.ci.oidc.listen.clone() {
        let h = hub.clone();
        let sd = shutdown.clone();
        let tls = issuer_tls.clone();
        sup::spawn(reg, &format!("issuer {listen}"), shutdown.clone(), move || {
            let (hub, sd, tls, listen) = (h.clone(), sd.clone(), tls.clone(), listen.clone());
            async move {
                let addr: SocketAddr = listen.parse().with_context(|| format!("[ci.oidc] listen {listen}"))?;
                let std_listener = std::net::TcpListener::bind(addr).with_context(|| format!("bind {addr}"))?;
                let listener = hyper_rt::tcp::TcpListener::from_owned(hyper_rt::tcp::OwnedStream::from(std_listener), crate::net::TCP_BACKLOG).map_err(|e| anyhow::anyhow!("adopt listener {addr}: {e}"))?;
                tracing::info!(%addr, https = tls.is_some(), "the OIDC issuer listening");
                let only = Arc::new(crate::ci::oidc::Only::new(hub));
                // A burst of connections taken in turns, as the main listener's (goal 9, plan 01a1a87b2cec step 3).
                let mut turns = crate::rt::Turns::new();
                loop {
                    let accepted = futures::select_biased! {
                        () = sd.cancelled().fuse() => return Ok(()),
                        r = listener.accept().fuse() => r,
                    };
                    match accepted {
                        Ok(stream) => {
                            let (only, remote, tls) = (only.clone(), stream.peer_addr().ok(), tls.clone());
                            crate::rt::spawn_spread(async move {
                                crate::http::server::serve_accepted(stream, only, remote, tls.as_ref()).await;
                            });
                            turns.end().await;
                        }
                        Err(e) => {
                            tracing::warn!(error = %format!("{e:#}"), "the issuer's accept failed");
                            crate::rt::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        });
    }

    // In-process bare-metal agent, connected over loopback QUIC like any other agent.
    if cfg.local_agent.enabled {
        // Known by its machine's id and shown by its name (docs/machines.md): what kiln kept under
        // its name moves to the id (the first time; after that there's nothing left to move).
        let shown = crate::pki::sanitize_name(&cfg.local_agent_name());
        let name = cfg.local_agent_key();
        if name != shown
            && let Err(e) = hub.move_runner(&shown, &name, &shown, &crate::os::hostname()).await
        {
            tracing::warn!(from = %shown, to = %name, error = %format!("{e:#}"), "the server's own runner didn't move to its machine id");
        }
        let creds = (pki.ca_der.clone(), pki.issue_local(&name)?);
        let http_port = cfg.server.http_addr.rsplit_once(':').map_or("7070", |(_, p)| p).to_owned();
        // Its microVMs' credentials leased from the server's run-lease broker in its process (opened above). A broker that
        // didn't open leaves it none: a launch granting a credential is then refused, typed.
        let leasing = lessors.map(|lessors| crate::sandbox::Leasing(Arc::new(lessors)));
        let opts = crate::agent::Opts {
            server_url: format!("http://127.0.0.1:{http_port}"),
            quic: Some(format!("127.0.0.1:{}", quic_bind.port())),
            name,
            labels: cfg.local_agent.labels.clone(),
            slots: cfg.local_agent.slots,
            work_dir: cfg.local_agent.work_dir.clone().unwrap_or_else(|| cfg.data("work")),
            state_dir: cfg.data("local-agent"),
            join_token: None,
            ephemeral: false,
            dedicated_job: None,
            dedicated_session: None,
            terminal: false, // the server already offers the "local" terminal
            job_terminal: cfg.terminal.enabled,
            shell: cfg.terminal.shell.clone(),
            credentials: Some(creds),
            instance: None,
            config: None,
            // W21-R15. The embedded agent is the server's authenticated fleet session endpoint.
            // Its peer links accept session traffic only; ordinary Reach runs keep their existing admission.
            reach: (!crate::convo::off()).then_some(true),
            // The server holds the group's store itself.
            observe: false,
            outpost: false,
            declared: cfg.agent.clone(),
            leasing,
            // In-process local-agent shares the process with `kiln server`, which already holds `http_addr`.
            node_http: None,
        };
        // Unified PeerNode execution role co-hosted in-process (shares this node's single
        // `convo::raft::Manager`, `convo::store::Store`, and P2P `reach` mesh directly).
        let agent_down = if cfg.ci.local { shutdown.clone() } else { shutdown_child() };
        let local_hub = hub.clone();
        sup::spawn(reg, "peer-node", shutdown.clone(), move || crate::agent::run_node(opts.clone(), agent_down.clone(), Some(local_hub.clone())));
    }

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        data = %cfg.server.data_dir.display(),
        "kiln server started"
    );
    if !cfg.ci.local && !std::env::var("KILN_SUPERVISED").is_ok_and(|v| v == "1") {
        tracing::info!("tip: run under `kiln supervise -- server` (or `kiln install`) for automatic restarts");
    }
    shutdown.cancelled().await;
    tracing::info!("shutting down");
    // Runners told when this server expects to answer again, and what the next start learns from kept (docs/resilience.md
    // C3, step 5): before anything else goes, so they hear it while their links are up.
    hub.drain_notice().await;
    // Log sources write their places down once their last records are written (a moment).
    if let Some(c) = crate::observe::collect::get().cloned() {
        let _ = crate::rt::blocking(move || c.stop_within(Duration::from_secs(3))).await;
    }
    hub.disconnect_all().await;
    // Sync's activity of the last few seconds, which it saves now and then.
    hub.sync.flush().await;
    // Flush every pending kept metadata file (`names.json`, `holders.json`, mirrors), commit all
    // queued conversation store updates, and drain pending SQLite group-commit writes FIRST.
    // Only stop local harnesses when no handover holds them (`!local.is_held()`), synchronously
    // flushing `local.json` via `stop_all()` without killing handed-over processes.
    crate::keep::flush().await;
    hub.harness.flush_convo().await;
    let _ = hub.store.flush_group();
    if !hub.harness.local.is_held() {
        let local = Arc::clone(&hub.harness.local);
        let _ = crate::rt::blocking(move || local.stop_all()).await;
    }
    // Lets the close frames go out and in-flight responses finish.
    crate::rt::sleep(Duration::from_millis(300)).await;
    Ok(())
}

/// The certificate for `server.https`: `server.https_cert` and `server.https_key` when both are
/// given, else the server's leaf from the kiln CA.
fn server_tls(cfg: &Config, leaf: &crate::pki::Leaf) -> anyhow::Result<crate::http::tls::ServerTls> {
    match (&cfg.server.https_cert, &cfg.server.https_key) {
        (Some(c), Some(k)) => {
            let cert = std::fs::read_to_string(c).with_context(|| format!("server.https_cert {}", c.display()))?;
            let key = std::fs::read_to_string(k).with_context(|| format!("server.https_key {}", k.display()))?;
            crate::http::tls::ServerTls::from_pem(&cert, &key).context("server.https_cert and server.https_key")
        }
        (None, None) => crate::http::tls::ServerTls::from_pem(&leaf.cert_pem, &leaf.key_pem).context("the kiln CA's certificate for HTTPS"),
        _ => anyhow::bail!("server.https_cert and server.https_key go together"),
    }
}

/// The local agent shares the process shutdown token.
fn shutdown_child() -> Shutdown {
    crate::SHUTDOWN.get().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert_eq!(host_of("http://kiln.kiln.svc:7070").as_deref(), Some("kiln.kiln.svc"));
        assert_eq!(host_of("10.0.0.5:7071").as_deref(), Some("10.0.0.5"));
        assert_eq!(host_of("https://ci.example/x").as_deref(), Some("ci.example"));
    }

    #[test]
    fn server_run_future_is_boxed_small_for_hyper_rt_shards() {
        let fut = run(Config::default(), Shutdown::new());
        let sz = std::mem::size_of_val(&fut);
        // `server::run` takes `Config` by value (~5 KiB) and boxes `run_inner` behind a single
        // heap-pinned pointer so it adds only pointer overhead rather than the ~96 KiB unboxed
        // state machine on a 2 MiB hyper-rt shard stack in debug builds.
        let ceiling = std::mem::size_of::<Config>().saturating_add(1024);
        assert!(sz <= ceiling, "server::run future grew to {sz} bytes (ceiling {ceiling})");
    }
}
