//! Carried Shards CI microVM executor (AD-3, W29-R30, CI-W2-C).
//!
//! Executes CI legs and `runs.using: shards` actions inside kiln's carried Shards microVMs on
//! Linux (`amd64` / `arm64`), mounting Slates CoW workspaces directly over virtio-fs
//! ([`kiln_seams::sandbox::Served`] backed by [`crate::sandbox::served::SlatesVolumes`]).
//!
//! Cross-OS behavior (AD-3):
//! - **Linux (`amd64` / `arm64`):** probes KVM + carried Shards availability (respecting
//!   `KILN_SHARDS=lint` via `cfg!(kiln_lint)`), mounts Slates CoW workspaces over virtio-fs when
//!   available (falling back to a virtio-fs host directory share when the local Slates daemon is
//!   absent), enforces default-deny TCP egress, and cleans up ephemeral Slates overlays on exit
//!   (landing on exit 0, discarding on non-zero/crash/cancel).
//! - **macOS ARM64 (`darwin/arm64`) & Windows (`windows/amd64`, `windows/arm64`):** compiles
//!   cleanly with typed `#[cfg]` stubs returning [`ShardsCiError::UnsupportedHost`] explaining
//!   that CI on Apple Silicon macOS and Windows executes natively with SHA-256-pinned CAS
//!   toolchains (and that Intel macOS `darwin/amd64` is explicitly unsupported).

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::FutureExt as _;
use kiln_ci::polyglot::TargetPlatform;
use kiln_seams::sandbox::{Boundary, Egress, Exit, Launch, Limits, Member, Output, Sandbox, Served, Share};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::rt::Shutdown;

/// Subprocess invocation arg for `kiln shards-ci-call <spec.json>` on Linux (W29-R30).
pub const CALL_ARG: &str = "shards-ci-call";

/// Environment variable carrying the registry pull token for [`call_main`], never written to disk.
pub const CALL_TOKEN: &str = "KILN_SHARDS_PULL_TOKEN";

/// Standard GitHub-compatible mount points inside a CI microVM.
pub const GUEST_WORKSPACE: &str = "/github/workspace";
pub const GUEST_HOME: &str = "/github/home";
pub const GUEST_WORKFLOW: &str = "/github/workflow";
pub const GUEST_FILE_COMMANDS: &str = "/github/file_commands";
pub const GUEST_RUNNER_TEMP: &str = "/github/runner_temp";

/// Default member name driven inside a Shards CI microVM image.
pub const DEFAULT_MEMBER: &str = "ci";

/// Default Slates overlay memory cap (4 GiB) when creating an ephemeral CI CoW overlay.
#[cfg(target_os = "linux")]
const DEFAULT_SLATES_OVERLAY_BYTES: u64 = 4 << 30;

/// Typed errors returned by the carried Shards CI microVM executor.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShardsCiError {
    #[error("carried Shards CI microVMs run on Linux (amd64/arm64), not {os}/{arch}: {reason} (AD-3)")]
    UnsupportedHost { os: String, arch: String, reason: String },
    #[error("this kiln binary was compiled with KILN_SHARDS=lint and carries placeholder Shards binaries, not a runnable microVM runtime")]
    LintBuild,
    #[error("carried Shards CI microVMs require KVM on Linux: {0}")]
    KvmUnavailable(String),
    #[error("invalid Shards CI call spec: {0}")]
    InvalidSpec(String),
    #[error("Slates virtio-fs workspace mount failed: {0}")]
    SlatesMount(String),
    #[error("Shards microVM sandbox refused execution: {0}")]
    Sandbox(String),
    #[error("Shards CI microVM timed out after {0}s")]
    TimedOut(u64),
    #[error("Shards CI I/O error: {0}")]
    Io(String),
}

/// Probe result describing a host capable of running carried Shards CI microVMs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Availability {
    pub target: TargetPlatform,
    pub hypervisor: String,
    pub virtiofs: String,
    pub version: Option<String>,
    pub shards_bin: Option<PathBuf>,
}

/// A transactional CoW cache directory shared into the CI microVM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CowMount {
    pub cache_id: String,
    pub host_path: PathBuf,
    pub guest_path: String,
    pub read_only: bool,
}

/// How the CI workspace is mounted into the Shards microVM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WorkspaceMount {
    /// Served directly by Slates over virtio-fs with zero host mount (AD-3, Shards D286).
    SlatesVirtioFs {
        volume_id: String,
        mount_at: String,
        read_only: bool,
    },
    /// Host directory shared into the microVM via virtio-fs.
    HostShare {
        host_path: PathBuf,
        mount_at: String,
        read_only: bool,
    },
}

/// Specification written by the runner step runtime for a Shards CI microVM call (AD-3, W29-R30).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallSpec {
    /// OCI or Shards image reference (`docker://...`, `shards://...`, or `name@sha256:...`).
    pub image: Option<String>,
    /// Optional path to an `Agentfile` inside the action directory (`runs.agentfile`).
    pub agentfile: Option<PathBuf>,
    /// Optional entrypoint/member override inside the microVM image.
    pub entrypoint: Option<String>,
    /// Arguments passed to the member/entrypoint.
    pub args: Vec<String>,
    /// Translated guest environment variables (`PATH` omitted so the image's own applies).
    pub env: Vec<(String, String)>,
    /// Host workspace directory (used directly or overlaid via Slates CoW).
    pub workspace: PathBuf,
    /// Optional pre-existing Slates volume ID to serve over virtio-fs at [`GUEST_WORKSPACE`].
    pub slates_volume: Option<String>,
    /// Host runner temp directory (`_github_home`, `_github_workflow`, temp files).
    pub temp: PathBuf,
    /// Host file-commands directory (`GITHUB_ENV`, `GITHUB_OUTPUT`, etc.).
    pub commands: PathBuf,
    /// Additional CoW cache mounts exposed to the microVM.
    pub cow_mounts: Vec<CowMount>,
    /// Requested vCPUs (optional; Shards envelope picks minimum when unset).
    pub cpus: Option<u32>,
    /// Requested guest memory in bytes (optional; rounded up to MiB).
    pub memory: Option<u64>,
    /// Declared egress allowlist (`host` or `host:port`, default-deny).
    pub egress: Vec<String>,
    /// Kiln server service URLs the leg is allowed to reach.
    pub kiln: Vec<String>,
    /// Runner state directory where carried Shards binaries and builds live.
    pub state_dir: PathBuf,
    /// Step deadline in seconds (`0` uses a 300s default).
    pub timeout_secs: u64,
}

/// Result of running a CI call inside a Shards microVM (or simulator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub killed: bool,
    pub timed_out: bool,
    pub slates_virtiofs: bool,
    pub box_id: Option<String>,
}

/// Checks whether this host can execute CI legs inside carried Shards microVMs.
///
/// Respects `KILN_SHARDS=lint` (`cfg!(kiln_lint)`) and enforces AD-3 host OS/arch rules:
/// Linux `amd64`/`arm64` with usable KVM and carried Shards succeeds; macOS ARM64, Windows,
/// and unsupported platforms return a typed [`ShardsCiError`].
#[cfg(target_os = "linux")]
pub fn probe() -> Result<Availability, ShardsCiError> {
    probe_linux(
        std::env::consts::ARCH,
        cfg!(kiln_lint),
        kvm_usable(),
        crate::sandbox::microvm().as_deref(),
    )
}

/// Non-Linux hosts (macOS ARM64, Windows amd64/arm64) execute CI natively with SHA-256-pinned
/// CAS toolchains rather than carried Linux Shards CI microVMs (AD-3).
#[cfg(not(target_os = "linux"))]
pub fn probe() -> Result<Availability, ShardsCiError> {
    Err(unsupported_host_error(std::env::consts::OS, std::env::consts::ARCH))
}

/// Pure host-probe evaluator (unit-testable across all OSes without touching `/dev/kvm`).
pub fn probe_host(os: &str, arch: &str, lint_build: bool, kvm: bool, microvm_why_not: Option<&str>) -> Result<Availability, ShardsCiError> {
    let norm_os = os.trim().to_ascii_lowercase();
    if norm_os != "linux" {
        return Err(unsupported_host_error(os, arch));
    }
    let target = TargetPlatform::from_os_arch("linux", arch).map_err(|e| ShardsCiError::UnsupportedHost {
        os: os.to_owned(),
        arch: arch.to_owned(),
        reason: e.to_string(),
    })?;
    if lint_build {
        return Err(ShardsCiError::LintBuild);
    }
    if !kvm {
        return Err(ShardsCiError::KvmUnavailable("/dev/kvm is missing or not read/write accessible by this runner".to_owned()));
    }
    if let Some(why) = microvm_why_not.filter(|w| !w.trim().is_empty()) {
        return Err(ShardsCiError::KvmUnavailable(why.to_owned()));
    }
    Ok(Availability {
        target,
        hypervisor: "KVM".to_owned(),
        virtiofs: "slates".to_owned(),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        shards_bin: None,
    })
}

#[cfg(target_os = "linux")]
fn probe_linux(arch: &str, lint_build: bool, kvm: bool, held: Option<&crate::sandbox::Microvms>) -> Result<Availability, ShardsCiError> {
    let why_not = held.and_then(|vms| {
        let f = crate::sandbox::facts_of(kvm, Some(vms));
        (!f.available).then_some(f.why_not).flatten()
    });
    probe_host("linux", arch, lint_build, kvm, why_not.as_deref())
}

#[cfg(target_os = "linux")]
fn kvm_usable() -> bool {
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

fn unsupported_host_error(os: &str, arch: &str) -> ShardsCiError {
    let reason = match TargetPlatform::from_os_arch(os, arch) {
        Ok(TargetPlatform::DarwinArm64) => {
            "Apple Silicon macOS (darwin/arm64) executes CI natively with SHA-256-pinned CAS toolchains and APFS clonefile CoW workspaces".to_owned()
        }
        Ok(TargetPlatform::WindowsAmd64 | TargetPlatform::WindowsArm64) => {
            "Windows executes CI natively with SHA-256-pinned CAS toolchains and ReFS CoW workspaces".to_owned()
        }
        Ok(TargetPlatform::LinuxAmd64 | TargetPlatform::LinuxArm64) => {
            "Linux host probe unavailable".to_owned()
        }
        Err(e) => e.to_string(),
    };
    ShardsCiError::UnsupportedHost {
        os: os.to_owned(),
        arch: arch.to_owned(),
        reason,
    }
}

/// Converts [`probe`] into a runner `executors` fact entry (`executors has shards`).
pub fn executor_fact(priority: String) -> Option<kiln_ci::facts::Executor> {
    let avail = probe().ok()?;
    let details = [
        ("hypervisor".to_owned(), avail.hypervisor),
        ("virtiofs".to_owned(), avail.virtiofs),
        ("target".to_owned(), avail.target.oci_slug().to_owned()),
        ("priority".to_owned(), priority),
    ]
    .into();
    Some(kiln_ci::facts::Executor { version: avail.version, details })
}

/// Normalizes action `egress` entries and Kiln service URLs into deduplicated `host:port` TCP
/// destinations accepted by Hex/Shards default-deny egress grants.
pub fn normalize_egress(egress: &[String], kiln_urls: &[String]) -> Result<Vec<String>, ShardsCiError> {
    let mut out = Vec::new();
    let mut push_unique = |dest: String| {
        if !out.contains(&dest) {
            out.push(dest);
        }
    };

    for raw in egress.iter().chain(kiln_urls.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(dest) = parse_host_port(trimmed) else {
            return Err(ShardsCiError::InvalidSpec(format!("invalid egress destination `{trimmed}`")));
        };
        push_unique(dest);
    }
    Ok(out)
}

fn parse_host_port(raw: &str) -> Option<String> {
    let (default_port, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (80u16, r)
    } else {
        (443u16, raw)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp).trim();
    if host_port.is_empty() {
        return None;
    }
    // Bracketed IPv6 literal (`[::1]` or `[::1]:8443`).
    if let Some(after_open) = host_port.strip_prefix('[') {
        let (addr, tail) = after_open.split_once(']')?;
        if addr.is_empty() || addr.chars().any(char::is_whitespace) {
            return None;
        }
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().ok().filter(|p| *p > 0)?,
            None if tail.is_empty() => default_port,
            None => return None,
        };
        return Some(format!("[{}]:{port}", addr.to_ascii_lowercase()));
    }
    // Regular hostname or IPv4 with optional `:port`.
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok().filter(|p| *p > 0)?),
        None => (host_port, default_port),
    };
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('*') {
        return None;
    }
    Some(format!("{host}:{port}"))
}

/// Computes the microVM `(vcpus, memory_mib)` envelope requested by `spec`, if either is set.
pub fn vm_size(spec: &CallSpec) -> Option<(u32, u64)> {
    if spec.cpus.is_none() && spec.memory.is_none() {
        return None;
    }
    let cpus = spec.cpus.unwrap_or(0);
    let mib = spec.memory.map_or(0, |bytes| bytes.div_ceil(1 << 20));
    Some((cpus, mib))
}

/// Validates `spec` and constructs a [`kiln_seams::sandbox::Launch`] configured for carried
/// Shards execution with either a Slates virtio-fs workspace ([`WorkspaceMount::SlatesVirtioFs`])
/// or a host virtio-fs share ([`WorkspaceMount::HostShare`]).
pub fn build_launch(spec: &CallSpec, mount: &WorkspaceMount, resolved_image: &str) -> Result<Launch, ShardsCiError> {
    let image = resolved_image.trim();
    if image.is_empty() {
        return Err(ShardsCiError::InvalidSpec("resolved Shards image reference must not be empty".to_owned()));
    }
    if spec.workspace.as_os_str().is_empty() {
        return Err(ShardsCiError::InvalidSpec("workspace path must not be empty".to_owned()));
    }
    let program = spec
        .entrypoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MEMBER)
        .to_owned();
    let member = Member(program.clone());
    let egress = normalize_egress(&spec.egress, &spec.kiln)?;

    let mut shares = Vec::new();
    let mut served = Vec::new();
    let workdir = match mount {
        WorkspaceMount::SlatesVirtioFs { volume_id, mount_at, read_only } => {
            if volume_id.trim().is_empty() {
                return Err(ShardsCiError::SlatesMount("Slates volume id must not be empty".to_owned()));
            }
            if !mount_at.starts_with('/') {
                return Err(ShardsCiError::SlatesMount(format!("virtio-fs mount path `{mount_at}` must be absolute")));
            }
            served.push(Served {
                source: volume_id.clone(),
                at: mount_at.clone(),
                writable: !read_only,
                members: vec![member.clone()],
            });
            mount_at.clone()
        }
        WorkspaceMount::HostShare { host_path, mount_at, read_only } => {
            if host_path.as_os_str().is_empty() {
                return Err(ShardsCiError::InvalidSpec("host share path must not be empty".to_owned()));
            }
            if !mount_at.starts_with('/') {
                return Err(ShardsCiError::InvalidSpec(format!("guest mount path `{mount_at}` must be absolute")));
            }
            shares.push(Share {
                host: host_path.to_string_lossy().into_owned(),
                at: mount_at.clone(),
                writable: !read_only,
                members: vec![member.clone()],
            });
            mount_at.clone()
        }
    };

    // Standard GitHub runner mounts inside the microVM (when provided by the caller).
    if !spec.temp.as_os_str().is_empty() {
        shares.push(Share {
            host: spec.temp.join("_github_home").to_string_lossy().into_owned(),
            at: GUEST_HOME.to_owned(),
            writable: true,
            members: vec![member.clone()],
        });
        shares.push(Share {
            host: spec.temp.join("_github_workflow").to_string_lossy().into_owned(),
            at: GUEST_WORKFLOW.to_owned(),
            writable: true,
            members: vec![member.clone()],
        });
        shares.push(Share {
            host: spec.temp.to_string_lossy().into_owned(),
            at: GUEST_RUNNER_TEMP.to_owned(),
            writable: true,
            members: vec![member.clone()],
        });
    }
    if !spec.commands.as_os_str().is_empty() {
        shares.push(Share {
            host: spec.commands.to_string_lossy().into_owned(),
            at: GUEST_FILE_COMMANDS.to_owned(),
            writable: true,
            members: vec![member.clone()],
        });
    }

    for cow in &spec.cow_mounts {
        if !cow.guest_path.starts_with('/') || cow.guest_path.contains("..") {
            return Err(ShardsCiError::InvalidSpec(format!("invalid CoW guest mount path `{}`", cow.guest_path)));
        }
        if cow.host_path.as_os_str().is_empty() {
            return Err(ShardsCiError::InvalidSpec(format!("empty CoW host path for cache `{}`", cow.cache_id)));
        }
        shares.push(Share {
            host: cow.host_path.to_string_lossy().into_owned(),
            at: cow.guest_path.clone(),
            writable: !cow.read_only,
            members: vec![member.clone()],
        });
    }

    let mut env: Vec<(String, String)> = spec.env.iter().filter(|(k, _)| k != "PATH").cloned().collect();
    if !env.iter().any(|(k, _)| k == "GITHUB_WORKSPACE") {
        env.push(("GITHUB_WORKSPACE".to_owned(), workdir.clone()));
    }
    if !env.iter().any(|(k, _)| k == "HOME") {
        env.push(("HOME".to_owned(), GUEST_HOME.to_owned()));
    }

    let mut launch = Launch::of(&program, &[]);
    launch.args = spec.args.clone();
    launch.env = env;
    launch.folder = Some(workdir);
    launch.shares = shares;
    launch.served = served;
    launch.limits = Limits::NONE;
    launch.egress = Egress::Only(egress);
    launch.boundary = Boundary::MicroVm { image: image.to_owned() };
    Ok(launch)
}

/// Executes `spec` inside any [`kiln_seams::Sandbox`] implementation (real carried Shards
/// [`crate::sandbox::hexvm::HexVms`] on Linux, or `HexVms` backed by `hex_api::sim::SimRuntime`
/// in cross-OS tests).
pub async fn execute_in_sandbox(
    sandbox: &dyn Sandbox,
    spec: &CallSpec,
    mount: WorkspaceMount,
    resolved_image: &str,
    cancel: &Shutdown,
) -> Result<ExecOutcome, ShardsCiError> {
    let slates_virtiofs = matches!(mount, WorkspaceMount::SlatesVirtioFs { .. });
    let launch = build_launch(spec, &mount, resolved_image)?;
    let run = sandbox.launch(launch).await.map_err(|e| ShardsCiError::Sandbox(e.to_string()))?;
    drive_run(run, spec.timeout_secs, slates_virtiofs, cancel).await
}

async fn drive_run(
    run: Box<dyn kiln_seams::sandbox::Run>,
    timeout_secs: u64,
    slates_virtiofs: bool,
    cancel: &Shutdown,
) -> Result<ExecOutcome, ShardsCiError> {
    let box_id = run.id();
    run.close_stdin();
    let limit = Duration::from_secs(if timeout_secs == 0 { 300 } else { timeout_secs });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code: Option<i32> = None;
    let mut killed = false;
    let mut timed_out = false;

    let collect = async {
        loop {
            futures::select_biased! {
                () = cancel.cancelled().fuse() => {
                    killed = true;
                    run.kill();
                    while let Some(out) = run.next().await {
                        match out {
                            Output::Stdout(b) => stdout.extend_from_slice(&b),
                            Output::Stderr(b) => stderr.extend_from_slice(&b),
                            Output::Exited(Exit::Code(c)) => exit_code = Some(c),
                            Output::Exited(Exit::Killed | Exit::OverLimit(_)) => exit_code = Some(137),
                        }
                    }
                    break;
                }
                item = run.next().fuse() => match item {
                    Some(Output::Stdout(b)) => stdout.extend_from_slice(&b),
                    Some(Output::Stderr(b)) => stderr.extend_from_slice(&b),
                    Some(Output::Exited(Exit::Code(c))) => {
                        exit_code = Some(c);
                        break;
                    }
                    Some(Output::Exited(Exit::Killed)) => {
                        killed = true;
                        exit_code = Some(137);
                        break;
                    }
                    Some(Output::Exited(Exit::OverLimit(_))) => {
                        killed = true;
                        exit_code = Some(137);
                        break;
                    }
                    None => break,
                }
            }
        }
    };

    if crate::rt::timeout(limit, collect).await.is_err() {
        timed_out = true;
        killed = true;
        run.kill();
        let _ = crate::rt::timeout(Duration::from_secs(5), async {
            while run.next().await.is_some() {}
        })
        .await;
    }

    Ok(ExecOutcome {
        exit_code: if timed_out { 124 } else { exit_code.unwrap_or(1) },
        stdout,
        stderr,
        killed,
        timed_out,
        slates_virtiofs,
        box_id,
    })
}

/// Runs a carried Shards CI microVM call on Linux (`amd64`/`arm64`), mounting a Slates CoW
/// workspace over virtio-fs when Slates is available on the runner (falling back to a virtio-fs
/// host share otherwise).
#[cfg(target_os = "linux")]
pub async fn run_call(spec: CallSpec, cancel: Shutdown) -> Result<ExecOutcome, ShardsCiError> {
    let _avail = probe()?;
    let state_dir = if spec.state_dir.as_os_str().is_empty() {
        crate::config::default_data_dir().join("agent")
    } else {
        spec.state_dir.clone()
    };

    // Ensure standard runner temp subdirectories exist before sharing into the microVM.
    if !spec.temp.as_os_str().is_empty() {
        let temp = spec.temp.clone();
        crate::rt::blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(temp.join("_github_home"))?;
            std::fs::create_dir_all(temp.join("_github_workflow"))?;
            Ok(())
        })
        .await
        .map_err(|e| ShardsCiError::Io(e.to_string()))?
        .map_err(|e| ShardsCiError::Io(e.to_string()))?;
    }

    let vms = match crate::sandbox::microvm() {
        Some(v) => v,
        None => crate::sandbox::hold(&state_dir, None, None)
            .await
            .map_err(|e| ShardsCiError::Sandbox(format!("holding carried Shards runtime: {e:#}")))?
            .ok_or(ShardsCiError::LintBuild)?,
    };

    let resolved_image = resolve_call_image(&vms, &spec).await?;

    // Prefer Slates CoW workspace over virtio-fs; if an explicit Slates volume ID is provided use
    // it directly, else try provisioning an ephemeral Slates overlay over `spec.workspace`.
    let (mount, ephemeral_slates) = prepare_workspace_mount(&spec).await;

    let launch = build_launch(&spec, &mount, &resolved_image)?;
    let slates_virtiofs = matches!(mount, WorkspaceMount::SlatesVirtioFs { .. });
    let run = vms
        .launch(None, launch, vm_size(&spec), &[])
        .await
        .map_err(|e| ShardsCiError::Sandbox(e.to_string()))?;
    let outcome = drive_run(run, spec.timeout_secs, slates_virtiofs, &cancel).await;

    if let Some((vol_id, workspace)) = ephemeral_slates {
        let land = outcome.as_ref().is_ok_and(|o| !o.killed && !o.timed_out && o.exit_code == 0);
        let _ = crate::rt::blocking(move || finish_ephemeral_slates(vol_id, &workspace, land)).await;
    }

    outcome
}

/// Non-Linux stub for [`run_call`] returning a clear AD-3 diagnostic.
#[cfg(not(target_os = "linux"))]
pub async fn run_call(_spec: CallSpec, _cancel: Shutdown) -> Result<ExecOutcome, ShardsCiError> {
    Err(unsupported_host_error(std::env::consts::OS, std::env::consts::ARCH))
}

#[cfg(target_os = "linux")]
async fn resolve_call_image(vms: &crate::sandbox::Microvms, spec: &CallSpec) -> Result<String, ShardsCiError> {
    if let Some(agentfile) = &spec.agentfile {
        let path = agentfile.clone();
        let text = crate::rt::blocking(move || std::fs::read_to_string(&path))
            .await
            .map_err(|e| ShardsCiError::Io(e.to_string()))?
            .map_err(|e| ShardsCiError::InvalidSpec(format!("reading Agentfile `{}`: {e}", agentfile.display())))?;
        let digest = crate::util::sha256_hex(text.as_bytes());
        let id = format!("ci-{}", digest.get(..12).unwrap_or("action"));
        let pinned = vms
            .images
            .pinned(crate::sandbox::image::Source::Kept { id: &id, text: &text, beside: None }, &[])
            .await
            .map_err(|e| ShardsCiError::Sandbox(format!("building Shards Agentfile: {e}")))?;
        return Ok(pinned.image);
    }
    let raw = spec
        .image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ShardsCiError::InvalidSpec("Shards action requires `runs.image` or `runs.agentfile`".to_owned()))?;
    let stripped = raw.strip_prefix("docker://").or_else(|| raw.strip_prefix("shards://")).unwrap_or(raw);
    Ok(stripped.to_owned())
}

#[cfg(target_os = "linux")]
async fn prepare_workspace_mount(spec: &CallSpec) -> (WorkspaceMount, Option<(slates_api::VolumeId, PathBuf)>) {
    if let Some(vol) = spec.slates_volume.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        return (
            WorkspaceMount::SlatesVirtioFs {
                volume_id: vol.to_owned(),
                mount_at: GUEST_WORKSPACE.to_owned(),
                read_only: false,
            },
            None,
        );
    }
    let workspace = spec.workspace.clone();
    let created = crate::rt::blocking(move || try_provision_slates_overlay(&workspace)).await.ok().flatten();
    match created {
        Some(vol_id) => (
            WorkspaceMount::SlatesVirtioFs {
                volume_id: slates_api::volume_id_text(vol_id),
                mount_at: GUEST_WORKSPACE.to_owned(),
                read_only: false,
            },
            Some((vol_id, spec.workspace.clone())),
        ),
        None => (
            WorkspaceMount::HostShare {
                host_path: spec.workspace.clone(),
                mount_at: GUEST_WORKSPACE.to_owned(),
                read_only: false,
            },
            None,
        ),
    }
}

#[cfg(target_os = "linux")]
fn try_provision_slates_overlay(workspace: &Path) -> Option<slates_api::VolumeId> {
    let mut inst = slates_api::Instance::attach(&crate::workspace::slates::instance()).ok()?;
    let name = format!("ci-shards-{}", crate::util::new_id());
    let spec = slates_api::VolumeSpec::overlay(&name, workspace, DEFAULT_SLATES_OVERLAY_BYTES);
    inst.provision(&spec).ok().map(|made| made.volume())
}

#[cfg(target_os = "linux")]
fn finish_ephemeral_slates(vol_id: slates_api::VolumeId, workspace: &Path, land: bool) {
    let Ok(mut inst) = slates_api::Instance::attach(&crate::workspace::slates::instance()) else { return };
    if land {
        let req = slates_api::LandingRequest {
            volume: vol_id,
            snapshot: None,
            target: workspace.to_string_lossy().into_owned(),
            filter: slates_api::Filter { include: Vec::new(), exclude: Vec::new() },
        };
        let _ = inst.land(&req, None);
    }
    let _ = inst.destroy(vol_id);
}

/// Entrypoint for `kiln shards-ci-call <spec.json>` on Linux (W29-R30).
///
/// Removes the private spec file immediately after reading, streams stdout/stderr from the
/// Shards microVM, translates SIGINT/SIGTERM into cancellation, and exits with the microVM's
/// status code.
#[cfg(target_os = "linux")]
pub fn call_main(spec_path: Option<std::ffi::OsString>) -> std::process::ExitCode {
    use std::io::Write as _;
    crate::rt::configure(crate::rt::Profile::tool());
    let run = async move {
        let path = PathBuf::from(spec_path.ok_or_else(|| ShardsCiError::InvalidSpec("usage: kiln shards-ci-call <spec.json>".to_owned()))?);
        let raw = std::fs::read(&path).map_err(|e| ShardsCiError::Io(format!("reading {}: {e}", path.display())));
        let _ = std::fs::remove_file(&path);
        let spec: CallSpec = serde_json::from_slice(&raw?).map_err(|e| ShardsCiError::InvalidSpec(format!("invalid call spec JSON: {e}")))?;
        let cancel = Shutdown::new();
        if let Ok(signals) = crate::rt::Signals::new(&[crate::rt::SIGINT, crate::rt::SIGTERM]) {
            let stop = cancel.clone();
            crate::rt::spawn(async move {
                if signals.next().await.is_some() {
                    stop.cancel();
                }
            });
        }
        Ok(run_call(spec, cancel).await?)
    };
    match crate::rt::block_on(run) {
        Ok(outcome) => {
            let _ = std::io::stdout().write_all(&outcome.stdout);
            let _ = std::io::stderr().write_all(&outcome.stderr);
            std::process::ExitCode::from(u8::try_from(outcome.exit_code).unwrap_or(1))
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "kiln: shards microVM: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Helper to build a default host-share [`WorkspaceMount`] for a local workspace directory.
pub fn host_workspace_mount(workspace: &Path) -> WorkspaceMount {
    WorkspaceMount::HostShare {
        host_path: workspace.to_path_buf(),
        mount_at: GUEST_WORKSPACE.to_owned(),
        read_only: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use hex_api::sim::{SIM_IMAGE, SimRuntime};
    use hex_api::{BoxId, Destination, Grant, Member as HexMember, MemberKind, Ports, Proto, Runtime as _};
    use kiln_ci::place::holder::BoxName;

    use super::*;
    use crate::sandbox::hexvm::HexVms;

    /// AD-3 / W29-R30: probe_host enables carried Shards microVMs on Linux amd64/arm64 with KVM,
    /// refuses `KILN_SHARDS=lint` builds, refuses missing KVM, and returns typed diagnostics on
    /// macOS ARM64, Windows, and Intel macOS (`darwin/amd64`).
    #[test]
    fn ad3_shards_ci_probe_enforces_5_target_and_lint_rules() -> anyhow::Result<()> {
        let amd64 = probe_host("linux", "x86_64", false, true, None)?;
        assert_eq!(amd64.target, TargetPlatform::LinuxAmd64);
        assert_eq!(amd64.hypervisor, "KVM");
        assert_eq!(amd64.virtiofs, "slates");

        let arm64 = probe_host("linux", "aarch64", false, true, None)?;
        assert_eq!(arm64.target, TargetPlatform::LinuxArm64);

        assert_eq!(probe_host("linux", "x86_64", true, true, None), Err(ShardsCiError::LintBuild));
        assert!(matches!(probe_host("linux", "x86_64", false, false, None), Err(ShardsCiError::KvmUnavailable(_))));
        assert!(matches!(probe_host("linux", "x86_64", false, true, Some("permission denied")), Err(ShardsCiError::KvmUnavailable(w)) if w.contains("permission denied")));

        // macOS ARM64 and Windows execute natively per AD-3.
        let mac = probe_host("darwin", "aarch64", false, false, None);
        assert!(matches!(&mac, Err(ShardsCiError::UnsupportedHost { reason, .. }) if reason.contains("Apple Silicon") && reason.contains("APFS")), "{mac:?}");
        let win = probe_host("windows", "x86_64", false, false, None);
        assert!(matches!(&win, Err(ShardsCiError::UnsupportedHost { reason, .. }) if reason.contains("ReFS")), "{win:?}");
        // Intel macOS explicitly unsupported.
        let intel = probe_host("darwin", "x86_64", false, false, None);
        assert!(matches!(&intel, Err(ShardsCiError::UnsupportedHost { reason, .. }) if reason.contains("Intel macOS")), "{intel:?}");
        Ok(())
    }

    /// AD-3 / W29-R30: carried Shards CI microVM execution over Hex's simulator mounts a Slates
    /// CoW workspace via `Served` virtio-fs, enforces default-deny TCP egress, and exits cleanly.
    #[test]
    fn ad3_shards_ci_executes_in_simulated_hex_microvm_with_slates_virtiofs() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let tmp = tempfile::tempdir()?;
            let ws = tmp.path().join("ws");
            let temp = tmp.path().join("temp");
            let cmds = tmp.path().join("cmds");
            let cow_dir = tmp.path().join("cow-target");
            std::fs::create_dir_all(&ws)?;
            std::fs::create_dir_all(&temp)?;
            std::fs::create_dir_all(&cmds)?;
            std::fs::create_dir_all(&cow_dir)?;

            let servers = hex_api::serve::sim::SimServers::new();
            servers.serve("vol-slates-ci-01").map_err(|e| anyhow::anyhow!("{e}"))?;
            let sim = Arc::new(SimRuntime::new().with_servers(Arc::new(servers.clone())));
            let seq = AtomicU64::new(0);
            let hex = HexVms::new(Arc::<SimRuntime>::clone(&sim), move || {
                Some(BoxName::Unreserved { epoch: 42, n: seq.fetch_add(1, Ordering::Relaxed) })
            })
            .serving();

            let spec = CallSpec {
                image: Some(SIM_IMAGE.to_owned()),
                agentfile: None,
                entrypoint: Some("claude".to_owned()),
                args: vec!["--ci-check".to_owned()],
                env: vec![("CI".to_owned(), "true".to_owned()), ("PATH".to_owned(), "/ignored".to_owned())],
                workspace: ws,
                slates_volume: Some("vol-slates-ci-01".to_owned()),
                temp,
                commands: cmds,
                cow_mounts: vec![CowMount {
                    cache_id: "cargo-target".to_owned(),
                    host_path: cow_dir,
                    guest_path: "/github/workspace/target".to_owned(),
                    read_only: false,
                }],
                cpus: Some(2),
                memory: Some(2 << 30),
                egress: vec!["crates.io".to_owned(), "https://github.com/org/repo".to_owned()],
                kiln: vec!["http://kiln.internal:7070/api".to_owned()],
                state_dir: tmp.path().to_path_buf(),
                timeout_secs: 30,
            };

            let mount = WorkspaceMount::SlatesVirtioFs {
                volume_id: "vol-slates-ci-01".to_owned(),
                mount_at: GUEST_WORKSPACE.to_owned(),
                read_only: false,
            };
            let launch = build_launch(&spec, &mount, SIM_IMAGE)?;
            assert_eq!(launch.served.len(), 1);
            assert_eq!(launch.served.first().map(|s| (s.source.as_str(), s.at.as_str())), Some(("vol-slates-ci-01", GUEST_WORKSPACE)));
            assert!(launch.shares.iter().any(|s| s.at == "/github/workspace/target"));
            assert!(!launch.env.iter().any(|(k, _)| k == "PATH"), "guest image PATH must not be overwritten");
            assert_eq!(vm_size(&spec), Some((2, 2048)));

            // Verify egress normalization produced deduplicated host:port TCP grants.
            let Egress::Only(hosts) = &launch.egress else { anyhow::bail!("expected default-deny Egress::Only") };
            assert_eq!(hosts, &vec!["crates.io:443".to_owned(), "github.com:443".to_owned(), "kiln.internal:7070".to_owned()]);

            // Run end-to-end inside the simulated Hex Shards microVM.
            let cancel = Shutdown::new();
            let outcome = execute_in_sandbox(&hex, &spec, mount, SIM_IMAGE, &cancel).await?;
            assert_eq!(outcome.exit_code, 0);
            assert!(!outcome.killed && !outcome.timed_out);
            assert!(outcome.slates_virtiofs);
            assert_eq!(servers.made().map_err(|e| anyhow::anyhow!("{e}"))?, 1, "Slates virtio-fs stream requested once at boot");
            let box_name = outcome.box_id.ok_or_else(|| anyhow::anyhow!("missing box_id"))?;
            assert_eq!(box_name, "kiln-z42-0");
            // Box must be cleaned up once execution completes.
            let id = BoxId::new(&box_name)?;
            assert!(matches!(sim.inspect(&id), Err(hex_api::Refusal::NoSuchBox(_))));

            // Verify Launch grants match Hex's expected TCP grants before teardown using a fresh box.
            let launch2 = build_launch(&spec, &host_workspace_mount(&spec.workspace), SIM_IMAGE)?;
            let run2 = hex.launch(launch2).await?;
            let id2 = BoxId::new(run2.id().as_deref().unwrap_or_default())?;
            let info = sim.inspect(&id2)?;
            let member = HexMember { kind: MemberKind::Harness, name: "claude".to_owned() };
            assert!(info.grants.contains(&Grant::Egress {
                member: member.clone(),
                to: Destination::Name("crates.io".to_owned()),
                ports: Ports { proto: Proto::Tcp, first: 443, last: 443 },
            }));
            assert!(info.grants.contains(&Grant::Egress {
                member,
                to: Destination::Name("kiln.internal".to_owned()),
                ports: Ports { proto: Proto::Tcp, first: 7070, last: 7070 },
            }));
            run2.close_stdin();
            while run2.next().await.is_some() {}
            Ok(())
        })
    }

    #[test]
    fn ad3_shards_ci_rejects_invalid_specs_and_wildcards() {
        let mut bad = CallSpec { workspace: PathBuf::from("/tmp/ws"), ..CallSpec::default() };
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), ""), Err(ShardsCiError::InvalidSpec(_))));
        bad.egress = vec!["*.example.com:443".to_owned()];
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), SIM_IMAGE), Err(ShardsCiError::InvalidSpec(_))));
        bad.egress.clear();
        bad.cow_mounts = vec![CowMount {
            cache_id: "escape".to_owned(),
            host_path: PathBuf::from("/tmp/a"),
            guest_path: "/github/../etc".to_owned(),
            read_only: false,
        }];
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), SIM_IMAGE), Err(ShardsCiError::InvalidSpec(_))));
    }
}
