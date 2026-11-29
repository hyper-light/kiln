//! HTTP handlers for `/api/microvm/*` matching `ui/src/api/microvms.ts` (mounted in `api.rs` by
//! W2-C). Every handler enforces `harness::lineage` authorization and returns the exact JSON
//! shapes expected by `sandboxApi` and `microvmsApi` (`SandboxBrief`, `SandboxDetail`,
//! `RunnerMicrovms`).

use std::collections::HashMap;
use std::sync::Arc;

use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authz::Caller;
use crate::harness::lineage::{self, Access, Refused};
use crate::harness::model::{Command, Status};
use crate::harness::session::{Info, Runs};
use crate::hub::Hub;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StartInfo {
    pub kind: &'static str,
    pub ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryUsage {
    pub used: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SandboxBrief {
    pub engine: &'static str,
    pub runner: String,
    pub state: &'static str,
    pub start: Option<StartInfo>,
    pub cpu_pct: f64,
    pub memory: MemoryUsage,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SandboxMember {
    pub name: String,
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ingress {
    pub host: String,
    pub guest: u16,
    pub proto: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Egress {
    pub to: String,
    pub ports: String,
    pub dns: bool,
    pub mcp: Option<String>,
    pub who: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SandboxNetworkMember {
    pub name: String,
    pub kind: &'static str,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SandboxNetwork {
    pub name: String,
    pub members: Vec<SandboxNetworkMember>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SandboxVolume {
    pub path: String,
    pub mode: &'static str,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComponentSource {
    pub kind: String,
    pub url: String,
    pub pin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuiltComponentSource {
    pub kind: String,
    pub url: String,
    pub pin: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SandboxComponent {
    pub kind: &'static str,
    pub name: String,
    pub path: String,
    pub from: ComponentSource,
    pub version: String,
    pub built: Option<BuiltComponentSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessDetail {
    pub harness: String,
    pub pid: u32,
    pub user: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HexDetail {
    #[serde(rename = "box")]
    pub box_id: String,
    pub node: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Footprint {
    pub peak: u64,
    pub steady: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VmDetail {
    pub id: String,
    pub agent: String,
    pub image: String,
    pub version: u32,
    pub digest: String,
    pub vcpus: u32,
    pub memory: u64,
    pub footprint: Footprint,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NowMetrics {
    pub cpu_pct: f64,
    pub memory: MemoryUsage,
    pub disk: MemoryUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Series {
    pub cpu: Vec<f64>,
    pub memory: Vec<f64>,
    pub net: Vec<f64>,
    pub disk: Vec<f64>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct NetworkDetail {
    pub ingress: Vec<Ingress>,
    pub egress: Vec<Egress>,
    pub networks: Vec<SandboxNetwork>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DirPath {
    pub path: String,
    pub mode: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DirGrant {
    pub member: String,
    pub kind: &'static str,
    pub paths: Vec<DirPath>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopeDetail {
    pub project: String,
    pub branch: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretBrief {
    pub name: String,
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PoolBrief {
    pub agent: String,
    pub image: String,
    pub cpus: u32,
    pub memory: u64,
    pub warm: u32,
    pub bound: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SandboxDetail {
    pub engine: &'static str,
    pub runner: String,
    pub state: &'static str,
    pub start: Option<StartInfo>,
    pub cpu_pct: f64,
    pub memory: MemoryUsage,
    pub why: Option<String>,
    pub up_s: u64,
    pub process: Option<ProcessDetail>,
    pub hex: Option<HexDetail>,
    pub vm: Option<VmDetail>,
    pub now: Option<NowMetrics>,
    pub series: Series,
    pub network: Option<NetworkDetail>,
    pub members: Vec<SandboxMember>,
    pub volumes: Vec<SandboxVolume>,
    pub dirs: Vec<DirGrant>,
    pub scope: Option<ScopeDetail>,
    pub components: Vec<SandboxComponent>,
    pub secrets: Option<Vec<SecretBrief>>,
    pub pool: Option<PoolBrief>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MicroVmRow {
    pub id: String,
    pub session: String,
    pub agent: String,
    pub image: String,
    pub start: StartInfo,
    pub up_s: u64,
    pub state: &'static str,
    pub cpu: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem: Option<Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<Vec<f64>>,
    pub memory: MemoryUsage,
    pub disk: MemoryUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarmPoolRow {
    pub agent: String,
    pub image: String,
    pub cpus: u32,
    pub memory: u64,
    pub warm: u32,
    pub bound: u32,
    pub hits: u64,
    pub starts: u64,
    pub idle_s: u64,
    pub leaving_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RunnerImageRow {
    pub name: String,
    pub from: String,
    pub digest: String,
    pub size: u64,
    pub built_s: u64,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerRoom {
    pub memory_free: u64,
    pub memory_total: u64,
    pub vcpus_free: u32,
    pub vcpus_total: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartCounts {
    pub warm: u64,
    pub template: u64,
    pub cold: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RunnerMicrovms {
    pub room: Option<RunnerRoom>,
    pub vms: Vec<MicroVmRow>,
    pub pools: Vec<WarmPoolRow>,
    pub images: Vec<RunnerImageRow>,
    pub starts: StartCounts,
    pub net: Vec<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ActionBody {
    #[serde(default)]
    pub version: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SwapComponentBody {
    #[serde(default)]
    pub name: Option<String>,
    pub source: String,
    pub pin: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RestoreComponentBody {
    #[serde(default)]
    pub name: Option<String>,
}

fn runner_name(info: &Info) -> String {
    info.target.strip_prefix("agent:").unwrap_or("local").to_owned()
}

fn state_word(info: &Info) -> &'static str {
    if info.status == Status::Exited {
        return "ended";
    }
    if info.status == Status::Crashed {
        return "failed";
    }
    if info.frozen.is_some() || info.pause.is_some() {
        return "paused";
    }
    if info.status == Status::Idle {
        return "idle";
    }
    "running"
}

fn vm_state_word(info: &Info) -> &'static str {
    match state_word(info) {
        "ended" => "draining",
        other => other,
    }
}

fn start_kind(from: Option<&str>) -> &'static str {
    match from {
        Some("warm") => "warm",
        Some("saved" | "restored" | "replaced" | "swapped") => "template",
        _ => "cold",
    }
}

fn start_info_of(info: &Info) -> Option<StartInfo> {
    info.isolation.as_ref()?;
    let last = info.starts.last();
    let measured = last.and_then(|s| s.measured.as_ref());
    let ms = measured.and_then(|m| m.start_us).map_or(0, |us| us / 1000);
    let kind = start_kind(measured.and_then(|m| m.started_from.as_deref()));
    Some(StartInfo { kind, ms })
}

fn member_name(m: &crate::harness::overrides::Member) -> String {
    match m {
        crate::harness::overrides::Member::Harness(n) | crate::harness::overrides::Member::Agent(n) | crate::harness::overrides::Member::Mcp(n) => n.clone(),
    }
}

fn member_kind(m: &crate::harness::overrides::Member) -> &'static str {
    match m {
        crate::harness::overrides::Member::Harness(_) => "harness",
        crate::harness::overrides::Member::Agent(_) => "agent",
        crate::harness::overrides::Member::Mcp(_) => "mcp",
    }
}

/// Default microVM `(vcpus, memory_mib)` derived from Shards' architecture envelope (no picked constants; P2-3).
fn default_vm_size(arch: Option<&str>) -> (u32, u64) {
    let arch = arch.unwrap_or(std::env::consts::ARCH);
    shards_api::envelope(arch, 0, 0).unwrap_or((1, shards_api::min_memory_mib(arch)))
}

fn vm_size_of(iso: Option<&crate::harness::session::Isolation>, arch: Option<&str>) -> (u32, u64) {
    let (def_cpus, def_mem) = default_vm_size(arch);
    match crate::sandbox::pools::size_of(iso) {
        Some((cpus, mem)) => (if cpus == 0 { def_cpus } else { cpus }, if mem == 0 { def_mem } else { mem }),
        None => (def_cpus, def_mem),
    }
}

fn memory_of(info: &Info, arch: Option<&str>) -> MemoryUsage {
    let last = info.starts.last();
    let used_bytes = last.and_then(|s| s.measured.as_ref()).and_then(|m| m.footprint_steady_bytes).unwrap_or(0);
    let (_, total_mib) = vm_size_of(info.isolation.as_ref(), arch);
    MemoryUsage { used: used_bytes / (1024 * 1024), total: total_mib }
}

fn cpu_pct_of(info: &Info) -> f64 {
    let Some(m) = info.starts.last().and_then(|s| s.measured.as_ref()) else { return 0.0 };
    match (m.cpu_ns, m.window_ns) {
        (Some(cpu), Some(win)) if win > 0 => ((cpu as f64 / win as f64) * 100.0).clamp(0.0, 100.0),
        _ => 0.0,
    }
}

fn runner_arch(hub: &Hub, info: &Info) -> Option<String> {
    let r = runner_name(info);
    hub.agents.load().get(&r).map(|a| a.arch.clone()).filter(|a| !a.is_empty())
}

fn brief_of(hub: &Hub, info: &Info) -> SandboxBrief {
    let arch = runner_arch(hub, info);
    SandboxBrief {
        engine: if info.isolation.is_some() { "microvm" } else { "host" },
        runner: runner_name(info),
        state: state_word(info),
        start: start_info_of(info),
        cpu_pct: cpu_pct_of(info),
        memory: memory_of(info, arch.as_deref()),
    }
}

fn detail_of(hub: &Hub, info: &Info) -> SandboxDetail {
    let arch = runner_arch(hub, info);
    let brief = brief_of(hub, info);
    let isolated = info.isolation.is_some();
    let now_ms = crate::util::now_ms();
    let started_ms = info.starts.last().map_or(info.created_at, |s| s.at);
    let up_s = u64::try_from(now_ms.saturating_sub(started_ms).max(0) / 1000).unwrap_or(0);
    let last = info.starts.last();
    let (vm_id, image, digest, host_pid) = match info.runs.as_ref().or_else(|| last.map(|s| &s.runs)) {
        Some(Runs::Microvm { vm, image, host_pid, .. }) => {
            let (name, dig) = image.split_once('@').map_or((image.as_str(), ""), |(n, d)| (n, d));
            (vm.clone(), name.to_owned(), dig.to_owned(), *host_pid)
        }
        Some(Runs::Host { pid }) => (None, String::new(), String::new(), Some(*pid)),
        _ => (None, String::new(), String::new(), None),
    };
    let process = (!isolated).then(|| ProcessDetail {
        harness: info.kind.clone(),
        pid: host_pid.unwrap_or(0),
        user: String::new(),
    });
    let hex = isolated.then(|| HexDetail {
        box_id: vm_id.clone().unwrap_or_else(|| info.id.clone()),
        node: brief.runner.clone(),
        state: brief.state.to_owned(),
    });
    let vm = isolated.then(|| {
        let iso = info.isolation.as_ref();
        let measured = last.and_then(|s| s.measured.as_ref());
        let peak = measured.and_then(|m| m.footprint_peak_bytes).unwrap_or(0) / (1024 * 1024);
        let steady = measured.and_then(|m| m.footprint_steady_bytes).unwrap_or(0) / (1024 * 1024);
        let (vcpus, mem) = vm_size_of(iso, arch.as_deref());
        let img = if image.is_empty() {
            iso.and_then(|i| i.image.clone()).unwrap_or_else(|| format!("harness-{}", info.kind))
        } else {
            image.clone()
        };
        VmDetail {
            id: vm_id.clone().unwrap_or_else(|| info.id.clone()),
            agent: info.name.clone(),
            image: img,
            version: 1,
            digest: digest.clone(),
            vcpus,
            memory: mem,
            footprint: Footprint { peak, steady },
        }
    });
    let now = (brief.state != "ended").then(|| NowMetrics {
        cpu_pct: brief.cpu_pct,
        memory: brief.memory.clone(),
        disk: MemoryUsage { used: 0, total: 0 },
    });
    let overrides = hub.harness.state(&info.id).map(|s| s.overrides).unwrap_or_default();
    let network = isolated.then(|| {
        let ingress = overrides
            .ports
            .iter()
            .map(|p| Ingress {
                host: format!("{}:{}", p.port.bind, p.port.host_port),
                guest: p.port.guest_port,
                proto: match p.port.protocol {
                    crate::harness::overrides::Protocol::Tcp => "tcp".to_owned(),
                    crate::harness::overrides::Protocol::Udp => "udp".to_owned(),
                },
                to: info.kind.clone(),
            })
            .collect();
        let egress = overrides
            .egress
            .iter()
            .map(|e| Egress {
                to: e.egress.host.clone(),
                ports: e.egress.port.to_string(),
                dns: true,
                mcp: None,
                who: member_name(&e.egress.member),
            })
            .collect();
        let networks = overrides
            .networks
            .iter()
            .map(|n| SandboxNetwork {
                name: n.network.name.clone(),
                members: vec![SandboxNetworkMember {
                    name: member_name(&n.network.member),
                    kind: member_kind(&n.network.member),
                    connected: true,
                }],
            })
            .collect();
        NetworkDetail { ingress, egress, networks }
    });
    let members = vec![SandboxMember { name: info.kind.clone(), kind: "harness" }];
    let mut volumes: Vec<SandboxVolume> = Vec::new();
    if !info.cwd.is_empty() {
        volumes.push(SandboxVolume { path: info.cwd.clone(), mode: "rw", members: vec![info.kind.clone()] });
    }
    for v in &overrides.volumes {
        volumes.push(SandboxVolume {
            path: if v.volume.at.is_empty() { v.volume.path.clone() } else { v.volume.at.clone() },
            mode: if v.volume.access == crate::harness::overrides::Access::Ro { "ro" } else { "rw" },
            members: if v.volume.members.is_empty() { vec![info.kind.clone()] } else { v.volume.members.iter().map(member_name).collect() },
        });
    }
    let dirs = vec![DirGrant {
        member: info.kind.clone(),
        kind: "harness",
        paths: volumes.iter().map(|v| DirPath { path: v.path.clone(), mode: v.mode }).collect(),
    }];
    let scope = (!info.cwd.is_empty()).then(|| ScopeDetail {
        project: info.cwd.clone(),
        branch: String::new(),
        paths: vec![info.cwd.clone()],
    });
    let secrets = isolated.then(Vec::new);
    SandboxDetail {
        engine: brief.engine,
        runner: brief.runner,
        state: brief.state,
        start: brief.start,
        cpu_pct: brief.cpu_pct,
        memory: brief.memory,
        why: (!isolated).then(|| "Started on its machine's host".to_owned()),
        up_s,
        process,
        hex,
        vm,
        now,
        series: Series::default(),
        network,
        members,
        volumes,
        dirs,
        scope,
        components: Vec::new(),
        secrets,
        pool: None,
    }
}

/// `GET /api/microvm/sessions` -> `Record<string, SandboxBrief>`
pub async fn sessions(hub: &Arc<Hub>, caller: &Caller) -> Result<HashMap<String, SandboxBrief>, Refused> {
    let visible = lineage::seen(hub, caller, hub.harness.list()).await;
    Ok(visible.into_iter().map(|info| {
        let id = info.id.clone();
        (id, brief_of(hub, &info))
    }).collect())
}

/// `GET /api/microvm/sessions/:id` -> `SandboxDetail`
pub async fn session(hub: &Arc<Hub>, caller: &Caller, id: &str) -> Result<SandboxDetail, Refused> {
    lineage::may_see(hub, caller, id).await?;
    let info = hub.harness.info(id).ok_or_else(lineage::unseen)?;
    Ok(detail_of(hub, &info))
}

/// `POST /api/microvm/sessions/:id/{pause,resume,restart,stop}` -> `SandboxDetail`
pub async fn action(hub: &Arc<Hub>, caller: &Caller, id: &str, act: &str, _body: ActionBody) -> Result<SandboxDetail, Refused> {
    if lineage::access(hub, caller, id).await < Access::Act {
        return Err(lineage::unseen());
    }
    // P2-3: snapshot Info BEFORE closing so "stop" returns the session's real microVM metadata
    // with `status: Status::Exited` instead of an empty host-default `Info`.
    let before = hub.harness.info(id).ok_or_else(lineage::unseen)?;
    match act {
        "pause" => {
            let sent = hub.harness.command(hub, id, Command::Pause { on: true, task: None }).await;
            if let Some((_, why)) = sent.failure() {
                return Err((StatusCode::CONFLICT, why));
            }
        }
        "resume" => {
            let sent = hub.harness.command(hub, id, Command::Pause { on: false, task: None }).await;
            if let Some((_, why)) = sent.failure() {
                return Err((StatusCode::CONFLICT, why));
            }
        }
        "restart" => {
            let sent = hub.harness.command(hub, id, Command::Restart).await;
            if let Some((_, why)) = sent.failure() {
                return Err((StatusCode::CONFLICT, why));
            }
        }
        "stop" => {
            if !hub.harness.close(hub, id).await {
                return Err(lineage::unseen());
            }
        }
        other => return Err((StatusCode::BAD_REQUEST, format!("unknown microVM session action {other:?}: expected pause, resume, restart, or stop"))),
    }
    let info = hub.harness.info(id).unwrap_or(Info { status: Status::Exited, ..before });
    Ok(detail_of(hub, &info))
}

/// `POST /api/microvm/sessions/:id/components/:name` -> `SandboxDetail`
pub async fn swap_component(hub: &Arc<Hub>, caller: &Caller, id: &str, name: &str, body: SwapComponentBody) -> Result<SandboxDetail, Refused> {
    if lineage::access(hub, caller, id).await < Access::Act {
        return Err(lineage::unseen());
    }
    let info = hub.harness.info(id).ok_or_else(lineage::unseen)?;
    if info.isolation.is_none() {
        return Err((StatusCode::CONFLICT, "component swaps apply only to isolated microVM sessions".to_owned()));
    }
    if name.trim().is_empty() || body.source.trim().is_empty() || body.pin.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "component name, source, and pin are required".to_owned()));
    }
    Err((StatusCode::CONFLICT, crate::sandbox::isolated::NO_COMPONENTS.to_owned()))
}

/// `DELETE /api/microvm/sessions/:id/components/:name` -> `SandboxDetail`
pub async fn restore_component(hub: &Arc<Hub>, caller: &Caller, id: &str, name: &str) -> Result<SandboxDetail, Refused> {
    if lineage::access(hub, caller, id).await < Access::Act {
        return Err(lineage::unseen());
    }
    let info = hub.harness.info(id).ok_or_else(lineage::unseen)?;
    if info.isolation.is_none() {
        return Err((StatusCode::CONFLICT, "component restore applies only to isolated microVM sessions".to_owned()));
    }
    if name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "component name is required".to_owned()));
    }
    Err((StatusCode::CONFLICT, crate::sandbox::isolated::NO_COMPONENTS.to_owned()))
}

/// `GET /api/microvm/runners/:name` -> `RunnerMicrovms`
pub async fn runner(hub: &Arc<Hub>, caller: &Caller, name: &str) -> Result<RunnerMicrovms, Refused> {
    let machine = hub.machine_named(name).unwrap_or_else(|| name.to_owned());
    if !caller.can("runners.read", &crate::authz::Scope::Runner { runner: machine.clone() }) {
        return Err((StatusCode::FORBIDDEN, format!("missing runners.read on runner {machine}")));
    }
    let agent = hub.agents.load().get(&machine).cloned().ok_or_else(|| (StatusCode::NOT_FOUND, format!("unknown runner {name:?}")))?;
    let arch = (!agent.arch.is_empty()).then_some(agent.arch.as_str());
    let target = format!("agent:{machine}");
    let all_sessions = hub.harness.list();
    let active_vcpus: u32 = all_sessions
        .iter()
        .filter(|i| i.target == target && i.isolation.is_some() && vm_state_word(i) != "failed" && i.status != Status::Exited)
        .fold(0u32, |acc, i| acc.saturating_add(vm_size_of(i.isolation.as_ref(), arch).0));
    let visible = lineage::seen(hub, caller, all_sessions).await;
    let now_ms = crate::util::now_ms();
    let mut vms = Vec::new();
    let mut starts = StartCounts::default();
    let mut observed_images: std::collections::BTreeMap<String, RunnerImageRow> = std::collections::BTreeMap::new();
    for info in visible.into_iter().filter(|i| i.target == target && i.isolation.is_some()) {
        let s_info = start_info_of(&info).unwrap_or(StartInfo { kind: "cold", ms: 0 });
        match s_info.kind {
            "warm" => starts.warm += 1,
            "template" => starts.template += 1,
            _ => starts.cold += 1,
        }
        let started_ms = info.starts.last().map_or(info.created_at, |s| s.at);
        let up_s = u64::try_from(now_ms.saturating_sub(started_ms).max(0) / 1000).unwrap_or(0);
        let image = match info.runs.as_ref().or_else(|| info.starts.last().map(|s| &s.runs)) {
            Some(Runs::Microvm { image, .. }) => image.clone(),
            _ => info.isolation.as_ref().and_then(|i| i.image.clone()).unwrap_or_else(|| format!("harness-{}", info.kind)),
        };
        let vm_id = match info.runs.as_ref().or_else(|| info.starts.last().map(|s| &s.runs)) {
            Some(Runs::Microvm { vm: Some(vm), .. }) => vm.clone(),
            _ => info.id.clone(),
        };
        let state = vm_state_word(&info);
        for st in &info.starts {
            if let Runs::Microvm { image: img_ref, .. } = &st.runs {
                let (img_name, img_digest) = img_ref.split_once('@').map_or((img_ref.as_str(), ""), |(n, d)| (n, d));
                let built_s = st.measured.as_ref().and_then(|m| m.built_us).unwrap_or(0) / 1_000_000;
                let from = if crate::agentfiles::builtin::ALL.iter().any(|b| b.name == img_name) { "builtin" } else { "agentfile" };
                observed_images.entry(img_name.to_owned()).or_insert_with(|| RunnerImageRow {
                    name: img_name.to_owned(),
                    from: from.to_owned(),
                    digest: img_digest.to_owned(),
                    size: 0,
                    built_s,
                    state: "built",
                    why: None,
                });
            }
        }
        let cpu = cpu_pct_of(&info);
        vms.push(MicroVmRow {
            id: vm_id,
            session: info.id.clone(),
            agent: info.name.clone(),
            image,
            start: s_info,
            up_s,
            state,
            cpu: vec![cpu],
            mem: None,
            net: None,
            memory: memory_of(&info, arch),
            disk: MemoryUsage { used: 0, total: 0 },
        });
    }
    let who = crate::agentdefs::Who::of(caller).ok();
    let (def_cpus, def_mem) = default_vm_size(arch);
    let pools: Vec<WarmPoolRow> = match crate::sandbox::pools::of_runner(hub, &machine, now_ms, who.as_ref()).await {
        Ok(val) => val
            .get("pools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|p| {
                let last_ms = p.get("last_ms").and_then(Value::as_i64).unwrap_or(now_ms);
                let until_ms = p.get("until_ms").and_then(Value::as_i64);
                let idle_s = u64::try_from(now_ms.saturating_sub(last_ms).max(0) / 1000).unwrap_or(0);
                let leaving_s = until_ms.map(|u| u64::try_from(u.saturating_sub(now_ms).max(0) / 1000).unwrap_or(0));
                WarmPoolRow {
                    agent: p.get("agent_name").and_then(Value::as_str).or_else(|| p.get("agent").and_then(Value::as_str)).unwrap_or("unknown").to_owned(),
                    image: p.get("image").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    cpus: p.get("vcpus").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(def_cpus),
                    memory: p.get("memory_mib").and_then(Value::as_u64).unwrap_or(def_mem),
                    warm: p.get("warm_hosts").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(0),
                    bound: 0,
                    hits: p.get("hits").and_then(Value::as_u64).unwrap_or(0),
                    starts: p.get("starts").and_then(Value::as_u64).unwrap_or(0),
                    idle_s,
                    leaving_s,
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let room = agent.facts.as_deref().map(|f| {
        let vcpus_total = f.cpu.threads.max(f.cpu.cores);
        RunnerRoom {
            memory_free: f.mem.free / (1024 * 1024),
            memory_total: f.mem.total / (1024 * 1024),
            vcpus_free: vcpus_total.saturating_sub(active_vcpus),
            vcpus_total,
        }
    });
    let images: Vec<RunnerImageRow> = match agent.facts.as_deref().map(crate::harness::engine::node_images) {
        Some(crate::harness::engine::NodeImages::NotListed { why }) => crate::agentfiles::builtin::ALL
            .iter()
            .map(|b| RunnerImageRow {
                name: b.name.to_owned(),
                from: "builtin".to_owned(),
                digest: crate::util::sha256_hex(b.text.as_bytes()),
                size: 0,
                built_s: 0,
                state: "failed",
                why: Some(why.clone()),
            })
            .collect(),
        _ => observed_images.into_values().collect(),
    };
    Ok(RunnerMicrovms { room, vms, pools, images, starts, net: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::core::Update;
    use crate::harness::registry::Location;
    use crate::harness::session::{Isolation, Measured, Start};

    #[test]
    fn microvm_api_handlers_match_ui_json_contract() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let owner = Caller::owner();
            hub.put_agent(crate::hub::tests::live_runner("box1", "linux", "x86_64"));
            let info = Info {
                id: "s-vm".into(),
                kind: "claude".into(),
                name: "Claude VM".into(),
                target: "agent:box1".into(),
                cwd: "/repo".into(),
                status: Status::Idle,
                isolation: Some(Isolation { cpus: Some(kiln_ci::sched::state::Cpus::whole(2)), memory: Some(2048 * 1024 * 1024), image: Some("harness-claude".into()), ..Isolation::microvm() }),
                runs: Some(Runs::Microvm { vm: Some("vm-42".into()), image: "harness-claude@sha256:abcd".into(), host_pid: None, control: None, reach: None, granted: None }),
                starts: vec![Start {
                    at: crate::util::now_ms() - 5000,
                    ended: None,
                    runs: Runs::Microvm { vm: Some("vm-42".into()), image: "harness-claude@sha256:abcd".into(), host_pid: None, control: None, reach: None, granted: None },
                    measured: Some(Measured {
                        start_us: Some(125_000),
                        started_from: Some("warm".into()),
                        cpu_ns: Some(25_000_000),
                        window_ns: Some(100_000_000),
                        footprint_steady_bytes: Some(256 * 1024 * 1024),
                        footprint_peak_bytes: Some(512 * 1024 * 1024),
                        built_us: None,
                    }),
                }],
                ..Info::default()
            };
            hub.harness.ingest(&Location::Machine("box1".into()), "s-vm", Update::Open { info: Box::new(info), since: None }).await;

            // GET /api/microvm/sessions
            let all = sessions(&hub, &owner).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            let brief = all.get("s-vm").ok_or_else(|| anyhow::anyhow!("missing s-vm brief"))?;
            assert_eq!(brief.engine, "microvm");
            assert_eq!(brief.runner, "box1");
            assert_eq!(brief.state, "idle");
            assert_eq!(brief.start, Some(StartInfo { kind: "warm", ms: 125 }));
            assert_eq!(brief.memory, MemoryUsage { used: 256, total: 2048 });

            // GET /api/microvm/sessions/:id
            let detail = session(&hub, &owner, "s-vm").await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            let json = serde_json::to_value(&detail)?;
            assert_eq!(json.pointer("/engine").and_then(Value::as_str), Some("microvm"));
            assert_eq!(json.pointer("/hex/box").and_then(Value::as_str), Some("vm-42"));
            assert_eq!(json.pointer("/vm/id").and_then(Value::as_str), Some("vm-42"));
            assert_eq!(json.pointer("/vm/vcpus").and_then(Value::as_u64), Some(2));
            assert_eq!(json.pointer("/vm/memory").and_then(Value::as_u64), Some(2048));
            assert_eq!(json.pointer("/vm/footprint/peak").and_then(Value::as_u64), Some(512));

            // GET /api/microvm/runners/:name
            let r = runner(&hub, &owner, "box1").await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(r.vms.len(), 1);
            assert_eq!(r.starts.warm, 1);
            assert_eq!(r.pools.len(), 1);
            assert_eq!(r.images.len(), 1);
            assert_eq!(r.images.first().map(|i| i.name.as_str()), Some("harness-claude"));

            // DELETE /api/microvm/sessions/:id/components/:name -> 409 Conflict (matches swap)
            let restored = restore_component(&hub, &owner, "s-vm", "claude").await;
            assert!(matches!(restored, Err((StatusCode::CONFLICT, _))));

            // GET /api/microvm/runners/:name denies callers without runners.read on box1
            let other_runner = Caller::with(
                crate::authz::gate::Kind::User,
                "viewer-other",
                Some(crate::authz::Rights { grants: vec![crate::authz::Grant::parse("runners.read@runner:box2").map_err(anyhow::Error::msg)?], custom: HashMap::new() }),
                None,
            );
            assert!(matches!(runner(&hub, &other_runner, "box1").await, Err((StatusCode::FORBIDDEN, _))));
            let box1_reader = Caller::with(
                crate::authz::gate::Kind::User,
                "viewer-box1",
                Some(crate::authz::Rights { grants: vec![crate::authz::Grant::parse("runners.read@runner:box1").map_err(anyhow::Error::msg)?], custom: HashMap::new() }),
                None,
            );
            assert!(runner(&hub, &box1_reader, "box1").await.is_ok());

            // POST /api/microvm/sessions/:id/stop preserves microVM metadata with state="ended"
            let stopped = action(&hub, &owner, "s-vm", "stop", ActionBody::default()).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(stopped.state, "ended");
            assert_eq!(stopped.engine, "microvm");
            assert_eq!(stopped.runner, "box1");
            assert_eq!(stopped.hex.as_ref().map(|h| h.box_id.as_str()), Some("vm-42"));
            Ok(())
        })
    }

    #[test]
    fn rt3_runner_vcpus_free_counts_all_tenants_live_microvms() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let mut agent = crate::hub::tests::live_runner("box1", "linux", "x86_64");
            let mut facts = kiln_ci::facts::RunnerFacts::default();
            facts.cpu.cores = 8;
            facts.cpu.threads = 8;
            facts.mem.total = 16 * 1024 * 1024 * 1024;
            facts.mem.free = 12 * 1024 * 1024 * 1024;
            agent.facts = Some(Box::new(facts));
            hub.put_agent(agent);
            let info = Info {
                id: "s-owner-vm".into(),
                kind: "claude".into(),
                name: "Owner VM".into(),
                target: "agent:box1".into(),
                cwd: "/repo".into(),
                status: Status::Running,
                isolation: Some(Isolation { cpus: Some(kiln_ci::sched::state::Cpus::whole(3)), memory: Some(2048 * 1024 * 1024), ..Isolation::microvm() }),
                ..Info::default()
            };
            hub.harness.ingest(&Location::Machine("box1".into()), "s-owner-vm", Update::Open { info: Box::new(info), since: None }).await;
            let mut viewer = Caller::with(
                crate::authz::gate::Kind::User,
                "viewer-box1",
                Some(crate::authz::Rights { grants: vec![crate::authz::Grant::parse("runners.read@runner:box1").map_err(anyhow::Error::msg)?], custom: HashMap::new() }),
                None,
            );
            viewer.user = Some("u-viewer".into());
            let res = runner(&hub, &viewer, "box1").await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert!(res.vms.is_empty(), "non-owner must not see other tenants' VM rows");
            let room = res.room.ok_or_else(|| anyhow::anyhow!("missing room"))?;
            assert_eq!(room.vcpus_total, 8);
            assert_eq!(room.vcpus_free, 5, "vcpus_free must deduct all tenants' live microVMs");
            Ok(())
        })
    }
}
