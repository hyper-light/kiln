//! Carried Shards CI microVM executor (AD-3, W29-R30, CI-W2-C).
//!
//! Executes CI legs and `runs.using: shards` actions inside kiln's carried Shards microVMs on
//! Linux (`amd64` / `arm64`), mounting Slates CoW workspaces directly over virtio-fs
//! ([`kiln_seams::sandbox::Served`] backed by [`crate::sandbox::served::SlatesVolumes`]).
//!
//! Cross-OS behavior (AD-3):
//! - **Linux (`amd64` / `arm64`):** probes KVM + carried Shards availability (respecting
//!   `KILN_SHARDS=lint` via `cfg!(kiln_lint)` and `crate::sandbox::facts_of`), executes CI actions
//!   in-process through the runner's already-held `crate::sandbox::microvm()` with explicit unique
//!   box names, streams stdout/stderr live without unbounded buffering, mounts Slates CoW
//!   workspaces over virtio-fs when available (falling back to a virtio-fs host directory share
//!   when the local Slates daemon is absent), enforces default-deny TCP egress with strict SSRF /
//!   loopback / IMDS / private-IP rejection on untrusted egress entries, and cleans up ephemeral
//!   Slates overlays unconditionally via an RAII guard (landing on exit 0 and propagating any
//!   landing error, discarding on non-zero/crash/cancel/error).
//! - **macOS ARM64 (`darwin/arm64`) & Windows (`windows/amd64`, `windows/arm64`):** compiles
//!   cleanly with typed `#[cfg]` stubs returning [`ShardsCiError::UnsupportedHost`] explaining
//!   that CI on Apple Silicon macOS and Windows executes natively with SHA-256-pinned CAS
//!   toolchains (and that Intel macOS `darwin/amd64` is explicitly unsupported).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::FutureExt as _;
use kiln_ci::place::holder::BoxName;
use kiln_ci::polyglot::TargetPlatform;
use kiln_seams::sandbox::{Boundary, Egress, Exit, Launch, Limits, Member, Output, Run, Sandbox, Served, Share};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::rt::Shutdown;

/// Subprocess invocation arg for standalone `kiln shards-ci-call <spec.json>` on Linux (W29-R30).
pub const CALL_ARG: &str = "shards-ci-call";

/// Standard GitHub-compatible mount points inside a CI microVM.
pub const GUEST_WORKSPACE: &str = "/github/workspace";
pub const GUEST_HOME: &str = "/github/home";
pub const GUEST_WORKFLOW: &str = "/github/workflow";
pub const GUEST_FILE_COMMANDS: &str = "/github/file_commands";
pub const GUEST_RUNNER_TEMP: &str = "/github/runner_temp";

/// Default member name driven inside a Shards CI microVM image.
pub const DEFAULT_MEMBER: &str = "ci";

/// Maximum duration spent draining final output after killing a cancelled or timed-out microVM.
pub const KILL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Cap on captured stdout/stderr bytes in [`execute_in_sandbox`] (used by tests / buffered callers).
const MAX_CAPTURED_BYTES: usize = 16 << 20;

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
    #[error("carried Shards CI microVMs require KVM and carried Shards on Linux: {0}")]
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

/// Specification for a carried Shards CI microVM call (AD-3, W29-R30).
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
    /// Declared egress allowlist (`host` or `host:port`, default-deny, SSRF-hardened).
    pub egress: Vec<String>,
    /// Trusted Kiln server service URLs the leg is allowed to reach.
    pub kiln: Vec<String>,
    /// Optional state directory for standalone `shards-ci-call` (ignored by in-process runner calls).
    pub state_dir: PathBuf,
    /// Step deadline in seconds (`0` uses a 300s fallback for standalone CLI; runner passes `.max(1)`).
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

/// Allocates a unique Hex [`BoxName`] for a CI microVM launch without requiring
/// `crate::reach::node::global()` to be initialized (uses placement's unreserved numbering when
/// available, else a process-unique `(epoch, seq)` pair).
pub fn next_box_name() -> BoxName {
    if let Some(node) = crate::reach::node::global() {
        return node.unreserved_box();
    }
    static EPOCH: OnceLock<u64> = OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let epoch = *EPOCH.get_or_init(|| {
        let pid = u64::from(std::process::id());
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::from(d.subsec_millis()));
        pid.saturating_mul(1000).saturating_add(ms).max(1)
    });
    BoxName::Unreserved {
        epoch,
        n: SEQ.fetch_add(1, Ordering::Relaxed),
    }
}

/// Checks whether this host can execute CI legs inside carried Shards microVMs.
///
/// Respects `KILN_SHARDS=lint` (`cfg!(kiln_lint)`), requires a held carried Shards microVM runtime
/// (`crate::sandbox::microvm()`), checks `shards_api::host_check` and Hex's `shards-image` class,
/// and enforces AD-3 host OS/arch rules.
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
    let facts = crate::sandbox::facts_of(kvm, held);
    let why_not = if !facts.available {
        Some(facts.why_not.unwrap_or_else(|| crate::sandbox::NO_MICROVM.to_owned()))
    } else if let Some(kiln_ci::facts::NodeImageClass::Unlisted { why }) = facts.image_class {
        Some(why)
    } else {
        None
    };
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

/// Normalizes untrusted action `egress` entries and trusted Kiln service URLs into deduplicated
/// `host:port` TCP destinations accepted by Hex/Shards default-deny egress grants
/// (`hex_api::check_grants` and `hex_api::unheld`).
///
/// Untrusted `egress` entries are strictly validated against SSRF vectors: loopback, cloud IMDS
/// link-local (`169.254.0.0/16`, `fe80::/10`), private RFC1918/ULA ranges, NAT64
/// (`64:ff9b::/96`, `64:ff9b:1::/48`), IPv4-mapped (`::ffff:0:0/96`), IPv4-translated
/// (`::ffff:0:0:0/96`), deprecated site-local (`fec0::/10`), 6to4 (`2002::/16`), IPv6 address
/// literals (unheld by Hex until `Upstream::MemberGrantsByAddress` lands), hex/octal IPv4 aliases
/// (`0xfe`, `0177`, `169.254.169.0xfe`), `localhost`, `host.docker.internal`, userinfo
/// (`user@host`), wildcards, and unbracketed IPv6 literals are all rejected fail-closed.
///
/// Trusted `kiln_urls` allow RFC1918 IPv4 peers and multi-label `.internal` FQDNs, while any
/// trusted destination that Hex cannot express as an accepted `Grant::Egress` (loopback,
/// single-label internal hostnames like `kiln`, `host.docker.internal`, IPv6 literals like
/// `[fd00::1]`, `0.0.0.0/8`, link-local, multicast/broadcast, IPv4-mapped IPv6) is omitted from
/// `Grant::Egress` rather than emitted where `ImageClass::create_image` would unconditionally
/// refuse box creation.
pub fn normalize_egress(egress: &[String], kiln_urls: &[String]) -> Result<Vec<String>, ShardsCiError> {
    let mut out = Vec::new();
    let mut push_unique = |dest: String| {
        if !out.contains(&dest) {
            out.push(dest);
        }
    };

    for raw in egress {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dest = parse_untrusted_host_port(trimmed)?;
        push_unique(dest);
    }
    for raw in kiln_urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(dest) = parse_kiln_host_port(trimmed)? {
            push_unique(dest);
        }
    }
    Ok(out)
}

/// Returns whether `(host, port)` forms a TCP `hex_api::Grant::Egress` accepted by both
/// `hex_api::check_grants` and `hex_api::unheld` (mirroring `crate::sandbox::hexvm::grants_of`).
fn is_hex_egress_held(host: &str, port: u16) -> bool {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    let to = match bare.parse::<IpAddr>() {
        Ok(ip) => hex_api::Destination::Address(ip),
        Err(_) => hex_api::Destination::Name(host.to_ascii_lowercase()),
    };
    let grants = [hex_api::Grant::Egress {
        member: hex_api::Member { kind: hex_api::MemberKind::Harness, name: DEFAULT_MEMBER.to_owned() },
        to,
        ports: hex_api::Ports { proto: hex_api::Proto::Tcp, first: port, last: port },
    }];
    hex_api::check_grants(&grants).is_ok() && hex_api::unheld(&grants).is_none()
}

fn parse_untrusted_host_port(raw: &str) -> Result<String, ShardsCiError> {
    let (host, port) = parse_host_port(raw, false)?;
    if !is_hex_egress_held(&host, port) {
        return Err(ShardsCiError::InvalidSpec(format!(
            "invalid egress destination `{raw}`: destination is not accepted by Hex egress grants"
        )));
    }
    Ok(format!("{host}:{port}"))
}

fn parse_kiln_host_port(raw: &str) -> Result<Option<String>, ShardsCiError> {
    let (host, port) = parse_host_port(raw, true)?;
    // Skip any trusted Kiln destination that Hex's `check_grants` or `unheld` would unconditionally
    // refuse as a `Grant::Egress` (loopback, single-label internal hostnames like `kiln`,
    // `host.docker.internal`, IPv6 address literals like `[fd00::1]`, `0.0.0.0/8`, link-local,
    // multicast/broadcast, IPv4-mapped IPv6).
    if !is_hex_egress_held(&host, port) {
        return Ok(None);
    }
    Ok(Some(format!("{host}:{port}")))
}

fn parse_host_port(raw: &str, allow_local_or_private: bool) -> Result<(String, u16), ShardsCiError> {
    let bad = |why: &str| ShardsCiError::InvalidSpec(format!("invalid egress destination `{raw}`: {why}"));
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("contains whitespace or control characters"));
    }
    let (default_port, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (80u16, r)
    } else if raw.contains("://") {
        return Err(bad("only http:// and https:// schemes are permitted"));
    } else {
        (443u16, raw)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(bad("empty authority"));
    }
    if authority.contains('@') {
        return Err(bad("userinfo (`user@host`) is forbidden"));
    }
    if authority.contains('*') {
        return Err(bad("wildcard hosts are forbidden"));
    }
    // Bracketed IPv6 literal (`[2001:db8::1]` or `[2001:db8::1]:8443`).
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((addr_str, tail)) = after_open.split_once(']') else {
            return Err(bad("unterminated IPv6 bracket"));
        };
        let ipv6: Ipv6Addr = addr_str.parse().map_err(|_| bad("malformed IPv6 literal"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| bad("invalid TCP port"))?,
            None if tail.is_empty() => default_port,
            None => return Err(bad("unexpected characters after `]`")),
        };
        if !allow_local_or_private {
            if is_forbidden_untrusted_ip(IpAddr::V6(ipv6)) {
                return Err(bad("loopback, link-local/IMDS, private, or translated IPv6 egress is forbidden"));
            }
            return Err(bad("IPv6 address literals are not supported in Hex/Shards egress grants yet; use a DNS hostname or public IPv4 address"));
        }
        return Ok((format!("[{ipv6}]"), port));
    }
    if authority.contains(']') {
        return Err(bad("stray `]` in host"));
    }
    // Hostname or IPv4 literal with optional `:port`; unbracketed IPv6 has multiple `:` and fails.
    let (host_raw, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            if h.contains(':') {
                return Err(bad("IPv6 literals must be bracketed as `[addr]:port`"));
            }
            let port = p.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| bad("invalid TCP port"))?;
            (h, port)
        }
        None => (authority, default_port),
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return Err(bad("empty host"));
    }
    if let Ok(ipv4) = host.parse::<Ipv4Addr>() {
        if !allow_local_or_private && is_forbidden_untrusted_ip(IpAddr::V4(ipv4)) {
            return Err(bad("loopback, link-local/IMDS, or private IPv4 egress is forbidden"));
        }
        return Ok((ipv4.to_string(), port));
    }
    if !is_valid_hostname(&host) {
        return Err(bad("invalid DNS hostname"));
    }
    if !allow_local_or_private && is_forbidden_untrusted_host(&host) {
        return Err(bad("local or cloud-metadata hostname is forbidden"));
    }
    Ok((host, port))
}

/// Returns whether a DNS label looks like a decimal, octal, or hexadecimal IPv4 numeric component
/// (e.g., `254`, `0177`, `0xfe`, `0x7f000001`), which `inet_aton` / resolvers may parse as an IP.
fn is_numeric_ip_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    let valid_labels = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    // Reject decimal, octal, or hexadecimal numeric final labels (RFC 3696 §2 + `inet_aton`
    // hardening: blocks `127.1`, `0177`, `0177.0.0.1`, `2130706433`, `0xfe`, `169.254.169.0xfe`,
    // `0x7f000001`, `127.0.0.0x1`).
    let numeric_tld = host.rsplit('.').next().is_some_and(is_numeric_ip_label);
    valid_labels && !numeric_tld
}

fn is_forbidden_untrusted_host(host: &str) -> bool {
    !host.contains('.')
        || host == hex_api::Destination::SHARDS_HOST
        || matches!(
            host,
            "localhost"
                | "localhost.localdomain"
                | "ip6-localhost"
                | "ip6-loopback"
                | "metadata.google.internal"
                | "metadata"
        )
        || host.ends_with(".localhost")
        || host.ends_with(".internal")
        || host.ends_with(".local")
}

fn is_forbidden_untrusted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, _, _] = v.octets();
            let this_network = a == 0;
            let cgnat = a == 100 && (64..=127).contains(&b);
            let reserved_high = a >= 240;
            this_network
                || v.is_loopback()
                || v.is_link_local()
                || v.is_private()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || cgnat
                || reserved_high
        }
        IpAddr::V6(v) => {
            let [s0, s1, s2, s3, s4, s5, _, _] = v.segments();
            let link_local = s0 & 0xffc0 == 0xfe80;
            let site_local = s0 & 0xffc0 == 0xfec0;
            let ula = s0 & 0xfe00 == 0xfc00;
            let nat64_well_known = s0 == 0x0064 && s1 == 0xff9b && s2 == 0 && s3 == 0 && s4 == 0 && s5 == 0;
            let nat64_local = s0 == 0x0064 && s1 == 0xff9b && s2 == 0x0001;
            let ipv4_mapped = v.to_ipv4_mapped().is_some();
            let ipv4_translated = s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0 && s4 == 0xffff && s5 == 0;
            let ipv4_compatible = s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0 && s4 == 0 && s5 == 0;
            let six_to_four = s0 == 0x2002;
            v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || link_local
                || site_local
                || ula
                || nat64_well_known
                || nat64_local
                || ipv4_mapped
                || ipv4_translated
                || ipv4_compatible
                || six_to_four
        }
    }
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

/// RAII guard owning an ephemeral Slates CoW overlay provisioned for a Shards CI call.
/// Ensures the overlay is ALWAYS destroyed even on early error or future cancellation, and
/// surfaces landing failures on exit 0 instead of silently discarding workspace writes.
#[cfg(target_os = "linux")]
struct EphemeralSlatesGuard {
    active: Option<(slates_api::VolumeId, PathBuf)>,
}

#[cfg(target_os = "linux")]
impl EphemeralSlatesGuard {
    fn new(active: Option<(slates_api::VolumeId, PathBuf)>) -> Self {
        Self { active }
    }

    async fn finish(mut self, land: bool) -> Result<(), ShardsCiError> {
        let Some((vol_id, workspace)) = self.active.take() else {
            return Ok(());
        };
        crate::rt::blocking(move || finish_ephemeral_slates(vol_id, &workspace, land))
            .await
            .map_err(|e| ShardsCiError::SlatesMount(format!("joining Slates cleanup task: {e}")))?
    }
}

#[cfg(target_os = "linux")]
impl Drop for EphemeralSlatesGuard {
    fn drop(&mut self) {
        if let Some((vol_id, _)) = self.active.take() {
            let spawned = std::thread::Builder::new()
                .name("kiln-slates-drop".to_owned())
                .spawn(move || destroy_ephemeral_slates(vol_id));
            if spawned.is_err() {
                destroy_ephemeral_slates(vol_id);
            }
        }
    }
}

/// Live handle to an in-process carried Shards CI microVM call with RAII Slates overlay cleanup.
pub struct ActiveCall {
    pub run: Box<dyn Run>,
    pub slates_virtiofs: bool,
    pub box_id: Option<String>,
    #[cfg(target_os = "linux")]
    overlay: EphemeralSlatesGuard,
}

impl ActiveCall {
    /// Drops the microVM handle (closing any virtio-fs stream) and lands or discards the ephemeral
    /// Slates overlay. Propagates landing errors when `land_workspace` is `true`.
    #[cfg(target_os = "linux")]
    pub async fn finish(self, land_workspace: bool) -> Result<(), ShardsCiError> {
        let Self { run, overlay, .. } = self;
        drop(run);
        overlay.finish(land_workspace).await
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn finish(self, _land_workspace: bool) -> Result<(), ShardsCiError> {
        drop(self.run);
        Ok(())
    }
}

/// Starts a carried Shards CI microVM call **in-process** through the runner's already-held
/// `crate::sandbox::microvm()` using an explicit unique [`BoxName`] (never fails with `UNNAMED`
/// when `reach::node::global()` is absent, and never opens a second concurrent `ImageRuntime`
/// against the live runner's `hex-records` directory).
#[cfg(target_os = "linux")]
pub async fn start_in_process(spec: CallSpec) -> Result<ActiveCall, ShardsCiError> {
    let _avail = probe()?;
    let vms = crate::sandbox::microvm().ok_or_else(|| {
        ShardsCiError::Sandbox(
            "carried Shards microVM runtime is not held by this runner; ensure the runner started with carried Shards enabled".to_owned(),
        )
    })?;
    launch_on_microvms(&vms, &spec).await
}

/// Non-Linux stub for [`start_in_process`] returning a clear AD-3 diagnostic.
#[cfg(not(target_os = "linux"))]
pub async fn start_in_process(_spec: CallSpec) -> Result<ActiveCall, ShardsCiError> {
    Err(unsupported_host_error(std::env::consts::OS, std::env::consts::ARCH))
}

#[cfg(target_os = "linux")]
async fn launch_on_microvms(vms: &crate::sandbox::Microvms, spec: &CallSpec) -> Result<ActiveCall, ShardsCiError> {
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

    let resolved_image = resolve_call_image(vms, spec).await?;

    // Provision Slates overlay and guard it immediately so any error in `build_launch` or
    // `vms.launch` destroys the 4 GiB overlay cleanly.
    let (mount, ephemeral_slates) = prepare_workspace_mount(spec).await;
    let overlay = EphemeralSlatesGuard::new(ephemeral_slates);

    let launch = build_launch(spec, &mount, &resolved_image)?;
    let slates_virtiofs = matches!(mount, WorkspaceMount::SlatesVirtioFs { .. });
    let run = vms
        .launch(Some(next_box_name()), launch, vm_size(spec), &[])
        .await
        .map_err(|e| ShardsCiError::Sandbox(e.to_string()))?;
    let box_id = run.id();
    run.close_stdin();
    Ok(ActiveCall { run, slates_virtiofs, box_id, overlay })
}

/// Executes `spec` inside any [`kiln_seams::Sandbox`] implementation (real carried Shards
/// [`crate::sandbox::hexvm::HexVms`] on Linux, or `HexVms` backed by `hex_api::sim::SimRuntime`
/// in cross-OS tests), capturing bounded stdout/stderr.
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
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let outcome = drive_run_streaming(
        run,
        spec.timeout_secs,
        slates_virtiofs,
        cancel,
        |chunk| append_bounded(&mut stdout, chunk),
        |chunk| append_bounded(&mut stderr, chunk),
    )
    .await?;
    Ok(ExecOutcome { stdout, stderr, ..outcome })
}

fn append_bounded(dst: &mut Vec<u8>, chunk: &[u8]) {
    let room = MAX_CAPTURED_BYTES.saturating_sub(dst.len());
    if room > 0 {
        let take = chunk.len().min(room);
        if let Some(slice) = chunk.get(..take) {
            dst.extend_from_slice(slice);
        }
    }
}

/// Drives a live sandbox [`Run`], streaming stdout and stderr chunks immediately to `on_stdout` /
/// `on_stderr` without unbounded buffering and bounding both cancel and timeout drains to
/// [`KILL_DRAIN_TIMEOUT`].
///
/// Cancellation-safe with respect to `Run::next()` (e.g. `HexRun::next()`): keeps one in-flight
/// `next_out` future across loop iterations and finishes `(&mut next_out).await` before draining
/// further items on cancel or timeout so an already-consumed `Exit::Code(0)` is never lost.
pub async fn drive_run_streaming<FOut, FErr>(
    run: Box<dyn Run>,
    timeout_secs: u64,
    slates_virtiofs: bool,
    cancel: &Shutdown,
    mut on_stdout: FOut,
    mut on_stderr: FErr,
) -> Result<ExecOutcome, ShardsCiError>
where
    FOut: FnMut(&[u8]),
    FErr: FnMut(&[u8]),
{
    let box_id = run.id();
    run.close_stdin();
    let limit = Duration::from_secs(if timeout_secs == 0 { 300 } else { timeout_secs });
    let mut exit_code: Option<i32> = None;
    let mut killed = false;
    let mut timed_out = false;

    enum Ev {
        Out(Option<Output>),
        Cancel,
        Timeout,
    }

    let mut next_out = run.next().fuse();
    let deadline = crate::rt::sleep_until(kiln_seams::clock::later(std::time::Instant::now(), limit)).fuse();
    futures::pin_mut!(deadline);
    loop {
        let ev = futures::select_biased! {
            item = &mut next_out => Ev::Out(item),
            () = cancel.cancelled().fuse() => Ev::Cancel,
            () = &mut deadline => Ev::Timeout,
        };
        match ev {
            Ev::Out(Some(Output::Stdout(b))) => {
                on_stdout(&b);
                next_out = run.next().fuse();
            }
            Ev::Out(Some(Output::Stderr(b))) => {
                on_stderr(&b);
                next_out = run.next().fuse();
            }
            Ev::Out(Some(Output::Exited(Exit::Code(c)))) => {
                exit_code = Some(c);
                break;
            }
            Ev::Out(Some(Output::Exited(Exit::Killed | Exit::OverLimit(_)))) => {
                killed = true;
                exit_code = Some(137);
                break;
            }
            Ev::Out(None) => break,
            Ev::Cancel | Ev::Timeout => {
                killed = true;
                if matches!(ev, Ev::Timeout) {
                    timed_out = true;
                }
                run.kill();
                let _ = crate::rt::timeout(KILL_DRAIN_TIMEOUT, async {
                    let mut cur = (&mut next_out).await;
                    while let Some(out) = cur {
                        match out {
                            Output::Stdout(b) => on_stdout(&b),
                            Output::Stderr(b) => on_stderr(&b),
                            Output::Exited(Exit::Code(c)) => {
                                exit_code = Some(c);
                                break;
                            }
                            Output::Exited(Exit::Killed | Exit::OverLimit(_)) => {
                                exit_code = Some(137);
                                break;
                            }
                        }
                        cur = run.next().await;
                    }
                })
                .await;
                break;
            }
        }
    }
    drop(next_out);

    Ok(ExecOutcome {
        exit_code: if timed_out { 124 } else { exit_code.unwrap_or(1) },
        stdout: Vec::new(),
        stderr: Vec::new(),
        killed,
        timed_out,
        slates_virtiofs,
        box_id,
    })
}

/// Runs a standalone carried Shards CI microVM call on Linux (`amd64`/`arm64`), streaming output
/// live to `on_stdout` / `on_stderr`. Reuses `crate::sandbox::microvm()` if held in-process, or
/// opens an **isolated per-call** `hex-records` directory so a standalone subprocess never races
/// a live runner's `hex-records` store, holding the carried Shards `flock` until after `vms` drops.
#[cfg(target_os = "linux")]
pub async fn run_call_streaming<FOut, FErr>(
    spec: CallSpec,
    cancel: Shutdown,
    on_stdout: FOut,
    on_stderr: FErr,
) -> Result<ExecOutcome, ShardsCiError>
where
    FOut: FnMut(&[u8]),
    FErr: FnMut(&[u8]),
{
    if cfg!(kiln_lint) {
        return Err(ShardsCiError::LintBuild);
    }
    if !kvm_usable() {
        return Err(ShardsCiError::KvmUnavailable("/dev/kvm is missing or not read/write accessible by this runner".to_owned()));
    }
    let _ = TargetPlatform::from_os_arch("linux", std::env::consts::ARCH).map_err(|e| ShardsCiError::UnsupportedHost {
        os: "linux".to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        reason: e.to_string(),
    })?;

    let (vms, _held_shards, isolated_dir) = match crate::sandbox::microvm() {
        Some(held) => (held, None, None),
        None => {
            let base = if spec.state_dir.as_os_str().is_empty() {
                crate::config::default_data_dir().join("agent")
            } else {
                spec.state_dir.clone()
            };
            let call_state = base.join("shards-calls").join(crate::util::new_id());
            let cs = call_state.clone();
            let (vms, shards) = crate::rt::blocking(move || -> anyhow::Result<(crate::sandbox::Microvms, crate::shards::Held)> {
                crate::shards::private_dir(&cs)?;
                let shards = crate::shards::write_out(&base)?;
                let vms = crate::sandbox::held_in(&cs, shards.shards.clone(), None, None)?;
                Ok((vms, shards))
            })
            .await
            .map_err(|e| ShardsCiError::Sandbox(format!("starting isolated Shards runtime: {e}")))?
            .map_err(|e| ShardsCiError::Sandbox(format!("starting isolated Shards runtime: {e:#}")))?;
            (std::sync::Arc::new(vms), Some(shards), Some(call_state))
        }
    };

    let active = launch_on_microvms(&vms, &spec).await;
    let res = match active {
        Ok(ActiveCall { run, slates_virtiofs, overlay, .. }) => {
            let outcome = drive_run_streaming(run, spec.timeout_secs, slates_virtiofs, &cancel, on_stdout, on_stderr).await;
            let land = outcome.as_ref().is_ok_and(|o| !o.killed && !o.timed_out && o.exit_code == 0);
            let finish_res = overlay.finish(land).await;
            match (outcome, finish_res) {
                (Ok(o), Ok(())) => Ok(o),
                (Err(e), _) => Err(e),
                (Ok(_), Err(e)) => Err(e),
            }
        }
        Err(e) => Err(e),
    };

    drop(vms);
    drop(_held_shards);
    if let Some(dir) = isolated_dir {
        let _ = crate::rt::blocking(move || std::fs::remove_dir_all(dir)).await;
    }
    res
}

/// Runs a carried Shards CI microVM call on Linux (`amd64`/`arm64`) with bounded output capture.
#[cfg(target_os = "linux")]
pub async fn run_call(spec: CallSpec, cancel: Shutdown) -> Result<ExecOutcome, ShardsCiError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let outcome = run_call_streaming(
        spec,
        cancel,
        |chunk| append_bounded(&mut stdout, chunk),
        |chunk| append_bounded(&mut stderr, chunk),
    )
    .await?;
    Ok(ExecOutcome { stdout, stderr, ..outcome })
}

/// Non-Linux stub for [`run_call`] returning a clear AD-3 diagnostic.
#[cfg(not(target_os = "linux"))]
pub async fn run_call(_spec: CallSpec, _cancel: Shutdown) -> Result<ExecOutcome, ShardsCiError> {
    Err(unsupported_host_error(std::env::consts::OS, std::env::consts::ARCH))
}

#[cfg(target_os = "linux")]
async fn resolve_call_image(vms: &crate::sandbox::Microvms, spec: &CallSpec) -> Result<String, ShardsCiError> {
    if let Some(agentfile) = &spec.agentfile {
        return build_local_agentfile(vms, agentfile).await;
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

/// Builds a local action `Agentfile` using its parent action directory (`agentfile.parent()`) as
/// the Shards build context so `COPY` instructions resolve sibling action files cleanly, tagged
/// deterministically by the SHA-256 digest of the action directory's contents.
#[cfg(target_os = "linux")]
async fn build_local_agentfile(vms: &crate::sandbox::Microvms, agentfile: &Path) -> Result<String, ShardsCiError> {
    let store = vms.images.store();
    let shards_home = store
        .parent()
        .ok_or_else(|| ShardsCiError::Sandbox("Shards images store has no parent SHARDS_HOME".to_owned()))?
        .to_path_buf();
    let state_dir = shards_home
        .parent()
        .ok_or_else(|| ShardsCiError::Sandbox("SHARDS_HOME has no parent state directory".to_owned()))?
        .to_path_buf();
    let context_dir = agentfile
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| ShardsCiError::InvalidSpec(format!("Agentfile `{}` has no parent context directory", agentfile.display())))?
        .to_path_buf();
    let af_path = agentfile.to_path_buf();
    let platform = match std::env::consts::ARCH {
        "x86_64" => "linux/amd64",
        "aarch64" => "linux/arm64",
        other => {
            return Err(ShardsCiError::UnsupportedHost {
                os: "linux".to_owned(),
                arch: other.to_owned(),
                reason: "Shards builds Linux images only for amd64 and arm64".to_owned(),
            });
        }
    };

    let content_hash = crate::rt::blocking(move || hash_action_context(&context_dir))
        .await
        .map_err(|e| ShardsCiError::Io(e.to_string()))??;
    let short_name = content_hash.get(..12).unwrap_or("action");
    let short_tag = content_hash.get(..24).unwrap_or("recipe");
    let image_name = format!("ci-action-{short_name}");
    let tag = format!("{image_name}:{short_tag}");

    // Reuse an already-built digest from the Shards home store when this exact content tag exists.
    let (store_check, tag_check) = (store.clone(), tag.clone());
    let cached_digest = crate::rt::blocking(move || lookup_cached_tag(&store_check, &tag_check))
        .await
        .map_err(|e| ShardsCiError::Io(e.to_string()))??;
    if let Some(digest) = cached_digest {
        return Ok(format!("{image_name}@{digest}"));
    }

    let scratch = state_dir.join("shards-builds").join(format!("ci-action-{}", crate::util::new_id()));
    let config_dir = scratch.join("docker-config");
    let iid_path = scratch.join("iid");

    let (sd, sc, cfg_d) = (state_dir.clone(), scratch.clone(), config_dir.clone());
    let held = crate::rt::blocking(move || -> anyhow::Result<crate::shards::Held> {
        crate::shards::private_dir(&sc)?;
        crate::shards::private_dir(&cfg_d)?;
        crate::shards::write_out(&sd)
    })
    .await
    .map_err(|e| ShardsCiError::Sandbox(format!("preparing Shards Agentfile build: {e}")))?
    .map_err(|e| ShardsCiError::Sandbox(format!("preparing Shards Agentfile build: {e:#}")))?;

    let context_dir_arg = agentfile
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut cmd = std::process::Command::new(&held.shards);
    cmd.arg("build")
        .arg("--progress=quiet")
        .arg("--platform")
        .arg(platform)
        .arg("--file")
        .arg(&af_path)
        .arg("--tag")
        .arg(&tag)
        .arg("--iidfile")
        .arg(&iid_path)
        .arg(context_dir_arg)
        .env("SHARDS_HOME", &shards_home)
        .env("DOCKER_CONFIG", &config_dir);

    let out = crate::proc::output(cmd, Duration::from_secs(600))
        .await
        .map_err(|e| ShardsCiError::Sandbox(format!("running carried shards build: {e:#}")));
    let iid_read = if let Ok(ref o) = out
        && o.status.success()
    {
        let p = iid_path.clone();
        Some(crate::rt::blocking(move || std::fs::read_to_string(&p)).await)
    } else {
        None
    };
    let sc_clean = scratch;
    let _ = crate::rt::blocking(move || std::fs::remove_dir_all(sc_clean)).await;
    drop(held);

    let out = out?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
        return Err(ShardsCiError::Sandbox(format!("building local Agentfile failed: {detail}")));
    }
    let raw_iid = iid_read
        .ok_or_else(|| ShardsCiError::Sandbox("shards build did not produce --iidfile".to_owned()))?
        .map_err(|e| ShardsCiError::Io(e.to_string()))?
        .map_err(|e| ShardsCiError::Sandbox(format!("reading --iidfile: {e}")))?;
    let digest = shards_image::reference::Digest::parse(raw_iid.trim())
        .map_err(|e| ShardsCiError::Sandbox(format!("invalid image digest `{}`: {e}", raw_iid.trim())))?;
    Ok(format!("{image_name}@{digest}"))
}

/// Maximum cumulative file bytes hashed from a local action's `Agentfile` build context (64 MiB).
#[cfg(target_os = "linux")]
const MAX_ACTION_CONTEXT_BYTES: u64 = 64 << 20;

#[cfg(target_os = "linux")]
fn lookup_cached_tag(store_root: &Path, tag: &str) -> Result<Option<String>, ShardsCiError> {
    if !store_root.is_dir() {
        return Ok(None);
    }
    let reference = shards_image::reference::Reference::parse(tag)
        .map_err(|e| ShardsCiError::Sandbox(format!("parsing Shards tag `{tag}`: {e}")))?;
    let store = shards_image::store::Store::open(store_root)
        .map_err(|e| ShardsCiError::Sandbox(format!("opening Shards store `{}`: {e}", store_root.display())))?;
    let digest = store
        .resolved(&reference.to_string())
        .map_err(|e| ShardsCiError::Sandbox(format!("looking up Shards tag `{tag}`: {e}")))?;
    Ok(digest.map(|d| d.to_string()))
}

#[cfg(target_os = "linux")]
fn hash_action_context(root: &Path) -> Result<String, ShardsCiError> {
    use sha2::{Digest as _, Sha256};
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    let mut count = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| ShardsCiError::InvalidSpec(format!("reading action directory `{}`: {e}", dir.display())))?;
        for entry in entries.flatten() {
            count = count.saturating_add(1);
            if count > 4096 {
                return Err(ShardsCiError::InvalidSpec("action Agentfile build context exceeds 4096 entries".to_owned()));
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut h = Sha256::new();
    let mut total_bytes = 0u64;
    for path in files {
        let meta = std::fs::metadata(&path)
            .map_err(|e| ShardsCiError::InvalidSpec(format!("stating `{}`: {e}", path.display())))?;
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_ACTION_CONTEXT_BYTES {
            return Err(ShardsCiError::InvalidSpec(format!(
                "action Agentfile build context exceeds {} MiB limit",
                MAX_ACTION_CONTEXT_BYTES >> 20
            )));
        }
        let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
        h.update(rel.as_bytes());
        h.update([0u8]);
        let bytes = std::fs::read(&path)
            .map_err(|e| ShardsCiError::InvalidSpec(format!("reading `{}`: {e}", path.display())))?;
        h.update((bytes.len() as u64).to_be_bytes());
        h.update(&bytes);
    }
    let out: [u8; 32] = h.finalize().into();
    Ok(hex::encode(out))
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
fn finish_ephemeral_slates(vol_id: slates_api::VolumeId, workspace: &Path, land: bool) -> Result<(), ShardsCiError> {
    let mut inst = slates_api::Instance::attach(&crate::workspace::slates::instance()).map_err(|e| {
        ShardsCiError::SlatesMount(format!("attaching to Slates to finalize overlay: {e}"))
    })?;
    let land_res = if land {
        let req = slates_api::LandingRequest {
            volume: vol_id,
            snapshot: None,
            target: workspace.to_string_lossy().into_owned(),
            filter: slates_api::Filter { include: Vec::new(), exclude: Vec::new() },
        };
        inst.land(&req, None).map(|_| ()).map_err(|e| {
            ShardsCiError::SlatesMount(format!(
                "landing Slates CoW overlay into `{}` failed: {e}",
                workspace.display()
            ))
        })
    } else {
        Ok(())
    };
    if let Err(e) = inst.destroy(vol_id) {
        tracing::warn!(error = %e, "destroying ephemeral Shards CI Slates overlay failed");
    }
    land_res
}

#[cfg(target_os = "linux")]
fn destroy_ephemeral_slates(vol_id: slates_api::VolumeId) {
    match slates_api::Instance::attach(&crate::workspace::slates::instance()) {
        Ok(mut inst) => {
            if let Err(e) = inst.destroy(vol_id) {
                tracing::warn!(error = %e, "destroying abandoned Shards CI Slates overlay failed");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "attaching to Slates to destroy abandoned overlay failed");
        }
    }
}

/// Entrypoint for standalone `kiln shards-ci-call <spec.json>` on Linux (W29-R30).
///
/// Removes the private spec file immediately after reading, streams stdout/stderr live from the
/// Shards microVM without unbounded memory buffering, translates SIGINT/SIGTERM into cancellation,
/// and exits with the microVM's status code.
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
        let outcome = run_call_streaming(
            spec,
            cancel,
            |chunk| {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(chunk);
                let _ = out.flush();
            },
            |chunk| {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(chunk);
                let _ = err.flush();
            },
        )
        .await?;
        Ok(outcome)
    };
    match crate::rt::block_on(run) {
        Ok(outcome) => std::process::ExitCode::from(u8::try_from(outcome.exit_code).unwrap_or(1)),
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

    /// AD-3: Linux amd64/arm64 with KVM succeeds; `KILN_SHARDS=lint` fails cleanly with
    /// `LintBuild`; macOS ARM64, Windows, and Intel macOS (`darwin/amd64`) fail cleanly with
    /// typed `UnsupportedHost` diagnostics.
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
        assert!(matches!(probe_host("linux", "x86_64", false, true, Some(crate::sandbox::NO_MICROVM)), Err(ShardsCiError::KvmUnavailable(_))));

        for (os, arch, expect_word) in [
            ("macos", "aarch64", "Apple Silicon"),
            ("windows", "x86_64", "Windows"),
            ("windows", "aarch64", "Windows"),
            ("macos", "x86_64", "Intel macOS"),
        ] {
            let err = probe_host(os, arch, false, true, None).err().ok_or_else(|| anyhow::anyhow!("expected error for {os}/{arch}"))?;
            let msg = err.to_string();
            assert!(msg.contains(expect_word), "expected `{expect_word}` in `{msg}`");
        }
        Ok(())
    }

    /// AD-3 / W29-R30: carried Shards CI microVM execution over Hex's simulator mounts a Slates
    /// CoW workspace via `Served` virtio-fs, launches cleanly with explicit `next_box_name()` even
    /// when `reach::node::global()` is absent (`HexVms::new(..., || None)`), enforces default-deny
    /// TCP egress, streams output live, and cleans up its box on exit.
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

            // Verify explicit `next_box_name()` launches cleanly even when the sandbox's default
            // namer returns `None` (simulating `reach::node::global() == None`!).
            let unnamed_hex = HexVms::new(Arc::<SimRuntime>::clone(&sim), || None).serving();
            let vms_without_node = crate::sandbox::of_hex(
                unnamed_hex,
                crate::sandbox::image::Images::new(PathBuf::from("shards"), tmp.path().join("home"), tmp.path().join("builds")),
                None,
            );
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
                kiln: vec!["http://10.20.30.40:7070/api".to_owned(), "http://kiln.internal:7070/api".to_owned()],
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

            // Verify egress normalization produced deduplicated host:port TCP grants (trusted kiln
            // LAN IP and `.internal` hostname permitted while untrusted egress allows public hosts).
            let Egress::Only(hosts) = &launch.egress else { anyhow::bail!("expected default-deny Egress::Only") };
            assert_eq!(
                hosts,
                &vec![
                    "crates.io:443".to_owned(),
                    "github.com:443".to_owned(),
                    "10.20.30.40:7070".to_owned(),
                    "kiln.internal:7070".to_owned(),
                ]
            );

            // Launch via `Microvms::launch(Some(next_box_name()), ...)` where default namer is `None`:
            // MUST succeed without `UNNAMED`!
            let explicit_name = next_box_name();
            let expected_id = explicit_name.to_string();
            let _valid_id = BoxId::new(&expected_id)?;
            let run = vms_without_node.launch(Some(explicit_name), launch, vm_size(&spec), &[]).await?;
            let cancel = Shutdown::new();
            let outcome = drive_run_streaming(run, spec.timeout_secs, true, &cancel, |_| {}, |_| {}).await?;
            assert_eq!(outcome.exit_code, 0);
            assert!(!outcome.killed && !outcome.timed_out);
            assert!(outcome.slates_virtiofs);
            assert_eq!(outcome.box_id.as_deref(), Some(expected_id.as_str()));
            assert_eq!(servers.made().map_err(|e| anyhow::anyhow!("{e}"))?, 1, "Slates virtio-fs stream requested once at boot");
            let id = BoxId::new(&expected_id)?;
            assert!(matches!(sim.inspect(&id), Err(hex_api::Refusal::NoSuchBox(_))));

            // Verify `execute_in_sandbox` and Hex TCP grants end-to-end.
            let seq = AtomicU64::new(0);
            let hex = HexVms::new(Arc::<SimRuntime>::clone(&sim), move || {
                Some(BoxName::Unreserved { epoch: 42, n: seq.fetch_add(1, Ordering::Relaxed) })
            })
            .serving();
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
                member: member.clone(),
                to: Destination::Address(IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40))),
                ports: Ports { proto: Proto::Tcp, first: 7070, last: 7070 },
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

    /// AD-3 security: `normalize_egress` rejects SSRF / loopback / cloud-IMDS / private RFC1918 /
    /// NAT64 / IPv4-mapped / IPv4-translated / deprecated site-local / 6to4 / hex-octal IPv4 /
    /// IPv6 literals / unbracketed IPv6 / userinfo / wildcard vectors in untrusted `spec.egress`,
    /// while permitting valid public IPv4/FQDN egress & Hex-held trusted `spec.kiln` URLs.
    #[test]
    fn ad3_shards_ci_rejects_invalid_specs_ssrf_imds_and_wildcards() -> anyhow::Result<()> {
        let mut bad = CallSpec { workspace: PathBuf::from("/tmp/ws"), ..CallSpec::default() };
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), ""), Err(ShardsCiError::InvalidSpec(_))));

        for evil in [
            "*.github.com",
            "127.0.0.1:8080",
            "http://127.0.0.1:7070/api",
            "169.254.169.254:80",
            "http://169.254.169.254/latest/meta-data/",
            "10.0.0.1:443",
            "172.16.0.1:443",
            "192.168.1.1:443",
            "100.64.0.1:443",
            "0.0.0.0:443",
            "0.1.2.3:80",
            "127.1:80",
            "0177:80",
            "0177.0.0.1:80",
            "0xfe:80",
            "0x7f000001:80",
            "169.254.169.0xfe:80",
            "127.0.0.0x1:80",
            "2130706433:80",
            "intranet:8080",
            "localhost:8080",
            "sub.localhost:443",
            "host.docker.internal:7070",
            "metadata.google.internal:80",
            "[::1]:443",
            "[::]:443",
            "[fe80::1]:443",
            "[fec0::1]:443",
            "[fc00::1]:443",
            "[64:ff9b::127.0.0.1]:80",
            "[64:ff9b:1::10.0.0.1]:443",
            "[::ffff:127.0.0.1]:80",
            "[::ffff:169.254.169.254]:80",
            "[::ffff:10.0.0.1]:443",
            "[::ffff:1.1.1.1]:443",
            "[::ffff:0:127.0.0.1]:80",
            "[2002:a9fe:a9fe::1]:80",
            "[2606:4700:4700::1111]:443",
            "::1",
            "2001:db8::1",
            "user@crates.io:443",
            "ftp://crates.io/foo",
        ] {
            let res = normalize_egress(&[evil.to_owned()], &[]);
            assert!(matches!(res, Err(ShardsCiError::InvalidSpec(_))), "expected SSRF/malformed/unheld egress `{evil}` to be rejected, got {res:?}");
        }

        // Public IPv4/FQDN untrusted egress and Hex-held trusted kiln LAN/FQDN URLs succeed;
        // loopback, single-label, `host.docker.internal`, and IPv6 kiln URLs are omitted cleanly
        // so Hex `check_grants` + `unheld` never refuse box creation.
        let ok = normalize_egress(
            &["1.1.1.1:443".to_owned(), "crates.io".to_owned()],
            &[
                "http://10.20.30.40:7070/api".to_owned(),
                "http://kiln.internal:7070/api".to_owned(),
                "http://kiln:7070/api".to_owned(),
                "https://[fd00::1]:8443/v1".to_owned(),
                "http://host.docker.internal:7070/api".to_owned(),
                "http://127.0.0.1:7070/api".to_owned(),
            ],
        )?;
        assert_eq!(ok, vec!["1.1.1.1:443", "crates.io:443", "10.20.30.40:7070", "kiln.internal:7070"]);

        bad.egress = vec!["169.254.169.254:80".to_owned()];
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), SIM_IMAGE), Err(ShardsCiError::InvalidSpec(_))));

        bad.egress.clear();
        bad.cow_mounts.push(CowMount {
            cache_id: "escape".to_owned(),
            host_path: PathBuf::from("/tmp/cache"),
            guest_path: "/github/../etc".to_owned(),
            read_only: false,
        });
        assert!(matches!(build_launch(&bad, &host_workspace_mount(&bad.workspace), SIM_IMAGE), Err(ShardsCiError::InvalidSpec(_))));
        Ok(())
    }

    /// RT-Fix-3 / P1 #2: every destination emitted by `normalize_egress` constructs exact
    /// `hex_api::Grant::Egress` entries that satisfy `hex_api::check_grants` AND `hex_api::unheld`
    /// and launch cleanly through `HexVms` over `SimRuntime` — including when `spec.kiln` holds
    /// single-label `http://kiln:7070`, IPv6 `https://[fd00::1]:8443`, `host.docker.internal`,
    /// `0.0.0.0/8`, link-local, multicast/broadcast, or IPv4-mapped IPv6.
    #[test]
    fn ad3_shards_ci_egress_grants_align_with_hex_check_grants_and_unheld() -> anyhow::Result<()> {
        let normalized = normalize_egress(
            &["crates.io".to_owned(), "https://github.com/org/repo".to_owned(), "1.1.1.1:443".to_owned()],
            &[
                "http://kiln:7070/api".to_owned(),
                "https://[fd00::1]:8443/v1".to_owned(),
                "http://host.docker.internal:7070/api".to_owned(),
                "http://127.0.0.1:7070/api".to_owned(),
                "http://localhost:7070/api".to_owned(),
                "http://sub.localhost:7070/api".to_owned(),
                "http://0.1.2.3:7070/api".to_owned(),
                "http://169.254.1.1:7070/api".to_owned(),
                "http://224.0.0.1:7070/api".to_owned(),
                "http://255.255.255.255:7070/api".to_owned(),
                "http://[::1]:7070/api".to_owned(),
                "http://[::ffff:10.20.30.40]:7070/api".to_owned(),
                "http://10.20.30.40:7070/api".to_owned(),
                "http://kiln.internal:7070/api".to_owned(),
            ],
        )?;
        assert_eq!(
            normalized,
            vec!["crates.io:443", "github.com:443", "1.1.1.1:443", "10.20.30.40:7070", "kiln.internal:7070"]
        );

        // Construct the exact `hex_api::Grant::Egress` list `HexVms::grants_of` builds and verify
        // BOTH `hex_api::check_grants` and `hex_api::unheld` accept it whole.
        let member = HexMember { kind: MemberKind::Harness, name: DEFAULT_MEMBER.to_owned() };
        let mut grants = Vec::new();
        for dest in &normalized {
            let (host, port_s) = dest.rsplit_once(':').ok_or_else(|| anyhow::anyhow!("missing port in {dest}"))?;
            let port: u16 = port_s.parse()?;
            let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
            let to = match bare.parse::<IpAddr>() {
                Ok(ip) => Destination::Address(ip),
                Err(_) => Destination::Name(host.to_ascii_lowercase()),
            };
            grants.push(Grant::Egress {
                member: member.clone(),
                to,
                ports: Ports { proto: Proto::Tcp, first: port, last: port },
            });
        }
        hex_api::check_grants(&grants)?;
        assert_eq!(hex_api::unheld(&grants), None, "normalized grants must never trigger hex_api::unheld");

        // Directly verify `is_forbidden_untrusted_ip` covers NAT64, IPv4-mapped, IPv4-translated,
        // deprecated site-local (`fec0::/10`), and 6to4 (`2002::/16`), while permitting public IPv6.
        for addr in [
            "64:ff9b::1.1.1.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "::ffff:1.1.1.1",
            "::ffff:127.0.0.1",
            "::ffff:0:1.1.1.1",
            "::ffff:0:127.0.0.1",
            "fec0::1",
            "feff::1",
            "2002:a9fe:a9fe::1",
            "2002:0101:0101::1",
        ] {
            let ip: IpAddr = addr.parse()?;
            assert!(is_forbidden_untrusted_ip(ip), "expected {addr} to be forbidden for untrusted egress");
        }
        assert!(!is_forbidden_untrusted_ip("2606:4700:4700::1111".parse()?));

        // Directly verify `is_valid_hostname` rejects hex/octal IPv4-style numeric labels.
        for bad_host in ["0xfe", "0XFE", "0177", "169.254.169.0xfe", "0x7f000001", "127.0.0.0x1", "0x7f.0x0.0x0.0x1", "0177.0.0.1"] {
            assert!(!is_valid_hostname(bad_host), "expected numeric/hex/octal host `{bad_host}` to be rejected");
        }
        for good_host in ["crates.io", "static.crates.io", "kiln.internal", "1password.com"] {
            assert!(is_valid_hostname(good_host), "expected valid host `{good_host}` to be accepted");
        }

        // End-to-end `HexVms` launch over `SimRuntime` with single-label, IPv6, and
        // `host.docker.internal` trusted kiln URLs must succeed without Hex refusal.
        crate::rt::block_on(async {
            let tmp = tempfile::tempdir()?;
            let ws = tmp.path().join("ws");
            std::fs::create_dir_all(&ws)?;
            let sim = Arc::new(SimRuntime::new());
            let seq = AtomicU64::new(0);
            let hex = HexVms::new(Arc::<SimRuntime>::clone(&sim), move || {
                Some(BoxName::Unreserved { epoch: 99, n: seq.fetch_add(1, Ordering::Relaxed) })
            });
            let spec = CallSpec {
                image: Some(SIM_IMAGE.to_owned()),
                entrypoint: Some("claude".to_owned()),
                workspace: ws,
                egress: vec!["crates.io".to_owned()],
                kiln: vec![
                    "http://kiln:7070/api".to_owned(),
                    "https://[fd00::1]:8443/v1".to_owned(),
                    "http://host.docker.internal:7070/api".to_owned(),
                    "http://10.20.30.40:7070/api".to_owned(),
                ],
                timeout_secs: 30,
                ..CallSpec::default()
            };
            let launch = build_launch(&spec, &host_workspace_mount(&spec.workspace), SIM_IMAGE)?;
            let run = hex.launch(launch).await?;
            run.close_stdin();
            while run.next().await.is_some() {}
            Ok::<_, anyhow::Error>(())
        })
    }

    /// AD-3 cancel-safety: models `HexRun::next()` which is NOT cancellation-safe (popping
    /// `Exit::Code(0)` on its first poll and then awaiting async teardown before yielding it).
    /// Verifies `drive_run_streaming` and a tick-racing loop never drop `next()` mid-flight and
    /// preserve `Exit::Code(0)` across both periodic timer ticks and late cancel signals.
    #[test]
    fn ad3_shards_ci_drive_run_is_cancel_safe_with_non_cancel_safe_run() -> anyhow::Result<()> {
        use std::sync::atomic::AtomicBool;
        use futures::future::BoxFuture;
        use kiln_seams::sandbox::{Refusal, Signal};

        struct DropGuard(Arc<AtomicBool>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        struct NonCancelSafeRun {
            stage: AtomicU64,
            dropped_in_flight: Arc<AtomicBool>,
            delay: Duration,
        }

        impl Run for NonCancelSafeRun {
            fn stdin<'a>(&'a self, _bytes: Vec<u8>) -> BoxFuture<'a, Result<(), Refusal>> {
                Box::pin(async { Ok(()) })
            }
            fn close_stdin(&self) {}
            fn next(&self) -> BoxFuture<'_, Option<Output>> {
                let stage = self.stage.fetch_add(1, Ordering::SeqCst);
                let dropped = Arc::clone(&self.dropped_in_flight);
                let delay = self.delay;
                Box::pin(async move {
                    match stage {
                        0 => Some(Output::Stdout(b"ok\n".to_vec())),
                        1 => {
                            // Popped Exit::Code(0), now awaiting teardown — if dropped before
                            // completion, `DropGuard` records the cancel-safety violation!
                            let guard = DropGuard(dropped);
                            crate::rt::sleep_until(std::time::Instant::now() + delay).await;
                            std::mem::forget(guard);
                            Some(Output::Exited(Exit::Code(0)))
                        }
                        _ => Some(Output::Exited(Exit::Code(-1))),
                    }
                })
            }
            fn signal(&self, _signal: Signal) -> Result<(), Refusal> {
                Ok(())
            }
            fn kill(&self) {}
            fn id(&self) -> Option<String> {
                Some("sim-cancel-safe".to_owned())
            }
            fn link(&self) -> BoxFuture<'_, Option<kiln_seams::sandbox::Link>> {
                Box::pin(async { None })
            }
        }

        crate::rt::block_on(async {
            // Case 1: cancel arrives while `next()` is mid-flight after popping `Exit::Code(0)`.
            let dropped1 = Arc::new(AtomicBool::new(false));
            let run1: Box<dyn Run> = Box::new(NonCancelSafeRun {
                stage: AtomicU64::new(0),
                dropped_in_flight: Arc::clone(&dropped1),
                delay: Duration::from_millis(40),
            });
            let cancel = Shutdown::new();
            let cancel_trigger = cancel.clone();
            crate::rt::spawn(async move {
                crate::rt::sleep_until(std::time::Instant::now() + Duration::from_millis(10)).await;
                cancel_trigger.cancel();
            });
            let mut out1 = Vec::new();
            let outcome = drive_run_streaming(run1, 10, false, &cancel, |b| out1.extend_from_slice(b), |_| {}).await?;
            assert!(!dropped1.load(Ordering::SeqCst), "drive_run_streaming must never drop in-flight Run::next()");
            assert_eq!(out1, b"ok\n");
            assert_eq!(outcome.exit_code, 0, "in-flight Exit::Code(0) must be preserved across cancel drain");

            // Case 2: periodic flush ticks fire multiple times while `next()` is Pending after
            // popping `Exit::Code(0)` (same pattern as `runtime.rs::run_shards_in_process`).
            let dropped2 = Arc::new(AtomicBool::new(false));
            let run2: Box<dyn Run> = Box::new(NonCancelSafeRun {
                stage: AtomicU64::new(0),
                dropped_in_flight: Arc::clone(&dropped2),
                delay: Duration::from_millis(120),
            });
            let mut ticks = 0usize;
            let mut next_out = run2.next().fuse();
            let exit = loop {
                enum Ev {
                    Out(Option<Output>),
                    Tick,
                }
                let ev = futures::select_biased! {
                    out = &mut next_out => Ev::Out(out),
                    () = crate::rt::sleep_until(std::time::Instant::now() + Duration::from_millis(5)).fuse() => Ev::Tick,
                };
                match ev {
                    Ev::Out(Some(Output::Stdout(_) | Output::Stderr(_))) => next_out = run2.next().fuse(),
                    Ev::Out(Some(Output::Exited(Exit::Code(c)))) => break c,
                    Ev::Out(_) => break -1,
                    Ev::Tick => ticks += 1,
                }
            };
            drop(next_out);
            assert!(ticks >= 2, "expected multiple timer ticks while Run::next() was pending, saw {ticks}");
            assert!(!dropped2.load(Ordering::SeqCst), "periodic timer ticks must never drop in-flight Run::next()");
            assert_eq!(exit, 0);
            Ok(())
        })
    }
}
