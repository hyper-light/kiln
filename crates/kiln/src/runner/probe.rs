//! What a runner reports about itself (docs/ci.md W13-R01, R02): built-in probes, run when it
//! connects, when the server asks (`ServerMsg::ProbeFacts`), and again as what they're found from
//! changes ([`Asks`]: a folder they find tools in, a container engine starting or stopping, a run
//! failing for a tool not found; goal 9, never a clock), and what its administrator declares
//! (`[agent.facts]`, and `[agent.probes]` commands whose output is read as a version). Nothing
//! else is guessed: a fact a probe can't establish is left out.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kiln_ci::facts::{Cpu, Disk, Executor, Gpu, Mem, Net, RunnerFacts, Virt};
use serde::{Deserialize, Serialize};

/// What an administrator declares of a runner (W13-R02).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Declared {
    /// Facts as they are (`location = "rack-2"`).
    pub facts: BTreeMap<String, String>,
    /// Commands whose output is read as a version (`cuda = "nvcc --version"`).
    pub probes: BTreeMap<String, String>,
    /// The most `kiln/cache@v1`'s local tier keeps in `<work>/_cache` (`cache_max = "20G"`; 10G
    /// when unset, docs/ci.md W08-R09).
    pub cache_max: Option<String>,
    /// The most agent sessions this machine has at work at once (`max_agent_sessions = 128`; from 1
    /// to 4096, kiln's default of 64 when unset): finished, paused and ended ones don't count.
    /// What's set for it on the server's Runners page wins over it (`crate::harness::limit`).
    pub max_agent_sessions: Option<usize>,
    /// The image its agents run in where its engine is `container` (`container_image = "ghcr.io/org/agents:1"`;
    /// docs/agentic.md W9): an OCI image with each harness its agents use on its `PATH`, and `tail`. None: its agents
    /// run in no container, and its facts say so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,
    /// Whether automatic recovery of crashed/missing agent harnesses is enabled on this runner
    /// (`[agent] auto_recover`, default `true` when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_recover: Option<bool>,
}

impl Declared {
    /// `[agent]` of the configuration file at `path`, when it has one: what a `kiln agent` reads.
    pub fn from_file(path: &Path) -> Declared {
        let Ok(text) = std::fs::read_to_string(path) else { return Declared::default() };
        let Ok(table) = text.parse::<toml::Table>() else { return Declared::default() };
        table.get("agent").cloned().and_then(|a| a.try_into().ok()).unwrap_or_default()
    }

    /// Read `[agent] auto_recover` from `path`, returning `None` when the file is unreadable or
    /// invalid TOML (e.g. half-written during live reload) so callers retain the previous value.
    pub fn auto_recover_from_file(path: &Path) -> Option<Option<bool>> {
        let text = std::fs::read_to_string(path).ok()?;
        let table = text.parse::<toml::Table>().ok()?;
        match table.get("agent") {
            Some(a) => a.clone().try_into::<Declared>().ok().map(|d| d.auto_recover),
            None => Some(None),
        }
    }
}

const TOOL_TIMEOUT: Duration = Duration::from_secs(5);

/// The first version number in `text`: `git version 2.47.1` → `2.47.1`, `go1.22.3` → `1.22.3`,
/// `v20.11.0` → `20.11.0`.
pub fn version_in(text: &str) -> Option<String> {
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.')) {
        let Some(start) = token.find(|c: char| c.is_ascii_digit()) else { continue };
        let rest = token.get(start..).unwrap_or_default();
        let v: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let v = v.trim_end_matches('.');
        if v.contains('.') && v.split('.').all(|p| !p.is_empty()) {
            return Some(v.to_owned());
        }
    }
    None
}

/// What `program args…` prints (out and err), when it runs and succeeds in time. It's looked for
/// where a leg's steps look (W13-R03): the runner's PATH, then the folders only its user's login
/// shell has (`crate::harness::kinds::search_path`), and run with the login shell's environment
/// (`RUSTUP_HOME`, `CARGO_HOME`, `NVM_DIR`, `MISE_*`, `GOROOT`, `JAVA_HOME`, …) in a neutral
/// working directory so shims resolve as they do in a leg's step. Both `which_in` and subprocess
/// spawn run off-shard via `crate::rt::blocking` so probing never stalls a `hyper-rt` shard.
async fn output(program: &str, args: &[&str]) -> Option<String> {
    let login = crate::reach::serve::login_env().await;
    let prog = program.to_owned();
    let (path, search) = crate::rt::blocking(move || {
        let search = crate::harness::kinds::search_path()?;
        let path = crate::os::which_in(&prog, &search)?;
        Some((path, search))
    })
    .await
    .ok()
    .flatten()?;
    output_with(&path, args, &login, Some(search.as_os_str()), program).await
}

/// Scrubs inherited `KILN` / `KILN_*` secrets/config, fills only missing environment variables
/// from the user's login shell (preserving explicit runner process overrides like `HOME`/
/// `RUSTUP_HOME`/`DOCKER_HOST`), applies `search_path` as `PATH`, and sets neutral `temp_dir` cwd.
fn apply_probe_env(c: &mut std::process::Command, login_env: &[(String, String)], search_path: Option<&std::ffi::OsStr>) {
    for (k, _) in std::env::vars_os() {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("KILN_") || upper == "KILN" {
            c.env_remove(&k);
        }
    }
    for (k, v) in login_env {
        if super::runtime::is_skipped_host_login_var(k) || std::env::var_os(k).is_some() {
            continue;
        }
        c.env(k, v);
    }
    if let Some(sp) = search_path {
        c.env("PATH", sp);
    }
    let tmp = std::env::temp_dir();
    if tmp.is_dir() {
        c.current_dir(tmp);
    }
}

async fn output_with(path: &Path, args: &[&str], login_env: &[(String, String)], search_path: Option<&std::ffi::OsStr>, program: &str) -> Option<String> {
    let mut c = std::process::Command::new(path);
    apply_probe_env(&mut c, login_env, search_path);
    c.args(args);
    match crate::proc::output(c, TOOL_TIMEOUT).await {
        Ok(o) if o.status.success() => Some(format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))),
        Ok(o) => {
            tracing::debug!(tool = %program, path = %path.display(), code = ?o.status.code(), stderr = %String::from_utf8_lossy(&o.stderr).trim(), "tool probe exited non-zero");
            None
        }
        Err(err) => {
            tracing::debug!(tool = %program, path = %path.display(), error = %err, "tool probe failed");
            None
        }
    }
}

/// The tools a runner's facts report when they're on `PATH`: each as its fact names it, the program
/// and the arguments that print its version (W13-R01, AD-3 polyglot parity).
pub const TOOLS: &[(&str, &str, &[&str])] = &[
    ("git", "git", &["--version"]),
    ("node", "node", &["--version"]),
    ("pnpm", "pnpm", &["--version"]),
    ("yarn", "yarn", &["--version"]),
    ("bun", "bun", &["--version"]),
    ("python3", "python3", &["--version"]),
    ("uv", "uv", &["--version"]),
    ("cargo", "cargo", &["--version"]),
    ("sccache", "sccache", &["--version"]),
    ("go", "go", &["version"]),
    ("java", "java", &["-version"]),
    ("gradle", "gradle", &["--version"]),
    ("mvn", "mvn", &["--version"]),
    ("dotnet", "dotnet", &["--version"]),
    ("cmake", "cmake", &["--version"]),
    ("meson", "meson", &["--version"]),
    ("zig", "zig", &["version"]),
    ("swift", "swift", &["--version"]),
    ("mise", "mise", &["--version"]),
    ("docker", "docker", &["--version"]),
    ("docker buildx", "docker", &["buildx", "version"]),
    ("podman", "podman", &["--version"]),
    ("firecracker", "firecracker", &["--version"]),
    ("kubectl", "kubectl", &["version", "--client"]),
];

/// Tools found on `PATH`, with the version each reports.
async fn tools() -> BTreeMap<String, String> {
    let found = futures::future::join_all(TOOLS.iter().map(|(name, program, args)| async move { output(program, args).await.as_deref().and_then(version_in).map(|v| ((*name).to_owned(), v)) })).await;
    found.into_iter().flatten().collect()
}

/// The executors this runner can run legs on right now, each probed: the host always; Firecracker
/// when its microVMs can run here (KVM, Firecracker, its guest kernel and e2fsprogs: W13-R05), with
/// its version and kernel; carried Shards on Linux (`amd64`/`arm64`) when KVM + carried Shards are
/// usable (AD-3, W29-R30); Docker (or Podman) when its engine answers, with its version and whether
/// it runs rootless. Docker isn't one on Windows: a leg in it keeps the host's paths (`C:\…`),
/// which its Linux container has no place for (a job's own containers still run there).
async fn executors() -> BTreeMap<String, Executor> {
    let mut out = BTreeMap::new();
    // How each runs its legs beside what matters on the machine, and why not idle where they
    // can't be (docs/priority.md).
    let priority = crate::rt::blocking(crate::os::contain::priority).await.unwrap_or_default();
    out.insert("host".to_owned(), Executor { version: None, details: [("priority".to_owned(), priority.clone())].into() });
    #[cfg(target_os = "linux")]
    if let Ok(Some(m)) = crate::rt::blocking(super::firecracker::Machine::find).await {
        let kernel = m.kernel.to_string_lossy().into_owned();
        // How its VMMs are confined (W13-R05): a jail of namespaces each, or none here.
        let jail = if m.jail { "namespaces" } else { "none" }.to_owned();
        let version = crate::rt::blocking(move || m.version()).await.ok().flatten();
        out.insert("firecracker".to_owned(), Executor { version, details: [("kernel".to_owned(), kernel), ("jail".to_owned(), jail), ("priority".to_owned(), priority.clone())].into() });
    }
    #[cfg(target_os = "linux")]
    if let Ok(Some(shards_exec)) = crate::rt::blocking(move || super::shards_ci::executor_fact(priority)).await {
        out.insert("shards".to_owned(), shards_exec);
    }
    if cfg!(windows) {
        return out;
    }
    let Ok(Some(bin)) = crate::rt::blocking(super::docker::find).await else { return out };
    let engine = if super::docker::is_podman(&bin) { "podman" } else { "docker" };
    let mut version = None;
    for format in ["{{.Server.Version}}", "{{.Version}}"] {
        if let Some(v) = output(&bin, &["version", "--format", format]).await.as_deref().and_then(version_in) {
            version = Some(v);
            break;
        }
    }
    let rootless = crate::rt::blocking(super::docker::rootless_engine).await.unwrap_or(false);
    let priority = format!("the least CPU weight: --cpu-shares {} (cpu.weight 1)", super::docker::LEG_CPU_SHARES);
    let details = [("engine".to_owned(), engine.to_owned()), ("rootless".to_owned(), rootless.to_string()), ("priority".to_owned(), priority)].into();
    out.insert("docker".to_owned(), Executor { version, details });
    out
}

/// W13-R01: one retained native provider for NVIDIA, AMD and Apple Silicon.
async fn gpus() -> (Vec<Gpu>, Option<String>) {
    let (out, why) = match crate::rt::blocking(native_gpu_facts).await {
        Ok(Ok(cards)) => (cards, None),
        Ok(Err(why)) => (Vec::new(), Some(why)),
        Err(why) => (Vec::new(), Some(why.to_string())),
    };
    GPU_PRESENT.store(!out.is_empty(), Ordering::Release);
    (out, why)
}

/// W13-R01: Hex's retained NVML / amdgpu / ADL / Apple providers, one instance per process.
/// Sampling uses installed drivers and retained handles; it starts no subprocess.
fn native_gpu_facts() -> Result<Vec<Gpu>, String> {
    static GPUS: std::sync::LazyLock<parking_lot::Mutex<kiln_gpu::Gpus>> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(kiln_gpu::Gpus::open()));
    let mut found = GPUS.lock();
    // A driver installed after startup is discovered on the next facts event, as Hex permits.
    if found.inventory().is_err() { *found = kiln_gpu::Gpus::open(); }
    let mut inventory = found.inventory().map(<[_]>::to_vec).map_err(ToString::to_string)?;
    let mut loads = found.sample().map(<[_]>::to_vec).map_err(ToString::to_string)?;
    if loads.iter().any(|l| l.busy_percent == Err(kiln_gpu::Unread::Gone) || l.memory_used_bytes == Err(kiln_gpu::Unread::Gone)) {
        *found = kiln_gpu::Gpus::open();
        let fresh = found.inventory().map(<[_]>::to_vec).map_err(ToString::to_string)?;
        inventory = fresh;
        let fresh = found.sample().map(<[_]>::to_vec).map_err(ToString::to_string)?;
        loads = fresh;
    }
    Ok(gpu_facts(&inventory, &loads))
}

fn gpu_facts(inventory: &[kiln_gpu::Gpu], loads: &[kiln_gpu::Load]) -> Vec<Gpu> {
    inventory.iter().enumerate().map(|(i, g)| {
        let load = loads.get(i);
        Gpu {
            vendor: match g.vendor { kiln_gpu::Vendor::Nvidia => "nvidia", kiln_gpu::Vendor::Amd => "amd", kiln_gpu::Vendor::Apple => "apple" }.into(),
            model: g.model.clone(), memory: g.memory_total_bytes, driver: Some(g.driver_version.clone()), id: Some(g.identity.to_string()),
            busy_per_mille: load.and_then(|l| l.busy_percent.ok()).map(|p| u16::from(p) * 10),
            memory_used: load.and_then(|l| l.memory_used_bytes.ok()),
        }
    }).collect()
}

/// Whether the internet is reachable directly, and the proxy the environment names (its
/// credentials left out).
async fn net() -> Net {
    let egress = crate::rt::timeout(Duration::from_secs(6), crate::http::io::connect("github.com", 443)).await.is_ok_and(|r| r.is_ok());
    let proxy = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty())).map(|p| match p.split_once("://") {
        Some((scheme, rest)) => format!("{scheme}://{}", rest.rsplit_once('@').map_or(rest, |(_, h)| h)),
        None => p.rsplit_once('@').map_or(p.as_str(), |(_, h)| h).to_owned(),
    });
    Net { egress, proxy }
}

/// CPU feature flags the processor has, as the standard library detects them.
fn cpu_flags() -> Vec<String> {
    #[allow(unused_mut)]
    let mut out: Vec<&str> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    {
        macro_rules! x86 {
            ($($f:tt),*) => { $( if std::arch::is_x86_feature_detected!($f) { out.push($f); } )* };
        }
        x86!("sse4.2", "popcnt", "aes", "pclmulqdq", "avx", "avx2", "fma", "bmi1", "bmi2", "f16c", "sha", "avx512f", "avx512bw", "avx512vl", "avx512vnni", "vaes", "vpclmulqdq");
    }
    #[cfg(target_arch = "aarch64")]
    {
        macro_rules! arm {
            ($($f:tt),*) => { $( if std::arch::is_aarch64_feature_detected!($f) { out.push($f); } )* };
        }
        arm!("neon", "aes", "sha2", "sha3", "crc", "lse", "dotprod", "fp16", "sve", "sve2", "bf16", "i8mm");
    }
    out.into_iter().map(str::to_owned).collect()
}

/// QEMU user emulation's registered platforms (`/proc/sys/fs/binfmt_misc/qemu-*`, enabled).
fn binfmt() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc/sys/fs/binfmt_misc") else { return Vec::new() };
    let mut out: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let arch = name.strip_prefix("qemu-")?.to_owned();
            let text = std::fs::read_to_string(e.path()).ok()?;
            (text.lines().next() == Some("enabled")).then_some(arch)
        })
        .map(|arch| {
            match arch.as_str() {
                "aarch64" => "linux/arm64",
                "arm" => "linux/arm/v7",
                "x86_64" => "linux/amd64",
                "i386" => "linux/386",
                "riscv64" => "linux/riscv64",
                "ppc64le" => "linux/ppc64le",
                "s390x" => "linux/s390x",
                "mips64el" => "linux/mips64le",
                "loongarch64" => "linux/loong64",
                other => return format!("linux/{other}"),
            }
            .to_owned()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether `/dev/kvm` is usable by this process, and nested virtualization is on.
fn kvm() -> (bool, bool) {
    let usable = cfg!(target_os = "linux") && std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok();
    let nested = ["/sys/module/kvm_intel/parameters/nested", "/sys/module/kvm_amd/parameters/nested"].iter().any(|p| std::fs::read_to_string(p).is_ok_and(|v| matches!(v.trim(), "Y" | "y" | "1")));
    (usable, nested)
}

/// The work directory's own file system (a `tmpfs` too, which `sysinfo`'s disks leave out): its
/// size and what this user may still write.
pub(crate) fn volume(dir: &Path) -> Option<Disk> {
    let (total, free) = crate::os::disk_space(dir)?;
    Some(Disk { total, free })
}

/// The machine's I/O pressure (docs/ci.md W24-R19): Linux's pressure stall information, the `full`
/// line's `avg10` of `/proc/pressure/io` (the share of the last 10 s in which all non-idle tasks
/// were stalled on I/O at once), in percent. `None` where the kernel doesn't report it.
fn io_pressure() -> Option<f64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::fs::read_to_string("/proc/pressure/io").ok().as_deref().and_then(io_full)
}

/// `full avg10` of a PSI file (`some avg10=0.00 avg60=0.00 avg300=0.00 total=0`, then the same
/// for `full`), as a runner's samples read it too (`crate::metrics::psi_avg10`).
fn io_full(text: &str) -> Option<f64> {
    crate::metrics::psi_avg10(text, "full")
}

/// This machine's size, as its facts give it: its CPUs (threads) and memory. What a runner's own
/// admission counts what exclusive legs hold against (docs/ci.md W05-R03).
pub(crate) fn size() -> Option<kiln_ci::sched::state::Resources> {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    (threads > 0 && sys.total_memory() > 0).then(|| kiln_ci::sched::state::Resources { cpu: kiln_ci::sched::state::Cpus::whole(u64::try_from(threads).unwrap_or(u64::MAX)), mem: sys.total_memory(), ..Default::default() })
}

/// The machine: its OS, CPU, memory, the work directory's volume, virtualization and emulation.
fn machine(work_dir: &Path) -> RunnerFacts {
    use sysinfo::{Disks, System};
    let mut sys = System::new();
    sys.refresh_cpu_all();
    sys.refresh_memory();
    let threads = u32::try_from(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)).unwrap_or(1);
    let cores = System::physical_core_count().and_then(|n| u32::try_from(n).ok()).unwrap_or(threads);
    let model = sys.cpus().first().map(|c| c.brand().trim().to_owned()).filter(|b| !b.is_empty());
    let dir = work_dir.canonicalize().unwrap_or_else(|_| work_dir.to_path_buf());
    let disk = volume(&dir).unwrap_or_else(|| {
        let disks = Disks::new_with_refreshed_list();
        disks.list().iter().filter(|d| dir.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| Disk { total: d.total_space(), free: d.available_space() }).unwrap_or_default()
    });
    let (kvm, nested) = kvm();
    let arch = std::env::consts::ARCH.to_owned();
    // Whether it holds isolated agents in microVMs (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step
    // 17): one answer, which `virt.microvm` says too.
    let isolation = crate::sandbox::facts(kvm);
    RunnerFacts {
        os: std::env::consts::OS.to_owned(),
        os_version: System::os_version(),
        os_distro: cfg!(target_os = "linux").then(System::distribution_id).filter(|d| !d.is_empty()),
        kernel: System::kernel_version(),
        arch_variant: match arch.as_str() {
            "aarch64" => Some("v8".to_owned()),
            "arm" => Some("v7".to_owned()),
            _ => None,
        },
        arch,
        cpu: Cpu { model, cores, threads, flags: cpu_flags() },
        mem: mem(sys.total_memory(), free_memory(&sys), crate::os::cgroup::memory_limit()),
        disk,
        virt: Virt { kvm, hvf: false, nested, microvm: isolation.available },
        isolation: Some(isolation),
        binfmt: binfmt(),
        // Its load, for admission (W24-R19).
        work: Some({
            let p = crate::host::pressure();
            kiln_ci::facts::WorkFacts { io_full: io_pressure(), mem_full: p.mem_full, memory_level: p.memory.map(|l| l.as_str().to_owned()) }
        }),
        machine_id: crate::os::machine_id(),
        // What its work volume is made of: file system, devices, their kinds and health
        // (docs/needs.md).
        storage: crate::sense::storage(&dir),
        ..RunnerFacts::default()
    }
}

/// The memory this runner may use (W13-R01): the machine's, no more than its cgroups' limit (a
/// systemd scope's or slice's, a container's, a pod's), which the scheduler gives legs out of
/// in resource mode (W05-R03).
fn mem(total: u64, free: u64, limit: Option<u64>) -> Mem {
    let total = limit.map_or(total, |l| l.min(total));
    Mem { total, free: free.min(total) }
}

/// What a Mac can give new work: its free and purgeable pages and its inactive pages of files'
/// contents, and while its swap is in use no more than its free pages and the inactive ones beyond
/// what its compressor holds (`kiln_ci::facts::VmPages::room`; `sysinfo`'s available memory there
/// counts pages in use,
/// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32), none while its pages can't be read.
#[cfg(target_os = "macos")]
fn free_memory(_sys: &sysinfo::System) -> u64 {
    crate::os::sense::memory_pages().map_or(0, |(pages, page)| pages.room(page))
}

/// What the machine can give new work, as its system says (Linux's `MemAvailable`, Windows'
/// `ullAvailPhys`).
#[cfg(not(target_os = "macos"))]
fn free_memory(sys: &sysinfo::System) -> u64 {
    sys.available_memory()
}

/// Every fact of this runner, its probes run now. `looked`: whether something asked for them that
/// may have changed the machine (a connection, the server's ask, a folder changing), not only a
/// run's tool not found ([`crate::sense::health::Health::probed_by`]).
pub async fn gather(work_dir: &Path, declared: &Declared, looked: bool) -> RunnerFacts {
    // Tools are found where legs' steps find them (`output`), the folders only the user's login
    // shell has among them: that shell is asked first, unless it answered since its startup files
    // last changed.
    let login = crate::reach::serve::login_env().await;
    let dir = work_dir.to_path_buf();
    let mut f = crate::rt::blocking(move || machine(&dir)).await.unwrap_or_default();
    // A test build posing as a runner of another platform (`--chaos platform=`, docs/ci.md
    // W04-AC07): that platform's OS and architecture, and so the labels they give.
    if let Some(p) = super::chaos::get().and_then(|c| c.platform.as_deref()).and_then(|p| kiln_ci::plan::matrix::Platform::parse(p).ok()) {
        f.arch_variant = p.variant.clone().or_else(|| (p.fact_arch == "aarch64").then(|| "v8".to_owned()));
        (f.os, f.arch) = (p.fact_os.to_owned(), p.fact_arch.to_owned());
    }
    // Hypervisor.framework on a Mac: the kernel says whether it's supported.
    if cfg!(target_os = "macos") {
        f.virt.hvf = output("sysctl", &["-n", "kern.hv_support"]).await.is_some_and(|v| v.trim() == "1");
    }
    (f.executors, f.tools, (f.gpus, f.gpu_unavailable), f.net) = futures::join!(executors(), tools(), gpus(), net());
    f.custom = declared.facts.clone();
    let probe_search = if declared.probes.is_empty() {
        None
    } else {
        crate::rt::blocking(crate::harness::kinds::search_path).await.ok().flatten()
    };
    for (name, script) in &declared.probes {
        let script_owned = script.clone();
        let Ok((program, args)) = crate::rt::blocking(move || crate::os::default_step_shell(&script_owned)).await else { continue };
        let mut c = std::process::Command::new(program);
        apply_probe_env(&mut c, &login, probe_search.as_deref());
        c.args(args);
        if let Ok(o) = crate::proc::output(c, Duration::from_secs(30)).await
            && o.status.success()
            && let Some(v) = version_in(&format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
        {
            f.custom.insert(name.clone(), v);
        }
    }
    f.kiln = Some(crate::updates::kiln_facts().await);
    f.workspaces = Some(crate::workspace::slates::facts().await);
    f.containers = Some(crate::workspace::container::facts(f.workspaces.as_ref(), declared.container_image.as_deref()).await);
    f.probed_at = crate::util::now_unix();
    // A tool a run here couldn't find, found now: work that needs it is offered again (S6).
    // Offload `which_in` filesystem walks and health lock onto `crate::rt::blocking` off-shard.
    let tool_names: std::collections::HashSet<String> = f.tools.keys().cloned().collect();
    let _ = crate::rt::blocking(move || {
        let path = crate::harness::kinds::search_path();
        if let Ok(mut h) = crate::sense::health::runner().lock() {
            h.probed_by(&|t| tool_names.contains(t) || path.as_ref().is_some_and(|p| crate::os::which_in(t, p).is_some()), looked);
        }
    })
    .await;
    f
}

// ------------------------------------------------------------------ what asks for them again

/// A run here failed for a tool not found (`crate::sense::run`, as `crate::sense::health` reads
/// its end): what the facts say of their tools may be wrong now (one removed), so they're probed
/// again (W13-R01; goal 9).
static MISSING: std::sync::LazyLock<crate::rt::Notify> = std::sync::LazyLock::new(crate::rt::Notify::new);

/// A run here failed for a tool not found: the facts are probed again.
pub fn tool_missing() {
    MISSING.notify();
}

/// W13-R01: coalesced workload-change events; a CPU-only host never invokes a GPU probe.
static GPU_CHANGED: std::sync::LazyLock<crate::rt::Notify> = std::sync::LazyLock::new(crate::rt::Notify::new);
static GPU_PRESENT: AtomicBool = AtomicBool::new(false);

pub fn gpu_changed() {
    if GPU_PRESENT.load(Ordering::Acquire) { GPU_CHANGED.notify(); }
}

pub async fn gpu_change() { GPU_CHANGED.notified().await; }

/// A runner's facts' probes, one at a time (W13-R01): an ask that comes while one runs gives one
/// more after it, a look if any of those asks was one.
#[derive(Debug, Default)]
pub struct Probing {
    state: parking_lot::Mutex<ProbeState>,
    facts: parking_lot::Mutex<Option<RunnerFacts>>,
}

/// W13-R01: publish pending work and transfer the single publisher in one critical section.
/// Separate atomic flags allow a finishing publisher to miss an in-flight request.
#[derive(Debug, Default)]
struct ProbeState {
    busy: bool,
    again: bool,
    looked: bool,
    full: bool,
}

impl Probing {
    /// Asked for a probe (a look at the machine anew when `looked`): whether this caller runs it,
    /// none running. One running takes the ask as its next.
    pub fn take(&self, looked: bool) -> bool {
        let mut state = self.state.lock();
        state.full = true;
        state.looked |= looked;
        Self::claim(&mut state)
    }

    pub fn take_gpu(&self) -> bool { Self::claim(&mut self.state.lock()) }

    fn claim(state: &mut ProbeState) -> bool {
        if state.busy {
            // W13-R01: let a finisher contend while the next request is being published.
            #[cfg(test)]
            std::thread::yield_now();
            state.again = true;
            false
        } else {
            state.busy = true;
            true
        }
    }

    /// The local CI admission reads the same retained inventory as placement.
    pub fn sized(&self, base: Option<kiln_ci::sched::state::Resources>) -> Option<kiln_ci::sched::state::Resources> {
        base.map(|mut size| {
            if let Some(facts) = self.facts.lock().as_ref() { size.gpu = u32::try_from(facts.gpus.len()).unwrap_or(u32::MAX); }
            size
        })
    }

    /// One publisher and one retained facts value. GPU events refresh counters and live room;
    /// a full probe requested meanwhile is never lost or overwritten by an older GPU snapshot.
    pub async fn read(&self, dir: &Path, declared: &Declared, looked: bool) -> RunnerFacts {
        let previous = self.facts.lock().clone();
        let (full, looked) = self.read_kind(looked);
        let facts = if full || previous.is_none() {
            gather(dir, declared, looked).await
        } else {
            let mut facts = previous.unwrap_or_default();
            let dir = dir.to_path_buf();
            if let Ok(fresh) = crate::rt::blocking(move || machine(&dir)).await {
                (facts.mem, facts.disk, facts.work, facts.storage) = (fresh.mem, fresh.disk, fresh.work, fresh.storage);
            }
            (facts.gpus, facts.gpu_unavailable) = gpus().await;
            facts.probed_at = crate::util::now_unix();
            facts
        };
        self.remember(&facts);
        facts
    }

    fn read_kind(&self, looked: bool) -> (bool, bool) {
        let mut state = self.state.lock();
        let full = std::mem::take(&mut state.full);
        let pending_look = full && std::mem::take(&mut state.looked);
        (full, looked || pending_look)
    }

    fn remember(&self, facts: &RunnerFacts) {
        let mut retained = facts.clone();
        // Runtime observations are a drained batch, published once, not part of retained facts.
        retained.runs.clear();
        *self.facts.lock() = Some(retained);
    }

    /// The probe that ran ends: whether another is to run now (asked meanwhile, and taken here),
    /// and whether it's a look.
    pub fn done(&self) -> Option<bool> {
        let mut state = self.state.lock();
        if std::mem::take(&mut state.again) {
            Some(std::mem::take(&mut state.looked))
        } else {
            state.busy = false;
            None
        }
    }

    /// Whether the probe about to run is a look (taken once).
    pub fn looks(&self) -> bool { std::mem::take(&mut self.state.lock().looked) }

}

/// What asks for a runner's facts again as it changes (W13-R01; goal 9: it was every 10 minutes):
/// a change in a folder of the search path, where its tools are found (`crate::harness::kinds::
/// path_changed`, watched anew as the login shell's PATH changes); in kiln's own folders
/// (`~/.kiln/bin`'s Firecracker, its guest kernel); a container engine's socket made or gone (its
/// engine started or stopped: Docker's, Podman's, Colima's, `DOCKER_HOST`'s); `/dev/kvm` coming;
/// and a run failing for a tool not found.
pub struct Asks {
    own: Arc<crate::os::watch::Watched>,
    engines: Arc<crate::os::watch::Watched>,
}

impl Default for Asks {
    fn default() -> Self {
        Self::new()
    }
}

impl Asks {
    pub fn new() -> Asks {
        let home = crate::os::home_dir();
        let kiln = home.join(".kiln");
        // Firecracker's, its guest kernel and KVM: Linux's alone.
        let own_dirs = if cfg!(target_os = "linux") { vec![kiln.join("bin"), kiln.join("firecracker"), PathBuf::from("/dev")] } else { Vec::new() };
        let own = crate::os::watch::Watched::new(&own_dirs, false, &["firecracker", "vmlinux", "kvm"]);
        let (dirs, names) = engine_sockets(&home);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let engines = crate::os::watch::Watched::new(&dirs, false, &names);
        Asks { own, engines }
    }

    /// The next ask: whether it's a look at the machine anew (a folder changed), or a run's tool
    /// not found (`false`).
    pub async fn next(&self) -> bool {
        use futures::FutureExt as _;
        futures::select_biased! {
            () = MISSING.notified().fuse() => false,
            () = crate::harness::kinds::path_changed().fuse() => true,
            () = self.own.changed().fuse() => true,
            () = self.engines.changed().fuse() => true,
        }
    }

    /// The wakes its folders took (tests count an idle runner's).
    pub fn wakes(&self) -> u64 {
        self.own.wakes().saturating_add(self.engines.wakes())
    }
}

/// Where a container engine's socket is made as it starts (and goes as it stops): the folders, and
/// the sockets' names. On macOS, `/var/run` (protected from FSEvents idle storms by
/// `ROOT_STRUCTURAL_FLAGS` in `os/watch_macos.rs`), `~/.docker/run`, and `~/.colima/default` are
/// registered unconditionally so Docker Desktop, OrbStack, Rancher, Lima, and Colima hot-detection
/// all work even when installed or started after the runner boots.
fn engine_sockets(home: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute());
    let docker_host = std::env::var("DOCKER_HOST").ok();
    engine_sockets_for(home, cfg!(target_os = "macos"), cfg!(windows), xdg.as_deref(), docker_host.as_deref())
}

fn engine_sockets_for(home: &Path, is_macos: bool, is_windows: bool, xdg: Option<&Path>, docker_host: Option<&str>) -> (Vec<PathBuf>, Vec<String>) {
    if is_windows {
        return (Vec::new(), Vec::new());
    }
    let mut dirs = if is_macos {
        vec![PathBuf::from("/var/run"), home.join(".docker").join("run"), home.join(".colima").join("default")]
    } else {
        vec![PathBuf::from("/var/run"), PathBuf::from("/run"), PathBuf::from("/run/podman"), home.join(".docker").join("run"), home.join(".colima").join("default")]
    };
    let mut names = vec!["docker.sock".to_owned(), "podman.sock".to_owned()];
    if let Some(run) = xdg.filter(|p| p.is_absolute()) {
        dirs.push(run.join("podman"));
        dirs.push(run.to_path_buf());
    }
    if let Some(sock) = docker_host.and_then(|h| h.strip_prefix("unix://").map(PathBuf::from))
        && let (Some(dir), Some(name)) = (sock.parent(), sock.file_name())
    {
        dirs.push(dir.to_path_buf());
        names.push(name.to_string_lossy().into_owned());
    }
    (dirs, names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W13-R01, goal 9: facts are probed one at a time, and what asks while one runs gives one
    /// more after it, a look if any of those asks was one; a run's tool not found tells the facts'
    /// asks at once. The planted mistakes these catch: a probe asked meanwhile let go (the old
    /// `busy` flag alone), and `tool_missing` telling nothing.
    #[test]
    fn w13_r01_g9_what_asks_while_a_probe_runs_gives_one_after_it() -> anyhow::Result<()> {
        let p = Probing::default();
        assert!(p.take(true), "idle: this ask runs it");
        assert!(p.looks(), "a look");
        assert!(!p.take(false), "one running takes the next ask");
        assert!(!p.take(false));
        assert_eq!(p.done(), Some(false), "one more after it, for both asks, not a look");
        assert!(!p.take(true), "the one after it runs: this ask is its next");
        assert_eq!(p.done(), Some(true), "a look asked meanwhile is one");
        assert_eq!(p.done(), None, "nothing asked since: done");
        assert!(p.take(false) && !p.looks(), "idle again; a run's tool not found is no look");
        assert_eq!(p.done(), None);
        crate::rt::block_on(async {
            while crate::rt::timeout(Duration::from_millis(200), MISSING.notified()).await.is_ok() {}
            tool_missing();
            anyhow::ensure!(crate::rt::timeout(Duration::from_secs(5), MISSING.notified()).await.is_ok(), "a tool not found told nothing");
            Ok(())
        })
    }

    /// W05-R03: a runner in a cgroup offers what the cgroup lets it use, not the machine's.
    #[test]
    fn w05_r03_a_runner_offers_its_cgroups_memory() {
        let g = 1u64 << 30;
        assert_eq!(mem(124 * g, 49 * g, Some(40 * g)), Mem { total: 40 * g, free: 40 * g }, "a 40G scope on a 124G machine");
        assert_eq!(mem(124 * g, 30 * g, Some(40 * g)), Mem { total: 40 * g, free: 30 * g });
        assert_eq!(mem(16 * g, 8 * g, Some(40 * g)), Mem { total: 16 * g, free: 8 * g }, "a limit over the machine's");
        assert_eq!(mem(124 * g, 49 * g, None), Mem { total: 124 * g, free: 49 * g }, "no limit");
    }

    #[test]
    fn w13_r01_versions() {
        let cases = [
            ("git version 2.47.1", Some("2.47.1")),
            ("go version go1.22.3 linux/amd64", Some("1.22.3")),
            ("v20.11.0\n", Some("20.11.0")),
            ("Python 3.12.4", Some("3.12.4")),
            ("openjdk version \"21.0.2\" 2024-01-16", Some("21.0.2")),
            ("github.com/docker/buildx v0.12.1 542e5d8", Some("0.12.1")),
            ("cargo 1.83.0 (5ffbef321 2024-10-29)", Some("1.83.0")),
            ("Firecracker v1.7.0\n", Some("1.7.0")),
            ("x86_64 nothing here", None),
        ];
        for (text, want) in cases {
            assert_eq!(version_in(text).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn w13_r02_declared() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.toml");
        std::fs::write(&path, "[server]\nhttp_addr = \"0.0.0.0:1\"\n\n[agent.facts]\nlocation = \"rack-2\"\n\n[agent.probes]\ncuda = \"nvcc --version\"\n")?;
        let d = Declared::from_file(&path);
        assert_eq!((d.facts.get("location").map(String::as_str), d.probes.get("cuda").map(String::as_str)), (Some("rack-2"), Some("nvcc --version")));
        assert_eq!(d.max_agent_sessions, None);
        assert_eq!(Declared::from_file(&dir.path().join("none.toml")), Declared::default());
        // Beside them, how many agent sessions it has at work at once (docs/agents.md).
        std::fs::write(&path, "[agent]\nmax_agent_sessions = 128\n\n[agent.facts]\nlocation = \"rack-2\"\n")?;
        let d = Declared::from_file(&path);
        assert_eq!((d.max_agent_sessions, d.facts.get("location").map(String::as_str)), (Some(128), Some("rack-2")));
        // Blocker #2: `[agent] auto_recover = false` must parse cleanly alongside every other
        // `[agent]` field without triggering `deny_unknown_fields` and wiping runner config.
        std::fs::write(
            &path,
            "[agent]\nauto_recover = false\ncache_max = \"20G\"\nmax_agent_sessions = 64\ncontainer_image = \"ghcr.io/org/agents:1\"\n\n[agent.facts]\nlocation = \"rack-3\"\n\n[agent.probes]\ncuda = \"nvcc --version\"\n",
        )?;
        let d = Declared::from_file(&path);
        assert_eq!(d.auto_recover, Some(false));
        assert_eq!(d.cache_max.as_deref(), Some("20G"));
        assert_eq!(d.max_agent_sessions, Some(64));
        assert_eq!(d.container_image.as_deref(), Some("ghcr.io/org/agents:1"));
        assert_eq!(d.facts.get("location").map(String::as_str), Some("rack-3"));
        assert_eq!(d.probes.get("cuda").map(String::as_str), Some("nvcc --version"));
        assert_eq!(Declared::auto_recover_from_file(&path), Some(Some(false)));
        // Half-written/unparseable TOML returns None so live Ev::Config keeps prior value.
        std::fs::write(&path, "[agent\nauto_recover = ")?;
        assert_eq!(Declared::auto_recover_from_file(&path), None);
        Ok(())
    }

    /// W24-R19: the I/O pressure a runner reports is PSI's `full avg10`.
    #[test]
    fn w24_r19_io_pressure() {
        let psi = "some avg10=12.50 avg60=8.00 avg300=2.10 total=123456\nfull avg10=7.25 avg60=3.00 avg300=1.00 total=65432\n";
        assert_eq!(io_full(psi), Some(7.25));
        assert_eq!(io_full("some avg10=1.00 avg60=0.00 avg300=0.00 total=1\n"), None, "a kernel without `full`");
        assert_eq!(io_full("full avg10=nan avg60=0.00\n"), None);
        assert_eq!(io_full(""), None);
        if cfg!(target_os = "linux") && std::path::Path::new("/proc/pressure/io").exists() {
            assert!(io_pressure().is_some_and(|p| (0.0..=100.0).contains(&p)), "{:?}", io_pressure());
        }
    }

    /// AD-3: runner `TOOLS` probe includes modern polyglot tools and parses each tool's version.
    #[test]
    fn ad3_polyglot_tools_probed_and_parsed() {
        let required = ["pnpm", "yarn", "bun", "uv", "cmake", "meson", "zig", "gradle", "mvn", "swift", "mise", "sccache"];
        for tool in required {
            assert!(TOOLS.iter().any(|(name, _, _)| *name == tool), "TOOLS missing polyglot tool `{tool}`");
        }
        assert!(!TOOLS.iter().any(|(name, _, _)| *name == "shards"), "carried Shards belongs in executors[\"shards\"], not external PATH TOOLS");
        let samples = [
            ("9.12.0\n", Some("9.12.0")),
            ("4.5.0\n", Some("4.5.0")),
            ("1.1.34\n", Some("1.1.34")),
            ("uv 0.5.1 (abc1234 2024-11-12)", Some("0.5.1")),
            ("cmake version 3.30.5\n", Some("3.30.5")),
            ("1.6.0\n", Some("1.6.0")),
            ("0.13.0\n", Some("0.13.0")),
            ("------------------------------------------------------------\nGradle 8.10.2\n", Some("8.10.2")),
            ("Apache Maven 3.9.9 (8e8579a8e76da9a9791171968b5f5b8c169c421c)", Some("3.9.9")),
            ("Apple Swift version 6.0.2 (swiftlang-6.0.2)", Some("6.0.2")),
            ("2024.11.5 macos-arm64 (2024-11-15)", Some("2024.11.5")),
            ("sccache 0.8.2\n", Some("0.8.2")),
        ];
        for (text, want) in samples {
            assert_eq!(version_in(text).as_deref(), want, "{text}");
        }
    }
}

#[cfg(test)]
mod gpu_port_tests {
    use super::*;
    #[test]
    fn w13_r01_native_gpu_facts_keep_identity_and_partial_counter_failure() -> Result<(), String> {
        let inventory = vec![kiln_gpu::Gpu { vendor: kiln_gpu::Vendor::Nvidia, model: "A100".into(), memory_total_bytes: 80 << 30, identity: kiln_gpu::Identity::Pci(kiln_gpu::PciAddress::parse("0000:01:00.0").ok_or("expected test value")?), driver_version: "550.54".into() }];
        let cards = gpu_facts(&inventory, &[kiln_gpu::Load { busy_percent: Err(kiln_gpu::Unread::Unsupported), memory_used_bytes: Ok(12 << 30) }]);
        let a = cards.first().ok_or("expected test value")?;
        assert_eq!(a.busy_per_mille, None);
        assert_eq!(a.memory_used, Some(12 << 30));
        assert_eq!(a.id.as_deref(), Some("0000:01:00.0"));
        let missing = gpu_facts(&inventory, &[]);
        assert_eq!(missing.first().ok_or("expected test value")?.memory, 80 << 30);
        assert_eq!(missing.first().ok_or("expected test value")?.memory_used, None);
        Ok(())
    }

    #[test]
    fn w13_r01_apple_facts_keep_full_registry_id_and_native_memory_budget() -> Result<(), String> {
        let inventory = vec![kiln_gpu::Gpu { vendor: kiln_gpu::Vendor::Apple, model: "Apple GPU".into(), memory_total_bytes: 80 << 30, identity: kiln_gpu::Identity::Metal(u64::MAX), driver_version: "Darwin".into() }];
        let cards = gpu_facts(&inventory, &[kiln_gpu::Load { busy_percent: Err(kiln_gpu::Unread::NoSample), memory_used_bytes: Ok(96 << 30) }]);
        let card = cards.first().ok_or("expected Apple facts")?;
        assert_eq!(card.vendor, "apple");
        assert_eq!(card.id.as_deref(), Some("metal:18446744073709551615"));
        assert_eq!(card.memory, 80 << 30, "Metal's working-set budget is not host RAM");
        assert_eq!(card.memory_used, Some(96 << 30), "retain the actual allocation even above its budget");
        assert_eq!(card.busy_per_mille, None, "a zero-tick window is not idle");
        Ok(())
    }
}

#[cfg(test)]
mod gpu_events_tests {
    use super::*;
    #[test]
    fn w13_r01_gpu_events_and_full_probe_share_one_publisher() -> Result<(), String> {
        let p = Probing::default();
        assert!(p.take_gpu());
        assert!(!p.state.lock().full);
        assert!(!p.take(true)); // A full read arriving during GPU I/O is retained.
        assert!(p.state.lock().full);
        assert_eq!(p.done(), Some(true));
        assert_eq!(p.done(), None);
        *p.facts.lock() = Some(RunnerFacts { gpus: vec![Gpu::default(); 2], ..RunnerFacts::default() });
        let base = kiln_ci::sched::state::Resources { cpu: kiln_ci::sched::state::Cpus::whole(8), ..Default::default() };
        assert_eq!(p.sized(Some(base)).ok_or("expected test value")?.gpu, 2);
        assert_eq!(p.sized(Some(base)).ok_or("expected test value")?.cpu, base.cpu);
        let facts = RunnerFacts { runs: vec![kiln_ci::runtime::Observation::default()], ..RunnerFacts::default() };
        p.remember(&facts);
        assert_eq!(facts.runs.len(), 1);
        assert!(p.facts.lock().as_ref().ok_or("expected test value")?.runs.is_empty(), "GPU refreshes must not train the same observation twice");
        Ok(())
    }
}

#[cfg(test)]
mod gpu_publisher_handoff_tests {
    use super::*;

    #[test]
    fn w13_r01_gpu_publisher_keeps_a_look_requested_before_its_read() {
        let p = Probing::default();
        assert!(p.take_gpu());
        let looked = p.looks();
        assert!(!p.take(true));
        assert_eq!(p.read_kind(looked), (true, true), "the full read must include the pending look, even when the GPU worker started first");
    }

    #[test]
    fn w13_r01_gpu_publisher_never_strands_a_request_at_handoff() {
        use std::sync::{Barrier, atomic::AtomicBool};
        let p = Probing::default();
        let barrier = Barrier::new(3);
        let claimed = AtomicBool::new(false);
        let continued = AtomicBool::new(false);
        let rounds = 20_000;
        let mut wrong = 0;
        std::thread::scope(|scope| {
            let (shared, latch, claimed_out, continued_out) = (&p, &barrier, &claimed, &continued);
            scope.spawn(move || {
                for _ in 0..rounds {
                    latch.wait();
                    claimed_out.store(shared.take(true), Ordering::SeqCst);
                    latch.wait();
                }
            });
            scope.spawn(move || {
                for _ in 0..rounds {
                    latch.wait();
                    continued_out.store(shared.done().is_some(), Ordering::SeqCst);
                    latch.wait();
                }
            });
            for _ in 0..rounds {
                if !p.take(false) { wrong += 1; }
                let _ = p.read_kind(p.looks());
                barrier.wait();
                barrier.wait();
                if usize::from(claimed.load(Ordering::SeqCst)) + usize::from(continued.load(Ordering::SeqCst)) != 1 { wrong += 1; }
                // One active read and at most one coalesced request: two finishes drain both.
                let _ = p.done();
                let _ = p.done();
            }
        });
        assert_eq!(wrong, 0, "exactly one publisher must own the request after its predecessor finishes");
    }

    /// macOS watches `/var/run` (guarded against idle wake storms by `ROOT_STRUCTURAL_FLAGS`),
    /// `~/.docker/run`, and `~/.colima/default` unconditionally so OrbStack/Rancher/Lima/Colima
    /// hot-detection works even before those dirs exist on disk.
    #[test]
    fn macos_engine_sockets_watches_var_run_docker_and_colima_unconditionally() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let docker_run = home.path().join(".docker").join("run");
        let colima = home.path().join(".colima").join("default");

        let (dirs_default, names_default) = engine_sockets_for(home.path(), true, false, None, None);
        anyhow::ensure!(dirs_default.contains(&PathBuf::from("/var/run")), "macOS should watch /var/run for OrbStack/Rancher/Docker symlink: {dirs_default:?}");
        anyhow::ensure!(dirs_default.contains(&docker_run), "macOS should watch ~/.docker/run unconditionally: {dirs_default:?}");
        anyhow::ensure!(dirs_default.contains(&colima), "macOS should watch ~/.colima/default unconditionally: {dirs_default:?}");
        anyhow::ensure!(names_default.iter().any(|n| n == "docker.sock"));

        let (dirs_explicit, names_explicit) = engine_sockets_for(home.path(), true, false, None, Some("unix:///custom/dir/custom.sock"));
        anyhow::ensure!(dirs_explicit.contains(&PathBuf::from("/custom/dir")));
        anyhow::ensure!(names_explicit.iter().any(|n| n == "custom.sock"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn w13_r01_probe_output_passes_login_env_and_uses_neutral_cwd() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let shim = dir.path().join("fake-cargo");
        std::fs::write(
            &shim,
            "#!/bin/sh\nif [ \"$PROBE_RUSTUP_HOME_TEST\" != \"/expected/rustup\" ]; then echo missing login var >&2; exit 1; fi\nif [ \"$HOME\" = \"/wrong/login/home\" ]; then echo overwrote runner HOME >&2; exit 1; fi\nif [ -n \"$KILN_LEAKED_TEST\" ] || [ -n \"$kiln_lower_test\" ] || [ -n \"$KILN_PROBE_UNSET_VAR\" ]; then echo leaked KILN var >&2; exit 1; fi\nprintf 'cargo 1.85.0 cwd=%s\\n' \"$PWD\"\n",
        )?;
        let mut perms = std::fs::metadata(&shim)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&shim, perms)?;

        let login = vec![
            ("KILN_PROBE_UNSET_VAR".to_owned(), "bad-kiln-prefix".to_owned()),
            ("KILN".to_owned(), "1".to_owned()),
            ("kiln".to_owned(), "1".to_owned()),
            ("TMPDIR".to_owned(), "/wrong/login/tmp".to_owned()),
            ("PROBE_RUSTUP_HOME_TEST".to_owned(), "/expected/rustup".to_owned()),
            ("HOME".to_owned(), "/wrong/login/home".to_owned()),
            ("KILN_LEAKED_TEST".to_owned(), "secret".to_owned()),
            ("kiln_lower_test".to_owned(), "secret".to_owned()),
            ("PATH".to_owned(), "/wrong/login/path".to_owned()),
        ];
        let search = std::ffi::OsString::from(dir.path());
        // Direct Command inspection: inherited KILN / KILN_* is removed, existing runner env is preserved,
        // missing login_env vars are applied, and PATH uses search_path.
        let mut inspect_cmd = std::process::Command::new(&shim);
        apply_probe_env(&mut inspect_cmd, &login, Some(search.as_os_str()));
        let envs: std::collections::BTreeMap<std::ffi::OsString, Option<std::ffi::OsString>> = inspect_cmd.get_envs().map(|(k, v)| (k.to_os_string(), v.map(std::ffi::OsStr::to_os_string))).collect();
        assert_eq!(envs.get(std::ffi::OsStr::new("PROBE_RUSTUP_HOME_TEST")), Some(&Some(std::ffi::OsString::from("/expected/rustup"))));
        assert_eq!(envs.get(std::ffi::OsStr::new("PATH")), Some(&Some(search.clone())));
        assert!(!envs.contains_key(std::ffi::OsStr::new("HOME")), "must not overwrite existing runner HOME");
        assert!(!envs.contains_key(std::ffi::OsStr::new("TMPDIR")), "must not inject TMPDIR from login_env");
        assert!(!envs.contains_key(std::ffi::OsStr::new("KILN")), "must not inject bare KILN from login_env");
        assert!(!envs.contains_key(std::ffi::OsStr::new("kiln")), "must not inject bare kiln from login_env");
        assert!(!envs.contains_key(std::ffi::OsStr::new("KILN_PROBE_UNSET_VAR")));
        assert!(!envs.contains_key(std::ffi::OsStr::new("kiln_lower_test")));
        for (k, _) in std::env::vars_os() {
            let upper = k.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("KILN_") || upper == "KILN" {
                assert_eq!(envs.get(&k), Some(&None), "inherited KILN var {k:?} must be explicitly removed");
            }
        }
        let shim_c = shim.clone();
        let out = crate::rt::block_on(async move { Ok(output_with(&shim_c, &["--version"], &login, Some(search.as_os_str()), "cargo").await) })?
            .ok_or_else(|| anyhow::anyhow!("probe output_with should pass missing login_env vars without overwriting runner env or leaking KILN_*"))?;
        assert_eq!(version_in(&out).as_deref(), Some("1.85.0"), "{out}");
        let expected_tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let got_cwd = out.split("cwd=").nth(1).map(str::trim).unwrap_or_default();
        let got_canon = std::fs::canonicalize(got_cwd).unwrap_or_else(|_| PathBuf::from(got_cwd));
        assert_eq!(got_canon, expected_tmp, "tool probe must run in neutral temp_dir, got {got_cwd:?}");
        Ok(())
    }
}
