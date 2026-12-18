//! What a runner reports about itself (docs/ci.md W13-R01, W13-R02): the facts routing rules
//! and requirements are decided over (W05-R22). Sent by runners as JSON in `AgentMsg::Facts`;
//! every field is optional or defaulted so runners and servers of different versions agree.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct RunnerFacts {
    /// `linux`, `macos`, `windows`, … (lower case, Rust's `std::env::consts::OS` spelling).
    pub os: String,
    pub os_version: Option<String>,
    /// e.g. `ubuntu`, `arch`, `debian`, from `/etc/os-release`'s `ID`.
    pub os_distro: Option<String>,
    pub kernel: Option<String>,
    /// `x86_64`, `aarch64`, … (Rust's `std::env::consts::ARCH` spelling).
    pub arch: String,
    /// e.g. `v8` for arm64, `v7` for arm.
    pub arch_variant: Option<String>,
    pub cpu: Cpu,
    pub mem: Mem,
    /// The volume holding the runner's work directory.
    pub disk: Disk,
    pub gpus: Vec<Gpu>,
    /// Why no native GPU counters can be read on this host, as the retained provider reports it.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_unavailable: Option<String>,
    pub virt: Virt,
    /// Executors that work right now, each with its version and details.
    pub executors: BTreeMap<String, Executor>,
    /// Platforms registered for QEMU user emulation (`linux/arm64`, …).
    pub binfmt: Vec<String>,
    /// Tools found on `PATH`, name → version.
    pub tools: BTreeMap<String, String>,
    pub net: Net,
    /// Facts an administrator declared, and the results of declared probes (W13-R02).
    pub custom: BTreeMap<String, String>,
    /// When the facts were gathered (unix seconds).
    pub probed_at: i64,
    /// The kiln the runner runs (kiln's `fleet`).
    pub kiln: Option<KilnFacts>,
    /// Whether its agents can have workspaces of their own (Slates volumes), and why not.
    pub workspaces: Option<Workspaces>,
    /// Whether it can run microVMs now, on what, and why not (kiln plan
    /// 01a1cd8e862e7169a074db3d5fa33f3d step 17): [`Virt::microvm`] is its `available`. Absent from a
    /// runner from before it.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isolation: Option<Isolation>,
    /// Whether it can run agents in containers of their own on their workspaces' Slates volumes, through which
    /// engine, and why not (docs/agentic.md W9; Slates' A-520). Absent from a runner from before it.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub containers: Option<ContainerFacts>,
    /// What W24's work needs to know of the machine (docs/ci.md W24, `RunnerFacts.work`).
    pub work: Option<WorkFacts>,
    /// The machine itself: a hash of the id its OS keeps for it (W13-R01). The server keeps it with
    /// the runner's name, so another machine joining with the same host name isn't taken for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// What the work directory's volume is made of: its file system and the devices under it,
    /// each with its type, interconnect and health (docs/needs.md, W13-R01). Probed with the
    /// other facts; the counters that change (throughput, latency, errors) are measured when a
    /// decision needs them, not reported here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
    /// Runs that finished on it since it last said (docs/needs.md): sent when one finishes, kept
    /// by the server for the learned run-time model ([`crate::runtime`]), and not kept with the
    /// facts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<crate::runtime::Observation>,
    /// What its own end of its link to the server negotiated (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 34):
    /// said with the facts it sends as it connects, kept by the server with that connection, and not kept with the
    /// facts. None from a runner from before it, and in a probe's report.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<Negotiated>,
}

/// What one end of a TLS 1.3 connection negotiated: its cipher suite and key exchange group, as rustls
/// names them (`TLS13_AES_256_GCM_SHA384`, `secp384r1MLKEM1024`), or by their IANA code where rustls names
/// none (`0x1303`). kiln's one type for it: a runner's link to the server (`RunnerFacts::link`), a reach
/// link's `secured`, and both ends of the link a sandboxed run's stdio rides (`kiln_seams::sandbox::Link`,
/// a session's `AgentLink`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Negotiated {
    pub suite: String,
    pub group: String,
}

/// The work directory's file system and the devices it is on, as found without privilege
/// (docs/needs.md; W13-R01).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Storage {
    /// Its type as the OS names it (`ext4`, `btrfs`, `xfs`, `apfs`, `NTFS`, `nfs4`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<String>,
    /// Where it is mounted (`/`, `/System/Volumes/Data`, `C:\`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount: Option<String>,
    /// What it is mounted from (`/dev/nvme0n1p3`, `/dev/disk3s5`, `server:/export`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// A file system served over the network (NFS, SMB, Ceph, a FUSE file system): no local
    /// device under it.
    pub network: bool,
    /// The physical devices under it (several for btrfs or md over many, a mirror, a stripe).
    pub devices: Vec<StorageDevice>,
}

/// What kind of device holds data, by what it is attached through, not its medium flag alone (a
/// virtio disk says it rotates; a disk image says it is solid state).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    /// NVMe over PCI Express (or Apple's fabric).
    Nvme,
    /// Solid state on another local bus (SATA, SAS, USB, eMMC).
    Ssd,
    /// Rotating media.
    Hdd,
    /// Over the network (NVMe over TCP, RDMA or FC; iSCSI; NBD; Ceph RBD).
    Network,
    /// A hypervisor's or a file's (virtio, Xen, Hyper-V, VMware, a loop device, a disk image).
    Virtual,
    /// Memory (`tmpfs`, `zram`, a RAM disk).
    Ram,
    /// What its OS doesn't say.
    #[default]
    #[serde(other)]
    Unknown,
}

/// One device under the work volume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct StorageDevice {
    /// Its name on its OS (`nvme0n1`, `disk0`, `PhysicalDrive0`).
    pub name: String,
    pub kind: DeviceKind,
    /// What it is attached through (`pcie`, `tcp`, `rdma`, `sata`, `sas`, `usb`, `virtio`,
    /// `Apple Fabric`, `PCI-Express`, `NVMe`, …), as its OS names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interconnect: Option<String>,
    /// What its driver declares (Linux `queue/rotational`, macOS `Medium Type`, Windows
    /// `IncursSeekPenalty`): reported, and weighed only with the interconnect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotational: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// `internal` or `external` (macOS's `Physical Interconnect Location`; a disk image's `file`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Its own account of its health, where an unprivileged reader can have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<DeviceHealth>,
}

/// A device's health as it reports it: NVMe's SMART / Health Information log page (NVMe Base
/// Specification §5.16.1.3), read through macOS's NVMeSMARTLib or Windows' protocol-specific
/// storage query, both unprivileged; or the OS's own verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct DeviceHealth {
    /// NVMe's critical warning bits (spare below threshold, temperature, reliability degraded,
    /// read-only, volatile backup failed); 0 when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub critical_warning: Option<u8>,
    /// Spare capacity left, percent, and the threshold the device warns below.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_spare: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_spare_threshold: Option<u8>,
    /// The vendor's estimate of its life used, percent (may pass 100).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentage_used: Option<u8>,
    /// Unrecovered data integrity errors over its life.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_errors: Option<u64>,
    /// Error information log entries over its life.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_log_entries: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_on_hours: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsafe_shutdowns: Option<u64>,
    /// Its composite temperature, kelvin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_k: Option<u16>,
    /// The OS's verdict where it gives one (Windows' `HealthStatus`: `healthy`, `warning`,
    /// `unhealthy`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl DeviceHealth {
    /// NVMe's SMART / Health Information log page (512 bytes, little-endian; NVMe Base
    /// Specification §5.16.1.3): byte 0 critical warning, 1-2 composite temperature (K), 3
    /// available spare, 4 its threshold, 5 percentage used, 128 power-on hours, 144 unsafe
    /// shutdowns, 160 media errors, 176 error log entries (each a 128-bit count, read to 64).
    pub fn of_nvme_log(page: &[u8]) -> Option<DeviceHealth> {
        let b = |i: usize| page.get(i).copied();
        let u64_at = |i: usize| page.get(i..i + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes);
        let temp = page.get(1..3).and_then(|s| s.try_into().ok()).map(u16::from_le_bytes).filter(|t| *t > 0);
        page.get(511)?;
        Some(DeviceHealth {
            critical_warning: b(0),
            temperature_k: temp,
            available_spare: b(3),
            available_spare_threshold: b(4),
            percentage_used: b(5),
            power_on_hours: u64_at(128),
            unsafe_shutdowns: u64_at(144),
            media_errors: u64_at(160),
            error_log_entries: u64_at(176),
            status: None,
        })
    }
}

/// The machine as W24's work sees it: its load now (admission, W24-R19). The work volume's free
/// disk is [`RunnerFacts::disk`]'s. Probed with the other facts, and said again as each run on
/// the runner ends (with [`RunnerFacts::runs`]): on change, never on a timer (docs/needs.md).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct WorkFacts {
    /// The share of time in which all the machine's non-idle tasks were stalled on I/O at once, in
    /// percent: Linux's pressure stall information, `/proc/pressure/io`'s `full`. Probed, its
    /// 10-second average; said as a run ends, the exact share over the interval since the run event
    /// before. `None` where the system doesn't report it.
    pub io_full: Option<f64>,
    /// The same of memory: the share in which all of them were stalled on memory at once
    /// (`/proc/pressure/memory`'s `full`), in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_full: Option<f64>,
    /// macOS's memory pressure level (`normal`, `warn`, `critical`); it keeps no stall times.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_level: Option<String>,
}

/// Isolated agents on a machine (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17; kiln's
/// docs/isolation.md): each harness in a microVM of its own, a member of an Agentfile's image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(rename = "IsolationFacts"))]
#[serde(default)]
pub struct Isolation {
    /// It can run microVMs now: its kiln carries their runtime, and the machine has a hypervisor it
    /// can use. A session that asks for a microVM is placed and admitted only where this holds
    /// ([`Virt::microvm`] says the same).
    pub available: bool,
    /// The hypervisor its microVMs run on (`KVM`, `Hypervisor.framework`, `WHP`), where known.
    pub hypervisor: Option<String>,
    /// Why it can't run microVMs now.
    pub why_not: Option<String>,
    /// Retired (the person's decision of 2026-11-23: each session chooses its engine, and a runner
    /// has none): how a runner from before ran new agent sessions, as its owner set it (`host`,
    /// `microvm` or `container`). kiln neither sets nor reads it. A runner from before still says
    /// it, so any word is taken, and the server drops it from the facts it keeps.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Whether its Hex node lists the class its image VMs run as (Hex's `shards-image`; kiln plan
    /// 01a1dd2e…, P2.2 and P2.4), as its runner read it from its node: a session that needs a
    /// microVM is placed only where it's listed. Absent from a runner holding no microVMs through
    /// Hex, and one from before it.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_class: Option<NodeImageClass>,
}

/// Whether a runner's Hex node lists the class its image VMs run as (Hex's `shards-image`; kiln
/// plan 01a1dd2e…, P2.2 and P2.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum NodeImageClass {
    /// Its node lists it: Shards' check of its host says it runs microVMs.
    Listed,
    /// Its node lists none, `why` in Hex's words: Shards' check of its host, or its node's image
    /// boot unconfigured (Hex's `ImageClass::serves`).
    Unlisted { why: String },
}

/// How an agent session runs (the person's decision of 2026-11-23: each session's choice, never its
/// runner's): as a process of its machine's host, the default, or in a Shards microVM of its own,
/// through Hex, where it asks for one. An agent definition says its sessions'.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(rename = "RunnerEngine"))]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// A process of its machine's, with no microVM.
    Host,
    /// A Shards microVM of its own, through Hex.
    Microvm,
    /// An OCI container of its own, through the machine's container engine, its workspace's Slates volume bound into it
    /// (docs/agentic.md W9; [`ContainerFacts`]). Only ever its owner's choice: never what a runner holds by default.
    Container,
}

impl Engine {
    /// Its name, as the API and the facts say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Engine::Host => "host",
            Engine::Microvm => "microvm",
            Engine::Container => "container",
        }
    }
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Agents' workspaces of their own on a machine: Slates volumes over their folders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Workspaces {
    /// Agents here can have them.
    pub available: bool,
    /// The Slates kiln links (`slates <commit>`: the revision it vendors), whose anchor and daemon are
    /// kiln's own executable.
    pub slates: Option<String>,
    /// How a volume is mounted here: `fuse` (Linux) or `nfs` (macOS).
    pub mount: Option<String>,
    /// Its Slates instance answers now.
    pub running: bool,
    /// Why agents here can't have them.
    pub why_not: Option<String>,
    /// What this machine lacks to give agents workspaces of their own, typed (`why_not` says it in words): what a start
    /// here is refused for, since every agent on a machine's host works in a volume of its own (docs/agentic.md W2).
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<WorkspaceMissing>,
}

/// What a machine lacks to give agents workspaces of their own ([`Workspaces::missing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMissing {
    /// `fusermount3` (Linux: the OS's fuse3 package ships it).
    Fusermount3,
    /// `/dev/fuse`, or its user's right to read and write it (Linux).
    FuseDevice,
    /// WinFsp (Windows: winfsp.dev).
    #[serde(rename = "winfsp")]
    WinFsp,
    /// `mount_nfs` on the PATH (a BSD).
    MountNfs,
    /// A mount Slates offers here that kiln makes.
    Mount,
    /// Workspaces kept by this kiln (one that keeps none).
    Workspaces,
    /// A kiln new enough for workspaces (its runner's is older).
    KilnUpgrade,
    /// Its machine's word on them (it hasn't said yet).
    Facts,
    /// A name for what it lacks: a runner from before kiln typed it said it in words alone (`why_not`).
    Unnamed,
}

/// Agents' containers on a machine (docs/agentic.md W9; Slates' A-520): each agent in a container of its own, its
/// workspace's Slates volume bound into it from the machine's mount. Its runner asks its engine through Slates' library
/// (`container_engine::engine_profile`), which judges the engine's profile, never kiln.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct ContainerFacts {
    /// Agents here can run in containers: it has workspaces, a container engine answers, Slates holds evidence for its
    /// profile, and kiln can run a container under that profile.
    pub available: bool,
    /// The engine's command line, by its full path (`docker`, else `podman`).
    pub program: Option<String>,
    /// The engine Slates' profile names: `docker-desktop`, `docker-engine` or `podman`.
    pub engine: Option<String>,
    /// The endpoint its command line reaches, as it names it (`local` for podman's own).
    pub endpoint: Option<String>,
    /// The engine's version, as it states it.
    pub version: Option<String>,
    /// The image its agents run in, as its administrator declared it (`[agent] container_image`).
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Why agents here can't run in containers, in words (Slates' own where Slates refused).
    pub why_not: Option<String>,
    /// What this machine lacks to run agents in containers, typed (`why_not` says it in words).
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<ContainerMissing>,
}

/// What a machine lacks to run agents in containers ([`ContainerFacts::missing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ContainerMissing {
    /// Workspaces of its own (a container binds its agent's volume: [`Workspaces::missing`] says what that lacks).
    Workspaces,
    /// A container engine that answers: `docker` or `podman` on the PATH, its daemon up.
    Engine,
    /// An engine whose profile Slates holds evidence for (Slates refused it, or its engine didn't answer Slates).
    Profile,
    /// Its workspaces mounted shared with other users, as a rootful Linux engine's containers need: kiln doesn't mount
    /// them so yet.
    SharedMount,
    /// A platform where a host mount is bound into a container at all (Windows: Slates asks no engine there).
    Platform,
    /// An image for its agents' containers, declared by its administrator (`[agent] container_image`).
    Image,
}

/// The kiln a runner runs, and where kiln's source is on its machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct KilnFacts {
    /// The commit it was built from; empty for a local build that knows none.
    pub commit: String,
    /// The start of its binary's SHA-256.
    pub build: String,
    pub version: String,
    /// The platform it was built for (`x86_64-unknown-linux-musl`, …).
    pub target: String,
    /// A checkout of kiln on the machine.
    pub checkout: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Cpu {
    pub model: Option<String>,
    pub cores: u32,
    pub threads: u32,
    /// Feature flags (`avx2`, `avx512f`, `sve`, …).
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Mem {
    pub total: u64,
    pub free: u64,
}

/// A macOS host's pages as `host_statistics64(HOST_VM_INFO64)` counts them (`mach/vm_statistics.h`'s
/// `vm_statistics64`), its room for new work read from them (kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 32: the balancer places by that room). XNU answers that call,
/// to a process that isn't Apple's, from one copy every such process shares, fresh for the first 2 to
/// 10 calls of each second (`rate_limit_host_statistics`, osfmk/kern/host.c, xnu-12377.121.6): the
/// counts XNU also keeps live (`free`; `swapins` where `swapins_live`) are read live, and the rest
/// say which copy they're of and how long it had been the host's answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmPages {
    /// `free_count`: free pages, the speculative ones among them (`vm_statistics.h`; `vm_stat`
    /// prints those apart), read live (`vm.page_free_count` and `vm.page_speculative_count`, the
    /// counters `free_count` is their sum of).
    pub free: u64,
    /// `active_count`: pages in use, never room. XNU's `AVAILABLE_NON_COMPRESSED_MEMORY` counts them
    /// with the free and inactive ones, and so does `sysinfo`'s available memory: by it a Mac with
    /// 62.0 of 62.5 GB of swap in use read 25 GB free (2026-11-13).
    pub active: u64,
    /// `inactive_count`: pages not used of late, the first taken when memory runs short.
    pub inactive: u64,
    /// `compressor_page_count`: the pages holding what the compressor pressed small, memory in use
    /// that didn't fit.
    pub compressor: u64,
    /// `external_page_count`: the pages holding files' contents (`vm_stat`'s "File-backed pages",
    /// Activity Monitor's cached files), active or inactive: an inactive one the kernel drops for new
    /// work at no process's cost.
    pub file_backed: u64,
    /// `purgeable_count`: the pages of memory its owners marked purgeable, which the kernel discards
    /// for new work at once.
    pub purgeable: u64,
    /// `swapins`: pages swapped in from the compressor's swap files since the host started, what its
    /// pace reads its swap-ins a second from (docs/needs.md, "Swap").
    pub swapins: u64,
    /// `swapins` is the host's live count (`vm.compressor.swapper.swapins_total`, the counter
    /// `HOST_VM_INFO64`'s is read from), not the copy's: a host before macOS 26.4 keeps no such sysctl.
    pub swapins_live: bool,
    /// Swap in use, in bytes (`vm.swapusage`'s `xsu_used`, read live), none when it couldn't be read:
    /// whether what the compressor holds has needed the disk ([`Self::room`]).
    pub swap_used: Option<u64>,
    /// Which copy of XNU's the other counts are of (two readings of one copy say the same): a count a
    /// copy said before says nothing of the time since, which is why a rate is never read from it.
    pub copy: u64,
    /// How long, at least, that copy had already been XNU's answer when it was read: zero for one first
    /// seen at this reading, and at most XNU's one-second window.
    pub copy_age: std::time::Duration,
}

impl VmPages {
    /// What the host can give new work, in bytes (`page`: the size of the pages it counts,
    /// `host_page_size`): what the kernel frees for it without compressing or swapping any process's
    /// memory. Its free pages, its purgeable ones, and its inactive pages holding files' contents,
    /// which it drops (as many of its inactive pages as hold files, at most: its counts don't say
    /// which inactive pages those are). Not its pages in use, nor the inactive ones of processes'
    /// memory: the kernel frees those only by compressing them, each into part of a page, at a cost to
    /// the processes that use them again. Linux's `MemAvailable` counts a Linux host's the same way:
    /// its free memory and the cache it can drop.
    ///
    /// While its swap is in use, no more than its free pages and its inactive pages beyond as many as
    /// its compressor holds. The compressor holds memory in use that didn't fit, and inactive pages are
    /// what makes room for it as it's used again: only those beyond it are room, and a host whose
    /// compressor holds more reads its free pages alone. The kernel's own words miss this: its
    /// available memory counts pages in use, and its pressure level read normal on Macs with 37 and
    /// 10.7 GB of swap in use (the recorded hosts in this module's tests; ROOT, 2026-11-13). Swap that
    /// couldn't be read counts as in use.
    ///
    /// With that bound alone, a 64 GiB Mac with no swap in use, none used in the 27 days since it
    /// started, read its free pages, 0.2 GB, and was refused every command that asked for memory
    /// (2026-12-17): its compressor held 55 GB of memory in 27 GB, more pages than were inactive,
    /// though 9.1 GB of its pages held files. Its free and inactive pages together, the reading
    /// before 2026-11-13, said 37 GB were free when a Mac's memory ran out (2026-11-05).
    pub fn room(&self, page: u64) -> u64 {
        let dropped = self.free.saturating_add(self.purgeable).saturating_add(self.inactive.min(self.file_backed));
        let pages = if self.swap_used == Some(0) { dropped } else { dropped.min(self.free.saturating_add(self.inactive.saturating_sub(self.compressor))) };
        pages.saturating_mul(page)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Disk {
    pub total: u64,
    pub free: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Gpu {
    pub vendor: String,
    pub model: String,
    pub memory: u64,
    pub driver: Option<String>,
    /// Stable hardware identity when the provider reports one (PCI address or vendor UUID).
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Utilisation in thousandths, absent when unreadable; never an invented idle sample.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_per_mille: Option<u16>,
    /// Device memory in use, bytes; absent when unreadable.
    #[cfg_attr(feature = "ts", ts(optional))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Virt {
    /// `/dev/kvm` is usable by the runner.
    pub kvm: bool,
    /// Hypervisor.framework is usable (macOS).
    pub hvf: bool,
    pub nested: bool,
    /// It can run microVMs now: a hypervisor it can use and the runtime that boots them, which kiln
    /// carries from kiln plan 01a1cd8e862e7169a074db3d5fa33f3d's step 16 (Shards, through Hex); its
    /// [`Isolation::available`]. Said by the runner; one that doesn't say so runs none (step 32: where
    /// a session that asks for a microVM, and the work it starts, are placed).
    pub microvm: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(rename = "ExecutorFacts"))]
#[serde(default)]
pub struct Executor {
    pub version: Option<String>,
    /// Free-form details (`rootless: true`, shards' features, …).
    pub details: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct Net {
    /// The internet is reachable directly.
    pub egress: bool,
    /// Only through this proxy.
    pub proxy: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W13-R01 (docs/needs.md): an NVMe health log page as the specification lays it out.
    #[test]
    fn w13_r01_nvme_health_log_page() {
        let mut page = vec![0u8; 512];
        let mut put = |at: usize, bytes: &[u8]| {
            if let Some(s) = page.get_mut(at..at + bytes.len()) {
                s.copy_from_slice(bytes);
            }
        };
        put(0, &[0x04]);
        put(1, &310u16.to_le_bytes());
        put(3, &[97, 10, 3]);
        put(128, &4321u64.to_le_bytes());
        put(144, &12u64.to_le_bytes());
        put(160, &2u64.to_le_bytes());
        put(176, &40u64.to_le_bytes());
        let h = DeviceHealth::of_nvme_log(&page);
        let want = DeviceHealth { critical_warning: Some(4), temperature_k: Some(310), available_spare: Some(97), available_spare_threshold: Some(10), percentage_used: Some(3), power_on_hours: Some(4321), unsafe_shutdowns: Some(12), media_errors: Some(2), error_log_entries: Some(40), status: None };
        assert_eq!(h, Some(want));
        assert_eq!(DeviceHealth::of_nvme_log(page.get(..100).unwrap_or(&[])), None, "a short page");
    }

    /// Old runners' facts read as before; a device kind a newer runner names reads as unknown.
    #[test]
    fn w13_r01_storage_is_optional_and_grows() -> Result<(), serde_json::Error> {
        let f: RunnerFacts = serde_json::from_str(r#"{"os":"linux","arch":"x86_64"}"#)?;
        assert_eq!(f.storage, None);
        assert!(!serde_json::to_string(&f)?.contains("storage"));
        let d: StorageDevice = serde_json::from_str(r#"{"name":"x","kind":"optane"}"#)?;
        assert_eq!(d.kind, DeviceKind::Unknown);
        let d: StorageDevice = serde_json::from_str(r#"{"name":"nvme0n1","kind":"nvme","interconnect":"pcie"}"#)?;
        assert_eq!((d.kind, d.interconnect.as_deref()), (DeviceKind::Nvme, Some("pcie")));
        Ok(())
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32 (ROOT, 2026-11-13): while its swap is in
    /// use, a Mac's room is no more than its free pages and its inactive pages beyond as many as its
    /// compressor holds, never pages in use. Macs' `vm_stat` (their `vm_statistics64`, 16 KiB pages)
    /// as recorded on 2026-11-13; `free` is "Pages free" and "Pages speculative", which the kernel's
    /// `free_count` counts together. Their file-backed pages weren't recorded: each is given as many as
    /// its inactive pages, the most there could be, which reads it highest.
    #[test]
    fn step32_a_macs_room_is_its_free_pages_and_the_inactive_beyond_its_compressors() {
        let page = 16_384;
        // A 64 GiB Mac at 06:40:14Z, nine compilers at once: 61,999 of 62,464 MiB of swap in use,
        // load 91. Its runner read 25 GB free (its free, active and inactive pages), and work was
        // placed on it. Its speculative pages weren't kept: `free` is "Pages free" alone.
        let swapping = VmPages { free: 3_805, active: 769_543, inactive: 750_125, compressor: 2_309_113, file_backed: 750_125, swap_used: Some(61_999 << 20), ..VmPages::default() };
        assert_eq!(swapping.room(page), 3_805 * page, "its compressor holds more pages than are inactive: its free pages alone");
        // A 36 GiB Mac at 07:23:27Z, six kiln compiles at once moved onto it: 22,584 of 23,552 MiB
        // of swap in use, load 23. Its runner said 13 GB free.
        let crowded = VmPages { free: 3_971 + 31_637, active: 442_304, inactive: 408_933, compressor: 1_287_005, file_backed: 408_933, swap_used: Some(22_584 << 20), ..VmPages::default() };
        assert_eq!(crowded.room(page), 35_608 * page, "the same: its free pages alone");
        // The same Mac at 06:55:29Z, its builds moved off: 37,347 of 38,912 MiB of swap in use, and
        // the kernel's pressure level 1, normal.
        let after = VmPages { free: 539_938 + 696_358, active: 1_266_849, inactive: 782_394, compressor: 564_488, file_backed: 782_394, swap_used: Some(37_347 << 20), ..VmPages::default() };
        assert_eq!(after.room(page), (1_236_296 + 217_906) * page);
        // A 128 GiB desktop Mac at 06:55:25Z, load 41: 10,745 of 12,288 MiB of swap in use, its
        // pressure level normal.
        let desktop = VmPages { free: 337_310 + 472_318, active: 2_731_319, inactive: 2_259_298, compressor: 2_028_728, file_backed: 2_259_298, swap_used: Some(10_745 << 20), ..VmPages::default() };
        assert_eq!(desktop.room(page), (809_628 + 230_570) * page);
        // An idle 36 GiB Mac at 06:55:39Z, load 2.4: 1,809 of 3,072 MiB of swap in use.
        let idle = VmPages { free: 563_065 + 132_218, active: 719_425, inactive: 628_564, compressor: 95_903, file_backed: 628_564, swap_used: Some(1_809 << 20), ..VmPages::default() };
        assert_eq!(idle.room(page), (695_283 + 532_661) * page);
        for mac in [swapping, crowded, after, desktop, idle] {
            assert_eq!(VmPages { swap_used: None, ..mac }.room(page), mac.room(page), "swap unread counts as in use");
            assert_eq!(VmPages { file_backed: 0, ..mac }.room(page), mac.free * page, "none of its inactive pages files: its free pages alone");
        }
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32: a Mac's room is what its kernel frees for
    /// new work without compressing or swapping any process's memory: its free and purgeable pages and
    /// its inactive pages of files' contents. A 64 GiB Mac's `vm_stat` on 2026-12-17, 27 days after
    /// it started: its compressor holding 3,365,712 pages in 1,653,179, 556,404 file-backed pages and
    /// 1,689,996 anonymous ones, no swap in use and none swapped in or out since it started, its
    /// pressure level normal. Its runner read its free pages alone, 0.2 GB, and refused every command
    /// that asked for memory.
    #[test]
    fn step32_a_macs_room_is_what_its_kernel_frees_without_compressing_any_process() {
        let page = 16_384;
        let mac = VmPages { free: 4_115 + 8_688, active: 1_123_700, inactive: 1_114_012, compressor: 1_653_179, file_backed: 556_404, purgeable: 274, swap_used: Some(0), ..VmPages::default() };
        assert_eq!(mac.room(page), (12_803 + 274 + 556_404) * page, "its free and purgeable pages and its files' inactive pages: 9.3 GB");
        assert_eq!(VmPages { file_backed: 2_000_000, ..mac }.room(page), (12_803 + 274 + 1_114_012) * page, "no more of its files' pages than are inactive");
        assert_eq!(VmPages { file_backed: 0, ..mac }.room(page), (12_803 + 274) * page, "its processes' inactive pages aren't room: freed only by compressing them");
        assert_eq!(VmPages { swap_used: Some(1 << 30), ..mac }.room(page), 12_803 * page, "a GiB of swap in use: its compressor holds more pages than are inactive, its free pages alone");
        assert_eq!(VmPages { swap_used: None, ..mac }.room(page), 12_803 * page, "swap unread counts as in use");
    }
}
