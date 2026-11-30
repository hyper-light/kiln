//! The machine's microVMs through Hex (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 17; #73 part 7): the
//! `Sandbox` seam over Hex's runtime (`hex_api::Runtime`), each launch a Shards image box of its own, its harness
//! member driven.
//!
//! - **Its box** is named as placement names the boxes kiln runs on its machine (`reach::place::holder`,
//!   `BoxName`: `kiln-r…` or `kiln-z…`), so its keeper pairs it with what kiln holds there. The seam's launch
//!   carries no name, so the sandbox is given its namer ([`HexVms::new`]); a launch placement named goes through
//!   [`HexVms::launch_as`].
//! - **Its spec** is `ClassSpec::ShardsImage`: the image pinned by its digest; one `Grant::Egress` by TCP for each
//!   destination its launch names (`host:port`, to its harness member); its harness member, given the launch's
//!   environment, folder and arguments; the launch's shares, each given as they start to the members it names
//!   (Shards' share member scope, D277: its harness, the one member a launch types; a share given to another is
//!   refused), and its folder at its own path, writable, its harness's.
//! - **Its size** is its session's isolation's where it gives one (vCPUs and memory, plan step 32, as a deployment
//!   experiment's variant sizes it: P7.1), else the least Shards boots (`shards_api::envelope` of no vCPU and no
//!   memory: one vCPU and shards-vmm's least memory for this architecture), as an allocation that envelope keeps:
//!   Shards gives an image run's microVM the host's memory to plug as its workload asks (D148, `api_run`'s
//!   `Shape::host_memory`). No number of kiln's.
//! - **What it lived on** ([`Meter::lived`], P7.1): its CPU time over its run and its footprint, steady (its last
//!   read, its final use once its box is gone) and peak (the most any read said), for its session's record.
//! - **Its run** is the member's: stdin, stdout and stderr its streams (`Proc::streams`), its end the member's,
//!   said once its box is gone (as Hex's own `Runtime::run` says a run's end), after all it wrote. Kill and drop
//!   delete its box (`Runtime::delete_with_host_use`). If a delete fails, it is asked again as the run's end is
//!   said. A delete answering `NoSuchBox` found the box already ended.
//! - **Its use** (#73 part 7 slice 3; plan step 32's charge) is read while it runs through Hex's `host_use`. Hex
//!   answers that on no event, so kiln reads it on its own charge cadence: placement's measures read a run's
//!   [`Meter`] as its group (`reach::place::Group::Hex`). As the run ends, what it cost is kept in kiln's records
//!   ([`USE`], [`HexVms::with_ledger`]) before anything acts on that end. The charge is Hex's final use, which the
//!   delete answers: read just before the delete's stop where the run still runs, its window the whole run; or, where
//!   the run ended on its own first, the use its VM told as it went down (Shards' D260),
//!   which Hex keeps with that end until the delete, its window ending where Hex first saw the end. The use last
//!   read is charged where the delete answers none, `NoSuchBox`, or `NotRunning`: a run that ended with no final use
//!   kept (its VM told none, as one whose process was killed tells none, or it was stopped before the delete), whose
//!   box then goes by a plain delete. A run never read and given no final use (it never started) is charged nothing.
//! - **Its credentials** (plan step 33, Shards' D242) are granted by reference: each of its launch's grants one of
//!   `ShardsImage::credentials`, to its harness member, toward the hosts it names, the reference the secret's name in
//!   kiln's store and never its value. Hex leases each value as the VM's egress first needs it, through the lessors
//!   its runtime was given (`hex_node::images::ImageRuntime::leasing`, kiln's `secrets::lessor::Lessors` over the
//!   node's run-lease broker), and fills it in outside the VM; the run sees placeholders alone. A sandbox whose
//!   runtime was given none ([`HexVms::leasing`] not called) holds no credentials: a launch granting one is refused,
//!   `Unsupported` ([`NO_BROKER`]), never run without them.
//! - **Its sign-in** (plan step 33, Shards' D242 step 8, Hex's C8): the one its launch grants its harness member
//!   (`secrets::signin::SignIn`, [`HexVms::launch_as`]), as `ShardsImage::sign_ins`: its CLI's own sign-in, its token
//!   response taken outside the VM and kept by the broker through the same lessors, its CLI given placeholders, and its
//!   access token filled in toward its provider's hosts alone. Held where credentials are, refused where they aren't
//!   ([`NO_BROKER`]).
//! - **What it refuses, typed:** egress to whatever its image grants (`Egress::Any`): Hex's grants are default
//!   deny, so a run names its destinations; limits it doesn't hold ([`HOLDS`]), and credentials where no broker
//!   leases them ([`NO_BROKER`]); a warm pool kept for its launches, until Hex's image class takes Shards' pools
//!   ([`NO_POOLS`]; kiln plan 01a1dd2e…, P3.1); and what Hex refuses, in Hex's words (`Awaits` as `Unsupported`, a run's
//!   own failure as `Failed`). Its run pauses and resumes through Hex (P5.5b, over Shards' D267), a box of a class Hex
//!   pauses none of refused ([`NO_PAUSE`]).
//! - **Its MCP lane** (Shards D254; #75 step 3): its harness member is asked for its MCP bridge (`/run/shards/mcp`,
//!   `ImageMember::mcp`), and each connection its harness makes to it is taken through Hex (`Runtime::mcp`, over its
//!   run's agent-control endpoint) as `super::Lanes`' next, for the runner to serve kiln's MCP over in its own
//!   process. Nothing of it is a grant or an address in the microVM.
//! - **Its signals** (Shards D238; #73 part 7) reach its harness member alone, on its own lane of its run's
//!   agent-control endpoint (`Runtime::signal_member`): its VM runs on, and its kill is still its box's delete.
//! - **Its volumes** (kiln plan 01a1dd2e…, P6.2; Shards' D271, D281): its launch's volumes of the node's Shards home,
//!   in its box's spec (`ShardsImage::volumes`), each to its harness member, which Hex plugs as its run starts and holds
//!   to its bound; and its box admitted with their bounds together as its disk (`disk_bytes`), which Hex draws each
//!   bound from. The home's volumes are listed and cleared through Hex (`Runtime::volumes`, `Runtime::clear_volume`),
//!   each on the blocking pool (each starts the node's `shards`, and a listing walks every volume's files); a refusal
//!   of a volume's is typed by its cause (`Refusal::Volume`).
//! - **Its link** (kiln plan step 35's `/runs/control`) is the agent-control link Hex's controller drives its run over
//!   (`Runtime::link`, Shards' `Linked::report`): each end's TLS as each says it, and every lane Hex was granted on it,
//!   `mcp:<member>` among them where its harness member's bridge is asked. Its stdio ride none of it: they are its run
//!   host's member streams.

use std::io::{BufRead as _, Write as _};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::BoxFuture;
use hex_api::{Allocation, BoxId, BoxSpec, CapacityResources, ClassSpec, Destination, Grant, HostUse, ImageMember, ImageShare, ImageVolume, Member, MemberKind, Ports, Proc, Proto, Runtime, RuntimeCost, ServedMount, ShardsImage};
use kiln_ci::place::holder::BoxName;
use kiln_seams::Records;
use kiln_seams::records::{Tx, Write};
use serde::{Deserialize, Serialize};
use kiln_seams::sandbox::{Boundary, Egress, Exit, Holds, KeptVolume, Launch, Link, Output, Pool, Refusal, Run, Sandbox, Share, Signal, VolumeCause};

/// What a box of Hex's holds its run to: no egress, egress to named destinations (each by TCP, to its harness
/// member), folders shared at any path, read-only or not, each given to its harness member as it starts or to its run's
/// root alone (`ShardsImage::shares`), and signals to its harness member (`Runtime::signal_member`, Shards'
/// agent-control endpoint). Not memory or process limits (Hex reads no OOM kill or refused fork of an image VM's
/// guest: its `usage_of`), or weights. Credentials it holds where its runtime leases them ([`HexVms::leasing`], its
/// [`Sandbox::holds`]); these say none. Volumes of its node's Shards home given to a launch, listed and cleared (kiln
/// plan 01a1dd2e…, P6.2: module docs).
pub const HOLDS: Holds = Holds { memory: false, processes: false, weights: false, no_egress: true, egress_by_host: true, shares: true, signals: true, credentials: false, live: true, swaps: false, components: false, pools: false, volumes: true, served: false };

/// Why a launch granting a credential is refused where no broker leases this machine's credentials (module docs).
pub const NO_BROKER: &str = "credentials filled in at its egress: no run-lease broker leases this machine's microVMs' credentials (its server's broker didn't open, or this runner has no link to its server to ask it over), and a run granted one is never run without it (Shards' D242)";
/// The cost profile its allocations are made under: Shards' least VM, its envelope alone. No overhead and no guest
/// allowance: what a VM takes past its envelope Hex learns from its windows (decision 9, `RuntimeCost::census_free`).
const PROFILE: [u8; 32] = *b"kiln harness microVM, least size";

/// The machine's microVMs as Hex holds them: a Shards image box for each launch.
pub struct HexVms {
    /// Hex's runtime. Shared, as Hex hands it out: `hex_node::images::ImageRuntime::new` answers an `Arc` (its books
    /// hold a weak reference to it), and each run holds a clone for its box's delete, which outlives any borrow.
    runtime: Arc<dyn Runtime>,
    /// Names the box of a launch the seam names none for: placement's numbering (module docs); none where no
    /// placement runs to number it.
    names: Box<dyn Fn() -> Option<BoxName> + Send + Sync>,
    /// Kiln's records, where each run's charge is kept as it ends ([`USE`]). With none, nothing is kept and the use
    /// is said at debug.
    ledger: Option<Arc<dyn Records>>,
    /// Each live run's VM by its box's name, for its [`Meter`] and its MCP lane. Let go of with its run.
    vms: parking_lot::Mutex<HashMap<String, Weak<Vm>>>,
    /// Whether its runtime leases its VMs' credentials, given lessors over a run-lease broker ([`HexVms::leasing`]).
    leases: bool,
    /// Whether its runtime was bound a server of its VMs' served folders ([`HexVms::serving`]).
    serves: bool,
}

/// The family of kiln's records each microVM's charge is kept in as its run ends: keyed by its box's name, a
/// [`Charged`] in JSON.
pub const USE: &str = "hex.use";

/// Which use a run was charged: Hex's final one, which its delete answered (read just before its stop, or told by its
/// VM with an end that came first and kept until then); or the last one read while it ran, where its delete answered
/// none, found it gone, or found it ended with none kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Charge {
    Final,
    LastRead,
}

/// What a VM process's counters say it cost its host in all, its vCPUs' guest time among it (Shards' D265, Hex's
/// `HostUse::charged`): its CPU time where its OS charges its vCPUs' guest time to it (`ToThread`: Linux's KVM,
/// macOS' Hypervisor.framework, Windows' root scheduler), that and its vCPUs' guest time beside it where it doesn't
/// (`Apart`: Windows' classic scheduler), and where its run host can't say (`Unknown`), no less than its vCPUs ran.
pub fn host_cpu_ns(used: &HostUse) -> u64 {
    let guest = used.guest_ns.iter().fold(0u64, |all, n| all.saturating_add(*n));
    match used.charged {
        hex_api::Charged::ToThread => used.cpu_ns,
        hex_api::Charged::Apart => used.cpu_ns.saturating_add(guest),
        hex_api::Charged::Unknown => used.cpu_ns.max(guest),
    }
}

/// A run's charge as [`USE`] keeps it: Hex's [`HostUse`] (its CPU time all it cost its host, its vCPUs' guest time
/// among it: [`host_cpu_ns`]), its window in nanoseconds, and which use it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Charged {
    pub of: Charge,
    pub cpu_ns: u64,
    pub footprint_bytes: u64,
    pub resident_bytes: u64,
    pub guest_ns: Vec<u64>,
    pub window_ns: u64,
}

impl Charged {
    pub fn of(used: &HostUse, of: Charge) -> Self {
        let window_ns = u64::try_from(used.window.as_nanos()).unwrap_or(u64::MAX);
        Charged { of, cpu_ns: host_cpu_ns(used), footprint_bytes: used.footprint_bytes, resident_bytes: used.resident_bytes, guest_ns: used.guest_ns.clone(), window_ns }
    }
}

/// A run's VM as kiln charges it: Hex's runtime and its box, the use last read of it (Hex's final use once its
/// delete answered one), and the records its charge is kept in.
struct Vm {
    runtime: Arc<dyn Runtime>,
    id: BoxId,
    name: String,
    /// Its harness member, whose MCP connections its lane takes and which its signals reach.
    member: Member,
    last: parking_lot::Mutex<Option<(HostUse, Charge)>>,
    /// The most memory any read of it said its VM held, its final use's among them (a session's peak footprint,
    /// P7.1).
    peak: std::sync::atomic::AtomicU64,
    ledger: Option<Arc<dyn Records>>,
}

/// What a run's VM uses, as one read of it says. Its CPUs are in thousandths, over the time since the read before
/// (over its whole window from its boot, at the first read). Its memory is counted as Hex counts a VM's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Used {
    pub cpu_milli: u64,
    pub footprint_bytes: u64,
}

/// A live run's VM, read on its charge's cadence ([`HexVms::meter`]).
#[derive(Clone)]
pub struct Meter(Arc<Vm>);

impl std::fmt::Debug for Meter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Meter").field(&self.0.name).finish()
    }
}

impl Meter {
    /// Reads what its VM costs its host now, and keeps it as the use last read. This is Hex's `host_use`, short and
    /// synchronous as Hex's calls are. Its CPUs are its CPU time over its window's growth since the read before.
    /// Both are counters its run host reads together, so no clock of kiln's enters it. Refused, in Hex's words,
    /// where its box is gone or its run host read none.
    pub fn read(&self) -> Result<Used, hex_api::Refusal> {
        let now = self.0.runtime.host_use(&self.0.id)?;
        self.0.peak.fetch_max(now.footprint_bytes, Ordering::AcqRel);
        let mut last = self.0.last.lock();
        let (cpu0, window0) = match &*last {
            Some((u, Charge::LastRead)) if u.window <= now.window => (host_cpu_ns(u), u.window),
            _ => (0, Duration::ZERO),
        };
        let span = now.window.saturating_sub(window0).as_nanos();
        let milli = u128::from(host_cpu_ns(&now).saturating_sub(cpu0)).saturating_mul(1000) / span.max(1);
        let used = Used { cpu_milli: u64::try_from(milli).unwrap_or(u64::MAX), footprint_bytes: now.footprint_bytes };
        // Once its delete has answered a final use, that use is what the run is charged: no read replaces it.
        if !matches!(*last, Some((_, Charge::Final))) {
            *last = Some((now, Charge::LastRead));
        }
        Ok(used)
    }
}

/// What a run's VM used over its life, as its meter last knew it (P7.1): its CPU time and window as its charge has
/// them (Hex's final use once its box is gone, else the use last read), its footprint then (its steady footprint), and
/// the most any read said it held (its peak).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lived {
    pub cpu_ns: u64,
    pub window_ns: u64,
    pub footprint_steady_bytes: u64,
    pub footprint_peak_bytes: u64,
}

impl Meter {
    /// What its run used over its life ([`Lived`]); none where nothing of it was ever read.
    pub fn lived(&self) -> Option<Lived> {
        let last = self.0.last.lock();
        let (used, of) = last.as_ref()?;
        let c = Charged::of(used, *of);
        Some(Lived { cpu_ns: c.cpu_ns, window_ns: c.window_ns, footprint_steady_bytes: c.footprint_bytes, footprint_peak_bytes: self.0.peak.load(Ordering::Acquire).max(c.footprint_bytes) })
    }
}

impl Vm {
    /// Keeps `used` as this run's charge in kiln's records, durably, before its caller acts on its end.
    async fn keep(&self, used: &HostUse, of: Charge) -> Result<(), String> {
        let Some(ledger) = &self.ledger else {
            tracing::debug!(vm = %self.name, ?of, cpu_ns = used.cpu_ns, footprint_bytes = used.footprint_bytes, window_ms = used.window.as_millis(), "its VM's cost over its run");
            return Ok(());
        };
        let value = serde_json::to_vec(&Charged::of(used, of)).map_err(|e| e.to_string())?;
        let put = Write::Put { family: USE.into(), key: self.name.as_bytes().to_vec(), value };
        ledger.commit(Tx { conds: Vec::new(), writes: vec![put] }).await.map(drop).map_err(|e| format!("its charge wasn't kept: {e}"))
    }
}

/// Deletes `vm`'s box and keeps what it cost before anything acts on its end (module docs).
/// - Where its delete answers a final use, that use is charged: its run's, whether it still ran at the delete or had
///   ended on its own before it.
/// - Where it answers none (its end unread), `NoSuchBox` (an earlier delete ended it and its answer was lost) or
///   `NotRunning` (its run ended with no final use kept, its box left as it was and then deleted plainly), the use last
///   read is charged. Where none was ever read (a run that never started), nothing is.
///
/// An error where its box may still be there or its charge wasn't kept, so a later delete asks again.
async fn finish(vm: &Arc<Vm>) -> Result<(), String> {
    let (runtime, id) = (Arc::clone(&vm.runtime), vm.id.try_clone().map_err(|e| e.to_string())?);
    let answered = crate::rt::blocking(move || runtime.delete_with_host_use(&id)).await.map_err(|e| format!("its delete didn't run: {e:#}"))?;
    match answered {
        Ok(Some(used)) => {
            vm.peak.fetch_max(used.footprint_bytes, Ordering::AcqRel);
            *vm.last.lock() = Some((used, Charge::Final));
        }
        Ok(None) | Err(hex_api::Refusal::NoSuchBox(_)) => {}
        // The fallback where Hex kept no final use: its run ended before this delete and its VM told none (as one
        // whose process was killed tells none), or it was stopped first. Hex leaves its box as it was (`NotRunning`),
        // so it goes by a plain delete, charged the use last read.
        Err(hex_api::Refusal::NotRunning(..)) => {
            let (runtime, id) = (Arc::clone(&vm.runtime), vm.id.try_clone().map_err(|e| e.to_string())?);
            match crate::rt::blocking(move || runtime.delete(&id)).await.map_err(|e| format!("its delete didn't run: {e:#}"))? {
                Ok(()) | Err(hex_api::Refusal::NoSuchBox(_)) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    let charge = vm.last.lock().clone();
    match charge {
        Some((used, of)) => vm.keep(&used, of).await,
        None => Ok(()),
    }
}

/// Hex's word for how a microVM started, as a session's record keeps it.
pub fn said(from: hex_api::StartedFrom) -> &'static str {
    match from {
        hex_api::StartedFrom::Booted => "booted",
        hex_api::StartedFrom::Saved => "saved",
        hex_api::StartedFrom::Restored => "restored",
        hex_api::StartedFrom::Replaced => "replaced",
        hex_api::StartedFrom::Warm => "warm",
    }
}

/// Why a launch with no box named is refused where no placement numbers one.
pub const UNNAMED: &str = "a microVM whose box no placement here names: kiln's placement isn't running on this machine";

impl HexVms {
    /// Over Hex's runtime `runtime`, naming each launch's box with `names`, which answers none where nothing numbers
    /// one (a launch then refused).
    pub fn new(runtime: Arc<dyn Runtime>, names: impl Fn() -> Option<BoxName> + Send + Sync + 'static) -> Self {
        Self { runtime, names: Box::new(names), ledger: None, vms: parking_lot::Mutex::new(HashMap::new()), leases: false, serves: false }
    }

    /// Its runtime was bound a server of its VMs' served folders (`hex_node::images::ImageRuntime::bind_servers`, Hex's
    /// `hex_api::serve::Servers`; Shards' D286), so it holds launches given folders another server serves (module docs).
    pub fn serving(self) -> Self {
        Self { serves: true, ..self }
    }

    /// Its runtime was given lessors over the node's run-lease broker (`hex_node::images::ImageRuntime::leasing`), so
    /// it holds launches granting credentials, each by reference (module docs).
    pub fn leasing(self) -> Self {
        Self { leases: true, ..self }
    }

    /// Keeps each run's charge in `ledger`, kiln's records ([`USE`]), as it ends.
    pub fn with_ledger(self, ledger: Arc<dyn Records>) -> Self {
        Self { ledger: Some(ledger), ..self }
    }

    /// The meter of live run `vm` (its box's name, `Run::id`), for placement to read its use on its charge's
    /// cadence. None once its run is let go of.
    pub fn meter(&self, vm: &str) -> Option<Meter> {
        self.vms.lock().get(vm).and_then(Weak::upgrade).map(Meter)
    }

    /// How live run `vm`'s microVM started, as its run host said it (Hex's `Usage::started_from`, Shards' D253): none
    /// where it said none, or its box is gone.
    pub async fn started_from(&self, vm: &str) -> Option<hex_api::StartedFrom> {
        let meter = self.meter(vm)?;
        let (runtime, id) = (Arc::clone(&meter.0.runtime), meter.0.id.try_clone().ok()?);
        crate::rt::blocking(move || runtime.usage(&id)).await.ok()?.ok()?.started_from
    }

    /// Execute `args` inside live microVM `vm`'s harness member via Hex `exec_member`, returning
    /// `(exit_code, combined_output)` bounded by `timeout` and `max_bytes`.
    pub async fn exec(&self, vm: &str, args: Vec<String>, cwd: Option<String>, timeout: Duration, max_bytes: usize) -> Result<(Option<i32>, String), String> {
        let Some(meter) = self.meter(vm) else {
            return Err(format!("microVM {vm} is not running"));
        };
        let runtime = Arc::clone(&meter.0.runtime);
        let id = meter.0.id.try_clone().map_err(|e| e.to_string())?;
        let member = meter.0.member.clone();
        crate::rt::blocking(move || -> Result<(Option<i32>, String), String> {
            use std::io::Read as _;
            let mut program = hex_api::Program::of(&[]);
            program.args = args;
            program.cwd = cwd;
            let stdio = hex_api::Stdio { stdin: None, stdout: None, stderr: None, ask: hex_api::Ask { stdin: false, stdout: true, stderr: true } };
            let mut proc = runtime.exec_member(&id, &member, program, stdio).map_err(|e| e.to_string())?;
            let given = proc.streams().map_err(|e| e.to_string())?;
            let read_pipe = |pipe: Option<_>, cap: usize, name: &'static str| -> Result<std::thread::JoinHandle<Vec<u8>>, String> {
                std::thread::Builder::new()
                    .name(name.into())
                    .spawn(move || {
                        let mut buf = Vec::new();
                        if let Some(fd) = pipe {
                            #[cfg(unix)]
                            let file = std::fs::File::from(fd);
                            #[cfg(windows)]
                            let file = hex_api::OwnedStream::from(fd);
                            let _ = file.take(u64::try_from(cap).unwrap_or(u64::MAX)).read_to_end(&mut buf);
                        }
                        buf
                    })
                    .map_err(|e| format!("spawning {name} reader thread: {e}"))
            };
            let out_t = read_pipe(given.stdout, max_bytes, "kiln-vm-exec-out")?;
            let err_t = read_pipe(given.stderr, max_bytes, "kiln-vm-exec-err")?;
            let exited = proc.wait_for(timeout).map_err(|e| e.to_string())?;
            let code = match exited {
                Some(hex_api::Exit::Code(c)) => Some(c),
                Some(_) => None,
                None => {
                    let _ = proc.kill();
                    None
                }
            };
            let mut out = out_t.join().unwrap_or_default();
            let err = err_t.join().unwrap_or_default();
            if !err.is_empty() {
                if !out.is_empty() && !out.ends_with(b"\n") {
                    out.push(b'\n');
                }
                out.extend_from_slice(&err);
            }
            if out.len() > max_bytes {
                out.truncate(max_bytes);
            }
            Ok((code, String::from_utf8_lossy(&out).into_owned()))
        })
        .await
        .map_err(|e| format!("{e:#}"))?
    }

    /// [`HexVms::launch_as`] in a box its namer names (the seam's launch, sized).
    pub async fn launch_sized(&self, launch: Launch, size: Option<(u32, u64)>, sign_ins: &[crate::secrets::signin::SignIn]) -> Result<Box<dyn Run>, Refusal> {
        let name = (self.names)().ok_or_else(|| Refusal::Unsupported(UNNAMED.into()))?;
        self.launch_as(name, launch, size, sign_ins).await
    }

    /// `launch` in a box named `name`, its microVM `size` (vCPUs, MiB) where its session's isolation gives one, as
    /// Shards' envelope keeps it (`shards_api::envelope`), else Shards' least, its harness member granted `sign_ins`
    /// (module docs): created, started and its harness member's streams taken, or refused, typed, with no box left
    /// behind.
    pub async fn launch_as(&self, name: BoxName, launch: Launch, size: Option<(u32, u64)>, sign_ins: &[crate::secrets::signin::SignIn]) -> Result<Box<dyn Run>, Refusal> {
        // Its grants checked as any sandbox's would be first (`Invalid`), then refused where no broker leases them.
        Holds { credentials: true, served: true, ..HOLDS }.check(&launch)?;
        if (!launch.credentials.is_empty() || !sign_ins.is_empty()) && !self.leases {
            return Err(Refusal::Unsupported(NO_BROKER.into()));
        }
        if !launch.served.is_empty() && !self.serves {
            return Err(Refusal::Unsupported(NO_SERVER.into()));
        }
        let Boundary::MicroVm { image } = &launch.boundary else { return Err(Refusal::Unsupported("a run outside a microVM".into())) };
        let member = Member { kind: MemberKind::Harness, name: launch.program.clone() };
        let grants = grants_of(&member, &launch.egress)?;
        let credentials = credentials_of(&member, &launch.credentials);
        let sign_ins = sign_ins_of(&member, sign_ins);
        let mut shares = launch.shares.iter().map(|s| share_of(s, &member)).collect::<Result<Vec<ImageShare>, Refusal>>()?;
        // Its folders another server serves (Shards' D286), each asked of the server its runtime was bound as its box boots.
        let served = launch.served.iter().map(|s| served_of(s, &member)).collect::<Result<Vec<ServedMount>, Refusal>>()?;
        // Its harness works in it from its first instruction: given to no member, it would reach its run's root alone,
        // and its harness's start would fail entering it (Shards' D277). A folder within one of its served folders is
        // that server's, never the machine's.
        if let Some(folder) = &launch.folder
            && !shares.iter().any(|s| &s.destination == folder)
            && !launch.served.iter().any(|s| within(folder, &s.at))
        {
            shares.push(ImageShare { source: PathBuf::from(folder), destination: folder.clone(), read_only: false, members: vec![member.clone()], exec: true });
        }
        // Its MCP bridge (Shards D254): nothing of it is a grant or an address.
        let driven = ImageMember { member: member.clone(), env: launch.env.clone(), workdir: launch.folder.clone(), args: launch.args.clone(), mcp: true };
        // Its volumes (P6.2), plugged by Hex as its run starts, each bound drawn from the disk its box is admitted with.
        let disk = disk_of(&launch.volumes)?;
        let volumes = volumes_of(&member, &launch.volumes)?;
        // Where its run takes a folder of the machine's live (Shards' D271 plug roots), and the most its harness may be
        // granted past its microVM as it runs (Shards' D278 ceiling), as its launch declared them (kiln plan 01a1dd2e…,
        // P6b.4, through Hex's P6b.3).
        let ceiling = grants_of(&member, &Egress::Only(launch.egress_ceiling.clone()))?;
        let class = ShardsImage { grants, members: vec![driven], shares, credentials, sign_ins, volumes, served, plug_roots: launch.plug_roots.clone(), ceiling, ..ShardsImage::new(image) };
        let id = name.id().map_err(seam)?;
        let spec = BoxSpec { id: id.try_clone().map_err(seam)?, bounds: hex_api::Bounds::default(), class: ClassSpec::ShardsImage(Box::new(class)), owner: None, devices: Vec::new(), allocation: Some(allocation(size, disk)?), route: None, band: 0 };
        let name = id.to_string();
        let vm = Arc::new(Vm { runtime: Arc::clone(&self.runtime), id: id.try_clone().map_err(seam)?, name: name.clone(), member: member.clone(), last: parking_lot::Mutex::new(None), peak: std::sync::atomic::AtomicU64::new(0), ledger: self.ledger.clone() });
        let runtime = Arc::clone(&self.runtime);
        let made = crate::rt::blocking(move || boot(&*runtime, spec, &id, &member)).await.map_err(|e| Refusal::Invalid { what: "its microVM", why: format!("{e:#}") })?;
        let started = match made {
            Ok(made) => HexRun::start(Arc::clone(&vm), made),
            // No box was made: none to delete (the name may be another's).
            Err((why, false)) => return Err(seam(why)),
            Err((why, true)) => Err(seam(why)),
        };
        match started {
            Ok(run) => {
                let mut vms = self.vms.lock();
                vms.retain(|_, v| v.strong_count() > 0);
                vms.insert(name, Arc::downgrade(&vm));
                Ok(Box::new(run))
            }
            Err(why) => {
                if let Err(e) = finish(&vm).await {
                    tracing::warn!(vm = %name, error = %e, "a microVM whose launch failed wasn't deleted");
                }
                Err(why)
            }
        }
    }
}

impl Sandbox for HexVms {
    fn launch<'a>(&'a self, launch: Launch) -> BoxFuture<'a, Result<Box<dyn Run>, Refusal>> {
        match (self.names)() {
            Some(name) => Box::pin(self.launch_as(name, launch, None, &[])),
            None => Box::pin(async { Err(Refusal::Unsupported(UNNAMED.into())) }),
        }
    }

    fn boundaries(&self) -> Vec<&'static str> {
        vec!["microvm"]
    }

    fn holds(&self) -> Holds {
        Holds { credentials: self.leases, served: self.serves, ..HOLDS }
    }

    // None yet (`HOLDS.pools`): the Hex kiln vendors boots each box on Shards' `ImageShards`, not its `ImagePools`
    // (kiln plan 01a1dd2e…, P3.1).
    fn keep(&self, pool: Pool) -> BoxFuture<'_, Result<(), Refusal>> {
        drop(pool);
        Box::pin(async { Err(Refusal::Unsupported(NO_POOLS.to_owned())) })
    }

    fn let_go(&self, pool: Pool) -> BoxFuture<'_, Result<(), Refusal>> {
        drop(pool);
        Box::pin(async { Err(Refusal::Unsupported(NO_POOLS.to_owned())) })
    }

    // A run's own anonymous volumes, made for one run alone and gone with it, are no launch's to be given: not listed.
    fn volumes(&self) -> BoxFuture<'_, Result<Vec<KeptVolume>, Refusal>> {
        let runtime = Arc::clone(&self.runtime);
        Box::pin(async move {
            let listed = crate::rt::blocking(move || runtime.volumes()).await.map_err(|e| Refusal::Invalid { what: "its volumes", why: format!("{e:#}") })?;
            Ok(listed.map_err(seam)?.into_iter().filter(|v| !v.anonymous).map(|v| KeptVolume { name: v.name, bytes: v.bytes, bound: v.bound, charge: v.charge, created_ns: v.created_ns }).collect())
        })
    }

    fn clear_volume(&self, name: String) -> BoxFuture<'_, Result<(), Refusal>> {
        let runtime = Arc::clone(&self.runtime);
        Box::pin(async move { crate::rt::blocking(move || runtime.clear_volume(&name)).await.map_err(|e| Refusal::Invalid { what: "its volumes", why: format!("{e:#}") })?.map_err(seam) })
    }
}

/// Why a box's image keeps no warm pool here yet.
pub const NO_POOLS: &str = "a warm pool kept for its launches: the Hex kiln vendors keeps none yet, its image class booting each box on Shards' ImageShards rather than its ImagePools (kiln plan 01a1dd2e…, P3.1)";

/// `share` as Hex mounts it into its box (`ShardsImage::shares`): its host folder at its path, read-only where it isn't
/// writable, and given as they start to the members it names, which see it from their first instruction (Shards'
/// share member scope, D277; `hex_api::ImageShare::members`): none, its run's root alone. Hex names a member by its
/// kind and its name, and a launch types the harness it drives (`driven`) alone, so a share given to any other member is
/// refused, never mounted where that member doesn't see it. Its files may be run from it (Shards' D279's `exec`, on), as
/// every share's were before D279: a launch's share names no `noexec` yet (kiln plan 01a1dd2e…, P6b.4).
fn share_of(share: &Share, driven: &Member) -> Result<ImageShare, Refusal> {
    let members = share
        .members
        .iter()
        .map(|named| {
            if driven.name == named.0 {
                Ok(driven.clone())
            } else {
                Err(Refusal::Unsupported(format!("a folder at {:?} given to {:?} as it starts, a member of its image it doesn't drive: Hex names each member by its kind, and a launch types the harness it drives alone", share.at, named.0)))
            }
        })
        .collect::<Result<Vec<Member>, Refusal>>()?;
    Ok(ImageShare { source: PathBuf::from(&share.host), destination: share.at.clone(), read_only: !share.writable, members, exec: true })
}

/// Why a launch given a folder another server serves is refused where its runtime was bound no server of them.
pub const NO_SERVER: &str = "a folder another server serves (a Slates volume served to its microVM with no mount of the machine's): this machine's microVMs were bound no server of them, so a run given one is never started without it (Shards' D286)";

/// `served` as Hex asks its server for it as its box boots (`ShardsImage::served`, Shards' D286): by its source, at its
/// place, read-only where it isn't writable, given as they start to the members it names, which Hex names by kind and
/// name, so one given to a member the launch doesn't drive is refused, as a share's is ([`share_of`]).
fn served_of(served: &kiln_seams::sandbox::Served, driven: &Member) -> Result<ServedMount, Refusal> {
    let members = served
        .members
        .iter()
        .map(|named| {
            if driven.name == named.0 {
                Ok(driven.clone())
            } else {
                Err(Refusal::Unsupported(format!("a folder served at {:?} given to {:?} as it starts, a member of its image it doesn't drive: Hex names each member by its kind, and a launch types the harness it drives alone", served.at, named.0)))
            }
        })
        .collect::<Result<Vec<Member>, Refusal>>()?;
    Ok(ServedMount { source: served.source.clone(), destination: served.at.clone(), read_only: !served.writable, members })
}

/// Whether `path` is `place` or lies beneath it, step by step.
fn within(path: &str, place: &str) -> bool {
    std::path::Path::new(path).starts_with(place)
}

/// `granted`'s credentials as Hex grants them to `member`: by reference alone, toward each host lowercased as its
/// egress grants name it ([`grants_of`]; RFC 4343), each once. Hex checks them against its grants as the box is made.
fn credentials_of(member: &Member, granted: &[kiln_seams::sandbox::CredentialGrant]) -> Vec<hex_api::CredentialGrant> {
    granted
        .iter()
        .map(|g| {
            let mut toward: Vec<String> = Vec::with_capacity(g.toward.len());
            for host in g.toward.iter().map(|h| h.to_ascii_lowercase()) {
                if !toward.contains(&host) {
                    toward.push(host);
                }
            }
            hex_api::CredentialGrant { member: member.clone(), reference: g.reference.clone(), toward, placeholder: g.placeholder.clone() }
        })
        .collect()
}

/// `granted`'s sign-ins as Hex grants them to `member` (Hex's C8): each by its name in kiln's store and its CLI, from
/// one provider, toward each host lowercased as [`credentials_of`] takes them, each once, with what an earlier capture
/// gave its CLI. Hex checks them against its grants and its credentials as the box is made (`check_sign_ins`).
fn sign_ins_of(member: &Member, granted: &[crate::secrets::signin::SignIn]) -> Vec<hex_api::SignInGrant> {
    granted
        .iter()
        .map(|g| {
            let mut toward: Vec<String> = Vec::with_capacity(g.toward.len());
            for host in g.toward.iter().map(|h| h.to_ascii_lowercase()) {
                if !toward.contains(&host) {
                    toward.push(host);
                }
            }
            hex_api::SignInGrant { member: member.clone(), sign_in: g.name.clone(), cli: g.provider.cli(), toward, captured: g.captured.clone() }
        })
        .collect()
}

impl super::Lanes for HexVms {
    fn carried(&self) -> Result<(), Refusal> {
        Ok(())
    }

    /// Run `run`'s next MCP connection, taken through Hex (`Runtime::mcp`): what its harness sends, Hex's program's
    /// stdout, and what it is sent, its stdin. `Ended` once its run is let go of, or its run or box has ended. Its VM
    /// isn't held while it waits, so a run let go of meanwhile is let go of.
    fn next(&self, run: &str) -> Result<super::McpConnection, Refusal> {
        let vm = self.vms.lock().get(run).and_then(Weak::upgrade).ok_or(Refusal::Ended)?;
        let member = vm.member.clone();
        let (runtime, id) = (Arc::clone(&vm.runtime), vm.id.try_clone().map_err(seam)?);
        drop(vm);
        let mut proc = runtime.mcp(&id, &member).map_err(seam)?;
        let given = proc.streams().map_err(seam)?;
        let (Some(to), Some(from)) = (given.stdin, given.stdout) else {
            return Err(Refusal::Invalid { what: "its MCP connection", why: "Hex gave its streams short".into() });
        };
        Ok(super::McpConnection { from: Box::new(Heard { from: hex_api::OwnedStream::from(from), _proc: proc }), to: Box::new(hex_api::OwnedStream::from(to)) })
    }
}

/// What the harness of one MCP connection Hex took sends, held with Hex's program for it, so the connection is let
/// go of only with what reads it.
struct Heard {
    from: hex_api::OwnedStream,
    _proc: Box<dyn Proc>,
}

impl std::io::Read for Heard {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.from, buf)
    }
}

/// The grants of `egress` for `member`: one by TCP for each destination it names, `host:port` (a name, lowercase
/// as Hex takes one: RFC 4343 compares names case-insensitively; or an address, IPv6 in brackets); each once.
fn grants_of(member: &Member, egress: &Egress) -> Result<Vec<Grant>, Refusal> {
    let Egress::Only(hosts) = egress else {
        return Err(Refusal::Unsupported("egress to whatever its image grants: Hex's grants are default deny, so a microVM's run names each destination it reaches".into()));
    };
    let mut grants: Vec<Grant> = Vec::new();
    for h in hosts {
        let invalid = |why: &str| Refusal::Invalid { what: "its egress", why: format!("{h:?} {why}") };
        let (host, port) = h.rsplit_once(':').ok_or_else(|| invalid("names no port: a grant past a microVM names its port"))?;
        let port: u16 = port.parse().map_err(|_| invalid("names no port of 1 to 65535"))?;
        let bare = host.strip_prefix('[').and_then(|a| a.strip_suffix(']')).unwrap_or(host);
        let to = match bare.parse::<std::net::IpAddr>() {
            Ok(address) => Destination::Address(address),
            Err(_) => Destination::Name(host.to_ascii_lowercase()),
        };
        let grant = Grant::Egress { member: member.clone(), to, ports: Ports { proto: Proto::Tcp, first: port, last: port } };
        if !grants.contains(&grant) {
            grants.push(grant);
        }
    }
    Ok(grants)
}

/// The VM `asked` (vCPUs, MiB; none: Shards' least on this architecture, module docs) as an allocation its envelope
/// keeps: whole vCPUs and MiB, in the units Hex's `Allocation::vm_size` reads them (1,000 CPU milli a vCPU, 2^20
/// bytes a MiB), and `disk` bytes of its node's disk, its volumes' bounds together ([`disk_of`]), byte by byte.
fn allocation(asked: Option<(u32, u64)>, disk: u64) -> Result<Allocation, Refusal> {
    let size = |why: String| Refusal::Invalid { what: "its microVM's size", why };
    let (cpus, memory) = asked.unwrap_or((0, 0));
    let (vcpus, mib) = shards_api::envelope(std::env::consts::ARCH, cpus, memory).map_err(|e| size(format!("{e:?}")))?;
    let guest = CapacityResources {
        cpu_milli: u64::from(vcpus).checked_mul(1000).ok_or_else(|| size(format!("{vcpus} vCPUs")))?,
        mem_bytes: mib.checked_mul(1 << 20).ok_or_else(|| size(format!("{mib} MiB")))?,
        disk_bytes: disk,
    };
    let quantum = CapacityResources { cpu_milli: 1000, mem_bytes: 1 << 20, disk_bytes: 1 };
    let cost = RuntimeCost { id: PROFILE, floor: CapacityResources::default(), ceiling: guest, quantum, guest_overhead: CapacityResources::default(), overhead: CapacityResources::default() };
    cost.allocate(guest).map_err(seam)
}

/// Creates `spec`'s box, starts it and takes `member`'s run and streams. Otherwise says why, and whether it made the
/// box, which its caller then deletes ([`finish`]).
fn boot(runtime: &dyn Runtime, spec: BoxSpec, id: &BoxId, member: &Member) -> Result<(Box<dyn Proc>, hex_api::Given), (hex_api::Refusal, bool)> {
    runtime.create(spec).map_err(|why| (why, false))?;
    // A start past Hex's learned patience answers `Lifecycle { Pending }` (decision 9), its boot going on, and
    // `Runtime::started` follows that boot to its answer as a wait follows its party, on no clock of kiln's (R03):
    // its run started, or its run's own failure (`Failed`). r41 (jupiter) took that answer as the start's refusal and
    // deleted the box, which ended its boot.
    let taken = match runtime.start(id) {
        Err(hex_api::Refusal::Lifecycle { cause: hex_api::LifecycleCause::Pending, .. }) => runtime.started(id).map(|_| ()),
        started => started,
    }
    .and_then(|()| runtime.member(id, member))
    .and_then(|mut p| {
        let given = p.streams()?;
        Ok((p, given))
    });
    taken.map_err(|why| (why, true))
}

/// Hex's refusal as the seam's: an invalid request as it is; what Hex awaits, or its platform or configuration
/// doesn't give, unsupported; a node full, full; a box gone, ended; a run that failed, its own failure; the rest
/// invalid, in Hex's words.
fn seam(r: hex_api::Refusal) -> Refusal {
    use hex_api::Refusal as H;
    match r {
        H::Invalid { what, why } => Refusal::Invalid { what, why },
        H::Awaits { needs } => Refusal::Unsupported(needs.to_string()),
        H::Platform { what, platform, why } => Refusal::Unsupported(format!("{what} on {platform}: {why}")),
        H::Unconfigured { what, why } => Refusal::Unsupported(format!("{what}: {why}")),
        H::Full(limit) | H::Exhausted { bound: limit, .. } => Refusal::Full { limit },
        H::NoSuchBox(_) | H::NotRunning(..) => Refusal::Ended,
        H::Volume { cause, why } => Refusal::Volume { cause: volume_cause(cause), why },
        H::Failed { why, .. } => Refusal::Failed(why),
        other => Refusal::Invalid { what: "its microVM", why: other.to_string() },
    }
}

/// What held one of Hex's volumes, as the seam says it: each cause by name.
fn volume_cause(cause: hex_api::VolumeCause) -> VolumeCause {
    match cause {
        hex_api::VolumeCause::Bound => VolumeCause::Bound,
        hex_api::VolumeCause::Clearing => VolumeCause::Clearing,
        hex_api::VolumeCause::InUse => VolumeCause::InUse,
        hex_api::VolumeCause::Unknown => VolumeCause::Unknown,
    }
}

/// `given`, a launch's volumes, as Hex gives them to its harness `member` (`ShardsImage::volumes`; kiln plan
/// 01a1dd2e…, P6.2): each by its name in the node's Shards home, its bound, its place and read-only or not. One given to
/// a member the launch doesn't drive is refused, as Hex drives none other.
fn volumes_of(member: &Member, given: &[kiln_seams::sandbox::Volume]) -> Result<Vec<ImageVolume>, Refusal> {
    let mut volumes = Vec::with_capacity(given.len());
    for (i, v) in given.iter().enumerate() {
        if let Some(other) = v.members.iter().find(|m| m.0 != member.name) {
            return Err(Refusal::Invalid { what: "a volume", why: format!("volumes[{i}] is given to {}, a member this launch doesn't drive (its harness is {})", other.0, member.name) });
        }
        volumes.push(ImageVolume { name: v.name.clone(), bound: v.bound, at: v.at.clone(), members: vec![member.clone()], read_only: v.read_only });
    }
    Ok(volumes)
}

/// The disk a box is admitted with for `volumes`: their bounds together, which Hex draws each one's bound from (its
/// `disk_bytes`), so each byte its volumes may hold is charged once. Refused past what a u64 counts.
fn disk_of(volumes: &[kiln_seams::sandbox::Volume]) -> Result<u64, Refusal> {
    volumes.iter().try_fold(0u64, |all, v| all.checked_add(v.bound.get())).ok_or_else(|| Refusal::Invalid { what: "its volumes", why: "their bounds together pass 2^64 bytes".into() })
}

/// Hex's word on a run's agent-control link (`Runtime::link`) as the seam's: each end's TLS by the names rustls gives
/// its suite and its group, or by its IANA code where rustls names none (`kiln_ci::facts::Negotiated`), and its lanes
/// by Shards' names, as Hex gives them.
fn link_of(link: hex_api::ControlLink) -> Link {
    let said = |end: hex_api::Negotiated| {
        let named = |name: Option<&str>, code: u16| name.map_or_else(|| format!("{code:#06x}"), str::to_owned);
        kiln_ci::facts::Negotiated { suite: named(end.suite_name, end.suite), group: named(end.group_name, end.group) }
    };
    Link { controller: said(link.controller), endpoint: said(link.endpoint), lanes: link.lanes }
}

/// What a run's threads say to its `next`: its output, then its member's end.
enum Said {
    Out(Output),
    Ended(Result<hex_api::Exit, hex_api::Refusal>),
}

impl crate::memory::queue::Weigh for Said {
    fn weight(&self) -> usize {
        match self {
            Said::Out(Output::Stdout(b) | Output::Stderr(b)) => size_of::<Self>().saturating_add(b.capacity()),
            Said::Out(Output::Exited(_)) | Said::Ended(_) => size_of::<Self>(),
        }
    }
}

/// Where its box's delete stands: none asked, under way (whether it ended its box with its charge kept is still to
/// come), or done.
enum Life {
    Running,
    Deleting(oneshot::Receiver<bool>),
    Deleted,
}

/// A harness member's run in its box.
struct HexRun {
    /// Its VM: Hex's runtime, as Hex hands it out ([`HexVms::runtime`]), its box and its charge.
    vm: Arc<Vm>,
    stdin: crate::memory::queue::Sender<Vec<u8>>,
    said: crate::memory::queue::Receiver<Said>,
    reading: futures::lock::Mutex<()>,
    life: parking_lot::Mutex<Life>,
    killed: AtomicBool,
    given_end: AtomicBool,
}

impl HexRun {
    /// The run of the member [`boot`] took in box `id`: a thread writes its stdin, one reads each of its stdout and
    /// stderr, and one waits for its end, then closes its stdin and, all it wrote read, says its end. Refused where a
    /// thread can't start, and its caller deletes its box.
    fn start(vm: Arc<Vm>, (proc, given): (Box<dyn Proc>, hex_api::Given)) -> Result<HexRun, Refusal> {
        let failed = |why: String| Refusal::Invalid { what: "its microVM's streams", why };
        let (Some(stdin), Some(stdout), Some(stderr)) = (given.stdin, given.stdout, given.stderr) else {
            return Err(failed("Hex gave its member's streams short".into()));
        };
        let (in_tx, in_rx) = crate::memory::queue::pipe::<Vec<u8>>(&crate::memory::owners::CHANNELS);
        let (said_tx, said) = crate::memory::queue::pipe::<Said>(&crate::memory::owners::CHANNELS);
        let threads = (|| {
            let mut input = hex_api::OwnedStream::from(stdin);
            spawn("kiln-hexvm-stdin", move || {
                while let Ok(bytes) = in_rx.recv_blocking() {
                    if input.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })?;
            let out = spawn_reader("kiln-hexvm-stdout", hex_api::OwnedStream::from(stdout), said_tx.clone(), Output::Stdout)?;
            let err = spawn_reader("kiln-hexvm-stderr", hex_api::OwnedStream::from(stderr), said_tx.clone(), Output::Stderr)?;
            let (closing, mut proc) = (in_tx.clone(), proc);
            spawn("kiln-hexvm-end", move || {
                let end = loop {
                    match proc.wait_for(Duration::MAX) {
                        Ok(Some(end)) => break Ok(end),
                        Ok(None) => {}
                        Err(e) => break Err(e),
                    }
                };
                // Its input ends with it, so what it left reading it (a simulated member's program) lets its
                // output end too.
                closing.close();
                let _ = (out.join(), err.join());
                if let Some(words) = refusal_said(&end) {
                    let _ = said_tx.send_blocking(Said::Out(Output::Stderr(words)));
                }
                let _ = said_tx.send_blocking(Said::Ended(end));
            })
        })();
        if let Err(e) = threads {
            return Err(failed(format!("its threads: {e}")));
        }
        Ok(HexRun { vm, stdin: in_tx, said, reading: futures::lock::Mutex::new(()), life: parking_lot::Mutex::new(Life::Running), killed: AtomicBool::new(false), given_end: AtomicBool::new(false) })
    }

    fn over(&self) -> bool {
        self.killed.load(Ordering::Acquire) || self.given_end.load(Ordering::Acquire)
    }

    /// Deletes its box and keeps its charge ([`finish`]), unless a delete was asked already: kill's and drop's.
    fn delete_soon(&self) {
        let mut life = self.life.lock();
        if !matches!(*life, Life::Running) {
            return;
        }
        let (done, wait) = oneshot::channel();
        *life = Life::Deleting(wait);
        let vm = Arc::clone(&self.vm);
        drop(crate::rt::spawn(async move {
            let finished = finish(&vm).await;
            if let Err(e) = &finished {
                tracing::warn!(vm = %vm.name, error = %e, "a microVM wasn't deleted, or its charge wasn't kept: asked again as its end is said");
            }
            let _ = done.send(finished.is_ok());
        }));
    }

    /// Its box gone and its charge kept, by the delete under way or by one asked here. One is asked here again where
    /// the one under way failed: a delete whose answer was lost finds its box gone (`NoSuchBox`) and charges the use
    /// last read.
    async fn gone(&self) {
        let life = std::mem::replace(&mut *self.life.lock(), Life::Deleted);
        let finished = match life {
            Life::Running => false,
            Life::Deleting(wait) => wait.await.unwrap_or(false),
            Life::Deleted => true,
        };
        if !finished && let Err(e) = finish(&self.vm).await {
            tracing::warn!(vm = %self.vm.name, error = %e, "a microVM whose run ended wasn't deleted, or its charge wasn't kept");
        }
    }
}

/// Starts `f` on a thread named `name`.
fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(f)
}

/// A thread handing on what `stream` says, as `wrap` says it, chunk by chunk as std's buffered reader takes them,
/// until its end, or until no one reads.
fn spawn_reader(name: &str, stream: hex_api::OwnedStream, said: crate::memory::queue::Sender<Said>, wrap: fn(Vec<u8>) -> Output) -> std::io::Result<std::thread::JoinHandle<()>> {
    spawn(name, move || {
        let mut r = std::io::BufReader::new(stream);
        loop {
            let chunk = match r.fill_buf() {
                Ok([]) => return,
                Ok(chunk) => chunk.to_vec(),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            r.consume(chunk.len());
            if said.send_blocking(Said::Out(wrap(chunk))).is_err() {
                return;
            }
        }
    })
}

/// What a member's end that Hex refused says on its stderr, its last words, so kiln's word on its session says why it
/// ended (its error is its stderr's tail) where its exit code can't: a member whose command Shards never started
/// ("its command never started (status 128): the volume at /tmp/...", adacachy's KVM, 2026-11-20) ended as a bare
/// `exit -1`. None for an end Hex collected.
fn refusal_said(end: &Result<hex_api::Exit, hex_api::Refusal>) -> Option<Vec<u8>> {
    end.as_ref().err().map(|why| format!("kiln: its microVM ended its harness's run: {why}\n").into_bytes())
}

/// A member's end as the seam says it: killed through [`Run::kill`], or by KILL, `Killed`; its code; a signal's
/// as a shell says one (128 and its number); and an end no one collected (Hex's `Unknown`, or its wait refused)
/// with no code, -1, as the host's runs say theirs (`super::plain_end`).
fn end_of(end: Result<hex_api::Exit, hex_api::Refusal>, killed: bool) -> Exit {
    match end {
        _ if killed => Exit::Killed,
        Ok(hex_api::Exit::Code(c)) => Exit::Code(c),
        Ok(hex_api::Exit::Signal(n)) if n == hex_api::Signal::KILL.number() => Exit::Killed,
        Ok(hex_api::Exit::Signal(n)) => Exit::Code(n.saturating_add(128)),
        Ok(hex_api::Exit::Unknown) | Err(_) => Exit::Code(-1),
    }
}

impl Run for HexRun {
    fn stdin<'a>(&'a self, bytes: Vec<u8>) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            if self.over() {
                return Err(Refusal::Ended);
            }
            self.stdin.send(bytes).await.map_err(|_| Refusal::Ended)
        })
    }

    fn close_stdin(&self) {
        self.stdin.close();
    }

    fn next(&self) -> BoxFuture<'_, Option<Output>> {
        Box::pin(async move {
            let _reading = self.reading.lock().await;
            if self.given_end.load(Ordering::Acquire) {
                return None;
            }
            let end = match self.said.recv().await {
                Ok(Said::Out(o)) => return Some(o),
                Ok(Said::Ended(end)) => end,
                // Its threads gone with no end said: none was collected.
                Err(_) => Ok(hex_api::Exit::Unknown),
            };
            self.gone().await;
            self.given_end.store(true, Ordering::Release);
            Some(Output::Exited(end_of(end, self.killed.load(Ordering::Acquire))))
        })
    }

    fn signal(&self, signal: Signal) -> Result<(), Refusal> {
        if self.over() {
            return Err(Refusal::Ended);
        }
        let to = match signal {
            Signal::Interrupt => hex_api::Signal::INT,
            Signal::Terminate => hex_api::Signal::TERM,
        };
        self.vm.runtime.signal_member(&self.vm.id, &self.vm.member, to).map_err(seam)
    }

    fn kill(&self) {
        if self.given_end.load(Ordering::Acquire) {
            return;
        }
        self.killed.store(true, Ordering::Release);
        self.delete_soon();
    }

    fn id(&self) -> Option<String> {
        Some(self.vm.name.clone())
    }

    // The agent-control link Hex's controller drives its run over (Hex's `Runtime::link`, which waits for its endpoint's
    // report; module docs). None where its run ended before that link was made, and none, warned, where Hex refuses it
    // otherwise.
    fn link(&self) -> BoxFuture<'_, Option<Link>> {
        Box::pin(async move {
            let (runtime, id) = (Arc::clone(&self.vm.runtime), self.vm.id.try_clone().ok()?);
            match crate::rt::blocking(move || runtime.link(&id)).await {
                Ok(Ok(link)) => Some(link_of(link)),
                Ok(Err(why @ (hex_api::Refusal::NoSuchBox(_) | hex_api::Refusal::NotRunning(..)))) => {
                    tracing::debug!(vm = %self.vm.name, why = %why, "its run ended before its agent-control link was made");
                    None
                }
                Ok(Err(why)) => {
                    tracing::warn!(vm = %self.vm.name, error = %why, "its microVM's agent-control link wasn't read");
                    None
                }
                Err(e) => {
                    tracing::warn!(vm = %self.vm.name, error = %format!("{e:#}"), "its microVM's agent-control link wasn't read");
                    None
                }
            }
        })
    }

    // Hex changes its box's network and folders in place (Hex's `Runtime::change`, its P6b.3 over Shards' D269, D271,
    // D278 and D285), each change as Hex's one call takes it ([`HexRun::live_of`]); a component's swap or restore is none
    // of them ([`NO_SWAP`]). One after its run's end is `Ended`; the rest in Hex's words.
    fn change(&self, change: kiln_seams::sandbox::Change) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async move {
            if self.over() {
                return Err(Refusal::Ended);
            }
            let live = self.live_of(change).await?;
            let (runtime, id) = (Arc::clone(&self.vm.runtime), self.vm.id.try_clone().map_err(seam)?);
            let made = crate::rt::blocking(move || runtime.change(&id, live))
                .await
                .map_err(|e| Refusal::Invalid { what: "its microVM", why: format!("{e:#}") })?;
            match made {
                Ok(()) => Ok(()),
                Err(hex_api::Refusal::Live { cause: hex_api::LiveCause::NotRunning | hex_api::LiveCause::Ended, .. }) => Err(Refusal::Ended),
                Err(why) => Err(seam(why)),
            }
        })
    }

    // None yet (`HOLDS.swaps`): Hex's wire calls for a component swapped into a running box (P6c.2, over Shards' P6c.1).
    fn swap(&self, launch: Launch) -> BoxFuture<'_, Result<Box<dyn Run>, Refusal>> {
        drop(launch);
        let over = self.over();
        Box::pin(async move { if over { Err(Refusal::Ended) } else { Err(Refusal::Unsupported(NO_SWAP.to_owned())) } })
    }

    // Hex pauses and resumes its box (Hex's `Runtime::pause` and `resume`, its P5.5b over Shards' D267): paused, its guest
    // runs no CPU and its stdio and connections are kept until it's resumed. One Hex says is paused already (or, for a
    // resume, running already) is as asked, as Hex's contract has a caller that lost its answer take it; one with no run,
    // or whose run has ended, is `Ended`; a box of a class Hex pauses none of, [`NO_PAUSE`]; the rest in Hex's words.
    fn pause(&self, on: bool) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async move {
            if self.over() {
                return Err(Refusal::Ended);
            }
            let (runtime, id) = (Arc::clone(&self.vm.runtime), self.vm.id.try_clone().map_err(seam)?);
            let moved = crate::rt::blocking(move || if on { runtime.pause(&id) } else { runtime.resume(&id) })
                .await
                .map_err(|e| Refusal::Invalid { what: "its microVM", why: format!("{e:#}") })?;
            match moved {
                Ok(()) => Ok(()),
                Err(hex_api::Refusal::Pause { cause, .. }) if matches!((on, cause), (true, hex_api::PauseCause::Paused) | (false, hex_api::PauseCause::Running)) => Ok(()),
                Err(hex_api::Refusal::Pause { cause: hex_api::PauseCause::NotRunning | hex_api::PauseCause::Ended, .. }) => Err(Refusal::Ended),
                Err(hex_api::Refusal::Pause { cause: hex_api::PauseCause::Class(_), .. }) => Err(Refusal::Unsupported(NO_PAUSE.to_owned())),
                Err(why) => Err(seam(why)),
            }
        })
    }
}

impl HexRun {
    /// `change` as Hex's one call takes it (Hex's `Live`; kiln plan 01a1dd2e…, P6b.3): a port published as its harness
    /// member's, which Hex holds it to (the seam's publish names none: Shards' D269 takes a guest port alone); a port let
    /// go by the publish its box holds at that socket, as Hex says it (`BoxInfo::live`); egress a member's by TCP, as its
    /// launch's is ([`grants_of`]); a network's grant whole; a folder of the machine's plugged in, read-only and runnable
    /// as it says (Shards' D279). A member is its harness, the one member Hex drives; another is refused, as a share given
    /// one is ([`share_of`]); a store's volume plugged in live and a component's swap or restore are refused
    /// `Unsupported`, saying why.
    async fn live_of(&self, change: kiln_seams::sandbox::Change) -> Result<hex_api::Live, Refusal> {
        use hex_api::{ImagePlug, Live, NetworkGrant as Granted, Way as HexWay};
        use kiln_seams::sandbox::{Change, PlugFor, PlugSource, Way as SeamWay};
        let driven = &self.vm.member;
        let member = |named: &kiln_seams::sandbox::Member| -> Result<Member, Refusal> {
            if named.0 == driven.name {
                Ok(driven.clone())
            } else {
                Err(Refusal::Unsupported(format!("a change for {:?}, a member of its image it doesn't drive: Hex names each member by its kind, and drives its harness alone", named.0)))
            }
        };
        let proto = |udp: bool| if udp { Proto::Udp } else { Proto::Tcp };
        let egress = |who: &kiln_seams::sandbox::Member, host: &str, port: u16| -> Result<Grant, Refusal> {
            let mut granted = grants_of(&member(who)?, &Egress::Only(vec![format!("{host}:{port}")]))?;
            granted.pop().ok_or_else(|| Refusal::Invalid { what: "its egress", why: format!("{host}:{port} names no grant") })
        };
        let network = |grant: kiln_seams::sandbox::NetworkGrant| Granted {
            name: grant.name,
            peer: grant.peer,
            proto: proto(grant.ports.udp),
            first: grant.ports.first,
            last: grant.ports.last,
            way: match grant.way {
                SeamWay::In => HexWay::In,
                SeamWay::Out => HexWay::Out,
            },
        };
        Ok(match change {
            Change::Publish { guest_port, udp, host, host_port } => {
                let host = host
                    .as_deref()
                    .ok_or_else(|| Refusal::Invalid { what: "a published port", why: "names no host address it's bound at: Hex publishes each at an address of the host's".into() })?;
                let host = host.parse::<std::net::IpAddr>().map_err(|_| Refusal::Invalid { what: "a published port", why: format!("{host:?} is no address of the host's") })?;
                Live::Grant(Grant::Publish { member: driven.clone(), proto: proto(udp), port: guest_port, host, host_port: if host_port == 0 { None } else { Some(host_port) } })
            }
            Change::Unpublish { udp, host } => {
                let at: std::net::SocketAddr = host.parse().map_err(|_| Refusal::Invalid { what: "a published port", why: format!("{host:?} is no address and port") })?;
                let (runtime, id) = (Arc::clone(&self.vm.runtime), self.vm.id.try_clone().map_err(seam)?);
                let shown = crate::rt::blocking(move || runtime.inspect(&id))
                    .await
                    .map_err(|e| Refusal::Invalid { what: "its microVM", why: format!("{e:#}") })?
                    .map_err(seam)?;
                let held = shown.live.unwrap_or_default();
                let grant = held
                    .published
                    .iter()
                    .filter(|bound| bound.at == at)
                    .filter_map(|bound| usize::try_from(bound.grant).ok().and_then(|i| held.grants.get(i)))
                    .find(|grant| matches!(grant, Grant::Publish { proto: p, .. } if *p == proto(udp)))
                    .cloned()
                    .ok_or_else(|| Refusal::Invalid { what: "a published port", why: format!("its microVM publishes nothing it took live at {at}") })?;
                Live::Revoke(grant)
            }
            Change::Grant { member: who, host, port } => Live::Grant(egress(&who, &host, port)?),
            Change::Revoke { member: who, host, port } => Live::Revoke(egress(&who, &host, port)?),
            Change::Connect { member: who, network: name, grant } => Live::Connect { member: member(&who)?, network: name, grant: network(grant) },
            Change::Disconnect { member: who, network: name, grant } => Live::Disconnect { member: member(&who)?, network: name, grant: network(grant) },
            Change::Plug { source, to, at, read_only, exec } => {
                let PlugSource::Host(folder) = source else {
                    return Err(Refusal::Unsupported("a volume of its store plugged in as it runs: Hex plugs a folder of the machine's alone, and gives a launch its volumes as it starts".into()));
                };
                let members = match to {
                    PlugFor::Every => Vec::new(),
                    PlugFor::Members(named) => named.iter().map(&member).collect::<Result<Vec<Member>, Refusal>>()?,
                };
                Live::Plug(ImagePlug { source: PathBuf::from(folder), members, at, read_only, exec })
            }
            Change::Unplug { at } => Live::Unplug { at },
            Change::Swap { .. } | Change::Restore { .. } => return Err(Refusal::Unsupported(NO_SWAP.to_owned())),
        })
    }
}

/// Why a box isn't paused and resumed: Hex pauses a Shards image VM alone (its P5.5b, over Shards' D267).
pub const NO_PAUSE: &str = "a running microVM paused where it is and resumed: Hex pauses a Shards image VM alone, and this box is of another class";

/// Why a box's harness isn't swapped for another in place yet.
pub const NO_SWAP: &str = "a harness swapped for another in its running microVM: the Hex kiln vendors has no wire call for one yet (kiln plan 01a1dd2e…, P6c.2)";

/// Why a harness swapped into a running box isn't granted its sign-in there yet (plan step 33): Hex grants one only as a
/// box is made (its C8), and has no call that swaps a member in place, nor one that grants a running box a sign-in.
pub const NO_SWAP_SIGN_IN: &str = "a sign-in granted to a harness swapped into its running microVM: Hex grants one only as a box is made (its C8), and the Hex kiln vendors has no wire call that swaps a member in place with one yet (kiln plan 01a1dd2e…, P6c.2)";

impl Drop for HexRun {
    fn drop(&mut self) {
        self.delete_soon();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    use hex_api::sim::{SIM_IMAGE, SimRuntime};
    use hex_api::{BoxId, BoxInfo, BoxSpec, Class, ClassSpec, Destination, Grant, HostUse, ImageShare, Member, MemberKind, Ports, Proc, Program, Proto, Refusal as H, Runtime, Stdio, Usage};
    use kiln_ci::place::holder::BoxName;
    use kiln_seams::Records as _;
    use kiln_seams::records::{Consistency, SimRecords};
    use kiln_seams::sandbox::{Boundary, Egress, Exit, Launch, Limits, Link, Output, Refusal, Run, Sandbox as _, Signal};

    use super::{Charge, Charged, HexVms, NO_SERVER, USE, Used, host_cpu_ns, refusal_said};

    /// kiln goal 90 (adacachy's KVM drive, 2026-11-20): a member's end Hex refused says why on its stderr, the words
    /// its session's error carries, where its exit code is a bare -1; one Hex collected says nothing more.
    #[test]
    fn g90_a_refused_members_end_says_why_on_its_stderr() -> anyhow::Result<()> {
        let refused: Result<hex_api::Exit, H> = Err(H::Failed { id: BoxId::new("kiln-z1-0")?, why: "its command never started (status 128)".into() });
        let said = refusal_said(&refused).map(|w| String::from_utf8_lossy(&w).into_owned()).unwrap_or_default();
        assert!(said.contains("kiln-z1-0") && said.contains("its command never started (status 128)"), "{said}");
        assert_eq!(refusal_said(&Ok(hex_api::Exit::Code(0))), None);
        assert_eq!(refusal_said(&Ok(hex_api::Exit::Unknown)), None);
        Ok(())
    }

    /// The sandbox over Hex's simulator, its boxes numbered as a runner process of epoch 7 numbers those of its runs
    /// that reserve nothing.
    fn vms() -> (Arc<SimRuntime>, HexVms) {
        let sim = Arc::new(SimRuntime::new());
        let n = AtomicU64::new(0);
        let vms = HexVms::new(Arc::<SimRuntime>::clone(&sim), move || Some(BoxName::Unreserved { epoch: 7, n: n.fetch_add(1, Ordering::Relaxed) }));
        (sim, vms)
    }

    /// Claude Code's member of the simulator's image, resuming a conversation, in its project's folder.
    fn launch(egress: Egress) -> Launch {
        Launch { limits: Limits::NONE, egress, folder: Some("/work/project".into()), boundary: Boundary::MicroVm { image: SIM_IMAGE.to_owned() }, ..Launch::of("claude", &["--resume", "c1"]) }
    }

    /// Its output and its ends, to its last word.
    async fn drain(run: &dyn Run) -> (Vec<u8>, Vec<Exit>) {
        let (mut out, mut ends) = (Vec::new(), Vec::new());
        while let Some(said) = run.next().await {
            match said {
                Output::Stdout(b) => out.extend(b),
                Output::Stderr(_) => {}
                Output::Exited(e) => ends.push(e),
            }
        }
        (out, ends)
    }

    /// #73 part 7 slice 1 (plan step 17): a launch is a Shards image box of Hex's, named as placement names it, its
    /// harness member driven: what it's given on stdin comes back on its stdout, its end once its stdin closes is
    /// its own, said once, and by then its box is gone. Its destination by name is granted by TCP to its harness
    /// member: Hex's simulator at c7603b0b takes it (`unheld` awaits UDP and IPv6 alone, no longer every egress), so
    /// an IPv6 destination is what's refused, `Awaits` as `Unsupported`; egress to whatever its image grants is
    /// refused too; neither leaves a box.
    #[test]
    fn s17_p7_a_members_run_echoes_its_stdin_ends_and_its_box_goes() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (sim, vms) = vms();
            let run = vms.launch(launch(Egress::Only(vec!["API.anthropic.com:443".into(), "api.anthropic.com:443".into()]))).await?;
            assert_eq!(run.id().as_deref(), Some("kiln-z7-0"));
            let id = BoxId::new("kiln-z7-0")?;
            let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
            let to = Destination::Name("api.anthropic.com".into());
            assert_eq!(sim.inspect(&id)?.grants, [Grant::Egress { member: harness, to, ports: Ports { proto: Proto::Tcp, first: 443, last: 443 } }], "one grant, by TCP to its port");
            run.stdin(b"one\n".to_vec()).await?;
            run.stdin(b"two\n".to_vec()).await?;
            run.close_stdin();
            let (out, ends) = drain(run.as_ref()).await;
            assert_eq!(String::from_utf8_lossy(&out), "one\ntwo\n");
            assert_eq!(ends, [Exit::Code(0)]);
            assert!(matches!(sim.inspect(&id), Err(hex_api::Refusal::NoSuchBox(_))), "its box is gone once its end is said");
            assert_eq!(run.stdin(b"late".to_vec()).await, Err(Refusal::Ended));
            assert_eq!(run.next().await, None);
            let any = vms.launch(launch(Egress::Any)).await.err();
            assert!(matches!(any, Some(Refusal::Unsupported(_))), "{any:?}");
            let v6 = vms.launch(launch(Egress::Only(vec!["[2001:db8::7]:443".into()]))).await.err();
            assert!(matches!(&v6, Some(Refusal::Unsupported(why)) if why.contains("IPv6")), "{v6:?}");
            let portless = vms.launch(launch(Egress::Only(vec!["api.anthropic.com".into()]))).await.err();
            assert!(matches!(portless, Some(Refusal::Invalid { what: "its egress", .. })), "{portless:?}");
            assert_eq!(sim.list()?, [], "no box is left of a refused launch");
            anyhow::Ok(())
        })
    }

    /// #73 part 7 (Shards D238): interrupt and stop reach the harness member alone (`Runtime::signal_member`), its end
    /// the signal's as a shell says one, said once its box is gone; a run that has ended takes no signal.
    #[test]
    fn s17_p7_interrupt_and_stop_reach_the_member_and_its_box_goes() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (sim, vms) = vms();
            assert!(vms.holds().signals, "Hex's boxes hold signals to their members");
            for (signal, number) in [(Signal::Interrupt, hex_api::Signal::INT), (Signal::Terminate, hex_api::Signal::TERM)] {
                let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
                run.signal(signal)?;
                let (_, ends) = drain(run.as_ref()).await;
                assert_eq!(ends, [Exit::Code(number.number().saturating_add(128))], "{signal:?}");
                assert_eq!(sim.list()?, [], "its box is gone once its end is said");
                assert_eq!(run.signal(signal), Err(Refusal::Ended));
            }
            anyhow::Ok(())
        })
    }

    /// #73 part 7 slice 1: a kill deletes its box, its end `Killed`, said once its box is gone; a run let go of takes
    /// its box with it.
    #[test]
    fn s17_p7_a_kill_and_a_drop_delete_the_box() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (sim, vms) = vms();
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            assert_eq!(sim.list()?, [], "its box is gone once its end is said");
            assert_eq!(run.signal(Signal::Terminate), Err(Refusal::Ended));
            let dropped = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            assert_eq!(sim.list()?.len(), 1);
            drop(dropped);
            // Its delete runs on the blocking pool: its box goes, and stays gone.
            for _ in 0..1000 {
                if sim.list()?.is_empty() {
                    break;
                }
                crate::rt::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(sim.list()?, [], "a run let go of takes its box with it");
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1dd2e…, P3.2: until Hex's image class takes Shards' pools (P3.1), Hex's mapping keeps none: a keep
    /// and a let-go are refused, typed, and it lists none.
    #[test]
    fn p3_2_hexs_mapping_refuses_a_warm_pool_typed_until_p3_1() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (_, vms) = vms();
            let pool = kiln_seams::sandbox::Pool { image: SIM_IMAGE.to_owned(), size: None };
            assert!(!vms.holds().pools, "it says it keeps pools");
            let refused = Err(Refusal::Unsupported(super::NO_POOLS.to_owned()));
            assert_eq!(vms.keep(pool.clone()).await, refused);
            assert_eq!(vms.let_go(pool).await, refused);
            assert!(vms.pools().is_empty(), "it lists pools");
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1dd2e…, P6b.4 through Hex's P6b.3 (Shards' D269, D271, D278, D285): a run's network and folders change
    /// in place through Hex, its launch's plug roots and egress ceiling its box's. Do launch one declaring a root and a
    /// ceiling, then grant its harness egress within the ceiling and past it, publish a port and let it go, connect it to
    /// a network and disconnect it, plug a folder in (read-only, its files kept from running) and unplug it, ask a swap, and
    /// after its kill, a connection. Expect each taken, Hex's record of the box saying each while held; past the ceiling,
    /// a refusal in Hex's words; the swap `Unsupported`; after its end, `Ended`.
    #[test]
    fn p6b_4_a_runs_network_and_folders_change_in_place_through_hex() -> anyhow::Result<()> {
        use kiln_seams::sandbox::{Change, Member as Who, NetworkGrant, PlugFor, PlugSource, Ports as SeamPorts, Way};
        crate::rt::block_on(async {
            let (sim, vms) = vms();
            assert!(vms.holds().live, "it takes changes live");
            let declared = Launch { plug_roots: vec!["/volumes".into()], egress_ceiling: vec!["api.example.com:443".into()], ..launch(Egress::Only(Vec::new())) };
            let run = vms.launch(declared).await?;
            let id = BoxId::new(&run.id().unwrap_or_default())?;
            let held = || sim.inspect(&id).map(|info| info.live.unwrap_or_default());
            let claude = || Who("claude".into());
            run.change(Change::Grant { member: claude(), host: "API.example.com".into(), port: 443 }).await?;
            anyhow::ensure!(held()?.grants.len() == 1, "{:?}", held()?);
            let past = run.change(Change::Grant { member: claude(), host: "elsewhere.example.com".into(), port: 443 }).await;
            anyhow::ensure!(matches!(&past, Err(Refusal::Invalid { why, .. }) if why.contains("past its image's grants and its ceiling")), "{past:?}");
            run.change(Change::Publish { guest_port: 3000, udp: false, host: Some("127.0.0.1".into()), host_port: 8080 }).await?;
            anyhow::ensure!(held()?.published.iter().any(|p| p.at.to_string() == "127.0.0.1:8080"), "{:?}", held()?);
            run.change(Change::Unpublish { udp: false, host: "127.0.0.1:8080".into() }).await?;
            anyhow::ensure!(held()?.published.is_empty(), "{:?}", held()?);
            let grant = || NetworkGrant { name: "alice".into(), peer: "bob".into(), ports: SeamPorts { udp: false, first: 8080, last: 8081 }, way: Way::Out };
            run.change(Change::Connect { member: claude(), network: "team".into(), grant: grant() }).await?;
            anyhow::ensure!(held()?.networks.len() == 1, "{:?}", held()?);
            run.change(Change::Disconnect { member: claude(), network: "team".into(), grant: grant() }).await?;
            let plug = Change::Plug { source: PlugSource::Host("/srv/data".into()), to: PlugFor::Members(vec![claude()]), at: "/volumes/data".into(), read_only: true, exec: false };
            run.change(plug).await?;
            anyhow::ensure!(held()?.plugs.first().is_some_and(|p| p.read_only && !p.exec && p.at == "/volumes/data"), "{:?}", held()?);
            run.change(Change::Unplug { at: "/volumes/data".into() }).await?;
            anyhow::ensure!(held()?.grants.len() == 1 && held()?.networks.is_empty() && held()?.plugs.is_empty(), "{:?}", held()?);
            let swap = run.change(Change::Restore { at: "/harness/claude".into() }).await;
            anyhow::ensure!(swap == Err(Refusal::Unsupported(super::NO_SWAP.to_owned())), "{swap:?}");
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            anyhow::ensure!(ends == [Exit::Killed], "its run went on until it was killed: {ends:?}");
            let late = run.change(Change::Connect { member: claude(), network: "team".into(), grant: grant() }).await;
            anyhow::ensure!(late == Err(Refusal::Ended), "{late:?}");
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1dd2e…, P5.5c over Hex's P5.5b: a box's run pauses and resumes through Hex. Do pause it twice, then
    /// resume it twice, then kill it and pause it. Expect each as asked (a pause of a paused run and a resume of a running
    /// one as asked too, Hex's word that it stands so), its run going on until it was killed, then `Ended`.
    #[test]
    fn p5_5c_a_runs_pause_and_resume_go_through_hex() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (_, vms) = vms();
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            for on in [true, true, false, false] {
                assert_eq!(run.pause(on).await, Ok(()), "pause {on}");
            }
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed], "its run went on until it was killed");
            assert_eq!(run.pause(true).await, Err(Refusal::Ended));
            anyhow::Ok(())
        })
    }

    /// #75 step 3 (Shards D254): a launch asks its harness member's MCP bridge in its box's spec (`ImageMember::mcp`),
    /// and the lane takes that member's connections in its run's box through Hex (`Runtime::mcp`), by the run's name:
    /// what the harness sends read from it, what it's sent written to it. A run of no name here, or one let go of, has
    /// none (`Ended`). Nothing of it is a grant: its egress is what its launch named.
    #[test]
    fn s35_mcp_a_launch_asks_its_members_bridge_and_its_lane_takes_its_connections() -> anyhow::Result<()> {
        use crate::sandbox::Lanes as _;
        use std::io::{Read as _, Write as _};
        crate::rt::block_on(async {
            let (rt, _records, vms) = metered();
            rt.harnesses.lock().push_back(HELLO.to_owned());
            vms.carried()?;
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
            let specs: Vec<BoxSpec> = rt.specs.lock().iter().map(|s| serde_json::from_str(s)).collect::<Result<_, _>>()?;
            let asked: Vec<(Member, bool)> = specs.iter().flat_map(|spec| match &spec.class {
                hex_api::ClassSpec::ShardsImage(image) => image.members.iter().map(|m| (m.member.clone(), m.mcp)).collect(),
                _ => Vec::new(),
            }).collect();
            assert_eq!(asked, [(harness.clone(), true)], "its harness member's bridge, asked");
            assert_eq!(rt.sim.inspect(&BoxId::new("kiln-z7-0")?)?.grants, [], "no grant for kiln's MCP");
            let mut conn = vms.next("kiln-z7-0")?;
            assert_eq!(*rt.bridged.lock(), [("kiln-z7-0".to_owned(), harness)], "its member's connection, in its box");
            conn.to.write_all(b"{}\n")?;
            drop(conn.to);
            let mut heard = String::new();
            conn.from.read_to_string(&mut heard)?;
            assert_eq!(heard, HELLO, "what its harness sent");
            let mut sent = String::new();
            rt.answered.lock().pop().ok_or_else(|| anyhow::anyhow!("no connection's other end"))?.read_to_string(&mut sent)?;
            assert_eq!(sent, "{}\n", "what its harness was sent");
            assert!(matches!(vms.next("kiln-z7-0"), Err(Refusal::Ended)), "its run's connections, ended (Hex's `NotRunning`)");
            assert!(matches!(vms.next("kiln-z7-9"), Err(Refusal::Ended)), "no run of that name");
            drop(run);
            anyhow::Ok(())
        })
    }

    /// P1.3 AC2 (Shards D254): a harness in its microVM that calls kiln's MCP through its bridge gets kiln's answer.
    /// Its connection is taken through Hex (`Runtime::mcp`) and served by this runner's bridge (`isolated::bridge`) over
    /// the runner's own reach node, as a session's launch serves it: what the harness reads back is kiln's `initialize`,
    /// naming its session, and kiln's result for its `tools/call` of `runners`.
    #[test]
    fn p1_3_a_harness_in_its_box_calls_kilns_mcp_and_gets_kilns_answer() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let config = crate::reach::node::Config {
                mirrors: dir.path().join("mirrors"),
                adopt_policy: crate::harness::moving::stream::StoragePolicy::Off,
                sense: false,
                ..crate::reach::node::Config::for_runner("here", dir.path(), true)
            };
            let (handle, _to_server) = crate::reach::node::start(config)?;
            let here = crate::reach::local::Here { handle, me: "here".into(), host: None, session: "iso-p13".into() };
            let (rt, _records, vms) = metered();
            let says = [
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "2.1.296"}}}),
                serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "runners", "arguments": {}}}),
            ];
            rt.harnesses.lock().push_back(says.iter().map(|v| format!("{v}\n")).collect());
            let vms = Arc::new(vms);
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            let served = crate::sandbox::isolated::bridge(Arc::clone(&vms) as Arc<dyn crate::sandbox::Lanes>, "kiln-z7-0".into(), Some(here), dir.path().to_string_lossy().into_owned())?;
            crate::rt::blocking(move || served.join()).await.map_err(|e| anyhow::anyhow!("{e}"))?.map_err(|_| anyhow::anyhow!("its bridge panicked"))?;
            let sent = rt.answered.lock().pop().ok_or_else(|| anyhow::anyhow!("its harness made no connection through Hex"))?;
            // Read as its harness reads: line by line, until both its asks are answered (or kiln's side ends).
            let heard = crate::rt::blocking(move || {
                let (mut heard, mut lines) = (String::new(), std::io::BufReader::new(sent));
                let answered = |heard: &str| [1, 2].iter().all(|id| heard.lines().any(|l| serde_json::from_str::<serde_json::Value>(l).is_ok_and(|a| a.get("id").and_then(serde_json::Value::as_u64) == Some(*id))));
                while !answered(&heard) && std::io::BufRead::read_line(&mut lines, &mut heard)? > 0 {}
                std::io::Result::Ok(heard)
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))??;
            let answers: Vec<serde_json::Value> = heard.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
            let answer = |id: u64| answers.iter().find(|a| a.get("id").and_then(serde_json::Value::as_u64) == Some(id)).ok_or_else(|| anyhow::anyhow!("no answer {id}: {heard}"));
            let init = answer(1)?;
            anyhow::ensure!(init.pointer("/result/serverInfo").is_some(), "not kiln's initialize: {init}");
            anyhow::ensure!(init.pointer("/result/instructions").and_then(serde_json::Value::as_str).is_some_and(|i| i.contains("iso-p13")), "its session not named: {init}");
            let runners = answer(2)?;
            let listed = runners.pointer("/result/structuredContent/runners").is_some_and(serde_json::Value::is_array);
            let nodes_own = runners.pointer("/result/structuredContent/error").and_then(serde_json::Value::as_str) == Some("not connected to the kiln server");
            anyhow::ensure!(listed || nodes_own, "not kiln's result for runners: {runners}");
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            anyhow::Ok(())
        })
    }

    /// What a stand-in harness sends over each MCP connection [`Metered`] hands out.
    const HELLO: &str = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";

    /// One MCP connection [`Metered`] hands out, as Hex's `Runtime::mcp` answers one: its stdout what the harness
    /// sends (`says`, then its end), its stdin what it is sent, whose other end the caller of [`Bridge::new`] reads;
    /// no stderr.
    struct Bridge {
        given: Option<hex_api::Given>,
    }

    impl Bridge {
        fn new(says: &str) -> Result<(Self, std::io::PipeReader), H> {
            use std::io::Write as _;
            let pipe = |what: &'static str| std::io::pipe().map_err(|e| H::Broken(format!("{what}: {e}")));
            let (sent, to) = pipe("its stdin")?;
            let (from, mut saying) = pipe("its stdout")?;
            // Written on a thread of its own, as a harness writes: a pipe holds only so much unread.
            let says = says.to_owned();
            std::thread::Builder::new().name("hexvm-test-harness".into()).spawn(move || drop(saying.write_all(says.as_bytes()))).map_err(|e| H::Broken(e.to_string()))?;
            Ok((Bridge { given: Some(hex_api::Given { stdin: Some(to.into()), stdout: Some(from.into()), stderr: None }) }, sent))
        }
    }

    impl Proc for Bridge {
        fn pid(&self) -> u32 {
            0
        }
        fn try_wait(&mut self) -> Result<Option<hex_api::Exit>, H> {
            Ok(None)
        }
        fn wait_for(&mut self, _: Duration) -> Result<Option<hex_api::Exit>, H> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), H> {
            Ok(())
        }
        fn streams(&mut self) -> Result<hex_api::Given, H> {
            self.given.take().ok_or_else(|| H::Invalid { what: "streams", why: "given once".into() })
        }
    }

    /// Hex's simulator for its boxes, each one's harness member a program of this machine (`program`, given its
    /// member's arguments, environment and folder from the box's spec), as Hex's image runtime runs one in its VM:
    /// its stdio the member's streams, a signal to it delivered to that program alone (`signal_member`, kept in
    /// [`HexProcs::signalled`]), and its box's delete its VM's stop, the program killed. For sessions driven through
    /// Hex as a person drives them (P1.3).
    #[cfg(unix)]
    pub(crate) struct HexProcs {
        sim: SimRuntime,
        program: std::path::PathBuf,
        members: parking_lot::Mutex<std::collections::HashMap<String, hex_api::ImageMember>>,
        pids: parking_lot::Mutex<std::collections::HashMap<String, u32>>,
        /// Each signal a member was sent, by its box, in order.
        pub(crate) signalled: parking_lot::Mutex<Vec<(String, hex_api::Signal)>>,
    }

    #[cfg(unix)]
    impl HexProcs {
        pub(crate) fn new(program: &std::path::Path) -> Self {
            Self { sim: SimRuntime::new(), program: program.to_path_buf(), members: Default::default(), pids: Default::default(), signalled: Default::default() }
        }

        /// The boxes it holds.
        pub(crate) fn boxes(&self) -> Result<Vec<BoxInfo>, H> {
            self.sim.list()
        }

        /// The sandbox over it, its boxes named as a runner process of epoch 7 names those that reserve nothing.
        pub(crate) fn vms(self: &Arc<Self>) -> HexVms {
            let n = AtomicU64::new(0);
            HexVms::new(Arc::clone(self) as Arc<dyn Runtime>, move || Some(BoxName::Unreserved { epoch: 7, n: n.fetch_add(1, Ordering::Relaxed) }))
        }

        /// Its member's program in box `id` stopped, as its VM's stop stops it.
        fn stop(&self, id: &BoxId) {
            if let Some(pid) = self.pids.lock().remove(id.as_str()).and_then(|p| i32::try_from(p).ok()) {
                let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
            }
        }
    }

    /// A member's program, as Hex's `Proc` says one.
    #[cfg(unix)]
    struct MemberProgram(std::process::Child);

    #[cfg(unix)]
    fn exit_of(status: std::process::ExitStatus) -> hex_api::Exit {
        use std::os::unix::process::ExitStatusExt as _;
        match (status.code(), status.signal()) {
            (Some(c), _) => hex_api::Exit::Code(c),
            (None, Some(n)) => hex_api::Exit::Signal(n),
            (None, None) => hex_api::Exit::Unknown,
        }
    }

    #[cfg(unix)]
    impl Proc for MemberProgram {
        fn pid(&self) -> u32 {
            self.0.id()
        }
        fn try_wait(&mut self) -> Result<Option<hex_api::Exit>, H> {
            self.0.try_wait().map(|s| s.map(exit_of)).map_err(|e| H::Broken(e.to_string()))
        }
        fn wait_for(&mut self, timeout: Duration) -> Result<Option<hex_api::Exit>, H> {
            if timeout == Duration::MAX {
                return self.0.wait().map(|s| Some(exit_of(s))).map_err(|e| H::Broken(e.to_string()));
            }
            let until = std::time::Instant::now() + timeout;
            loop {
                if let Some(end) = self.try_wait()? {
                    return Ok(Some(end));
                }
                if std::time::Instant::now() >= until {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn kill(&mut self) -> Result<(), H> {
            self.0.kill().map_err(|e| H::Broken(e.to_string()))
        }
        fn streams(&mut self) -> Result<hex_api::Given, H> {
            Ok(hex_api::Given { stdin: self.0.stdin.take().map(Into::into), stdout: self.0.stdout.take().map(Into::into), stderr: self.0.stderr.take().map(Into::into) })
        }
    }

    #[cfg(unix)]
    impl Runtime for HexProcs {
        fn classes(&self) -> Vec<Class> {
            self.sim.classes()
        }
        fn create(&self, spec: BoxSpec) -> Result<BoxInfo, H> {
            if let hex_api::ClassSpec::ShardsImage(image) = &spec.class
                && let Some(harness) = image.members.iter().find(|m| m.member.kind == MemberKind::Harness)
            {
                self.members.lock().insert(spec.id.to_string(), harness.clone());
            }
            self.sim.create(spec)
        }
        fn start(&self, id: &BoxId) -> Result<(), H> {
            self.sim.start(id)
        }
        fn exec(&self, id: &BoxId, program: Program, stdio: Stdio) -> Result<Box<dyn Proc>, H> {
            self.sim.exec(id, program, stdio)
        }
        fn run(&self, spec: BoxSpec, program: Program, stdio: Stdio) -> Result<Box<dyn Proc>, H> {
            self.sim.run(spec, program, stdio)
        }
        fn signal(&self, id: &BoxId, signal: hex_api::Signal) -> Result<(), H> {
            self.sim.signal(id, signal)
        }
        fn inspect(&self, id: &BoxId) -> Result<BoxInfo, H> {
            self.sim.inspect(id)
        }
        fn usage(&self, id: &BoxId) -> Result<Usage, H> {
            self.sim.usage(id)
        }
        fn list(&self) -> Result<Vec<BoxInfo>, H> {
            self.sim.list()
        }
        fn delete(&self, id: &BoxId) -> Result<(), H> {
            self.stop(id);
            self.sim.delete(id)
        }
        fn delete_with_host_use(&self, id: &BoxId) -> Result<Option<HostUse>, H> {
            self.delete(id).map(|()| None)
        }
        fn member(&self, id: &BoxId, member: &Member) -> Result<Box<dyn Proc>, H> {
            self.sim.inspect(id)?;
            let spec = self.members.lock().get(id.as_str()).cloned().filter(|m| &m.member == member).ok_or_else(|| H::Invalid { what: "member", why: format!("box {id}'s spec names no {member} its caller drives") })?;
            let mut command = std::process::Command::new(&self.program);
            command.args(&spec.args).envs(spec.env.iter().map(|(k, v)| (k, v))).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            if let Some(dir) = &spec.workdir {
                command.current_dir(dir);
            }
            let child = command.spawn().map_err(|e| H::Broken(format!("its member's program: {e}")))?;
            self.pids.lock().insert(id.to_string(), child.id());
            Ok(Box::new(MemberProgram(child)))
        }
        fn signal_member(&self, id: &BoxId, member: &Member, signal: hex_api::Signal) -> Result<(), H> {
            self.sim.inspect(id)?;
            let pid = self.pids.lock().get(id.as_str()).copied().ok_or_else(|| H::NotRunning(id.clone(), "signal a member"))?;
            let to = nix::sys::signal::Signal::try_from(signal.number()).map_err(|e| H::Broken(e.to_string()))?;
            let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).map_err(|e| H::Broken(e.to_string()))?);
            nix::sys::signal::kill(pid, to).map_err(|_| H::NotRunning(id.clone(), "signal a member: it has ended"))?;
            self.signalled.lock().push((format!("{id}/{member}"), signal));
            Ok(())
        }
    }

    /// Hex's simulator with a VM's host use as Hex's image runtime answers it (`host_use`, and the final use
    /// `delete_with_host_use` answers, its window the whole run, `None` for a box never started), which the
    /// simulator doesn't model. Read `n` is `use_at(n)`. Its first delete may lose its answer (the box deleted,
    /// an error said), and its start may be refused, or answer `Lifecycle { Pending }` with its box started, as an
    /// image box's start does past Hex's learned patience (decision 9), `started` then answering it or its run's own
    /// failure. Its started runs may be taken to have ended on their own with
    /// no final use told (Shards' D260: a VM whose process was killed tells none), each delete with its use then
    /// refused `NotRunning` and its box left as it was, as Hex's image class refuses it; otherwise a run that ended
    /// on its own is answered its final use, as one still running is. Its credentials as Hex's image class leases
    /// them (plan step 33), which the simulator doesn't model either: a box granting one refused `Unconfigured` as
    /// it is created where it was given no lessors (`ImageClass::can_lease`), else its run's lessor asked of them as
    /// it starts (`ImageClass::run_lessor`) and kept by box; and each spec it was asked to create kept as its wire
    /// writes it.
    #[derive(Default)]
    pub(crate) struct Metered {
        sim: SimRuntime,
        started: parking_lot::Mutex<std::collections::HashSet<String>>,
        reads: AtomicU64,
        deletes: AtomicU64,
        lose_first_answer: AtomicBool,
        refuse_start: AtomicBool,
        pending_start: AtomicBool,
        /// What `started` answers in place of its box: its run's own failure (`Failed`), in these words.
        start_failed: parking_lot::Mutex<Option<String>>,
        /// How many times `started` was asked.
        followed: AtomicU64,
        ended_untold: AtomicBool,
        lessors: parking_lot::Mutex<Option<Arc<dyn hex_api::lease::Lessors>>>,
        lessees: parking_lot::Mutex<Vec<(String, Arc<dyn hex_api::lease::Lessor>)>>,
        specs: parking_lot::Mutex<Vec<String>>,
        bridged: parking_lot::Mutex<Vec<(String, Member)>>,
        /// What the harness says on each MCP connection it makes, in turn; none left, its run's connections ended.
        harnesses: parking_lot::Mutex<std::collections::VecDeque<String>>,
        /// The harness's end of each connection handed out: what it was sent.
        answered: parking_lot::Mutex<Vec<std::io::PipeReader>>,
        /// What `link` answers for a box it holds, as Hex's image class reports a run's link; none, refused as a run
        /// whose connection ended before its endpoint reported is.
        links: parking_lot::Mutex<Option<hex_api::ControlLink>>,
    }

    /// Read `n` of a VM's use: its CPU time growing as n squared, its window as n, so a read's CPUs are its
    /// growth since the read before, not its whole run's.
    fn use_at(n: u64) -> HostUse {
        HostUse { cpu_ns: n * n * 1_000_000, footprint_bytes: (64 << 20) + n, resident_bytes: (80 << 20) + n, guest_ns: vec![n * 500_000], window: Duration::from_millis(n * 4), charged: hex_api::Charged::ToThread, paused: Duration::ZERO }
    }

    /// A VM's final use, as its delete reads it with its end.
    fn final_use() -> HostUse {
        HostUse { cpu_ns: 90_000_000, footprint_bytes: 96 << 20, resident_bytes: 112 << 20, guest_ns: vec![70_000_000], window: Duration::from_secs(1), charged: hex_api::Charged::ToThread, paused: Duration::ZERO }
    }

    /// D265: a VM's host CPU is its process's CPU time where its OS charges its vCPUs' guest time to it, that and its
    /// vCPUs' beside it where it doesn't, and, where its run host can't say, no less than its vCPUs ran.
    #[test]
    fn a_vms_host_cpu_counts_its_guest_time_once_however_its_os_charges_it() {
        let at = |charged| HostUse { cpu_ns: 30, guest_ns: vec![50, 20], charged, ..HostUse::default() };
        assert_eq!(host_cpu_ns(&at(hex_api::Charged::ToThread)), 30);
        assert_eq!(host_cpu_ns(&at(hex_api::Charged::Apart)), 100);
        assert_eq!(host_cpu_ns(&at(hex_api::Charged::Unknown)), 70);
        let held = HostUse { cpu_ns: 90, guest_ns: vec![50, 20], ..HostUse::default() };
        assert_eq!(host_cpu_ns(&held), 90, "unknown, its CPU time past its guest time's is all of it");
        let huge = HostUse { cpu_ns: u64::MAX, guest_ns: vec![u64::MAX, 1], charged: hex_api::Charged::Apart, ..HostUse::default() };
        assert_eq!(host_cpu_ns(&huge), u64::MAX, "saturates, never wraps");
    }

    impl Runtime for Metered {
        fn classes(&self) -> Vec<Class> {
            self.sim.classes()
        }
        fn create(&self, spec: BoxSpec) -> Result<BoxInfo, H> {
            self.specs.lock().push(serde_json::to_string(&spec).map_err(|e| H::Broken(e.to_string()))?);
            if matches!(&spec.class, hex_api::ClassSpec::ShardsImage(image) if !image.credentials.is_empty()) && self.lessors.lock().is_none() {
                return Err(H::Unconfigured { what: "lessors for its image VMs' credentials", why: "given none".into() });
            }
            self.sim.create(spec)
        }
        fn start(&self, id: &BoxId) -> Result<(), H> {
            if self.refuse_start.load(Ordering::Acquire) {
                return Err(H::Invalid { what: "start", why: "refused by the test".into() });
            }
            if !self.sim.inspect(id)?.credentials.is_empty() {
                let lessors = self.lessors.lock().clone().ok_or_else(|| H::Broken("a box granting credentials with no lessors".into()))?;
                let lessor = lessors.lessor(id)?;
                self.lessees.lock().push((id.to_string(), lessor));
            }
            self.sim.start(id)?;
            self.started.lock().insert(id.to_string());
            if self.pending_start.load(Ordering::Acquire) {
                return Err(H::Lifecycle { id: id.clone(), cause: hex_api::LifecycleCause::Pending, why: None });
            }
            Ok(())
        }
        /// As Hex's image class answers it once a boot has come to its end: [`Metered::start_failed`]'s failure, or
        /// the box as inspect answers it.
        fn started(&self, id: &BoxId) -> Result<BoxInfo, H> {
            self.followed.fetch_add(1, Ordering::AcqRel);
            if let Some(why) = self.start_failed.lock().clone() {
                return Err(H::Failed { id: id.clone(), why });
            }
            self.sim.inspect(id)
        }
        fn exec(&self, id: &BoxId, program: Program, stdio: Stdio) -> Result<Box<dyn Proc>, H> {
            self.sim.exec(id, program, stdio)
        }
        fn run(&self, spec: BoxSpec, program: Program, stdio: Stdio) -> Result<Box<dyn Proc>, H> {
            self.sim.run(spec, program, stdio)
        }
        fn signal(&self, id: &BoxId, signal: hex_api::Signal) -> Result<(), H> {
            self.sim.signal(id, signal)
        }
        fn inspect(&self, id: &BoxId) -> Result<BoxInfo, H> {
            self.sim.inspect(id)
        }
        fn usage(&self, id: &BoxId) -> Result<Usage, H> {
            self.sim.usage(id)
        }
        fn list(&self) -> Result<Vec<BoxInfo>, H> {
            self.sim.list()
        }
        fn delete(&self, id: &BoxId) -> Result<(), H> {
            self.sim.delete(id)
        }
        fn member(&self, id: &BoxId, member: &Member) -> Result<Box<dyn Proc>, H> {
            self.sim.member(id, member)
        }
        fn signal_member(&self, id: &BoxId, member: &Member, signal: hex_api::Signal) -> Result<(), H> {
            self.sim.signal_member(id, member, signal)
        }
        /// As Hex's image class answers it: `Invalid` where its box's spec asks no bridge of `member`, `NoSuchBox`
        /// once its box is gone; else its harness's next connection ([`Bridge`], [`Metered::harnesses`]), and
        /// `NotRunning` where it makes no more.
        fn mcp(&self, id: &BoxId, member: &Member) -> Result<Box<dyn Proc>, H> {
            let info = self.sim.inspect(id)?;
            let asked = self.specs.lock().iter().any(|s| serde_json::from_str::<BoxSpec>(s).is_ok_and(|spec| spec.id == info.id && matches!(&spec.class, hex_api::ClassSpec::ShardsImage(image) if image.members.iter().any(|m| &m.member == member && m.mcp))));
            if !asked {
                return Err(H::Invalid { what: "mcp", why: format!("box {id}'s spec asks no MCP bridge of {member}") });
            }
            self.bridged.lock().push((id.to_string(), member.clone()));
            let says = self.harnesses.lock().pop_front().ok_or_else(|| H::NotRunning(id.clone(), "mcp: its run ended"))?;
            let (bridge, sent) = Bridge::new(&says)?;
            self.answered.lock().push(sent);
            Ok(Box::new(bridge))
        }
        /// As Hex's image class answers it: `NoSuchBox` once its box is gone; else [`Metered::links`]'s.
        fn link(&self, id: &BoxId) -> Result<hex_api::ControlLink, H> {
            self.sim.inspect(id)?;
            self.links.lock().clone().ok_or_else(|| H::NotRunning(id.clone(), "link: its run ended"))
        }
        fn delete_with_host_use(&self, id: &BoxId) -> Result<Option<HostUse>, H> {
            self.deletes.fetch_add(1, Ordering::AcqRel);
            if self.ended_untold.load(Ordering::Acquire) && self.started.lock().contains(id.as_str()) {
                self.sim.inspect(id)?;
                return Err(H::NotRunning(id.clone(), "delete with its host use: its run ended on its own, its VM telling none of its use"));
            }
            self.sim.delete(id)?;
            let started = self.started.lock().remove(id.as_str());
            if self.lose_first_answer.swap(false, Ordering::AcqRel) {
                return Err(H::Invalid { what: "delete", why: "its answer was lost".into() });
            }
            Ok(started.then(final_use))
        }
        fn host_use(&self, id: &BoxId) -> Result<HostUse, H> {
            self.sim.inspect(id)?;
            Ok(use_at(self.reads.fetch_add(1, Ordering::AcqRel) + 1))
        }
        fn volumes(&self) -> Result<Vec<hex_api::HomeVolume>, H> {
            self.sim.volumes()
        }
        fn clear_volume(&self, name: &str) -> Result<(), H> {
            self.sim.clear_volume(name)
        }
    }

    /// Kiln plan 01a1dd2e…, P6.2 (Shards' D271, D281, through Hex's P6.2): a launch's volumes reach Hex in its box's
    /// spec, each to its harness member by its name in the node's Shards home, with its bound, and its box is admitted
    /// with their bounds together as its disk, from which Hex draws each bound. The home lists them with their bounds;
    /// a clearing is refused `Volume { InUse }` while its run holds one, its files kept; once its run has ended it's
    /// cleared, and cleared again it's `Volume { Unknown }`. A volume given to a member the launch doesn't drive is
    /// refused, and leaves no box.
    #[test]
    fn p6_2_a_launchs_volumes_reach_hex_in_its_spec_with_their_bounds_as_its_disk() -> anyhow::Result<()> {
        use kiln_seams::sandbox::{KeptVolume, Member as Who, Volume, VolumeCause};
        let (gib, mib) = (std::num::NonZeroU64::MIN.saturating_add((1 << 30) - 1), std::num::NonZeroU64::MIN.saturating_add((1 << 20) - 1));
        let volume = |name: &str, bound: std::num::NonZeroU64, to: &str| Volume { name: name.into(), bound, at: format!("/volumes/{name}"), members: vec![Who(to.into())], read_only: false };
        let (rt, _records, hex) = metered();
        crate::rt::block_on(async move {
            let given = vec![volume("kiln-agent-a", gib, "claude"), volume("kiln-agent-b", mib, "claude")];
            let run = hex.launch(Launch { volumes: given, ..launch(Egress::Only(Vec::new())) }).await?;
            let specs = rt.specs.lock().clone();
            let spec: BoxSpec = serde_json::from_str(specs.first().ok_or_else(|| anyhow::anyhow!("no box was asked for"))?)?;
            assert_eq!(spec.allocation.as_ref().map(|a| a.resources.disk_bytes), Some(gib.get() + mib.get()), "its volumes' bounds together, as its disk");
            let ClassSpec::ShardsImage(image) = spec.class else { anyhow::bail!("its box isn't a Shards image's") };
            let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
            let want = |name: &str, bound| hex_api::ImageVolume { name: name.into(), bound, at: format!("/volumes/{name}"), members: vec![harness.clone()], read_only: false };
            assert_eq!(image.volumes, [want("kiln-agent-a", gib), want("kiln-agent-b", mib)], "each to its harness member, by its name in the home");
            let bounds = |kept: Vec<KeptVolume>| kept.into_iter().map(|k| (k.name, k.bound)).collect::<Vec<_>>();
            assert_eq!(bounds(hex.volumes().await?), [("kiln-agent-a".to_owned(), Some(gib.get())), ("kiln-agent-b".to_owned(), Some(mib.get()))]);
            let held = hex.clear_volume("kiln-agent-a".into()).await;
            assert!(matches!(held, Err(Refusal::Volume { cause: VolumeCause::InUse, .. })), "{held:?}");
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            assert_eq!(hex.clear_volume("kiln-agent-a".into()).await, Ok(()), "once its run has ended");
            assert_eq!(bounds(hex.volumes().await?), [("kiln-agent-b".to_owned(), Some(mib.get()))]);
            let gone = hex.clear_volume("kiln-agent-a".into()).await;
            assert!(matches!(gone, Err(Refusal::Volume { cause: VolumeCause::Unknown, .. })), "{gone:?}");
            let others = hex.launch(Launch { volumes: vec![volume("kiln-agent-c", mib, "codex")], ..launch(Egress::Only(Vec::new())) }).await.err();
            assert!(matches!(&others, Some(Refusal::Invalid { what: "a volume", why }) if why.contains("codex")), "{others:?}");
            assert_eq!(rt.sim.list()?, [], "a refused launch leaves no box");
            anyhow::Ok(())
        })
    }

    /// The sandbox over [`Metered`], its charges kept in records of its own.
    fn metered() -> (Arc<Metered>, Arc<SimRecords>, HexVms) {
        let (rt, records) = (Arc::new(Metered::default()), Arc::new(SimRecords::new()));
        let n = AtomicU64::new(0);
        let vms = HexVms::new(Arc::<Metered>::clone(&rt), move || Some(BoxName::Unreserved { epoch: 7, n: n.fetch_add(1, Ordering::Relaxed) })).with_ledger(Arc::<SimRecords>::clone(&records));
        (rt, records, vms)
    }

    /// The charge kept for VM `vm`, if any.
    async fn charged(records: &SimRecords, vm: &str) -> anyhow::Result<Option<Charged>> {
        let row = records.get(USE, vm.as_bytes(), Consistency::Linearizable).await?;
        Ok(row.map(|r| serde_json::from_slice(&r.value)).transpose()?)
    }

    /// Reads its output until its end is said: the charge kept for `vm` at that moment.
    async fn charged_as_it_ends(run: &dyn Run, records: &SimRecords, vm: &str) -> anyhow::Result<(Exit, Option<Charged>)> {
        while let Some(said) = run.next().await {
            if let Output::Exited(end) = said {
                return Ok((end, charged(records, vm).await?));
            }
        }
        anyhow::bail!("its run ended with no end said")
    }

    /// #73 part 7 slice 3 (plan step 17): a run's use is read on its charge's cadence through its meter, its CPUs
    /// over the window since the read before. A kill whose delete loses its answer (its box deleted) has its
    /// delete asked again as its end is said; that one answers `NoSuchBox`, so the run ended, and it's charged
    /// the use last read, kept in kiln's records.
    #[test]
    fn s17_p7_s3_a_retried_delete_finding_its_box_gone_charges_the_use_last_read() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, records, vms) = metered();
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            let meter = vms.meter("kiln-z7-0").ok_or_else(|| anyhow::anyhow!("a live run has its meter"))?;
            assert_eq!(meter.read()?, Used { cpu_milli: 250, footprint_bytes: use_at(1).footprint_bytes }, "1 ms of CPU over its first 4 ms");
            assert_eq!(meter.read()?, Used { cpu_milli: 750, footprint_bytes: use_at(2).footprint_bytes }, "3 ms more over 4 ms more");
            rt.lose_first_answer.store(true, Ordering::Release);
            run.kill();
            let (end, kept) = charged_as_it_ends(run.as_ref(), &records, "kiln-z7-0").await?;
            assert_eq!(end, Exit::Killed);
            assert_eq!(rt.deletes.load(Ordering::Acquire), 2, "its delete asked again, which found it gone");
            assert_eq!(kept, Some(Charged::of(&use_at(2), Charge::LastRead)), "charged the use last read");
            assert_eq!(rt.sim.list()?, []);
            assert!(matches!(meter.read(), Err(H::NoSuchBox(_))), "a VM gone reads nothing");
            drop((run, meter));
            assert!(vms.meter("kiln-z7-0").is_none(), "a run let go of has no meter");
            anyhow::Ok(())
        })
    }

    /// #73 part 7 slice 3: the final use a delete answers is in kiln's records before the run's end is said, both
    /// for a run that ended on its own and for a kill, whose final use is charged over any use read before it.
    #[test]
    fn s17_p7_s3_the_final_use_is_kept_before_its_end_is_said() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (_rt, records, vms) = metered();
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            run.close_stdin();
            let (end, kept) = charged_as_it_ends(run.as_ref(), &records, "kiln-z7-0").await?;
            assert_eq!(end, Exit::Code(0));
            assert_eq!(kept, Some(Charged::of(&final_use(), Charge::Final)), "kept as its end is said");
            let killed = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            vms.meter("kiln-z7-1").ok_or_else(|| anyhow::anyhow!("a live run has its meter"))?.read()?;
            killed.kill();
            let (end, kept) = charged_as_it_ends(killed.as_ref(), &records, "kiln-z7-1").await?;
            assert_eq!(end, Exit::Killed);
            assert_eq!(kept, Some(Charged::of(&final_use(), Charge::Final)), "its final use, not the one read before");
            anyhow::Ok(())
        })
    }

    /// #73 part 7 slice 3: a run that never started (its start refused) is refused, its box deleted, and charged
    /// nothing: its delete answers no use, and none was read.
    #[test]
    fn s17_p7_s3_a_run_that_never_started_is_charged_nothing() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, records, vms) = metered();
            rt.refuse_start.store(true, Ordering::Release);
            let refused = vms.launch(launch(Egress::Only(Vec::new()))).await.err();
            assert!(matches!(refused, Some(Refusal::Invalid { what: "start", .. })), "{refused:?}");
            assert_eq!(rt.deletes.load(Ordering::Acquire), 1, "the box it made was deleted");
            assert_eq!(rt.sim.list()?, []);
            assert_eq!(charged(&records, "kiln-z7-0").await?, None, "charged nothing");
            assert!(vms.meter("kiln-z7-0").is_none());
            anyhow::Ok(())
        })
    }

    /// r41 (jupiter, 2026-11-18T07:07:53Z; Hex's `hex.image.boot` ran out at its learned 7.745 s): a start past Hex's
    /// patience answers `Lifecycle { Pending }`, its boot going on (decision 9), and the launch follows that boot to its
    /// answer through `started` and takes its run. Red: the answer taken as the start's refusal, the launch refused
    /// "its microVM isn't valid: box kiln-z7-0: native operation is pending", r41's words, and its box deleted.
    #[test]
    fn s17_p7_a_start_past_hexs_patience_is_followed_to_its_run() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, _records, vms) = metered();
            rt.pending_start.store(true, Ordering::Release);
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            assert_eq!(rt.followed.load(Ordering::Acquire), 1, "its boot followed once, by started");
            run.stdin(b"one\n".to_vec()).await?;
            run.close_stdin();
            let (out, ends) = drain(run.as_ref()).await;
            assert_eq!(String::from_utf8_lossy(&out), "one\n");
            assert_eq!(ends, [Exit::Code(0)]);
            anyhow::Ok(())
        })
    }

    /// A start followed to its run's own failure (Hex's `Failed`: its command never started, or its VM failed; Shards'
    /// D249) is refused `Failed` in Hex's words, never as a launch that isn't valid, and its box is deleted. Red: Hex's
    /// `Failed` taken for an invalid microVM.
    #[test]
    fn s17_p7_a_start_followed_to_its_runs_failure_is_refused_failed() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, _records, vms) = metered();
            rt.pending_start.store(true, Ordering::Release);
            *rt.start_failed.lock() = Some("its command never started: no such file".into());
            let refused = vms.launch(launch(Egress::Only(Vec::new()))).await.err();
            assert_eq!(refused, Some(Refusal::Failed("its command never started: no such file".into())));
            assert_eq!(refused.map(|r| r.to_string()).as_deref(), Some("its run failed: its command never started: no such file"));
            assert_eq!(rt.sim.list()?, [], "its box deleted");
            anyhow::Ok(())
        })
    }

    /// Kiln goal af2998eb, Phase 7: a run that ended before its delete with no final use told (as a VM whose process
    /// was killed tells none) is refused `NotRunning` by Hex's delete with its use, which leaves its box as it was;
    /// kiln then deletes it plainly and charges the use last read, kept before its end is said. (A box whose VM told
    /// its final use is charged it, `Charge::Final`, as the tests above hold.)
    #[test]
    fn p7_a_run_ended_with_no_final_use_told_goes_by_a_plain_delete_charged_its_last_read() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, records, vms) = metered();
            rt.ended_untold.store(true, Ordering::Release);
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            vms.meter("kiln-z7-0").ok_or_else(|| anyhow::anyhow!("a live run has its meter"))?.read()?;
            run.kill();
            let (end, kept) = charged_as_it_ends(run.as_ref(), &records, "kiln-z7-0").await?;
            assert_eq!(end, Exit::Killed);
            assert_eq!(kept, Some(Charged::of(&use_at(1), Charge::LastRead)), "charged the use last read");
            assert_eq!(rt.deletes.load(Ordering::Acquire), 1, "asked for its use once, then deleted plainly");
            assert_eq!(rt.sim.list()?, [], "its box gone");
            anyhow::Ok(())
        })
    }

    /// Credential `reference`'s value in the store the tests' broker leases from: never in a spec, a log or the VM.
    const REFERENCE: &str = "providers/anthropic";
    /// What stands for it in its run's requests (Shards' D242), as kiln's broker mints one.
    const STANDS: &str = "kiln-placeholder-0123456789abcdef";
    const VALUE: &str = "sk-ant-api03-s33-never-in-a-spec";

    /// Claude Code's launch reaching api.anthropic.com by TCP on 443, granted [`REFERENCE`] toward it.
    fn granted() -> Launch {
        let credentials = vec![kiln_seams::sandbox::CredentialGrant { reference: REFERENCE.to_owned(), toward: vec!["api.anthropic.com".to_owned()], placeholder: STANDS.to_owned() }];
        Launch { credentials, ..launch(Egress::Only(vec!["api.anthropic.com:443".into()])) }
    }

    /// #74 credentials (plan step 33, Shards' D242): a launch granting a credential reaches Hex with it by reference,
    /// to its harness member toward its host, and a lessor of kiln's (`secrets::lessor::Lessors`, over the run-lease
    /// broker) asked for its run as it starts, which leases the value by that reference alone. No spec Hex was asked
    /// to create holds the value.
    #[test]
    fn s33_a_credential_grant_reaches_hex_by_reference_with_a_lessor() -> anyhow::Result<()> {
        use kiln_seams::secrets::{SecretValue, Secrets as _, SimSecrets};

        let clock = kiln_seams::clock::SimClock::new();
        let lessors = crate::rt::block_on(async move {
            let secrets = Arc::new(SimSecrets::new(Arc::new(clock.clone())));
            secrets.create(REFERENCE, SecretValue::new(VALUE.as_bytes().to_vec())).await.map_err(anyhow::Error::msg)?;
            let broker = crate::secrets::broker::Broker::open(secrets, crate::store::Store::in_memory()?, Arc::new(clock.clone())).await?;
            anyhow::Ok(crate::secrets::lessor::Lessors::new(Arc::new(broker), Arc::new(clock.clone())))
        })?;
        let (rt, _records, vms) = metered();
        *rt.lessors.lock() = Some(Arc::new(lessors));
        let vms = vms.leasing();
        anyhow::ensure!(vms.holds().credentials, "a sandbox whose runtime leases says it holds no credentials");
        let (vms, run) = crate::rt::block_on(async move {
            let run = vms.launch(granted()).await?;
            anyhow::Ok((vms, run))
        })?;
        let id = BoxId::new("kiln-z7-0")?;
        let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
        let by_reference = hex_api::CredentialGrant { member: harness, reference: REFERENCE.to_owned(), toward: vec!["api.anthropic.com".to_owned()], placeholder: STANDS.to_owned() };
        assert_eq!(rt.sim.inspect(&id)?.credentials, [by_reference], "its grant, by reference, to its harness member");
        let specs = rt.specs.lock().clone();
        anyhow::ensure!(specs.len() == 1 && specs.iter().all(|s| s.contains(REFERENCE) && !s.contains(VALUE)), "a spec holds the value or no reference: {specs:?}");
        let lessee = rt.lessees.lock().iter().find(|(b, _)| b == "kiln-z7-0").map(|(_, l)| Arc::clone(l));
        let lessor = lessee.ok_or_else(|| anyhow::anyhow!("no lessor was asked for its run"))?;
        // As Hex's run host asks, off kiln's runtime: the value leased by its reference.
        let leased = lessor.lease(REFERENCE, None).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(leased.value.expose() == VALUE.as_bytes(), "the lessor leased another value");
        lessor.release(&leased.lease);
        crate::rt::block_on(async move {
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            drop(vms);
            anyhow::Ok(())
        })
    }

    /// #74 credentials (plan step 33): where no broker leases this machine's credentials, a launch granting one is
    /// refused, typed (`Unsupported`, [`super::NO_BROKER`]), and leaves no box: never run without its credential.
    /// A grant toward a host its egress doesn't reach is `Invalid` first, as any sandbox's is.
    #[test]
    fn s33_a_credential_grant_with_no_broker_is_refused_typed() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (sim, vms) = vms();
            anyhow::ensure!(!vms.holds().credentials, "a sandbox with no broker says it holds credentials");
            let refused = vms.launch(granted()).await.err();
            anyhow::ensure!(matches!(&refused, Some(Refusal::Unsupported(why)) if why == super::NO_BROKER), "{refused:?}");
            let unreached = Launch { egress: Egress::Only(vec!["example.com:443".into()]), ..granted() };
            let refused = vms.launch(unreached).await.err();
            anyhow::ensure!(matches!(&refused, Some(Refusal::Invalid { what: "a credential grant", .. })), "{refused:?}");
            assert_eq!(sim.list()?, [], "a refused launch leaves no box");
            anyhow::Ok(())
        })
    }

    /// Plan step 33 (Shards' D242, step 8; Hex's C8): a launch's sign-in reaches Hex as its harness member's, by its
    /// name in kiln's store and its provider's CLI, toward each host once in lowercase, with the placeholders an earlier
    /// capture gave its CLI. Where no broker leases this machine's credentials it is refused, typed, and leaves no box.
    #[test]
    fn s33_a_sign_in_reaches_hex_as_its_members_with_its_cli_and_earlier_capture() -> anyhow::Result<()> {
        use crate::secrets::signin::{Provider, SignIn};

        let earlier = hex_api::Captured { access: "sign-ins/claude/owner/access".into(), access_placeholder: format!("kiln-placeholder-{}", "a".repeat(64)), refresh_placeholder: Some(format!("kiln-placeholder-{}", "b".repeat(64))) };
        let sign_in = SignIn { provider: Provider::ClaudeCode, name: "claude/owner".into(), toward: vec!["API.anthropic.com".into(), "api.anthropic.com".into()], captured: Some(earlier.clone()) };
        let reaching = || launch(Egress::Only(vec!["api.anthropic.com:443".into(), "platform.claude.com:443".into()]));
        let (rt, _records, hex) = metered();
        let hex = hex.leasing();
        let granted = [sign_in.clone()];
        let (hex, run) = crate::rt::block_on(async move {
            let run = hex.launch_sized(reaching(), None, &granted).await?;
            anyhow::Ok((hex, run))
        })?;
        let specs = rt.specs.lock().clone();
        let spec: BoxSpec = serde_json::from_str(specs.first().ok_or_else(|| anyhow::anyhow!("no box was asked for"))?)?;
        let ClassSpec::ShardsImage(image) = spec.class else { anyhow::bail!("its box isn't a Shards image's") };
        let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
        let want = hex_api::SignInGrant { member: harness, sign_in: "claude/owner".into(), cli: hex_api::SignInCli::ClaudeCode, toward: vec!["api.anthropic.com".into()], captured: Some(earlier) };
        assert_eq!(image.sign_ins, [want], "its sign-in, by its name, to its harness member");
        crate::rt::block_on(async move {
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            drop(hex);
            anyhow::Ok(())
        })?;
        crate::rt::block_on(async move {
            let (sim, unleased) = vms();
            let refused = unleased.launch_sized(reaching(), None, &[sign_in]).await.err();
            anyhow::ensure!(matches!(&refused, Some(Refusal::Unsupported(why)) if why == super::NO_BROKER), "{refused:?}");
            assert_eq!(sim.list()?, [], "a refused launch leaves no box");
            anyhow::Ok(())
        })
    }

    /// Kiln plan 01a1cd8e…, P1.4 (Shards' D277, through Hex's member scope on `ImageShare`): a launch's shares reach Hex given
    /// to the members they name, its harness by its kind, and one given to none to its run's root alone; its folder, which
    /// none of them shares, is given to its harness, which works in it from its first instruction. A share given to a
    /// member it doesn't drive is refused, typed, asking Hex for no box.
    #[test]
    fn p1_4_a_launchs_shares_reach_hex_given_to_their_members_and_its_folder_to_its_harness() -> anyhow::Result<()> {
        use kiln_seams::sandbox::{Member as Who, Share};
        crate::rt::block_on(async {
            let (rt, _records, vms) = metered();
            let share = |host: &str, at: &str, writable: bool, members: &[&str]| Share { host: host.into(), at: at.into(), writable, members: members.iter().map(|m| Who((*m).to_owned())).collect() };
            let shares = vec![share("/Users/ada/proj", "/work/proj", true, &["claude"]), share("/Users/ada/plugins", "/plugins/a", false, &["claude"]), share("/Users/ada/cache", "/cache", true, &[])];
            let run = vms.launch(Launch { shares, ..launch(Egress::Only(Vec::new())) }).await?;
            let specs = rt.specs.lock().clone();
            let spec: BoxSpec = serde_json::from_str(specs.first().ok_or_else(|| anyhow::anyhow!("no box was asked for"))?)?;
            let ClassSpec::ShardsImage(image) = spec.class else { anyhow::bail!("its box isn't a Shards image's") };
            let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
            let mount = |source: &str, destination: &str, read_only: bool, members: Vec<Member>| ImageShare { source: source.into(), destination: destination.into(), read_only, members, exec: true };
            let given = [
                mount("/Users/ada/proj", "/work/proj", false, vec![harness.clone()]),
                mount("/Users/ada/plugins", "/plugins/a", true, vec![harness.clone()]),
                mount("/Users/ada/cache", "/cache", false, Vec::new()),
                mount("/work/project", "/work/project", false, vec![harness.clone()]),
            ];
            assert_eq!(image.shares, given, "each share given to the members it names, and its folder to its harness");
            let elsewhere = vec![share("/Users/ada/data", "/data", true, &["claude", "helper"])];
            let refused = vms.launch(Launch { shares: elsewhere, ..launch(Egress::Only(Vec::new())) }).await.err();
            assert!(matches!(&refused, Some(Refusal::Unsupported(why)) if why.contains("\"helper\"")), "{refused:?}");
            assert_eq!(rt.specs.lock().len(), 1, "a refused launch asks Hex for no box");
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            anyhow::Ok(())
        })
    }

    /// Kiln goal 01a1ec34599974448f6b7663ddb07001 (Shards' D286, Hex's `ShardsImage::served`): a launch's folder another
    /// server serves reaches Hex by its source, Hex asking the server its runtime was bound for its stream as the box
    /// boots. Do launch a run whose folder lies in a folder served writable to its harness, on microVMs bound a server of
    /// that source. Expect its box's image to serve it by its source at its place, writable, given to its harness, no
    /// folder of the machine's shared at its folder, and the server asked for one stream. Do launch it on microVMs bound
    /// no server, and give the folder to a member the launch doesn't drive. Expect each refused Unsupported, the first
    /// saying why ([`NO_SERVER`]), the second naming the member, and no box asked for either.
    #[test]
    fn g265_a_launchs_served_folder_reaches_hex_by_its_source_and_is_no_share_of_the_machine() -> anyhow::Result<()> {
        use kiln_seams::sandbox::{Member as Who, Served};
        crate::rt::block_on(async {
            let servers = hex_api::serve::sim::SimServers::new();
            servers.serve("0123456789abcdef0123456789abcdef").map_err(|e| anyhow::anyhow!("{e}"))?;
            let rt = Arc::new(Metered { sim: SimRuntime::new().with_servers(Arc::new(servers.clone())), ..Metered::default() });
            let n = AtomicU64::new(0);
            let vms = HexVms::new(Arc::<Metered>::clone(&rt), move || Some(BoxName::Unreserved { epoch: 7, n: n.fetch_add(1, Ordering::Relaxed) })).serving();
            assert!(vms.holds().served, "microVMs bound a server hold served folders");
            let served = |members: &[&str]| Served { source: "0123456789abcdef0123456789abcdef".into(), at: "/work".into(), writable: true, members: members.iter().map(|m| Who((*m).to_owned())).collect() };
            let run = vms.launch(Launch { served: vec![served(&["claude"])], ..launch(Egress::Only(Vec::new())) }).await?;
            let specs = rt.specs.lock().clone();
            let spec: BoxSpec = serde_json::from_str(specs.first().ok_or_else(|| anyhow::anyhow!("no box was asked for"))?)?;
            let ClassSpec::ShardsImage(image) = spec.class else { anyhow::bail!("its box isn't a Shards image's") };
            let harness = Member { kind: MemberKind::Harness, name: "claude".into() };
            assert_eq!(image.served, [hex_api::ServedMount { source: "0123456789abcdef0123456789abcdef".into(), destination: "/work".into(), read_only: false, members: vec![harness] }]);
            assert!(image.shares.is_empty(), "its folder, in a served folder, is no share of the machine's: {:?}", image.shares);
            assert_eq!(servers.made().map_err(|e| anyhow::anyhow!("{e}"))?, 1, "its stream asked of the server once, as its box booted");
            let other = vms.launch(Launch { served: vec![served(&["helper"])], ..launch(Egress::Only(Vec::new())) }).await.err();
            assert!(matches!(&other, Some(Refusal::Unsupported(why)) if why.contains("\"helper\"")), "{other:?}");
            let (unbound, _, plain) = metered();
            assert!(!plain.holds().served, "microVMs bound no server hold no served folder");
            let refused = plain.launch(Launch { served: vec![served(&["claude"])], ..launch(Egress::Only(Vec::new())) }).await.err();
            assert!(matches!(&refused, Some(Refusal::Unsupported(why)) if why == NO_SERVER), "{refused:?}");
            assert!(unbound.specs.lock().is_empty(), "a refused launch asks Hex for no box");
            assert_eq!(rt.specs.lock().len(), 1, "a refused launch asks Hex for no box");
            run.kill();
            let (_, ends) = drain(run.as_ref()).await;
            assert_eq!(ends, [Exit::Killed]);
            anyhow::Ok(())
        })
    }

    /// Kiln plan step 35's `/runs/control`: a run's link is Hex's agent-control link to its microVM (`Runtime::link`),
    /// each end's TLS said by the names rustls gives it, or by its IANA code where rustls names none, and its lanes as
    /// Hex gives them, `mcp:0` among them; the same each time it's asked. A link Hex refuses is none.
    #[test]
    fn s35_a_runs_link_is_hexs_agent_control_link_its_ends_by_rustls_names_or_iana_codes() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (rt, _records, vms) = metered();
            let end = |suite_name, group_name| hex_api::Negotiated { suite: 0x1302, suite_name, group: 0x11ec, group_name };
            let lanes: Vec<String> = ["control", "exec", "log:run", "mcp:0"].map(String::from).into();
            *rt.links.lock() = Some(hex_api::ControlLink { controller: end(Some("TLS13_AES_256_GCM_SHA384"), Some("X25519MLKEM768")), endpoint: end(None, None), lanes: lanes.clone() });
            let run = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            let said = |suite: &str, group: &str| kiln_ci::facts::Negotiated { suite: suite.into(), group: group.into() };
            let want = Link { controller: said("TLS13_AES_256_GCM_SHA384", "X25519MLKEM768"), endpoint: said("0x1302", "0x11ec"), lanes };
            assert_eq!(run.link().await, Some(want.clone()));
            assert_eq!(run.link().await, Some(want), "the same each time it's asked");
            *rt.links.lock() = None;
            let unlinked = vms.launch(launch(Egress::Only(Vec::new()))).await?;
            assert_eq!(unlinked.link().await, None, "a link Hex refuses is none");
            for run in [run, unlinked] {
                run.kill();
                let (_, ends) = drain(run.as_ref()).await;
                assert_eq!(ends, [Exit::Killed]);
            }
            anyhow::Ok(())
        })
    }
}
