# Releases

kiln builds and ships itself: every push to the release branch (`main`) runs `.kiln/release.yaml`,
which builds every platform's binary from that commit, all at once, each on a machine of its own
platform where kiln has one. By the time that commit is deployed, its binaries are usually ready,
and every runner upgrades as soon as the server runs it. The server also starts the pipeline on
its own commit when a platform's binary is missing (below), and it runs from **System → Builds →
Build every platform** (or the Runners page, when a machine's platform has no build yet), on a tag
(`v*`), or by hand. A newer push replaces a build still under way.

1. Three jobs, at once, each building the UI first, then its binaries with `ci/release/build.sh`:
   - `linux`, on the server's own Linux runner: x86_64 and aarch64, static musl.
   - `windows`, on the same runner: x86_64, cross-built with zig.
   - `macos`, on a Mac: Apple silicon only (kiln doesn't run on Intel Macs), built natively with
     the Mac's own toolchain and SDK, minimum macOS 11. It `requires` a Mac with cargo and node,
     so it waits for one rather than going to a Mac without developer tools. On Linux, `build.sh` can cross-build them too (zig, linking against
     `ci/release/macos-stubs`: text stubs listing the symbols kiln imports from CoreFoundation,
     IOKit and libobjc, which macOS binds to the real libraries at load time). If a dependency
     starts importing something new, `ci/release/regen-macos-stubs.sh` rebuilds the stubs.
2. Each job leaves its binaries as artifacts (`dist/kiln-<target>`). As each job succeeds, the
   server keeps each one that isn't its own platform as that platform's binary (`[updates]` names
   the pipeline: `release_repo = "hyper-light/kiln"`, `release_pipeline = "release"`,
   `release_branch = "main"`), recording the run and commit. No token is involved. A server that
   knows the commit it runs keeps only builds of that commit, so no platform runs ahead of the
   server or behind it: a push's binaries wait in its run until the server runs that commit, and
   are kept then.
3. Every runner can then be upgraded remotely, from the Runners page or System → Updates; the
   server keeps release binaries immutably and content-addressed under `binaries/<target>/<sha256>`
   (retaining at least the 3 most recent builds per target plus every active rollout target), serves
   its own binary from a startup-opened file descriptor (never re-opening a replaced `/proc/self/exe`),
   and supports RFC 9110 `Range` / `If-Range` / `206 Partial Content` / `416 Range Not Satisfiable`
   with `ETag`, `Accept-Ranges: bytes`, `Content-Length`, and explicit stream error propagation on
   `/dl/kiln`, `/dl/kiln/<target>`, and `/dl/kiln/<target>/<build>`. Runners check local staged
   digests first, resume `.part` downloads with jittered exponential backoff and RFC 6298
   RTT-derived stall timeouts, validate ELF64 / Mach-O 64 / PE executable headers + architecture +
   SHA-256 statically off async shards, sign staged builds fail-fast on macOS **before** atomic
   rename (never exposing an unsigned binary at the destination), and perform rename-aside with
   guaranteed `.old-<pid>` rollback on Windows.

**Each runner has an update policy, and nothing is forced.** System → Updates sets it for one
runner, any selection of them, or all:
- **Automatic**: upgraded as soon as there is a build of the newest kiln for its platform.
- **Notify** (the default): its row says a newer kiln is available and where the build comes from
  (this server's own build, a release run, a machine that built it); it's upgraded when you choose.
- **Off**: left alone. It isn't upgraded, on its own or with *Upgrade all*, until its policy
  changes.

A machine can also refuse upgrades itself, whatever the server says: `[updates] accept = false` in
its own kiln config (`kiln config set updates.accept false`). Its runner refuses every upgrade
from then on, and tells its server within a minute, which shows it as *off on the machine*; no
restart is needed. Every runner is also told when a newer kiln is available for it, and where
its build comes from: it logs it, and keeps it in `update-available.json` in its state directory.

From the command line:

```sh
kiln updates                                  # every runner: what it runs, its updates, what's next
kiln updates policy off --all                 # or: automatic | notify, for runners named
kiln updates policy automatic build-box-1 build-box-2
kiln updates upgrade build-box-1              # now (or --all; runners with updates off are left alone)
kiln updates build                            # build every platform of the server's commit
kiln config set updates.accept false          # this machine refuses upgrades (kiln config get/unset/show/path)
```

`kiln config` changes this machine's kiln config file in place, keeping its comments, and refuses
a change kiln couldn't read (an unknown key, a wrong type) before writing anything.

`PUT /api/updates/runners/{name}` with `{"policy": "auto" | "notify" | "off"}` sets one;
`PUT /api/updates/policy` with `{"policy": …, "runners": [...]}` (or `"all": true`) sets many.
`[updates] follow = false` still turns automatic upgrades off for every runner. The server exports
each runner's state as Prometheus gauges: `kiln_runner_up`, `kiln_runner_behind`,
`kiln_runner_update_policy{policy}` and `kiln_runner_version_info{version}`.

A runner with no binary of the server's commit yet doesn't wait on another machine: it waits only
while its own platform's job is building, and otherwise the commit is built from the server's
source right away. No checkout of kiln is needed anywhere. A machine with the tools (cargo and
node, as its runner reports them) builds the commit itself; a Mac's build is kept, so the other
Macs download it. A Windows machine builds it too, with git besides: its build runs in Git Bash,
found beside git, and links its C runtime in, so its binary is kept for every Windows machine and
its own runner takes it by download, as it takes any upgrade. A Windows machine's build is made
on Windows alone (the Shards kiln carries for it is built there). A Mac without them (no developer tools) gets its build over the wire: a Mac
that has them builds the commit natively, else a Linux machine cross-builds it
(`ci/release/build.sh`: zig, against the macOS stubs). The binary comes back to the server, and the
Mac downloads it in the same upgrade. One build of a commit serves every Mac: while one is under
way, the other Macs wait for it rather than start another.

## How a runner is upgraded: blue/green

A runner under `kiln supervise` on Linux (`amd64`/`arm64`), macOS (`arm64`), or Windows
(`amd64`/`arm64`) is never killed abruptly while it runs. Remote/automatic upgrades (fleet
rollouts, UI upgrades, `kiln updates upgrade`) start a parallel candidate via the supervisor's
`start_candidate` RPC, while manual binary swaps (`kiln install --agent --upgrade` on the same
server) atomically replace the installed binary (signed before rename on macOS) and converge
through `kiln supervise` once idle, preserving `N-1` rollback. In a blue/green rollout, the new
build comes up beside the running one and takes over only once it proves healthy:

1. The runner checks whether `<state>/versions/<build>/` already holds the verified digest, or
   resumes downloading into `.part` over RFC 9110 `Range` + `If-Range`, verifies static ELF64 /
   Mach-O 64 / PE headers, architecture, size, and SHA-256 off async shards, signs the staged
   `.part` fail-fast on macOS **before** renaming it atomically into `<state>/versions/<build>/`,
   and touches `<state>/versions/.latest` so non-recursive macOS `WatchPaths` fires.
2. Its supervisor starts the new build beside it (`start_candidate`), authenticated over an
   owner-only Unix domain socket (`SO_PEERCRED` / `LOCAL_PEERPID` on Linux/macOS) or explicit
   user-SID DACL Named Pipe (`GetNamedPipeClientProcessId` on Windows), failing closed on every
   control RPC unless the peer PID matches the active supervised child. The supervisor tracks
   children via real OS handles (`pidfd` on Linux, `kqueue EVFILT_PROC` on macOS, `HANDLE` on
   Windows). Once welcomed by the server, the new build connects to blue's handover endpoint,
   sends a `Frame::Phase` progress heartbeat (extending blue's readiness deadline up to
   `3 * READY_WITHIN`) followed by `Frame::Ready`, and ranks oldest until promoted so new work
   stays with the existing runner.
3. Once green is ready, blue enters `Draining` immediately, actively quiesces active streaming turns
   to a clean turn boundary (flushing `input_stages` / `input_retained` / `input_receipts` and
   draining `owned_reach`), synchronously closes its local HTTP listener (`:7073`), shuts down its
   local `convo_raft` instance and moves the local Raft WAL and conversation stores directly to
   green under the same node identity (explicit `ServerMsg::Drain` stops new work placement while
   keeping Raft leadership on the active execution owner until sessions finish or migrate), and
   transfers every agent session (plus PTYs on Unix) with live OS handles (`SCM_RIGHTS` on Unix,
   `DuplicateHandle` on Windows). No live process is killed before supervisor promotion commits.
   Forwarded reliable commands use synchronous `Frame::ForwardAck` (awaited off the runner event
   loop), and session closes persist durable per-machine tombstones (`<state>/closed-sessions.log`)
   plus local SQLite and Raft tombstones so a closed conversation never resurrects across handover,
   failover, or rollback.
4. Once handover finishes, the supervisor atomically promotes green and records the previous healthy
   build (`N-1`) in `supervise-<key>.json`. Blue signs a local handover receipt with HMAC-SHA256
   using `<state>/handover.key` addressed to green's `to_instance`
   (`<state>/handover-receipt-<job>.json`) and sends it to green so green delivers authenticated
   completion to the server even if blue's QUIC link drops right after promotion (and retiring blue
   never consumes green's receipt). Blue finishes running CI jobs, then exits.

Each agent session handed over running is signed for (docs/ci.md W27-R08): the runner upgraded
signs its hand-on at the session's epoch, and the new build, once it's promoted, asks for the
session's identity at the next epoch with its receipt, then goes on at that epoch. The session's
copy on the server goes on where it was, nothing sent again. Before the new build is promoted, a
rollback leaves the session with the runner it came from. A session started again from its record
goes over as before.

The machine's runner role goes over signed too (the Transfers plan's step 8): after its sessions,
the runner upgraded hands it on, signed as its runner process, to a new build that says it takes it
so, and the new build signs its receipt as its own runner process once that identity is
certified; both go to the server. The upgrade's job, which is the replant's record of that machine
(`GET /api/updates/jobs/<id>`), lists each transfer: the runner role, from the process replaced
to its new build, and each agent session it held as the upgrade began (`transfers`), and anything
that moved without one (`moved_without_a_transfer`).

If the new build doesn't come up, the runner rolls back without losing live processes and the
machine never goes offline. That covers a build that can't connect, crashes, or fails readiness.
The new build is killed, and the upgrade's log says why it failed. A promoted build that crashes
rapidly three times in a row automatically rolls back to the explicitly tracked `previous_healthy`
(`N-1`) build rather than falling back to a stale installation binary.

The upgrade's log (System → Updates, and the Runners page) follows each step: the download, the
new build starting and connecting, what was handed over and what couldn't be, and the old runner
retiring. While the old runner finishes its jobs, the machine lists both processes, and what still
keeps the old one running.

For tracing (OTel), each upgrade is a span under `kiln::upgrade` named `upgrade`. Its children are
`upgrade.start`, `upgrade.healthy`, one `upgrade.move` per session or terminal,
`upgrade.retire`, and `upgrade.rollback`. Each records `result` (`ok`, `failed`, `skipped`, or
`rolled_back` on the root) and `error`.

The machine's local sockets, for `kiln spawn` and `kiln run`, are the same for every runner process
of a machine. Shells opened before an upgrade keep using them. The process that runs the machine's
sessions serves them: a new build takes them once it has taken over, and the old one takes them
back after a rollback. No other kiln process takes one a live process serves (a local `kiln
server`'s own agent given the runner's name and state folder, say), and a socket left with nothing
behind it (something took its file, then ended) is served again within seconds.

**On a Mac, run `kiln signing setup` once** (`kiln setup` offers it, and `install.sh` hands over
to `kiln setup` at a terminal). macOS's local network privacy judges every program
by its code signature. kiln's builds are ad hoc signed, so to macOS each upgrade is a program it
has never seen, cut off from the local network, and so from the kiln server, until someone allows
it again. `kiln signing setup` makes kiln a signing identity on the Mac: a self-signed certificate
for code signing, in a keychain of kiln's own (`~/Library/Keychains/kiln-signing.keychain-db`).
macOS asks once to trust it for code signing. Then kiln signs every kiln binary installed there,
and from then on every binary it installs or downloads, all under one identifier
(`io.github.hyper-light.kiln`). The runner takes up its signed binary, macOS asks once more
whether kiln may use the local network, and upgrades keep that permission. `kiln signing` says
whether a machine is set up. A signed binary keeps the build id it was handed out as
(`<binary>.kiln-build` beside it), so the server knows it for that build; launchd's watcher writes it
too, and each runner brings the watcher up to date with its own kiln as it starts. An upgrade is
done once the runner reports the commit it was upgraded to, even on a binary signed again since.

A runner not under a supervisor (`kiln agent` run by hand) still upgrades as before, through
`kiln install --agent --upgrade`. A supervised runner keeps its agent sessions across an upgrade on
every platform: on Linux it re-executes itself in place (keeping its terminals too); on macOS and
Windows it hands its sessions to its supervisor, which starts the new binary as a fresh process
(macOS keeps its terminals; Windows' restart, as ConPTY handover is a separate step).

## Version compatibility

Runners are not gated or disconnected by how many commits behind the server they are. Any runner
speaking the server's wire protocol (`proto::VERSION`, `docs/wire.md`) stays connected, runs jobs,
agents and terminals, and upgrades normally; feature differences are negotiated via capabilities
(`CAP_*`).

## One runner a machine

A machine runs one kiln runner. `kiln join` (or `kiln install --agent`) on a machine whose runner
is running never starts a second one beside it, and never enrolls the machine again under it (the
runner's credentials would change under it):

- **Its runner works for that server already**, by whatever address it was given (the server
  vouches for the machine's own certificate, so a LAN address and a NodePort are one server): the
  new kiln takes it over. It starts beside the runner as the machine's newest process, with the
  runner's name, labels and slots, reaching the server at the address given. The old runner takes
  no new work, hands the new one its agent sessions as their turns end, and is retired (its service
  stopped and disabled) once it holds nothing.
- **It works for another server:** joining stops it first, once asked (or with `--yes`). Its agents
  stay with that server.
- **The server can't be asked:** nothing is joined. Try again once it answers.
- **It is the server's own machine, and the server runs its local agent:** that agent is the
  machine's runner, so joining under its name is refused (409) rather than enrolled as `<name>-2`.
  Turn the server's off (`[local_agent] enabled = false`) to run a separate runner there.

`kiln install` of a server, where none was, on a machine whose runner is running isn't installed
either: the server's local agent would be a second runner beside it, under the machine's name. It
says how to go on instead: `kiln join --server <its server>` to bring the runner up to the new
kiln, `[local_agent] enabled = false` in the config first for a server beside the runner without
a runner of its own, or `kiln uninstall --agent` first for a server in its place.

**Handing over.** While a machine has more than one runner process (a take-over, an upgrade beside
the running runner, or one left over from before), the server has each older process hand its
agent sessions to the newest. A session waits for its turn to end, and kiln's queue holds what is
sent meanwhile. Then the older process packs its timeline, state and queue and sends it to the
server, which passes it on to the newest process. The two share the machine's disk and home, so
the session's folder and its harness's record stay where they are: the newest resumes the
harness's own session from them, as after a restart, and the timeline says it was taken over. The
older process lets go only once the newest says it took the session over. If it couldn't, the
session goes on where it was, and the timeline says why. Should two processes ever both hold one
session (an answer lost as a link dropped), the newer keeps it and the older lets go. Terminals stay
with the process they run in until they close, and jobs finish where they run. Once an older
process holds nothing, the newest retires it. While a new build of the runner takes the machine
over (a blue/green upgrade), nothing is handed over: the newest process is then the one leaving,
and a session it took would end with it. Sessions wait for the new build. A process that is
handing everything over turns away a session that was already on its way to it, and that
session goes on where it was until it's asked for again.

**Nothing vanishes.** The server keeps which process of its machine holds each session, across
restarts (`holders.json` beside its agents' names). A process that says what it runs speaks for its
own sessions only: another process's, while that one isn't connected, are listed as away, never
closed.

Hand-overs take a server and runner processes that know them (`CAP_HANDOVER`, docs/wire.md). A
runner from before keeps what it runs until that ends, as it always did.

## When an upgrade fails

System → Updates says what each runner does next, and what went wrong when an upgrade failed (its
row reads *upgrade failed* or *build failed*, with the upgrade's output under it). From there:

- **Retry** tries the same way again now, without waiting for kiln's next automatic try (failed
  automatic upgrades back off exponentially from 5 minutes up to 24 hours rather than being
  permanently abandoned after 2 tries).
- **Download instead** / **Build it instead**: the other way, when it's open. A download needs a
  binary of the newest kiln for the machine's platform. A build needs a machine with the tools to
  make it: the runner's own, or for a Mac without them, another Mac (or a Linux machine,
  cross-building) whose build it then downloads. A way that can't be taken now says why (no binary
  yet, a release run still building one, no machine with the tools for it, terminals turned off),
  so a runner kiln is waiting on can still be upgraded the other way.
- **Diagnose** (on every connected runner) looks at it, and lists in its row what's wrong, worst
  first, each with the repair that fixes it when kiln can make it (below).
- **Ask an agent**, under a diagnosis, fills Mission control's composer on that machine with a first message
  written for it: what kiln knows (the build it runs and the one it was going to, the error, the
  upgrade's last lines, what the diagnosis found) and where to look (the runner's log, a build's
  whole output in `~/.cache/kiln/self-build/build-<job>.log` on the machine that built it, disk,
  memory, toolchains). It asks the agent to fix the cause on the machine without stopping or
  reinstalling the runner, and to say what it changed. Read and change the message before starting
  it; the agent asks before commands and edits unless you choose otherwise.

`POST /api/updates/runners/{name}` with `{"way": "download" | "build"}` does the same as the
buttons (no body: the way kiln picks). `GET /api/updates` lists each runner's `ways`, each with `ok`
and `why`, and for a build another machine makes, `on` (that machine); an upgrade job made that way
carries `on` too.

### Diagnosing and repairing a runner

A diagnosis has two halves (`crate::doctor`):

- **What the server knows:** whether the runner is connected (and when it was last heard), the
  kiln it runs against the newest and what it does next, its last upgrade (failed, with its error
  and last lines; under way; or done), the Rust a failed self-build needed as cargo said it, and
  memory nearly full.
- **What the machine finds about itself**, asked over its link to the server (runners from this
  build on: an older one says so, and is diagnosed from what the server knows): room on the volumes
  where it works and keeps its state, what its self-builds keep (`~/.cache/kiln/self-build`), the
  newest self-build's log and whether it ended with errors, its clock against the server's, and on
  a Mac whether kiln is signed (docs above).

Each finding is `ok`, `info`, `warn` or `fail`, with a title, what was seen, and the repair that
fixes it when kiln can make it:

| Repair | What it does |
|---|---|
| `retry-upgrade` (with `way`) | upgrades it now, that way (the other way after a failed one, when it's open) |
| `clear-self-build-cache` | removes what self-builds compiled (the next one compiles from scratch); its logs stay. Refused while an upgrade of it is under way |
| `prune-versions` | removes older kiln builds the runner keeps; the one running and the newest few stay |
| `re-sign` | signs kiln again (a Mac whose signing is set up; setting it up is `kiln signing setup` at the Mac, which macOS asks about) |

No repair stops what the machine runs: none restarts its runner. A runner's own repairs run on
the machine itself, and come back with what they did.

| Method | Path | |
|---|---|---|
| GET | `/api/agents/{name}/diagnose` | `{runner, at, worst, findings: [{id, level, title, detail?, fix?: {action, label, way?}}], machine_checked, why, updates}`, worst first (`runners.read`) |
| POST | `/api/agents/{name}/repair` | `{action, way?}` → `{ok, action, message}` (or `{ok, action, job}` for an upgrade); 409 with why when it can't (`runners.manage`) |
| GET | `/api/updates/runners` | `{runners, jobs}`: the runners the caller may read against the newest kiln, and their latest upgrades (`runners.read` anywhere; a caller with it on some runners sees those) |

Agents do the same through kiln's operations (`runners.list`, `runners.diagnose`, `runners.repair`,
`updates.list`, `updates.retry`, `updates.policy`), with the rights of whoever they act for: a person
who can't manage runners can't have an agent repair one. `runners.list` (`GET /api/agents`) and
`updates.list` list the runners the caller may read: an agent attached to one runner sees that one.
When an upgrade goes through, the agent of an incident about that runner's upgrading (open, or
reported on) is told, so it checks the runner and resolves the incident rather than wait on it.

An upgrade kiln stopped waiting for can still finish: the runner switches once it's idle. When its
new build reports in later (and, upgrading blue/green, takes over), the job reads as done after all
and the runner as up to date.

### How long kiln waits

| | default | `[updates]` |
|---|---|---|
| for a runner to switch to its new build and report in, counted once it has no jobs running | 15 minutes | `upgrade_minutes` |
| while a runner finishes the jobs it is running (it switches only once they end) | 6 hours | `wait_for_jobs_minutes` |
| for a machine to build kiln itself, install included | 60 minutes | `build_minutes` |

System → Updates → *How long kiln waits* changes them for this server (kept in its database; *Use
kiln.toml's* goes back), and so does `PUT /api/updates/waits` with all three (`DELETE` goes back). A
change applies to upgrades under way too. A job that ran out of time says which wait it was, with a
link to change it.

## Every platform in step with the server

A server built knowing its commit (`KILN_COMMIT`) keeps every platform in step with itself. Every
5 minutes it compares the other platforms' binaries against that commit. When any isn't built from
it, the server first keeps what the push's build of that commit made, then, if a platform is still
missing, runs the release pipeline on that commit. As its jobs succeed, every machine's runner can
be upgraded to exactly what the server runs, so platforms don't drift apart.

- The commit must be in the repository kiln builds from (`release_repo`). A commit deployed
  before it was pushed can't start. The server tries again as soon as kiln sees a push to the
  release branch, and every 10 minutes until then. A build that fails is tried again after 30
  minutes, at most 3 times.
- An uploaded binary isn't built from any commit, so the next build replaces it.
- A run of the release pipeline at the commit still under way is the build: the server starts no
  other, and neither does *Build every platform* (System → Builds).
- With kiln's own workflows on the CI engine (`[ci] kiln_workflows`), the build is the engine's run
  of release.yaml. Each leg's `artifacts:` are an artifact of that leg (`artifacts-linux`,
  `artifacts-macos`, docs/ci.md W08-R08). As each leg succeeds, the binaries in its artifact are
  checked and kept, as a v1 job's are. A machine waiting on the build is told which run and leg.
- `[updates] in_step = false` turns this off. System → Builds shows the commit, and which
  platforms are behind it.

The server learns its commit when it's built:
- `cargo build` takes it from git, unless tracked files have changes.
- The Docker build can't see `.git`, so pass it in:

```sh
docker build --build-arg KILN_COMMIT=$(git rev-parse HEAD) -t kiln:dev .
```

`deploy/cluster/bootstrap.sh` does this for you. An image built without it still works, but its
server can't keep other platforms in step.

By hand, from a checkout on Linux (on a Mac, `build.sh` builds the macOS targets natively):

```sh
npm ci --prefix ui && npm run --prefix ui build
ci/release/build.sh                                  # or a subset: ci/release/build.sh aarch64-apple-darwin
KILN_RELEASE_URL=http://server:7070 KILN_RELEASE_TOKEN=$(kiln token) ci/release/publish.sh   # another server
```

Adding machines then needs nothing but the server:

```sh
curl -fsSL http://server:7070/install.sh | sh -s -- --join          # Linux, macOS
```

The script hands over to `kiln setup` once kiln is on the machine: at a terminal it asks first,
and on a Mac gives kiln its own signature; without one it asks nothing.

Windows (PowerShell): download `http://server:7070/dl/kiln/x86_64-pc-windows-msvc` to `kiln.exe`
and run `kiln.exe join --server http://server:7070`.

## Upgrading a runner

A runner takes a new binary up once no job runs on it, and keeps its terminals; agent sessions
continue in the new binary. Before switching, it checks the new binary starts (`kiln --version`);
one that doesn't is never switched to.

- **Linux:** the runner re-executes itself in place (same process), and so does its supervisor.
- **macOS:** nothing re-executes itself. macOS's local network privacy stops recognising a
  process that replaced its own image, so after an in-place upgrade the runner's connections to
  the server failed with "No route to host" until kiln was started afresh. Instead, the runner
  hands its terminals **and its agent sessions' harness processes** to its supervisor
  (`kiln supervise`) and exits, and the supervisor starts the new binary as a fresh process that
  takes them over: the pipes and PTYs are passed across, not reopened, so a session's reply that
  was streaming goes on and its shells keep running. A session whose process can't be handed over
  stops and resumes from its record, as after a restart. (The supervisor from before this carried
  terminals only; its runner's sessions resume from their records until the supervisor itself is
  started afresh.)
- **Windows:** nothing re-executes itself (Windows has no exec). As on macOS, the runner hands its
  agent sessions' harness processes to its supervisor and exits, and the supervisor starts the new
  binary as a fresh process that goes on with them. Windows has no `SCM_RIGHTS`: the runner writes
  its harness handle values over a pipe the fresh runner inherits, and the supervisor duplicates
  each into itself (so it holds the job, kill-on-close, across the gap and the harness isn't taken)
  before it answers, so the runner exits knowing they are held. Its **terminals** (ConPTY) are not
  handed over yet; they restart, as they always did. (The supervisor from before this restarted the
  runner and its terminals; its runner's sessions resume from their records until the supervisor
  itself is started afresh.)

On macOS the launchd job (`~/Library/LaunchAgents/io.github.hyper-light.kiln-agent.plist`) runs a
launcher, `~/.local/share/kiln/launcher/kiln-agent`: a copy of kiln that upgrades never replace,
running the `kiln` they do (`~/.local/bin/kiln`) with `supervise --exe`. kiln's macOS builds are
ad hoc signed, so to macOS every build is a new program; a job that ran the new build itself would
be blocked from the local network after every upgrade until someone allowed it again. macOS asks
once ("kiln-agent would like to find devices on your local network") the first time the launcher
runs; allow it. `kiln install --agent` and `kiln join` make the launcher and keep one that works,
and an older runner, from before launchers, has launchd start it afresh from one at its next
upgrade. If the launchd job can't be loaded, they say why; a runner they start outside launchd
instead stops at logout.

A Mac where nobody can answer that question (a CI machine) can let every program reach the kiln
server's network instead (macOS 15.5 or later; restart afterwards):

```sh
sudo defaults write com.apple.network.local-network AllowedEthernetLocalNetworkAddresses -array "192.168.1.0/24"
sudo defaults write com.apple.network.local-network AllowedWiFiLocalNetworkAddresses -array "192.168.1.0/24"
```

## Windows: Smart App Control and signing

Where Windows 11's Smart App Control is on, Windows runs a program only if a trusted publisher
signed it or Microsoft's cloud knows it. kiln's Windows binary is unsigned unless the release signs
it (below), so the first time a machine runs a new build, Windows may refuse it: the upgrade fails
with "An Application Control policy has blocked this file" (os error 4551), the runner keeps the
build it has, and kiln tries again, which passes once Microsoft's cloud knows the build. Each
refusal is in Event Viewer (Applications and Services Logs → Microsoft → Windows → CodeIntegrity →
Operational: event 3077, policy `VerifiedAndReputableDesktop`). Jobs that build and run programs
on such a machine meet the same check. Smart App Control can be turned off (Windows Security → App
& browser control), but Windows can't turn it back on without a reset.

The release signs its Windows binary once it's set up to (`ci/release/sign-windows.sh`), through
Microsoft's Artifact Signing (formerly Trusted Signing) with [jsign](https://ebourg.github.io/jsign/),
pinned and checked. The machine that runs the release's `windows` job needs Java. To set it up:

1. In Azure, an Artifact Signing account and a certificate profile. Its endpoint is the region's
   the account is in, e.g. `https://eus.codesigning.azure.net`.
2. An app registration with the *Artifact Signing Certificate Profile Signer* role on the profile.
3. The release's way to act as it, one of:
   - kiln's own identity, nothing stored: an `azure` integration for the app registration, which
     has a federated credential for kiln's issuer (`kiln oidc`; Azure must reach its keys), and a
     secret brokered from it:
     `kiln secrets set WINDOWS_SIGNING_TOKEN --scope repo:hyper-light/kiln --from 'integration:<name>?scope=https://codesigning.azure.net/.default'`
   - a client secret of the app registration's: the secret `AZURE_CLIENT_SECRET`, and the variables
     `AZURE_TENANT_ID` and `AZURE_CLIENT_ID`.
4. The variables `WINDOWS_SIGNING_ENDPOINT`, `WINDOWS_SIGNING_ACCOUNT` and `WINDOWS_SIGNING_PROFILE`
   (`kiln vars set NAME VALUE --scope repo:hyper-light/kiln`).

Until then, the release says it didn't sign, and ships the binary unsigned as before.
