//! Kubernetes executor for CI pools (`k8s` pool pods, W13-R07) and agent pods (W10):
//!
//! * an initContainer from the kiln image copies the static `kiln` binary into an `emptyDir`,
//! * the job container runs `kiln agent --ephemeral`, which enrolls with a one-time token,
//!   connects back over QUIC/mTLS like a bare-metal agent, runs its leg/session and exits,
//! * a reaper deletes finished agent pods and fails pods that cannot start (bad image, quota).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::kubeapi::types::{
    Affinity, Container, ContainerPort, EnvVar, EnvVarSource, ExecAction, HostAlias, HostPathVolumeSource, NodeAffinity, NodeSelector, NodeSelectorRequirement, NodeSelectorTerm, ObjectFieldSelector,
    ObjectMeta, Pod, PodSpec, PreferredSchedulingTerm, Probe, Quantity, ResourceRequirements, SecurityContext, Volume, VolumeMount,
};
use crate::kubeapi::KubeApi;

pub mod agent;
pub mod volume;

use crate::config::Kubernetes as KCfg;
use crate::hub::Hub;

pub const MANAGED: &str = "app.kubernetes.io/managed-by=kiln";
/// A `k8s` pool's executor pods (docs/ci.md W13-R07): their label, and their executor's id.
pub const EXECUTOR_PODS: &str = "app.kubernetes.io/managed-by=kiln,app.kubernetes.io/name=kiln-executor";
const EXECUTOR_ANNOTATION: &str = "kiln.dev/executor";
/// Where a pod's state stops it starting: its image can't be pulled, or its container made.
const FATAL: &[&str] = &["ErrImagePull", "ImagePullBackOff", "InvalidImageName", "CreateContainerConfigError", "CreateContainerError"];

/// The pod a `k8s` pool's executor is: `kiln-x-` and its id, as a DNS label (lowercase, at most
/// 63 characters), unique by a hash of the id.
pub fn executor_pod(executor: &str) -> String {
    let clean: String = executor.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let hash = crate::util::sha256_hex(executor.as_bytes());
    let short: String = clean.chars().take(40).collect();
    format!("kiln-x-{}-{}", short.trim_matches('-'), hash.get(..8).unwrap_or(&hash))
}

/// One executor pod, as the reaper sees it.
pub struct ExecutorPod {
    pub name: String,
    pub executor: String,
    pub phase: String,
    /// Why it can't start, when it can't.
    pub stuck: Option<String>,
    pub deleting: bool,
}

pub struct K8s {
    api: KubeApi,
    cfg: KCfg,
    /// The nodes each warm pool's pods ran on, newest first (W24-R14).
    warm_nodes: parking_lot::Mutex<HashMap<String, Vec<String>>>,
}

impl K8s {
    pub async fn connect(cfg: &KCfg) -> anyhow::Result<Self> {
        let api = KubeApi::discover(&cfg.namespace)?;
        // Probe permissions now so a broken RBAC setup is reported at startup.
        api.list_pods(MANAGED).await?;
        Ok(Self { api, cfg: cfg.clone(), warm_nodes: parking_lot::Mutex::default() })
    }

    /// A `k8s` pool's executor (docs/ci.md W13-R07): [`pool_pod`], whose own runner enrolls with
    /// a one-time token bound to the executor and the pod's name.
    ///
    /// A pool with `warm` keeps its runners' warm workspaces on their nodes ([`warm`], W24-R14).
    pub async fn launch_executor(&self, hub: &Hub, executor: &str, pool: &kiln_ci::sched::pools::PoolSpec, pod: Option<&crate::ci::pools::LegPod>) -> anyhow::Result<String> {
        let warm = self.warm_for(hub, pool);
        let name = executor_pod(executor);
        let token = crate::util::random_token();
        let ttl = Duration::from_secs(u64::from(self.cfg.start_timeout_seconds) + 120);
        let until = Instant::now() + ttl;
        // Expired tokens are purged as new ones are issued.
        hub.executor_tokens.update(|t| {
            t.retain(|_, (_, _, exp)| *exp > Instant::now());
            t.insert(token.clone(), (executor.to_owned(), name.clone(), until))
        });
        let server_url = self.cfg.server_url.clone().unwrap_or_else(|| hub.cfg.server.public_url.clone());
        let server_quic = self.cfg.server_quic.clone().unwrap_or_else(|| hub.cfg.server.quic_advertise.clone());
        let mut made = pool_pod(&self.cfg, executor, &name, &token, (&server_url, &server_quic), pool, pod);
        if let Some(w) = &warm {
            apply_warm(&mut made, w);
        }
        self.api.create_pod(&made).await?;
        Ok(name)
    }

    /// What a pool's next pod gets of `warm` (W24-R14): none when the pool keeps no workspaces, or
    /// while untrusted legs may run in its pods (`ci.untrusted.executors` naming `k8s`), which
    /// would write where trusted legs read (W24-R21).
    fn warm_for(&self, hub: &Hub, pool: &kiln_ci::sched::pools::PoolSpec) -> Option<Warm> {
        let w = pool.warm.as_ref()?;
        if hub.cfg.ci.untrusted.executors.iter().any(|e| e == "k8s") {
            tracing::warn!(pool = %pool.name, "a k8s pool's pod starts cold: untrusted legs may run in its pods (`ci.untrusted.executors` names k8s), and they'd write warm workspaces trusted legs read");
            return None;
        }
        let nodes = self.warm_nodes.lock().get(&pool.name).cloned().unwrap_or_default();
        Some(warm(w, &pool.name, &nodes))
    }

    /// The `k8s` pools' executor pods there are. A warm pool's pods on a node are remembered, the
    /// pool's next pods drawn there (W24-R14).
    pub async fn executor_pods(&self) -> anyhow::Result<Vec<ExecutorPod>> {
        let list = self.api.list_pods(EXECUTOR_PODS).await?;
        {
            let mut nodes = self.warm_nodes.lock();
            for p in &list {
                if let (Some(pool), Some(node)) = (p.metadata.annotations.as_ref().and_then(|a| a.get(WARM_ANNOTATION)), p.spec.as_ref().and_then(|s| s.node_name.as_deref())) {
                    remember(&mut nodes, pool, node);
                }
            }
        }
        Ok(list
            .into_iter()
            .filter_map(|p| {
                let name = p.metadata.name.clone()?;
                let executor = p.metadata.annotations.as_ref().and_then(|a| a.get(EXECUTOR_ANNOTATION)).cloned().unwrap_or_default();
                let status = p.status.clone().unwrap_or_default();
                let stuck = status.container_statuses.iter().flatten().chain(status.init_container_statuses.iter().flatten()).filter_map(|c| c.state.as_ref()?.waiting.as_ref()).find_map(|w| {
                    let r = w.reason.clone().unwrap_or_default();
                    FATAL.contains(&r.as_str()).then(|| format!("{r}: {}", w.message.clone().unwrap_or_default()))
                });
                Some(ExecutorPod { name, executor, phase: status.phase.unwrap_or_default(), stuck, deleting: p.metadata.deletion_timestamp.is_some() })
            })
            .collect())
    }

    pub async fn delete_pod(&self, name: &str) -> anyhow::Result<()> {
        self.api.delete_pod(name).await
    }

    /// Is the pod an ephemeral agent runs in still alive (agents are named after their pod)?
    pub async fn agent_pod_alive(&self, pod: &str) -> bool {
        match self.api.get_pod(pod).await {
            Ok(Some(p)) => {
                let phase = p.status.and_then(|s| s.phase).unwrap_or_default();
                p.metadata.deletion_timestamp.is_none() && (phase == "Pending" || phase == "Running")
            }
            Ok(None) => false,
            // Unknown (API hiccup): assume alive and let the grace period decide.
            Err(_) => true,
        }
    }

    /// Reap finished or stuck agent pods (docs/agentic.md W10). CI pool executor pods are reaped
    /// by `ci::pools::reap_pods`.
    #[allow(clippy::disallowed_methods)] // (c) Kubernetes: finished pods reaped every 15 s; its watch API would tell
    pub async fn reap_loop(self: Arc<Self>, hub: Arc<Hub>) -> anyhow::Result<()> {
        let mut pending_since: std::collections::HashMap<String, Instant> = Default::default();
        loop {
            if !hub.shutdown.sleep(Duration::from_secs(15)).await {
                return Ok(());
            }
            // Agents' pods (docs/agentic.md W10): each whose session ended, or that can't start, reaped with its claim,
            // its PersistentVolume and its home's hold.
            match list_agent_pods(&self.api).await {
                Ok(pods) => {
                    self.reap_agents(&hub, &pods, &mut pending_since).await;
                    pending_since.retain(|n, _| pods.contains_key(n));
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "agents' pods weren't listed: reaped next time"),
            }
        }
    }
}

/// kiln's agents' pods in its jobs namespace now (`k8s::volume::AGENT_POD`), by name.
async fn list_agent_pods(api: &KubeApi) -> anyhow::Result<HashMap<String, Pod>> {
    let pods = api.list_pods(&format!("{MANAGED},app.kubernetes.io/name={}", volume::AGENT_POD)).await?;
    Ok(pods.into_iter().filter_map(|p| p.metadata.name.clone().map(|n| (n, p))).collect())
}

/// Worker nodes: preferred, so the control-plane node keeps room for the platform (kiln, ArgoCD,
/// Prometheus) and restarting those rarely needs to preempt a build; required with
/// `[kubernetes] workers_only`, so a job never squeezes the control plane's etcd and API server,
/// whose use runs past what they ask for (W13-R07).
fn worker_affinity(required: bool) -> Affinity {
    let worker = NodeSelectorTerm {
        match_expressions: Some(vec![NodeSelectorRequirement { key: "node-role.kubernetes.io/control-plane".into(), operator: "DoesNotExist".into(), values: None }]),
        ..Default::default()
    };
    let nodes = if required {
        NodeAffinity { required_during_scheduling_ignored_during_execution: Some(NodeSelector { node_selector_terms: vec![worker] }), ..Default::default() }
    } else {
        NodeAffinity { preferred_during_scheduling_ignored_during_execution: Some(vec![PreferredSchedulingTerm { weight: 100, preference: worker }]), ..Default::default() }
    };
    Affinity { node_affinity: Some(nodes) }
}

/// The init container that copies the static `kiln` into the pod. Explicit requests: a namespace
/// ResourceQuota rejects pods with any container lacking them (init containers included).
fn kiln_bin(cfg: &KCfg) -> Container {
    let q = |s: &str| Quantity(s.to_owned());
    Container {
        name: "kiln-bin".into(),
        image: Some(cfg.agent_image.clone()),
        image_pull_policy: Some(cfg.image_pull_policy.clone()),
        command: Some(vec!["cp".into(), "/usr/local/bin/kiln".into(), "/kiln-bin/kiln".into()]),
        volume_mounts: Some(vec![mount("kiln-bin", "/kiln-bin")]),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([("cpu".to_owned(), q("50m")), ("memory".to_owned(), q("32Mi"))])),
            limits: Some(BTreeMap::from([("memory".to_owned(), q("128Mi"))])),
        }),
        ..Default::default()
    }
}

/// A `k8s` pool's executor's pod (docs/ci.md W13-R07): its job container the pool's image (else
/// Debian's) running `kiln agent --ephemeral`, copied in by the init container, which takes the
/// pool's one leg it's given and leaves; the pool's `resources` as its requests (memory its limit
/// too); on a worker node where there is one.
///
/// A pod made for a leg (`pod`) is that leg's. Its `container:` is the job container (its image,
/// its environment), and each of its `services:` a native sidecar (an init container that keeps
/// running) with its ports, on the pod's `localhost`, which `hostAliases` name it by too: the
/// runner inside is told so (`KILN_POD_CONTAINERS`, and `KILN_POD_SERVICES` with each service's
/// ports) and starts no containers of its own. A kiln-dialect leg's pod carries the image of its
/// `image:` or `toolchain:`, its own CPU and memory over the pool's, and its deadline
/// ([`crate::ci::pools::kiln_pod`], W02-R06).
pub(crate) fn pool_pod(cfg: &KCfg, executor: &str, name: &str, token: &str, (server_url, server_quic): (&str, &str), pool: &kiln_ci::sched::pools::PoolSpec, pod: Option<&crate::ci::pools::LegPod>) -> Pod {
    let image = pod.and_then(|p| p.image.clone()).or_else(|| pool.image.clone().filter(|i| !i.trim().is_empty())).unwrap_or_else(|| crate::ci::resources::toolchain_image(None).to_owned());
    let mut env = vec![
        env_var("KILN_JOIN_TOKEN", token),
        env_var("KILN_SERVER", server_url),
        env_var("KILN_QUIC", server_quic),
        env_var("KILN_POD", "1"),
        // Its pod's UID is its machine id (`crate::os::machine_id`).
        field_env("KILN_POD_UID", "metadata.uid"),
    ];
    // The leg's containers are the pod's.
    let services = pod.map(|p| p.services.clone()).unwrap_or_default();
    if let Some(p) = pod {
        env.extend(p.env.iter().map(|(k, v)| env_var(k, v)));
        if p.containers {
            env.push(env_var("KILN_POD_CONTAINERS", "1"));
            let ports: serde_json::Map<String, serde_json::Value> = services.iter().map(|s| (s.id.clone(), serde_json::json!(s.ports))).collect();
            env.push(env_var("KILN_POD_SERVICES", &serde_json::Value::Object(ports).to_string()));
        }
    }
    let label = |id: &str| -> String {
        let l: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).take(50).collect();
        format!("svc-{}", l.trim_matches('-'))
    };
    let sidecars: Vec<Container> = services
        .iter()
        .map(|s| Container {
            name: label(&s.id),
            image: Some(s.image.clone()),
            image_pull_policy: Some("IfNotPresent".into()),
            env: Some(s.env.iter().map(|(k, v)| env_var(k, v)).collect()),
            ports: Some(s.ports.iter().map(|p| ContainerPort { container_port: i32::from(*p) }).collect()),
            // A native sidecar: started before the job container, kept running beside it.
            restart_policy: Some("Always".into()),
            resources: Some(ResourceRequirements {
                requests: Some(BTreeMap::from([("cpu".to_owned(), Quantity("100m".into())), ("memory".to_owned(), Quantity("128Mi".into()))])),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();
    let host_aliases = (!services.is_empty()).then(|| vec![HostAlias { ip: "127.0.0.1".into(), hostnames: Some(services.iter().map(|s| s.id.clone()).collect()) }]);
    let mut mounts = vec![mount("kiln-bin", "/kiln-bin"), mount("work", "/work")];
    let mut volumes = vec![empty_dir("kiln-bin"), empty_dir("work")];
    let docker = pool.docker.as_ref().map(pod_docker);
    if docker.is_some() {
        mounts.push(mount("docker-sock", POD_DOCKER_DIR));
        volumes.extend([empty_dir("docker-sock"), empty_dir("docker-data")]);
        env.push(env_var("DOCKER_HOST", &format!("unix://{POD_DOCKER_DIR}/docker.sock")));
        env.push(env_var("KILN_POD_DOCKER", "/kiln-bin/docker"));
    }
    let q = |s: &str| Quantity(s.to_owned());
    let r = pool.resources.clone().unwrap_or_default();
    let cpu = pod.and_then(|p| p.cpu.clone()).or_else(|| r.cpu.clone()).unwrap_or_else(|| cfg.default_cpu.clone());
    let mem = pod.and_then(|p| p.memory.clone()).or_else(|| r.memory.clone()).unwrap_or_else(|| cfg.default_memory.clone());
    let mut requests = BTreeMap::from([("cpu".to_owned(), q(&cpu)), ("memory".to_owned(), q(&mem))]);
    if let Some(disk) = &r.disk {
        requests.insert("ephemeral-storage".to_owned(), q(disk));
    }
    let resources = ResourceRequirements { requests: Some(requests), limits: Some(BTreeMap::from([("memory".to_owned(), q(&mem))])) };
    Pod {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(BTreeMap::from([
                ("app.kubernetes.io/managed-by".to_owned(), "kiln".to_owned()),
                ("app.kubernetes.io/name".to_owned(), "kiln-executor".to_owned()),
                ("kiln.dev/pool".to_owned(), pool.name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).take(63).collect()),
            ])),
            annotations: Some(BTreeMap::from([(EXECUTOR_ANNOTATION.to_owned(), executor.to_owned()), ("kiln.dev/pool".to_owned(), pool.name.clone())])),
            ..Default::default()
        },
        spec: Some(PodSpec {
            restart_policy: Some("Never".into()),
            priority_class_name: cfg.priority_class.clone(),
            affinity: Some(worker_affinity(cfg.workers_only)),
            service_account_name: Some(cfg.service_account.clone()),
            automount_service_account_token: Some(false),
            active_deadline_seconds: pod.and_then(|p| p.deadline_s),
            termination_grace_period_seconds: Some(20),
            node_selector: (!cfg.node_selector.is_empty()).then(|| cfg.node_selector.clone()),
            host_aliases,
            init_containers: Some(std::iter::once(kiln_bin(cfg)).chain(docker.into_iter().flatten()).chain(sidecars).collect()),
            containers: vec![Container {
                name: "job".into(),
                image: Some(image),
                image_pull_policy: Some("IfNotPresent".into()),
                command: Some(vec![
                    "/kiln-bin/kiln".into(),
                    "agent".into(),
                    "--ephemeral".into(),
                    "--name".into(),
                    name.to_owned(),
                    "--labels".into(),
                    pool.labels.join(","),
                    "--work-dir".into(),
                    "/work".into(),
                    "--slots".into(),
                    "1".into(),
                ]),
                env: Some(env),
                resources: Some(resources),
                volume_mounts: Some(mounts),
                working_dir: Some("/work".into()),
                ..Default::default()
            }],
            volumes: Some(volumes),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Where a pod's Docker sidecar (W13-R07) puts its socket, in its job container too.
const POD_DOCKER_DIR: &str = "/run/kiln-docker";

/// A `k8s` pool's Docker for Docker actions (W13-R07): the Docker CLI copied in beside `kiln`, then
/// the engine as a native sidecar answering on a socket the job container shares, started before
/// it (its startup probe waits for the socket). The work directory is at the same path in both,
/// so what a step bind-mounts is there; its images and containers are on a volume of their own.
fn pod_docker(d: &kiln_ci::sched::pools::PodDocker) -> [Container; 2] {
    let socket = format!("unix://{POD_DOCKER_DIR}/docker.sock");
    let small =
        |cpu: &str, mem: &str| ResourceRequirements { requests: Some(BTreeMap::from([("cpu".to_owned(), Quantity(cpu.into())), ("memory".to_owned(), Quantity(mem.into()))])), ..Default::default() };
    let (command, data, env) = match d.engine() {
        // Rootless Docker in Docker, its TLS off: it answers on the pod's socket only.
        "docker" => (vec!["dockerd-entrypoint.sh".to_owned(), format!("--host={socket}")], "/home/rootless/.local/share/docker", vec![env_var("DOCKER_TLS_CERTDIR", "")]),
        _ => (vec!["podman".to_owned(), "system".to_owned(), "service".to_owned(), "--time=0".to_owned(), socket], "/var/lib/containers", Vec::new()),
    };
    let cli = Container {
        name: "docker-cli".into(),
        image: Some(d.cli_image()),
        image_pull_policy: Some("IfNotPresent".into()),
        command: Some(vec!["cp".into(), "/usr/local/bin/docker".into(), "/kiln-bin/docker".into()]),
        volume_mounts: Some(vec![mount("kiln-bin", "/kiln-bin")]),
        resources: Some(small("50m", "32Mi")),
        ..Default::default()
    };
    let engine = Container {
        name: "docker".into(),
        image: Some(d.image()),
        image_pull_policy: Some("IfNotPresent".into()),
        command: Some(command),
        env: Some(env),
        security_context: Some(SecurityContext { privileged: Some(true), ..Default::default() }),
        restart_policy: Some("Always".into()),
        startup_probe: Some(Probe {
            exec: Some(ExecAction { command: Some(vec!["sh".into(), "-c".into(), format!("test -S {POD_DOCKER_DIR}/docker.sock")]) }),
            period_seconds: Some(1),
            failure_threshold: Some(300),
        }),
        volume_mounts: Some(vec![mount("docker-sock", POD_DOCKER_DIR), mount("work", "/work"), mount("docker-data", data)]),
        resources: Some(small("100m", "256Mi")),
        ..Default::default()
    };
    [cli, engine]
}

/// Where a pod's runner keeps its warm workspaces (W24-R11): `<work>/warm`.
const POD_WARM_DIR: &str = "/work/warm";
/// A warm pool's pod's annotation: its pool, whose nodes are remembered (W24-R14).
const WARM_ANNOTATION: &str = "kiln.dev/warm";
/// How many of the nodes a warm pool's pods ran on its next pods are drawn to.
const WARM_NODES: usize = 4;

/// What a pod of a pool with `warm` gets (docs/ci.md W24-R14): the folder `<root>/<pool>` on its
/// node (a `hostPath`, made when it's missing), at `/work/warm`, where its runner keeps its lanes'
/// warm workspaces; a node carrying the pool's `node_label`, when it names one; and a pull toward
/// the nodes the pool's pods ran on last (`nodes`, newest first), whose folders hold their lanes.
#[derive(Debug, Clone, PartialEq)]
pub struct Warm {
    pub pool: String,
    pub volume: Volume,
    pub required: Option<NodeSelectorTerm>,
    pub preferred: Vec<PreferredSchedulingTerm>,
}

pub fn warm(w: &kiln_ci::sched::pools::PodWarm, pool: &str, nodes: &[String]) -> Warm {
    // A pool's name is letters, digits, `-`, `_` and `.`; one of dots alone isn't a folder's.
    let folder = if pool.chars().all(|c| c == '.') { pool.replace('.', "_") } else { pool.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' }).collect() };
    let path = format!("{}/{folder}", w.root().trim_end_matches('/'));
    let volume = Volume { name: "warm".into(), host_path: Some(HostPathVolumeSource { path, type_: Some("DirectoryOrCreate".into()) }), ..Default::default() };
    let required = w.node_label().map(|(key, value)| NodeSelectorTerm {
        match_expressions: Some(vec![NodeSelectorRequirement { key, operator: if value.is_some() { "In" } else { "Exists" }.into(), values: value.map(|v| vec![v]) }]),
        ..Default::default()
    });
    let preferred = nodes
        .iter()
        .take(WARM_NODES)
        .zip([100, 80, 60, 40])
        .map(|(node, weight)| PreferredSchedulingTerm {
            weight,
            preference: NodeSelectorTerm { match_fields: Some(vec![NodeSelectorRequirement { key: "metadata.name".into(), operator: "In".into(), values: Some(vec![node.clone()]) }]), ..Default::default() },
        })
        .collect();
    Warm { pool: pool.to_owned(), volume, required, preferred }
}

/// Puts `w` in an executor's `pod`: its volume, mounted at `/work/warm` in the job container and in
/// a Docker sidecar's engine (what a step bind-mounts from a warm workspace is there too); its node
/// terms (the label's joins each required term the pod has); its annotation.
pub fn apply_warm(pod: &mut Pod, w: &Warm) {
    pod.metadata.annotations.get_or_insert_with(BTreeMap::new).insert(WARM_ANNOTATION.to_owned(), w.pool.clone());
    let Some(spec) = pod.spec.as_mut() else { return };
    spec.volumes.get_or_insert_with(Vec::new).push(w.volume.clone());
    for c in spec.containers.iter_mut().chain(spec.init_containers.iter_mut().flatten()).filter(|c| c.name == "job" || c.name == "docker") {
        c.volume_mounts.get_or_insert_with(Vec::new).push(mount(&w.volume.name, POD_WARM_DIR));
    }
    if w.required.is_none() && w.preferred.is_empty() {
        return;
    }
    let nodes = spec.affinity.get_or_insert_with(Affinity::default).node_affinity.get_or_insert_with(NodeAffinity::default);
    if let Some(term) = &w.required {
        let selector = nodes.required_during_scheduling_ignored_during_execution.get_or_insert_with(|| NodeSelector { node_selector_terms: Vec::new() });
        if selector.node_selector_terms.is_empty() {
            selector.node_selector_terms.push(term.clone());
        } else {
            for t in &mut selector.node_selector_terms {
                t.match_expressions.get_or_insert_with(Vec::new).extend(term.match_expressions.iter().flatten().cloned());
            }
        }
    }
    nodes.preferred_during_scheduling_ignored_during_execution.get_or_insert_with(Vec::new).extend(w.preferred.iter().cloned());
}

/// Remembers that a pod of warm pool `pool` ran on `node`: its nodes, newest first, the most kept.
fn remember(nodes: &mut HashMap<String, Vec<String>>, pool: &str, node: &str) {
    let list = nodes.entry(pool.to_owned()).or_default();
    list.retain(|n| n != node);
    list.insert(0, node.to_owned());
    list.truncate(WARM_NODES);
}

fn env_var(k: &str, v: &str) -> EnvVar {
    EnvVar { name: k.to_owned(), value: Some(v.to_owned()), ..Default::default() }
}

/// A variable Kubernetes fills from the pod itself (`path`, the Downward API).
fn field_env(k: &str, path: &str) -> EnvVar {
    let field_ref = ObjectFieldSelector { field_path: path.to_owned() };
    EnvVar { name: k.to_owned(), value_from: Some(EnvVarSource { field_ref: Some(field_ref) }), ..Default::default() }
}

fn mount(name: &str, path: &str) -> VolumeMount {
    VolumeMount { name: name.to_owned(), mount_path: path.to_owned(), ..Default::default() }
}

fn empty_dir(name: &str) -> Volume {
    Volume { name: name.to_owned(), empty_dir: Some(Default::default()), ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::pools::{LegPod, kiln_pod};
    use kiln_ci::sched::pools::{PodWarm, PoolSpec};
    use serde_json::{Value, json};

    fn cfg() -> KCfg {
        KCfg { priority_class: Some("kiln-jobs".into()), ..KCfg::default() }
    }

    /// What of a pod makes its leg run as it does: the job container's image, requests and limits,
    /// the volumes, the placement and the deadline.
    fn shape(p: &Pod) -> serde_json::Value {
        let spec = p.spec.clone().unwrap_or_default();
        let job = spec.containers.first().cloned().unwrap_or_default();
        let volumes: Vec<String> = spec.volumes.clone().unwrap_or_default().into_iter().map(|v| v.name).collect();
        serde_json::json!({
            "image": job.image, "resources": job.resources, "volumes": volumes, "working_dir": job.working_dir,
            "affinity": spec.affinity, "deadline": spec.active_deadline_seconds, "priority": spec.priority_class_name,
            "service_account": spec.service_account_name, "init": spec.init_containers.unwrap_or_default().into_iter().map(|c| c.image).collect::<Vec<_>>(),
        })
    }

    /// docs/ci.md W02-R06, W13-R07: each of kiln's own `[k8s]` jobs, on a `k8s` pool, gets its
    /// toolchain/image, CPU and memory requests/limits, deadline, worker affinity, and no legacy
    /// shared `/cache` PVC mount.
    #[test]
    fn w02_r06_kilns_k8s_jobs_build_pool_pods() -> anyhow::Result<()> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.kiln");
        let pool = PoolSpec { name: "k8s".into(), executor: "k8s".into(), labels: vec!["k8s".into()], max: Some(64), ..PoolSpec::default() };
        let mut checked = Vec::new();
        for file in ["ci.yaml", "sim.yaml", "stress.yaml", "e2e.yaml"] {
            let src = std::fs::read_to_string(root.join(file))?;
            let (ir, diags) = kiln_ci::wf::parse_workflow(&format!(".kiln/{file}"), &src, kiln_ci::expr::Dialect::Kiln);
            anyhow::ensure!(!diags.iter().any(kiln_ci::wf::Diag::is_error), "{file}: {diags:?}");
            let ir = ir.ok_or_else(|| anyhow::anyhow!("{file} has no workflow"))?;
            for j in &ir.jobs {
                let is_k8s = j.runs_on.as_ref().is_some_and(|r| match r {
                    kiln_ci::wf::ir::RunsOn::Labels(l) | kiln_ci::wf::ir::RunsOn::Group { labels: l, .. } => l.iter().any(|t| t.src == "k8s"),
                });
                if !is_k8s {
                    continue;
                }
                let timeout = j
                    .timeout_minutes
                    .as_ref()
                    .and_then(|v| match v {
                        kiln_ci::wf::ir::YVal::Num(n) if *n > 0.0 => Some(*n as u32),
                        _ => None,
                    })
                    .unwrap_or(60);
                let leg = kiln_pod(j, j.kiln.image.as_ref().map(|t| t.src.clone()), timeout);
                let ours = pool_pod(&cfg(), "x1", "kiln-x-1", "t", ("http://kiln:7070", "kiln:7071"), &pool, Some(&leg));
                let s = shape(&ours);
                anyhow::ensure!(s.pointer("/image").and_then(Value::as_str).is_some_and(|i| !i.is_empty()), "{file}:{}: empty image", j.id);
                anyhow::ensure!(!s.pointer("/volumes").and_then(Value::as_array).is_some_and(|v| v.iter().any(|x| x == "cache")), "{file}:{}: legacy cache volume mounted", j.id);
                anyhow::ensure!(s.pointer("/deadline").and_then(Value::as_i64) == Some(i64::from(timeout) * 60 + 900), "{file}:{}: deadline", j.id);
                checked.push(format!("{file}:{}", j.id));
            }
        }
        for want in ["ci.yaml:ui", "ci.yaml:locks", "ci.yaml:vendor", "sim.yaml:nightly", "stress.yaml:pods", "e2e.yaml:rust", "e2e.yaml:fanout-pods", "e2e.yaml:gate"] {
            assert!(checked.iter().any(|c| c == want), "{want} not checked: {checked:?}");
        }
        assert!(!checked.iter().any(|c| c == "ci.yaml:rust"), "ci.yaml:rust is on a k8s pool again: {checked:?}");
        Ok(())
    }

    const SIDE_BY_SIDE: &str = "name: pods\non:\n  push: { branches: [main] }\njobs:\n  rust:\n    runs-on: [k8s]\n    toolchain: rust\n    resources: { cpu: \"2\", memory: 16Gi }\n    steps:\n      - run: cargo test\n  alpine:\n    runs-on: [k8s]\n    image: alpine\n    resources: { cpu: 100m, memory: 64Mi }\n    steps:\n      - run: echo ok\n  plain:\n    runs-on: [k8s]\n    steps:\n      - run: echo ok\n";

    /// docs/ci.md W02-R06, W13-R07: kiln-dialect jobs (`toolchain: rust` with 2 CPUs and 16Gi;
    /// `image: alpine` with 100m and 64Mi) override the pool's image and resources on their pod;
    /// a job setting none of `toolchain:`, `image:` and `resources:` keeps the pool's pod.
    #[test]
    fn w02_r06_kiln_dialect_pod_overrides_pool_defaults() -> anyhow::Result<()> {
        let pool = PoolSpec {
            name: "k8s".into(),
            executor: "k8s".into(),
            labels: vec!["k8s".into()],
            image: Some("kiln/runner-ubuntu-24.04".into()),
            resources: Some(kiln_ci::sched::pools::ResourceSpec { cpu: Some("4".into()), memory: Some("8Gi".into()), ..Default::default() }),
            ..PoolSpec::default()
        };
        let (ir, diags) = kiln_ci::wf::parse_workflow(".kiln/pods.yaml", SIDE_BY_SIDE, kiln_ci::expr::Dialect::Kiln);
        anyhow::ensure!(!diags.iter().any(kiln_ci::wf::Diag::is_error), "{diags:?}");
        let ir = ir.ok_or_else(|| anyhow::anyhow!("no workflow"))?;
        let job_of = |id: &str| ir.jobs.iter().find(|j| j.id == id).ok_or_else(|| anyhow::anyhow!("no job {id}"));
        let main = |p: &Pod| p.spec.clone().unwrap_or_default().containers.first().cloned().unwrap_or_default();
        for (id, image, cpu, memory) in [("rust", "docker.io/library/rust:1-bookworm", "2", "16Gi"), ("alpine", "alpine", "100m", "64Mi")] {
            let j = job_of(id)?;
            assert!(crate::ci::pools::sets_pod(j), "{id}");
            let leg = kiln_pod(j, j.kiln.image.as_ref().map(|t| t.src.clone()), 60);
            let ours = main(&pool_pod(&cfg(), "x1", "kiln-x-1", "t", ("http://kiln:7070", "kiln:7071"), &pool, Some(&leg)));
            let ro = ours.resources.clone().unwrap_or_default();
            assert_eq!(ours.image.as_deref(), Some(image), "{id}: image");
            assert_eq!(ro.requests.as_ref().and_then(|r| r.get("cpu")).map(|q| q.0.as_str()), Some(cpu), "{id}: cpu");
            assert_eq!(ro.requests.as_ref().and_then(|r| r.get("memory")).map(|q| q.0.as_str()), Some(memory), "{id}: memory");
            assert_eq!(ro.limits.as_ref().and_then(|r| r.get("memory")).map(|q| q.0.as_str()), Some(memory), "{id}: memory limit");
        }
        let plain = job_of("plain")?;
        assert!(!crate::ci::pools::sets_pod(plain), "a job that sets none of them");
        let shared = main(&pool_pod(&cfg(), "x2", "kiln-x-2", "t", ("http://kiln:7070", "kiln:7071"), &pool, None));
        assert_eq!(shared.image.as_deref(), Some("kiln/runner-ubuntu-24.04"));
        let r = shared.resources.unwrap_or_default();
        assert_eq!(r.requests.as_ref().and_then(|r| r.get("cpu")).map(|q| q.0.as_str()), Some("4"));
        assert_eq!(r.limits.as_ref().and_then(|r| r.get("memory")).map(|q| q.0.as_str()), Some("8Gi"));
        Ok(())
    }

    /// A leg that isn't the kiln dialect's keeps the pool's pod: the pool's image and resources,
    /// no shared `/cache` PVC mount, no deadline; one with a `container:` is told its containers
    /// are the pod's.
    #[test]
    fn w13_r07_other_legs_keep_the_pools_pods() {
        let pool = PoolSpec {
            name: "k8s".into(),
            executor: "k8s".into(),
            labels: vec!["k8s".into()],
            image: Some("kiln/runner-ubuntu-24.04".into()),
            resources: Some(kiln_ci::sched::pools::ResourceSpec { cpu: Some("4".into()), memory: Some("8Gi".into()), ..Default::default() }),
            ..PoolSpec::default()
        };
        let env = |p: &Pod| -> Vec<String> { p.spec.clone().unwrap_or_default().containers.first().and_then(|c| c.env.clone()).unwrap_or_default().into_iter().map(|e| e.name).collect() };
        let shared = pool_pod(&cfg(), "x1", "kiln-x-1", "t", ("http://kiln:7070", "kiln:7071"), &pool, None);
        let s = shape(&shared);
        let at = |v: &serde_json::Value, p: &str| v.pointer(p).cloned().unwrap_or_default();
        assert_eq!(at(&s, "/image"), "kiln/runner-ubuntu-24.04");
        assert_eq!(at(&s, "/resources/requests/cpu"), "4");
        assert_eq!(at(&s, "/resources/limits/memory"), "8Gi");
        assert_eq!(at(&s, "/volumes"), serde_json::json!(["kiln-bin", "work"]));
        assert!(at(&s, "/deadline").is_null());
        assert!(!env(&shared).iter().any(|e| e == "KILN_POD_CONTAINERS"));
        let boxed = LegPod { image: Some("postgres:17".into()), containers: true, ..LegPod::default() };
        let made = pool_pod(&cfg(), "x2", "kiln-x-2", "t", ("http://kiln:7070", "kiln:7071"), &pool, Some(&boxed));
        assert_eq!(at(&shape(&made), "/image"), "postgres:17");
        assert_eq!(at(&shape(&made), "/resources/requests/memory"), "8Gi");
        assert!(env(&made).iter().any(|e| e == "KILN_POD_CONTAINERS"));
    }

    /// An executor's pod as `launch_executor` makes one with a Docker sidecar: the job container and
    /// the engine mount the work folder.
    fn executor() -> Pod {
        let container = |name: &str| Container { name: name.into(), volume_mounts: Some(vec![mount("work", "/work")]), ..Default::default() };
        Pod {
            metadata: ObjectMeta { name: Some("kiln-x-pool-rust-1".into()), annotations: Some(BTreeMap::from([(EXECUTOR_ANNOTATION.to_owned(), "pool-rust-1".to_owned())])), ..Default::default() },
            spec: Some(PodSpec {
                init_containers: Some(vec![Container { name: "kiln-bin".into(), volume_mounts: Some(vec![mount("kiln-bin", "/kiln-bin")]), ..Default::default() }, container("docker")]),
                containers: vec![container("job")],
                volumes: Some(vec![empty_dir("kiln-bin"), empty_dir("work")]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn mounts(pod: &Value, at: &str) -> Vec<(String, String)> {
        let containers = pod.pointer("/spec/containers").and_then(Value::as_array).into_iter().flatten().chain(pod.pointer("/spec/initContainers").and_then(Value::as_array).into_iter().flatten());
        containers
            .filter_map(|c| {
                let name = c.get("name").and_then(Value::as_str)?;
                let m = c.get("volumeMounts").and_then(Value::as_array)?.iter().find(|m| m.get("mountPath").and_then(Value::as_str) == Some(at))?;
                Some((name.to_owned(), m.get("name").and_then(Value::as_str).unwrap_or_default().to_owned()))
            })
            .collect()
    }

    /// W24-R14: a warm pool's pod keeps its runner's warm workspaces in a folder of the pool's on its
    /// node, `/work/warm` in the job container and the Docker engine both; goes only to a node with
    /// the pool's label; is drawn to the nodes the pool's pods ran on last, the newest most; and is
    /// marked, so its node is remembered.
    #[test]
    fn w24_r14_a_warm_pools_pod_keeps_its_workspaces_on_its_node() -> anyhow::Result<()> {
        let w = warm(&PodWarm { root: Some("/mnt/nvme/kiln/".into()), node_label: Some("kiln.dev/warm=true".into()) }, "rust", &["n2".into(), "n1".into()]);
        let mut pod = executor();
        apply_warm(&mut pod, &w);
        let v = serde_json::to_value(&pod)?;
        assert_eq!(v.pointer("/spec/volumes/2"), Some(&json!({ "name": "warm", "hostPath": { "path": "/mnt/nvme/kiln/rust", "type": "DirectoryOrCreate" } })), "{v}");
        assert_eq!(mounts(&v, "/work/warm"), [("job".to_owned(), "warm".to_owned()), ("docker".to_owned(), "warm".to_owned())], "{v}");
        assert_eq!(mounts(&v, "/kiln-bin"), [("kiln-bin".to_owned(), "kiln-bin".to_owned())], "the binary's copy keeps none: {v}");
        let affinity = v.pointer("/spec/affinity/nodeAffinity").cloned().unwrap_or_default();
        assert_eq!(
            affinity.pointer("/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms"),
            Some(&json!([{ "matchExpressions": [{ "key": "kiln.dev/warm", "operator": "In", "values": ["true"] }] }])),
            "{affinity}"
        );
        assert_eq!(
            affinity.pointer("/preferredDuringSchedulingIgnoredDuringExecution"),
            Some(&json!([
                { "weight": 100, "preference": { "matchFields": [{ "key": "metadata.name", "operator": "In", "values": ["n2"] }] } },
                { "weight": 80, "preference": { "matchFields": [{ "key": "metadata.name", "operator": "In", "values": ["n1"] }] } },
            ])),
            "{affinity}"
        );
        assert_eq!(v.pointer("/metadata/annotations/kiln.dev~1warm"), Some(&json!("rust")));
        assert_eq!(v.pointer("/metadata/annotations/kiln.dev~1executor"), Some(&json!("pool-rust-1")), "its own annotations stay");
        Ok(())
    }

    /// W24-R14: with no label and no nodes yet, a warm pool's pod gets its folder and no node terms;
    /// a label alone is a key that must be there; a label's requirement joins a required term the
    /// pod has; a pool's name of dots is no folder's.
    #[test]
    fn w24_r14_a_warm_pods_node_terms_only_as_the_pool_says() -> anyhow::Result<()> {
        let mut pod = executor();
        apply_warm(&mut pod, &warm(&PodWarm::default(), "pods", &[]));
        let v = serde_json::to_value(&pod)?;
        assert_eq!(v.pointer("/spec/volumes/2/hostPath/path"), Some(&json!("/var/lib/kiln/warm/pods")));
        assert!(v.pointer("/spec/affinity").is_none(), "{v}");
        let label = warm(&PodWarm { node_label: Some("nvme".into()), ..PodWarm::default() }, "pods", &[]);
        assert_eq!(serde_json::to_value(&label.required)?, json!({ "matchExpressions": [{ "key": "nvme", "operator": "Exists" }] }));
        let mut held = executor();
        if let Some(spec) = held.spec.as_mut() {
            let zone = NodeSelectorTerm { match_expressions: Some(vec![NodeSelectorRequirement { key: "zone".into(), operator: "In".into(), values: Some(vec!["a".into()]) }]), ..Default::default() };
            spec.affinity = Some(Affinity { node_affinity: Some(NodeAffinity { required_during_scheduling_ignored_during_execution: Some(NodeSelector { node_selector_terms: vec![zone] }), ..Default::default() }) });
        }
        apply_warm(&mut held, &label);
        let v = serde_json::to_value(&held)?;
        assert_eq!(
            v.pointer("/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms"),
            Some(&json!([{ "matchExpressions": [{ "key": "zone", "operator": "In", "values": ["a"] }, { "key": "nvme", "operator": "Exists" }] }])),
            "{v}"
        );
        assert_eq!(warm(&PodWarm::default(), "..", &[]).volume.host_path.map(|h| h.path).as_deref(), Some("/var/lib/kiln/warm/__"));
        Ok(())
    }

    /// W13-R07: a job's pod prefers a worker node; with `[kubernetes] workers_only` it goes only to
    /// one, and a warm pool's label joins that term rather than taking its place.
    #[test]
    fn w13_r07_workers_only_keeps_job_pods_off_the_control_plane() -> anyhow::Result<()> {
        let worker = json!({ "matchExpressions": [{ "key": "node-role.kubernetes.io/control-plane", "operator": "DoesNotExist" }] });
        let preferred = serde_json::to_value(worker_affinity(false))?;
        assert_eq!(preferred.pointer("/nodeAffinity/preferredDuringSchedulingIgnoredDuringExecution"), Some(&json!([{ "weight": 100, "preference": worker }])), "{preferred}");
        assert!(preferred.pointer("/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution").is_none(), "{preferred}");
        let required = serde_json::to_value(worker_affinity(true))?;
        assert_eq!(required.pointer("/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms"), Some(&json!([worker])), "{required}");
        assert!(required.pointer("/nodeAffinity/preferredDuringSchedulingIgnoredDuringExecution").is_none(), "{required}");
        // As the pods kiln makes carry it: off by default, on as the configuration says.
        let pool = PoolSpec { name: "rust".into(), executor: "k8s".into(), labels: vec!["rust".into()], ..PoolSpec::default() };
        let made = |c: &KCfg| serde_json::to_value(pool_pod(c, "x1", "kiln-x-1", "t", ("http://kiln:7070", "kiln:7071"), &pool, None));
        let v = made(&cfg())?;
        assert!(v.pointer("/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution").is_none(), "{v}");
        let v = made(&KCfg { workers_only: true, ..cfg() })?;
        assert_eq!(v.pointer("/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms"), Some(&json!([worker])), "{v}");
        let mut pod = executor();
        if let Some(spec) = pod.spec.as_mut() {
            spec.affinity = Some(worker_affinity(true));
        }
        apply_warm(&mut pod, &warm(&PodWarm { node_label: Some("nvme".into()), ..PodWarm::default() }, "pods", &[]));
        let v = serde_json::to_value(&pod)?;
        assert_eq!(
            v.pointer("/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/nodeSelectorTerms"),
            Some(&json!([{ "matchExpressions": [{ "key": "node-role.kubernetes.io/control-plane", "operator": "DoesNotExist" }, { "key": "nvme", "operator": "Exists" }] }])),
            "{v}"
        );
        Ok(())
    }

    /// W24-R14 on the pod [`pool_pod`] makes: a warm pool's pod with a Docker engine mounts its
    /// node's folder at `/work/warm` in the job container and in the engine, beside the pool's own
    /// volumes, and is drawn to the node its pods ran on last.
    #[test]
    fn w24_r14_a_warm_pools_pod_from_pool_pod() -> anyhow::Result<()> {
        let pool = PoolSpec {
            name: "rust".into(),
            executor: "k8s".into(),
            labels: vec!["rust".into()],
            docker: Some(kiln_ci::sched::pools::PodDocker::default()),
            warm: Some(PodWarm::default()),
            ..PoolSpec::default()
        };
        let mut pod = pool_pod(&cfg(), "x1", "kiln-x-1", "t", ("http://kiln:7070", "kiln:7071"), &pool, None);
        let preferred = |v: &Value| v.pointer("/spec/affinity/nodeAffinity/preferredDuringSchedulingIgnoredDuringExecution").and_then(Value::as_array).cloned().unwrap_or_default();
        let before = preferred(&serde_json::to_value(&pod)?);
        apply_warm(&mut pod, &warm(&PodWarm::default(), &pool.name, &["n1".into()]));
        let v = serde_json::to_value(&pod)?;
        assert_eq!(mounts(&v, "/work/warm"), [("job".to_owned(), "warm".to_owned()), ("docker".to_owned(), "warm".to_owned())], "{v}");
        let volumes = v.pointer("/spec/volumes").and_then(Value::as_array).cloned().unwrap_or_default();
        let named = |n: &str| volumes.iter().find(|x| x.get("name").and_then(Value::as_str) == Some(n)).cloned();
        assert_eq!(named("warm"), Some(json!({ "name": "warm", "hostPath": { "path": "/var/lib/kiln/warm/rust", "type": "DirectoryOrCreate" } })), "{v}");
        assert!(named("work").is_some() && named("cache").is_none(), "the pool's own work volume stays without legacy cache PVC: {v}");
        let after = preferred(&v);
        assert!(before.iter().all(|t| after.contains(t)), "the pod's own node preferences stay: {v}");
        assert!(after.iter().any(|t| t.pointer("/preference/matchFields/0/values") == Some(&json!(["n1"]))), "drawn to the node it ran on last: {v}");
        Ok(())
    }

    /// W24-R14: a warm pool remembers the nodes its pods ran on, newest first, each once, the four
    /// newest kept.
    #[test]
    fn w24_r14_a_warm_pool_remembers_its_nodes_newest_first() {
        let mut nodes = HashMap::new();
        for n in ["a", "b", "c", "a", "d", "e"] {
            remember(&mut nodes, "rust", n);
        }
        remember(&mut nodes, "go", "z");
        assert_eq!(nodes.get("rust").cloned().unwrap_or_default(), ["e", "d", "a", "c"]);
        assert_eq!(nodes.get("go").cloned().unwrap_or_default(), ["z"]);
    }
}
