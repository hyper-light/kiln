# kiln's Antigravity CLI integration, matched to t3code

kiln drives Google's Antigravity CLI (`agy acp`) the way upstream t3code does, because Google
bans clients that behave unexpectedly. This file is the contract: each item has an ID that tests
and commits cite (`agy-t3code A12`), the behaviour to match, and where upstream does it.

Reference: t3code `f58085a1c2` (2026-11-23), `https://github.com/pingdotgg/t3code`. Paths are
relative to its root. Short names: AUTHSUP `apps/server/src/provider/antigravityAuthSupport.ts`,
AUTH `.../AntigravityAuth.ts`, CB `.../antigravityCallback.ts`, INST `.../AntigravityInstallation.ts`,
REL `.../antigravityCliRelease.ts`, LIM `.../antigravityUsageLimits.ts`, PROV `.../AntigravityProvider.ts`,
PINST `.../providerInstallation.ts`, DRV `.../Drivers/AntigravityDriver.ts`, ACP
`.../acp/AntigravityAcpSupport.ts`, PROTO `.../acp/AntigravityProtocol.ts`, OUTCOME
`.../acp/AntigravityTurnOutcome.ts`, FILES `.../acp/AntigravitySessionFiles.ts`, CLIENTFILES
`.../acp/AntigravityClientFiles.ts`, CHILD `.../acp/AntigravityChildWork.ts`, PATHS
`.../acp/AntigravityProfilePaths.ts`, ADAPT `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.ts`,
RT `packages/provider-acp/src/server/AcpSessionRuntime.ts`, ADAPTER `packages/provider-acp/src/server/adapter.ts`,
CLIENT `packages/effect-acp/src/client.ts`, WIRE `packages/effect-acp/src/protocol.ts`, MAN
`apps/server/src/provider/model-manifest.json`, SPAWN
`.repos/effect/packages/platform/node-shared/src/NodeChildProcessSpawner.ts`, SPAWNOPT
`.repos/effect/packages/platform/node-shared/src/internal/nodeChildProcessSpawner.ts`. `.repos/effect`
is upstream's vendored Effect 4.1.5. kiln's code is cited by its file and the item's name, without
lines, because its lines move.

## Decisions (Ada, 2026-11-23)

- **Scope.** kiln mirrors the agy portions of t3code: what agy or Google receives from kiln's
  Antigravity integration (the launch, the environment, the profile's files, ACP messages, sign-in and
  sign-out, the quota and installer requests), and how kiln answers what agy sends. t3code's own
  product machinery is not copied: where it fetches its model manifest from, its background-activity
  cadence, when it closes idle sessions, how it lays out its own prompt text, and its default model
  (Ada, 2026-11-23: "We don't want to mirror t3code entirely wholesale. Just the agy portions.").
- **Identity.** kiln names itself in `initialize`:
  `clientInfo {"name":"kiln","title":"kiln","version":<kiln's>}`. Upstream sends `t3-code` for
  managed agy 1.5.1+ and `zed` otherwise (ACP:107-112). kiln's MCP server keeps the name `kiln` and
  kiln's own tools (A32, A47). agy titles an MCP tool call `Run mcp_<server>_<tool>` (ACP:186-188),
  so agy's names for kiln's tools carry `kiln` where upstream's carry `t3-code`. kiln's own
  environment variables take the place of t3code's in agy's environment (A5).
- **Profile key.** The profile folder hashes the id `antigravity` (A3). kiln has one Antigravity
  account per machine, and t3code's default instance id is its driver name
  (`packages/contracts/src/providerInstance.ts:107-108`; DRV:86). kiln's folder is the one t3code's
  default account gets.
- **Mirror.** Within that scope, everything else mirrors upstream, including the private profile per account, the quota
  reads from Google's endpoints, and managed installs with version gating.
- **System prompt.** kiln's standing text for `systemPrompt.append` is its installed-skills list
  (A31). Upstream appends its pull-request instructions there (ADAPT:161).
- **Profile contents.** kiln keeps its own state outside the profile. It puts no file in
  `GEMINI_HOME` beyond what upstream writes there for agy: `settings.json` (A7), the links (A8) and
  the record of copies (W4). Upstream's own `t3-runtime-modes.json` is not copied.
- **Requests to Google.** kiln copies every header t3code's requests to Google carry, over HTTP/1.1:
  the ones t3code sets, Node `fetch`'s defaults, and the `b3` and `traceparent` trace headers (A56).
  User-Agent is the exception. On every one of those requests it is kiln's own,
  `kiln/<kiln version> (os_type=<platform>; arch=<arch>)`, with platform and arch spelled as Node's
  `process.platform` and `process.arch`, as upstream spells them. It takes the place of both the
  Antigravity hub string and Node's `node`. TLS and ALPN can't match Node's (Not copied).
- **Processes.** kiln keeps its own rule for agy: no systemd scope and no OOM score change (Not
  copied). It copies upstream's process group and its stop (A59).
- **Automatic continue.** kiln keeps its automatic "continue" after a usage limit for Antigravity, as
  for every harness (A40). t3code has one too. Its `UsageLimitRecoveryWorker` sends "Continue where you
  left off." once the limit resets, and only when a person has turned on `autoResumeLimitedThreads`
  (`apps/server/src/orchestration-v2/UsageLimitRecoveryWorker.ts:57-78`;
  `packages/contracts/src/settings.ts:1481`). kiln keeps its own, with its own text and default, by
  Ada's choice.
- **`/screen`.** kiln keeps `/screen` for Antigravity. It opens agy's own terminal interface, `agy`
with no arguments, beside a session (`crates/kiln/src/harness/screen.rs`;
  `crates/kiln/src/harness/kinds.rs`, Antigravity's `screen`). It runs on the session's private profile
  with the same environment as the session's agy (A3, A5). While the screen is open, two agy processes
  share the profile. When it closes, kiln starts the session's agy again once the session is idle
  (`crates/kiln/src/harness/screen.rs`, `watch`).
- **Effect's side effects.** These are not copied, because they come from t3code's RPC library
  (Effect), not from its choices: the `traceId`, `spanId` and `sampled` fields on JSON-RPC requests,
  and request ids starting at 2^30. kiln numbers from 1. The JSON-RPC trace fields to agy stay off.
  The HTTP trace headers to Google are copied (A56).
- **Platforms.** Linux, macOS and Windows all matter. Every item holds on each, and W1-W8 give the
  Windows forms.

## Launch

- **A1.** Find agy from the first source that applies, and treat that source's failure as an error
  (INST:637-710):
  1. The configured path, with `~` expanded. A path with a separator names one file. A bare name is
     looked up entry by entry on `PATH`. If no candidate is agy, fail with "The custom Antigravity
     executable is missing or not executable, or it is not the agy CLI." Never fall through to the
     managed runtime or `PATH` (INST:641-651).
  2. The managed runtime, when `<managed>/active.json` exists (A15). A damaged or withdrawn release is
     an error (INST:652-662).
  3. `agy` on `PATH`, entry by entry (INST:615-635, 663-666).

  When the managed folder exists, the lookup runs under the managed lock (A15). If that fails and
  there is neither a configured path nor `active.json`, `agy` on `PATH` is tried without the lock
  (INST:687-702). A candidate must be a regular file. Except on Windows, it must also have one of
  the three execute bits (INST:266-278). Its invoked name or its realpath's name must match
  `/^(?:agy|antigravity)(?:\.(?:exe|cmd|bat))?$/i` (INST:167-171). Spawn the invoked path, not the
  realpath. A candidate whose realpath is a release under the managed `versions/` counts as that
  managed release (INST:562-581).
- **A2.** argv `<exe> acp --gemini-dir <profile> --app-data-dir antigravity-acp`. Google sign-in
  appends `--login`. The working folder is the workspace for a conversation and a new temp folder for
  a helper. AUTHSUP:554-563, DRV:447; ADAPTER:2902; DRV:381-382, 428-429.
- **A3.** The profile is `<state>/providers/antigravity/<lowercase hex SHA-256 of the instance id's
  UTF-8>`. kiln hashes the id `antigravity` (Decisions). On every launch, create three folders with
  mode 0700, and chmod each to 0700 except on Windows: the profile, `<profile>/antigravity-acp`, and
  the runtime temp root `<state>/antigravity-tmp/<first 12 hex>` (A6). Each account has one profile,
  and all accounts share the runtimes. kiln writes nothing else into the profile, and while `/screen`
  is open a second agy runs on it (Decisions). AUTHSUP:185-196, 514-531; DRV:172-188, 256-262.
- **A4.** Remove these keys from the environment, matching names case-insensitively:
  `GEMINI_API_KEY GOOGLE_API_KEY GOOGLE_APPLICATION_CREDENTIALS GOOGLE_CLOUD_PROJECT
  GOOGLE_CLOUD_LOCATION GOOGLE_CLOUD_QUOTA_PROJECT GOOGLE_GENAI_USE_VERTEXAI GCLOUD_PROJECT
  CLOUDSDK_CORE_PROJECT AGY_ACP_CCPA_PROJECT AGY_ACP_ENABLE_OAUTH GEMINI_HOME
  AGY_ACP_FORCE_FILE_STORAGE AGY_CLI_DISABLE_AUTO_UPDATE BROWSER PYTHONUNBUFFERED
  ELECTRON_RUN_AS_NODE CHROME_CRASHPAD_PIPE_NAME`. AUTHSUP:62-82, 209-212.
- **A5.** Then set (AUTHSUP:202-245):
  - `GEMINI_API_KEY=<key>` for `gemini-api-key` and `GOOGLE_API_KEY=<key>` for `agent-platform`, only
    when the key isn't empty. `agent-platform` without a key relies on `settings.json`'s `gcp` (A7).
  - On Linux, `SSL_CERT_FILE` to the first file that exists of an absolute `NIX_SSL_CERT_FILE`,
    `/etc/ssl/certs/ca-bundle.crt`, `/etc/ssl/certs/ca-certificates.crt`,
    `/etc/pki/tls/certs/ca-bundle.crt`, `/etc/ssl/cert.pem`, only when neither `SSL_CERT_FILE` nor
    `SSL_CERT_DIR` is defined. A variable set to an empty value counts as defined
    (AUTHSUP:225-229, 445-464).
  - For `oauth-personal` only, `SSH_CONNECTION` to the inherited value when it isn't empty, else
    `127.0.0.1 0 127.0.0.1 0`. agy 1.5 then keeps the Google sign-in in a file in the profile instead
    of one OS keyring entry shared by every profile (AUTHSUP:230-234).
  - `GEMINI_HOME=<profile>`, `AGY_ACP_FORCE_FILE_STORAGE=1`, `AGY_CLI_DISABLE_AUTO_UPDATE=1`,
    `BROWSER=<A9 helper>`, `PYTHONUNBUFFERED=1`, `ELECTRON_RUN_AS_NODE=1`.
  - `TMPDIR=<A6 run folder>` (`TEMP` and `TMP` on Windows).

  Upstream's base is its own environment merged with the instance's configured variables (DRV:166).
  A conversation also gets the app's own variables, and a helper gets none (DRV:321-329;
  ADAPTER:1125-1136). Upstream's are t3code's. kiln's are `KILN_REACH_SOCK`, `KILN_HARNESS_SOCK`,
  `KILN_RUNNER_SOCK` and `KILN_AGENT`, its session mark (Decisions; `crates/kiln/src/harness/kinds.rs`,
  `set_env_over`; `crates/kiln/src/harness/survivors.rs`, `MARK`).
- **A6.** Each process gets `<state>/antigravity-tmp/<first 12 hex of the profile hash>/run-XXXXXX`
  (0700), deleted after it exits (DRV:277-300). agy is a PyInstaller bundle that unpacks about 1 GB
  per launch. When the driver starts, it moves the runtime temp root aside as
  `<first 12 hex>.old-XXXXXX/runtime` and deletes every `*.old-*` beside it in the background. It
  does the same to the legacy `<profile>/antigravity-acp/tmp` (DRV:201-210; FILES:174-201).
- **A7.** On every launch, rewrite `<profile>/antigravity-acp/settings.json` as
  `{"auth":{"type":"<method>"}}`, plus `"gcp":{"project","location"}` when set, ending in a
  newline. It never holds a key. `auth.type` limits what a logout clears. AUTHSUP:142-155, 532-538.
- **A8.** Link into the profile, only when the target exists: `config/skills` to
  `~/.gemini/config/skills` and `antigravity-cli/skills` to `~/.gemini/antigravity-cli/skills`
  (directory symlinks), and `AGENTS.md`, `GEMINI.md` and `config/skills.json` to the same names under
  `~/.gemini` (symlinks). AUTHSUP:256-391.
  - Targets are absolute paths under the home folder: `$HOME` on Linux and macOS, else the OS home,
    and W5 on Windows (`apps/server/src/provider/Drivers/AntigravitySkills.ts:10-24`).
  - When a target is missing, a link at its link path is removed (AUTHSUP:290-298).
  - An empty folder at the link path is removed and replaced by the link. A non-empty folder or a
    regular file stays as it is. A link that points elsewhere is re-pointed (AUTHSUP:299-322).
  - A failure is logged, and the launch goes on (AUTHSUP:323-331).
- **A9.** `BROWSER` is a helper command agy runs with a URL. It writes one marker line with the URL
  as JSON to stderr and exits 0, so agy never opens a browser. It also exits 0 when stderr is
  closed, so agy's Python never falls back to a real browser (AUTHSUP:55-59). `BROWSER` is a
  POSIX-quoted command line. Each word is in single quotes, a `'` is written as `'"'"'`, and the
  words are joined by spaces. Upstream's is `'<node>' '-e' '<source>' '--' '%s'`, and agy puts the
  URL in place of `%s` (AUTHSUP:198-200, 425-428). Before each launch, run the helper once with
  `https://example.invalid/t3-antigravity-browser-preflight` (kiln uses its own marker and URL).
  Run it directly, with agy's environment and no shell, not through `BROWSER`. Require exit 0, empty
  stdout and exactly the marker line on stderr, each within 4,096 bytes, within 30 s
  (AUTHSUP:474-512). Refuse a helper command that contains the path-list separator, and a helper
  path that contains CR, LF, NUL or `%s`. On Windows, the helper path's backslashes become `/`
  (AUTHSUP:425-439).
- **A10.** agy's sign-in links are taken out of its output before JSON-RPC parsing
  (AUTHSUP:27-37, 646-748).
  - On stdout, a line that begins `Open the following link to authenticate the ACP server: ` never
    reaches the parser. Its URL must pass A27's link check, or the session ends with "Antigravity
    returned an invalid Google sign-in URL." A valid link goes to a sign-in that takes loopback links
    (A27), and the line is dropped. Outside such a sign-in, the line ends the session with the
    sign-in-required error (A25). Every other line goes to the parser (A60).
  - On stderr, a line carries a URL when it begins with that prefix or with the A9 marker. A line
    over 16,442 characters, or a URL that fails the check, is ignored. A valid URL goes to the
    sign-in, or ends the session with the sign-in-required error outside one. If the stderr handler
    fails, agy is stopped as A59 forces a stop (RT:1719-1738).
  - Upstream also fails a stdout line over 16 MiB. kiln doesn't (Not copied).
- **A11.** Health checks never launch agy. DRV:540-577.
- **A59.** On Linux and macOS, agy leads its own process group, because Effect spawns it detached on
  every platform but Windows (SPAWNOPT:9-15). A stop signals the group (SPAWN:121-124, 503-525).
  - A forced stop, after A10's stderr failure or A38's cancel timeout, sends SIGTERM, then SIGKILL
    1 s later if any member of the group lives (RT:1730, 2590-2595; SPAWN:584-613).
  - Closing a session sends SIGTERM to the group and waits for agy to exit, with no SIGKILL
    (SPAWN:601-604, 677-695).
  - When agy exits by itself, upstream sends its group SIGTERM too, so what agy left running ends with
    it (SPAWN:681-688, 711-719). kiln doesn't (Decisions, scope): what a harness left running stays and
    kiln takes it over, as for every harness, and neither agy nor Google can see that signal, agy having
    exited. Its group is signalled only when kiln stops agy itself, as above.
  - On Windows, W7.

  kiln adds no wrapper, scope or OOM score change (Decisions).
- **A60.** agy speaks NDJSON JSON-RPC on stdio (ADAPTER:147). After A10, split stdout on newlines,
  skip blank lines, and end the session on any other line that isn't valid JSON-RPC. A truncated last
  line at exit is left to the exit status (WIRE:193-230). A request's frame is
  `{jsonrpc, method, params, id}`, in that order
  (`.repos/effect/packages/effect/src/rpc/RpcSerialization.ts:497-511`). Its params go in the order the
  method's schema declares them, whatever order upstream's code builds them in, because Effect encodes
  them through the schema. `initialize` is the exception, and goes as built
  (`packages/effect-acp/src/rpc.ts:144-280`; `.repos/effect/packages/effect/src/SchemaAST.ts:3143-3178`).
  Never send a request cancel, such as `$/cancel_request`, for an abandoned request. Upstream drops its
  RPC library's interrupt message, because ACP has no such method (WIRE:370-377). An incoming
  `$/cancel_request` is an unknown notification and is ignored (A49; CLIENT:869-877).

## Versions and installs

- **A12.** The version gates come from MAN:89-98. At least 1.5.0 and below 2 is supported, below
  1.5.0 is broken, and at least 1.5.12 and below 2 is recommended. Install, activation and
  resolution refuse a broken or unsupported version (INST:238-250, 652-662, 841-845, 861-866). A
  session start refuses only a broken one, that is, below 1.5.0 (DRV:337-357;
  `packages/provider-core/src/server/compatibility.ts:12-23`). Version 2.0.0 and later match no
  range, so their status is `unknown`, and nothing refuses them. A version is read after a leading `v`
  is dropped, with `^(?:agy_acp_server_)?(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.-]+)?$`. Anything else is
  `unknown` (`apps/server/src/provider/providerCompatibility.ts:73-91`). Upstream refreshes these
  rules from its own GitHub repository when update checks are on, so they can change without a
  release (`apps/server/src/provider/ModelManifest.ts:28-29, 245-262`). kiln keeps the values at
  f58085a1c2 in its code and never fetches upstream's manifest (Decisions, scope).
- **A13.** Manifest `GET https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/<target>.json`,
  target `<darwin|linux|windows>_<amd64|arm64>[_musl]`. On Linux the target is musl when
  `/lib/libc.musl-aarch64.so.1` exists on arm64, or `/lib/libc.musl-x86_64.so.1` on x64
  (INST:1232-1237). No request goes out where Google publishes no target (INST:1226). 10 s, failures
  ignored. Schema `{version: /^\d+\.\d+\.\d+$/, url, sha512: /^[a-fA-F0-9]{128}$/}`. A withdrawn
  latest version clears the offer (INST:1246-1249). Headers: A56. REL:3-27; INST:1238-1244.
- **A14.** The asset URL must be exactly
  `https://storage.googleapis.com/antigravity-public/antigravity-cli/<version>-<digits>/<darwin|linux|windows>-<arm|x64>[-musl]/cli_<mac|linux|windows>_<x64|arm64>[_musl].<tar.gz|exe>`.
  Verify the SHA-512; cap the download and the executable at 512 MiB; allow 45 minutes; require
  1280 MiB free. No signature exists to check. Headers: A56. REL:38-50; INST:56-59, 933-1002.
- **A15.** Layout `<base>/tools/antigravity-acp/<platform>-<arch>/versions/<first 64 hex of the sha512>/`,
  with Node's names for platform and arch, such as `linux-x64`, `darwin-arm64` and `win32-x64`
  (INST:197-205). The release holds the executable `antigravity` (`agy.exe` on Windows) and
  `.install-complete.json` `{"releaseId","version","executable":{"name","bytes"}}`, at most 8 KiB.
  `active.json` `{"releaseId"}` is first written as `contents.tmp` (flag `wx`, mode 0600) in an
  `active.json.XXXXXX` folder inside the managed folder, then renamed (INST:861-897). A download goes
  to `versions/.install-XXXXXX/download` (flag `wx`, mode 0600) (INST:947-953, 983). Modes are 0555
  for the executable, 0400 for the record and 0500 for the folder, so agy's own updater can't replace
  it. Windows gets no modes (INST:321-350, 1075-1080). Every start applies the active release's
  modes again (INST:1476-1485). The cross-process lock is proper-lockfile on the managed folder, so
  it is `<managed>.lock`. It goes stale after 30 s, is refreshed every 10 s, and is retried 60 times
  at 25-150 ms (INST:392-407). Leases keep a release in use, and inactive releases are pruned
  (INST:712-732, 819-839). INST:62-73, 1062-1100.
- **A16.** `tar -tzf` must list exactly the executable, and `tar -tvzf` must print one line that
  starts with `-`, a regular file. Extract only it with `tar -xOzf <archive> <name>` into the
  executable (flag `wx`, mode 0700, at most 512 MiB), then chmod it 0755. Windows copies the `.exe`.
  INST:1004-1051.
- **A17.** Check Google's manifest (A13) only when a person installs agy or opens its installation's
  status, at most hourly. The check records the offered version and never installs. There is no timer.
  Install forces a check. Upstream's "update checks" setting is t3code's (Decisions, scope).
  PINST:198-212; INST:60, 1222-1271.
- **A18.** Validate a new runtime in a temp profile with `initialize` only, within 90 s. Require
  `agentInfo.name == "Antigravity ACP Server"`, `agentInfo.version` equal to the manifest's,
  `protocolVersion` 1 or 2, `loadSession`, `sessionCapabilities.resume`, `auth.logout`, and an
  `oauth-personal` auth method. Map stderr `AF_INET6|enforce_kernel_ipv6_support` and
  `page-size.cc|Compile-time page size does not match` to their own messages. INST:744-817.
- **A19.** The microVM image launches agy the same way where these apply (argv, env, profile).

## Handshake and auth

- **A20.** `initialize` params: `{"protocolVersion":2,"info":<clientInfo>,"capabilities":<cap>,
  "clientCapabilities":{"fs":{"readTextFile":<R>,"writeTextFile":false},"terminal":false,
  "session":{"notices":{},"compaction":{}}<E>},"clientInfo":<clientInfo>}`. For a conversation,
  `R` is true, `<cap>` is `{"elicitation":{"form":{}}}` and `<E>` is `,"elicitation":{"form":{}}`.
  For a helper process (sign-in, catalog, logout, validation), `R` is false, `<cap>` is `{}` and
  there is no `<E>`. No `_meta`. RT:1873-1888, 2310-2316; ACP:131-139; ADAPTER:2915-2924; CLIENT:693-717.
- **A21.** agy answers in the v1 shape (`agentInfo`, no `info`), so the v1 method names follow:
  `authenticate`, `logout`, `session/load`. CLIENT:719-723, 1108-1133.
- **A22.** Read from the answer: `agentInfo.version` (refuse below 1.5; steering needs 1.5.0),
  `agentCapabilities._meta.antigravity.systemPrompt.append`, `loadSession`,
  `sessionCapabilities.{resume,additionalDirectories}`, `promptCapabilities`, `mcpCapabilities`,
  `auth.logout`, `authMethods`. ACP:75-104; DRV:338-357.
- **A23.** Send `authenticate {"methodId":<configured method, default "oauth-personal">}` right
  after `initialize`, with no timeout, on every process that opens a session: a conversation, the
  helper after a sign-in, and the catalog helper. Send it even when agy doesn't list the method.
  Three processes send none:
  - the sign-out process, which sends `initialize` then `logout` (AUTH:612-620);
  - install validation, which sends only `initialize` (INST:787);
  - a start refused for its version, which stops after `initialize` (DRV:338-355).

  ACP:124-125; RT:2495-2506. Test: `apps/server/src/provider/AntigravityAuth.test.ts:565-573`.
- **A24.** When the start's `session/new` or `session/resume` fails with `-32000`, authenticate
  again and retry it once. If agy sent `authMethods`, the configured id must be among them. If it sent
  none, the configured id goes unchecked. The method's `type` must be absent or `agent`. A later
  `session/load` gets no retry, and a second `-32000` fails. RT:2393-2437, 2507-2513, 2697-2710.
- **A25.** Sign-in is required on `-32000`, on `-32603` whose message starts "No browser is
  available here", and on a sign-in URL during a normal session (A10). AUTHSUP:167-177.
- **A26.** For a Google sign-in, stop the account's processes. Then run A2 with `--login` in a new
  temp folder with its own A6 run folder, without `DISPLAY` or `WAYLAND_DISPLAY`, and with no shell
  (DRV:424-454; AUTH:331-333). A stdout line that starts `https://accounts.google.com/` after
  trimming is the link, and stderr is read and ignored (DRV:463-474). The link must have origin
  `https://accounts.google.com`, path `/o/oauth2/auth`, exactly one `state` (1-512 characters, no
  whitespace), one `redirect_uri` equal to `https://antigravity.google/oauth-callback` and one
  `response_type=code`. It must have no user, password, fragment or whitespace, and at most 16384
  characters (AUTHSUP:575-617). A second, different link is an error (AUTH:290-301). The person's
  answer is trimmed. It must match `/^[\w./~-]{1,2048}$/`, or be the callback page's URL with the same
  `state` and one non-empty `code`, which is sent whole (AUTHSUP:619-644). Write it to agy's stdin
  with a newline, close stdin, and require exit 0 (DRV:455-492; SPAWN:197-198). Then a helper process
  runs `initialize`, `authenticate oauth-personal`, `session/new` and the catalog (A46), and its files
  are deleted (A35). 300 s in all. AUTH:34-45, 331-372, 667-677.
- **A27.** Other methods use no `--login`, and A23 does the work. A link agy prints is a loopback
  link, with path `/o/oauth2/v2/auth` and redirect `http://127.0.0.1:<port>/` on a port of at least
  1024 (AUTHSUP:578-617). Check a pasted redirect before forwarding it (CB:12-62):
  - at most 16,384 characters;
  - `http:`, host `127.0.0.1`, and the origin and path of the link's `redirect_uri`;
  - no user, password or fragment;
  - exactly one `state`, equal to the link's;
  - either one non-empty `code` and no `error`, or one non-empty `error` and no `code`, so an
    `error=access_denied` redirect is forwarded too;
  - at most one `iss`, equal to `https://accounts.google.com`.

  Forward it as one `GET` of its path and query to 127.0.0.1, with no proxy, on a new connection
  (`Connection: close`). Read the body to its end, within 10 s, and require a 2xx. That only means it
  arrived (CB:64-113).
- **A28.** A Google account's token is the file `<profile>/antigravity-acp/antigravity-oauth-token`
  (because of A5's `SSH_CONNECTION`). It holds
  `{"token":{"access_token","refresh_token"?,"expiry"?}}` (LIM:43-51). Gemini Enterprise reads that
  file first and the OS keyring only when the file is absent. Its keyring entry is service `gemini`,
  account `antigravity`, read on macOS and Linux with `@napi-rs/keyring`
  (`AsyncEntry("gemini", "antigravity").getSecret()`) and on Windows as W8 says. A Google account
  never reads the keyring. go-keyring's `go-keyring-base64:` and `go-keyring-encoded:` prefixes are
  decoded on every platform (LIM:147-158, 231-243, 360-367). API keys stay in kiln's secret store and
  reach agy only through A5. kiln ignores `acp_token.json` (A66).
- **A29.** Signed-in state: never launch agy to check (A11). An account is signed in after any
  successful start, and signed out after an A25 error. PROV:405-460; DRV:366-373, 690-692.
  - The A25 error of a sign-in that takes agy's links (A27) is that sign-in's own and says nothing of the
    account (DRV:369-371). Neither does one of a sign-in's helper after its session opened (DRV:367-374).
    kiln also counts one that ends an open session (A10), where upstream waits for the next start.
  - An A25 error clears what a sign-out clears (A30), each time (PROV:590-591).
  - A start that ends after a sign-out doesn't count (PROV:411-421). kiln's sign-out ends every process
    of the account before it signs out (A30), and a start counts only when no sign-out came after its
    process began.
  - The state outlives a restart (`apps/server/src/provider/providerStatusCache.ts:77-95`). kiln keeps it
    with the account's method, outside the profile (Decisions), and shows it with no start of agy (A11).
    A signed-in account counts again only for the method it signed in with, and only where agy is
    installed (`apps/server/src/provider/ProviderRegistry.ts:302-323`). A file that can't be read says
    nothing (`apps/server/src/provider/providerStatusCache.ts:108-133`). Whatever a start or a sign-out
    said since kiln started wins over the file (PROV:332-333). A process that goes on through an upgrade of
    kiln was heard by the kiln before, so it is no start.
  - Upstream carries only a signed-in account past its next health check, which turns a signed-out one to
    not checked yet (`apps/server/src/provider/ProviderRegistry.ts:307-319`). kiln makes no health check
    (A11), so a signed-out account stays signed out until a start or a sign-in.

  Tests: `apps/server/src/provider/ProviderRegistry.test.ts:2094-2177`;
  `apps/server/src/provider/Drivers/AntigravityDriver.test.ts:574-630`.
- **A30.** Sign-out cancels a sign-in in progress, then stops the sessions and the helper processes.
  A fresh process sends `initialize`, requires `agentCapabilities.auth.logout`, then sends
  `logout {}`, with no `authenticate`. 90 s in all. AUTH:580-656.
  - kiln doesn't copy upstream's typed `/logout` (Decisions, scope, Ada 2026-11-24). Upstream signs out in
    place of a person's message that is exactly `/logout` after trimming, with no attachments, and refuses
    anyone else's (AUTH:690; `apps/server/src/provider/ProviderAuthService.ts:308-330`). In kiln a person
    signs out with `/logout` in kiln's composer or on the account card, as for every harness. agy and
    Google see the same either way, since the sign-out itself is kiln's `logout {}` to agy through its
    helper.
  - So such a message never goes to agy, whoever sent it. One that reaches kiln's Antigravity adapter
    (through the API, the CLI, MCP or another agent) is refused at once, and the person is told to sign
    out with `/logout` in kiln's composer or on the account card. Nothing of agy's starts for it: no
    process, session (A31, A33), setting (A43) or start again (A40, A41). A waiting message edited into
    one is refused as it comes up.
  - Once agy answered `logout`, the account's models go, with their thinking levels, and so do its usage
    limits (PROV:508-538, 590-591; AUTH:620-621). A sign-out that fails clears nothing (AUTH:611-626). The
    read of the limits under way stops, and none that ends later lands (A55; PROV:300-303).
  - The models and limits go from kiln's list for the machine and from the account's sessions. What a
    session lists afterwards counts as the account's only while the account is signed in (PROV:462-471).
  - A sign-in clears the limits alone, as it may be another account's (PROV:573-589). Its session's models
    take the place of the ones before (PROV:438).
  - Upstream clears its cached slash commands, skills, workspaces and permission modes too (PROV:525-537).
    kiln caches none of these for the account. Each session lists its own as it opens.

  Tests: `apps/server/src/provider/AntigravityProvider.test.ts:460-496, 563-582, 745-824, 855-888`;
  `apps/server/src/provider/AntigravityAuth.test.ts:543-577, 605-630, 659-667`.
- **A61.** Request timeouts. `initialize`, `session/new` and a start's `session/resume` have 90 s
  each, and `session/load` has 90 s (RT:87-89, 1404-1420, 2310-2322, 2446-2487, 2138-2195).
  `authenticate`, `session/set_config_option`, `session/prompt` and a mid-session `session/resume`
  have none (RT:2495-2506, 2711-2728). Stop's cancel has its own 15 s (A38), and the helpers have
  their overall limits (A18, A26, A30, A46).

## Sessions

- **A31.** `session/new {cwd, [additionalDirectories], mcpServers, [_meta]}`, its keys in that order
  (A60; `packages/effect-acp/src/_generated/schema.gen.ts:5082-5106`). `additionalDirectories` goes only
  when advertised and there are extra roots, and `_meta
  {"antigravity":{"systemPrompt":{"append":<text>}}}` only when advertised and only for conversations.
  Helpers send `mcpServers: []`. kiln's `<text>` is its installed-skills list, where upstream's is its
  pull-request instructions (Decisions; ADAPT:161). RT:2452-2482; ACP:86-104.
- **A32.** The MCP servers a conversation sends follow agy's `mcpCapabilities` (RT:2360-2374):
  - with `acp`, `[{"type":"acp","name":"kiln","serverId":"kiln"}]`, served over ACP;
  - else with `http`,
    `[{"type":"http","name":"kiln","url":<endpoint>,"headers":[{"name":"Authorization","value":<v>}]}]`;
  - else one stdio server, `[{"name":"kiln","command":<command>,"args":[...],"env":[...]}]`.

  Upstream's server is `t3-code`. Its stdio form runs t3code's bridge (`acp-mcp-bridge`) with
  `ELECTRON_RUN_AS_NODE=1`, `T3_ACP_MCP_ENDPOINT` and `T3_ACP_MCP_AUTHORIZATION` (ADAPTER:1082-1122).
  kiln's is `kiln reach mcp` under the name `kiln` (Decisions; `crates/kiln/src/reach/mcp.rs`,
  `acp_config`). On Windows it reaches the runner over the loopback, where it uses a socket elsewhere
  (`crates/kiln/src/reach/loopback.rs`, `acp_config`).
  Upstream adds no other header, because agy doesn't set `deferMcpTools`. agy 1.5.14 advertises no
  `mcpCapabilities` (`docs/research/agy-acp/live-1.5.14-macos-arm64.log:10`, answering kiln's own
  `initialize`), so upstream sends it the stdio form. The 1.1.1 answer upstream recorded advertises
  `http` and `sse` (`packages/effect-acp/test/fixtures/antigravity-initialize.json:10-13`).
- **A33.** Opening a conversation that already has an agy session sends
  `session/resume {sessionId, cwd, [additionalDirectories], mcpServers, [_meta]}`, within 90 s
  (RT:2446-2470; ACP:126; `packages/effect-acp/src/_generated/schema.gen.ts:5160-5193`). If that fails
  with a `session/resume` or `session/load` error, the process is closed, and a new one sends
  `initialize`, `authenticate` and `session/new` (ADAPTER:7819-7826, 8075-8097). After agy's process
  ended or has to restart (A40, A41, A59), the next turn starts a new process. It sends `initialize`,
  `authenticate`, `session/new`, then
  `session/load {mcpServers, cwd, [additionalDirectories], sessionId, [_meta]}` within 90 s
  (ADAPTER:8120-8146, 9206-9225, 9551-9562; RT:87, 2697-2710;
  `packages/effect-acp/src/_generated/schema-v1.gen.ts:5363-5388`). Each method's keys go in its own
  schema's order (A60). While a load runs, drop notifications marked `_meta.isReplay` and any for the
  session being loaded (RT:1800-1849). Test: `packages/effect-acp/src/client.test.ts:880-882`. A58
  closes idle sessions.
  - A session that can't be resumed or loaded, and one whose history can't be sent (A40), goes on in a
    new session. Its first prompt says the conversation so far, as upstream's recovery does
    (`apps/server/src/orchestration-v2/ProviderTurnStartService.ts:1739-1769`).
  - Upstream's recovery starts one more agy before the first prompt and then closes the one it replaces
    (ADAPTER:7864-8034, 10221-10249). kiln closes the old process first and starts one new one.
- **A34.** Never send `session/fork`, `session/delete` or `session/list`. Send `session/close` only
  at session teardown, within 10 s, when agy advertises `sessionCapabilities.close`, no teardown or
  restart is pending, and no request of agy's waits for its answer. A prompt that is still open doesn't
  hold it back (ADAPTER:2618-2652, 10103-10148). agy 1.5.14 advertises `close`
  (`docs/research/agy-acp/live-1.5.14-macos-arm64.log:10`), so upstream sends it when a conversation
  closes cleanly, such as A58's idle close.
- **A35.** After a helper process closes, delete its session files only if the helper provably owns
  them. The session id must be a UUID v4.
  - With a `.meta` (agy before 1.5), its `cwd` must equal the helper's temp folder.
  - Without one (agy 1.5), read `conversations/<id>.db` as A65 says. Table `trajectory_metadata_blob`
    must have exactly one row of at most 1 MiB. Its proto field 6, if present, must equal the id.
    Every workspace URI (fields 1.1 and 7) must resolve to the helper's folder, compared after
    realpath and lower-cased on Windows. Corrupt data, or any other workspace, keeps the files.

  Then delete `.db`, `.db-wal`, `.db-shm`, `.db-journal`, `.meta`, `brain/<id>` and
  `annotations/<id>.pbtxt` under `antigravity-acp`. FILES:13-168. Test:
  `apps/server/src/provider/acp/AntigravitySessionFiles.test.ts:97-100`.
- **A58.** Not copied (Decisions, scope): upstream closes a conversation 30 minutes after it went
  idle, because its ACP sessions have no native resume
  (`apps/server/src/orchestration-v2/ProviderSessionManager.ts:81-84, 581-589`; ADAPTER:875). That is
  t3code's session management. kiln keeps its own lifecycle. When kiln does start agy again for a
  conversation, it opens it with `initialize`, `authenticate` and `session/resume` (A33).
## Prompts and turns

- **A36.** Attachment blocks follow the message block (A64), in the order the attachments were
  given, never grouped by kind (ACP:425-538; ADAPT:228-238). Every attachment must exist as a regular
  file, or the prompt is refused, even one that would go as its path only (ACP:447-466). A MIME type
  is lower-cased, without parameters (ACP:431).
  - Images (`image/bmp`, `image/jpeg`, `image/png`, `image/webp`) go as
    `{"type":"image","data":<base64>,"mimeType"}` when `promptCapabilities.image` is true. An image
    over 10 MiB, or one past the 50 MiB total, refuses the whole prompt with `-32602` (ACP:476-487).
  - Audio, one of 11 MIME types, goes as `{"type":"audio","data":<base64>,"mimeType"}` when
    `promptCapabilities.audio` is true, at most 20 MiB (ACP:330-343). agy 1.5.14 advertises no audio
    (`docs/research/agy-acp/live-1.5.14-macos-arm64.log:10`).
  - A PDF goes as `{"type":"resource_link","name","uri":<file URL>,"mimeType","size":<bytes on disk>}`
    when `promptCapabilities.embeddedContext` is true (ACP:494-496;
    `packages/effect-acp/src/_generated/schema.gen.ts:5343-5388`).
  - A text file (`text/*`, one of 8 MIME types, or one of 47 extensions) goes as
    `{"type":"resource","resource":{"text","uri","mimeType"}}` when `embeddedContext` is true. At
    most 1 MiB. A UTF-16 byte-order mark selects UTF-16, and invalid text or a NUL refuses the prompt
    (ACP:344-404, 517-536; `packages/effect-acp/src/_generated/schema.gen.ts:2418-2438`).
  - Pasted text, any other file, and a file over its limit or past the 50 MiB total go as their path
    only, in the message (ACP:440-446, 476-481).

  ACP:406-545.
- **A37.** One prompt at a time. On agy 1.5.0 and later, a message during a turn is a second
  `session/prompt` while the first is open, with no cancel (ADAPT:257-258; ACP:76-84). Its blocks are
  the app context not yet sent, the message with its attachment paths, and the attachment blocks. It
  has no instruction wrapper and no runtime instructions (ADAPTER:10024-10031). When agy answers a
  prompt or a steer with "Agent is already processing", send it again every 1 s until the turn stops,
  ends or takes a newer prompt (ADAPTER:153, 161-165, 195-215, 9282-9283). `/goal <objective>` is the
  exception (A63). ADAPTER:9957-10093.
  - The newest prompt's answer is the turn's. An earlier one's adds its tokens to the turn's, and ends
    nothing (ADAPTER:9292-9305, 9364).
  - A turn's own text goes trimmed, and a steer's as it is (ADAPTER:9176, 10024-10031; ADAPT:228).
  - A slash command waits for the turn's end, because agy would run a steered one in place of the turn's
    task. One is a message with no attachments whose trimmed text matches `/^\/[\w:-]+(?:\s|$)/u`. A
    turn that is exactly `/compact` or `/logout` takes no steers, and what is sent during it waits
    (`apps/server/src/orchestration-v2/CommandPolicy.ts:74-83, 117-136`;
    `packages/shared/src/composerTrigger.ts:164-170`).
  - A steer still reading its attachments when the turn ends or stops isn't sent, and waits for the next
    turn (ADAPTER:9971-9983).
- **A38.** Stop sends `session/cancel {sessionId}` while the turn's prompt is open. It cancels a turn
  whose prompt settled only while agy's background work goes on (A39, A67), because the cancel is what
  ends that work. With no turn open, Stop sends nothing. A new message never cancels (A37).
  ADAPT:254-256; `apps/server/src/orchestration-v2/ProviderTurnControlService.ts:311-317`;
  ADAPTER:10572-10596, 10614-10683, 10737-10776.
  - What agy waits for a person to answer is answered `cancelled` before the cancel goes
    (ADAPTER:6709-6766, 10743). A settled turn ends at once (ADAPTER:10745-10750).
  - With a prompt open, the cancel waits until the prompt is queued, for at most 15 s. The prompt
    then has 15 s to end. Otherwise agy is stopped as A59 forces a stop (RT:91, 2590-2595, 2608-2661).
  - A turn whose attachments are still being read is starting, and Stop waits for it (ADAPTER:9951-9955,
    10513). kiln waits at most 15 s, then gives the message up and sends neither it nor a cancel.
  - Stop waits 10 s for the turn to finish, then leaves it open (ADAPTER:2039-2040, 10778-10790).
  - From Stop until the next prompt, nothing agy does opens a turn, and what it asks is answered
    `cancelled` (ADAPTER:5456-5462, 5687-5692, 6656-6658, 7436-7442, 8616-8631, 9754).

  Test: `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:2104-2131`.
- **A39.** A turn outlives its prompt while agy still works (ADAPT:241-253). When its newest prompt is
  answered with no failure (A40), a turn that nothing holds ends at once, and any other stays open
  (ADAPTER:4339-4375, 9426-9473). What holds it:
  - A permission or a form agy waits on (ADAPTER:4343, 5703-5734).
  - A running `execute` call that isn't a daemon (`rawInput.IsDaemon` not true) holds the turn until
    it ends, or until 30 minutes pass with no activity (PROTO:61-66; ADAPT:250-253; ADAPTER:8899-8930).
    A daemon command never holds it.
  - A `Run schedule` or `Running schedule` call holds the turn, with no limit, until it fires or Stop
    (PROTO:49-59). Test: `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:1403-1413`.
  - A subagent at work (A67).
  - A reply agy has queued, when the prompt completed (ADAPTER:9452-9467). It's an unread high-priority
    message in `brain/<session>/.system_generated/messages/*.json`, against `read.json`, or a
    `SYSTEM_MESSAGE` without low priority as the last line of
    `brain/<session>/.system_generated/logs/transcript.jsonl` (CHILD:671-777). These reads take only a
    session id matching `^[A-Za-z0-9-]{1,64}$` and prove each path (PATHS). An inbox of more than 256
    message files, or a `read.json` over 1 MiB, counts as no message, and a message file over 1 MiB is
    skipped. Only the transcript's last 64 KiB is read, then its last 256 KiB. Every failure counts as no
    pending reply (CHILD:30-38, 134, 654).

  A held turn that nothing holds any more ends 3 s after the last update, or 2 minutes after it while a
  reply is open. `usage_update` ends a reply. agy's output opens one, and so does kiln's answer to a
  permission or a form, or a reply found queued (ADAPT:246; ADAPTER:150-152, 4420-4427, 5718-5734,
  5826-5844, 8867-8897). At the end of the 3 s, kiln checks for a queued reply again, and one holds the
  turn 2 more minutes (ADAPTER:8882-8892).

  agy can also go on by itself once its turn has ended. A message, a tool call that ends, a permission
  or a form then opens a turn with no prompt. It holds what agy did since the last turn, and it ends as
  a held turn does (ADAPTER:1797-1869, 5446-5562, 5680-5717, 9807-9878). Such a request waits for the
  turn it opens (ADAPTER:7436-7442). A message sent during a held turn steers it, and its prompt carries
  the turn on (ADAPTER:10032-10055).
- **A40.** agy reports upstream failures as `end_turn`, so read the turn's outcome from
  `<profile>/antigravity-acp/conversations/<sessionId>.db`, table `steps` (OUTCOME:199-274).
  - Before each prompt and each steer, record the file's device and inode and `max(idx)` of `steps`.
    After the prompt returns, read only rows above that index, from the same file or one this prompt
    created. A session id that doesn't match `^[\w-]+$`, or a path that fails the proof (PATHS),
    leaves only the typed stop reason. Reads follow A65 (OUTCOME:49, 68-110, 207-274;
    ADAPTER:9880-9884, 9986-9989).
  - Skip the check when the stop reason is `error` or `cancelled`, or the turn was interrupted
    (ADAPTER:9366-9372).
  - An error as the last step (type 17) is read from its first 16 KiB. A typed `refusal`,
    `\breason:QUOTA_EXHAUSTED\b`, HTTP 429 or `RESOURCE_EXHAUSTED` is a usage limit, with the reset
    time when the error carries one. 500 and above is retryable. A 404 after the model answered (a
    type 15 step) is transient. An invalid thinking signature means a fresh session next time. Any
    other error fails the turn with agy's message (OUTCOME:16-37, 131-197).
  - On a transient 404, send one `"continue"` as a steer and keep the process. Only if that steer
    fails, fail the turn and restart agy (ADAPTER:9373-9409). Every other recorded failure restarts
    agy before the next message (ADAPTER:9410-9412).

  When a usage limit pauses the session, kiln's own pause applies (Decisions). Once the limit
  resets, kiln goes on with the turn the limit cut off by sending its `CONTINUE` text as a new prompt
  (`crates/kiln/src/harness/pause.rs`, `CONTINUE`; `crates/kiln/src/harness/acp.rs`, `go_on`).
  Upstream's own is off unless a person turns it on (Decisions).
- **A41.** A prompt with no activity for 15 minutes ends the process, with no `session/cancel`
  (ADAPT:300-301). Activity is one of `agent_message`, `agent_message_chunk`, `agent_thought`,
  `agent_thought_chunk`, `tool_call`, `tool_call_update`, `tool_call_content_chunk`,
  `terminal_output_chunk`, `terminal_update`, `plan`, `plan_update`, `plan_removed`,
  `compaction_update` or `compaction_summary_chunk` (ADAPTER:226-242). The clock starts when the
  prompt is dispatched. It pauses while agy has a request open to kiln, a permission is pending, a
  tool is pending, running or waiting, or a subagent works (ADAPTER:8932-8945). A host sleep that
  overruns a 60 s slice by more than 10 s starts it over (ADAPTER:156-157, 9020-9047). On expiry,
  kiln cancels pending requests, checks the outcome (A40) within 5 s, fails the turn and closes the
  process (ADAPTER:1783, 8951-9018). The next message restarts agy (A33). A turn agy opened by itself
  (A39) has no such clock until a prompt goes in it (ADAPTER:9026-9027, 10090-10092). A58 is the separate
  idle close.
- **A67.** A subagent at work holds the turn (ADAPT:309-314; ADAPTER:4339-4375). A tool call launches one
  when its title is `Running start_subagent`, `Run start_subagent?`, `Running invoke_subagent`,
  `Run invoke_subagent?` or `Run invoke_subagent`, its kind is `other` or absent, and its `_meta` doesn't
  carry `is_mcp_tool_call` true (PROTO:549-572). agy reports no end for a subagent. It's pending while
  its call is, failed when its call fails, and at work from then on, also once its call completed
  (ADAPT:113-137). One that failed or is idle isn't at work again in that turn (ADAPTER:1973-1985,
  3716-3723).
  - When the newest prompt is answered, when a reply of a held turn ends, and when a turn opens by itself
    (A39), kiln reads the records of the subagents that are at work or pending. One they don't prove at
    work is idle, and holds the turn no more (ADAPTER:4377-4408, 5836-5841, 9446, 9857-9858).
  - The records are under `brain/<session>/.system_generated/`. Each `subagents/<child>.json` is a child.
    A child is at work until a message it sent is in the session's `messages/`, or its record's `state`
    is `SUBAGENT_STATE_KILLED`. The call that launched it is in the child's own `messages/`. There the
    session's message has `sourceMetadata.tool.toolCall`, with the name `invoke_subagent` and the call's
    id (CHILD:500-609, 779-822).
  - Ids match `^[A-Za-z0-9-]{1,64}$`, and each path is proven as in A65. More than 64 children, an inbox
    of more than 256 messages, or a message that is over 1 MiB or can't be read proves nothing, so no
    subagent holds the turn. `read.json` is not a message (CHILD:30, 38-39, 134, 539-576). Where kiln
    can't reach agy's records, a subagent never holds the turn (ADAPTER:4363-4368).

  Tests: `apps/server/src/provider/acp/AntigravityChildWork.test.ts:502-542`;
  `apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:1944-2102`.
- **A62.** A message that is exactly `/compact` after trimming, with no attachments, compacts. Wait up
  to 2 s for the commands agy advertises for the session, and refuse locally unless `compact` is among
  them (ADAPTER:155, 990-992, 9590-9614). Otherwise it goes to agy as an ordinary `session/prompt`
  with the text `/compact`. As a slash command, it gets no app context, no wrapper and no runtime
  instructions (A64). agy 1.5.14 advertises `compact` (`docs/research/agy-acp/live-1.5.14-macos-arm64.log:14`).
- **A63.** When agy advertises a `goal` command, `/goal` is agy's own goal command (DRV:628-632). agy
  1.5.14 advertises it (`docs/research/agy-acp/live-1.5.14-macos-arm64.log:14`). Refuse every `/goal`
  form but `/goal <objective>` locally. `/goal <objective>` during a running turn never steers it.
  Stop the turn (A38, so `session/cancel`), then send the objective as a new `session/prompt`. A turn
  held only by agy's background work (A39) isn't stopped, and the objective waits for its end
  (`apps/server/src/orchestration-v2/Orchestrator.ts:1701-1718, 7527-7534, 7643-7670`;
  `apps/server/src/orchestration-v2/CommandPolicy.ts:89-103`).
- **A64.** Not copied (Decisions, scope): the layout of upstream's own prompt text, its app context,
  wrappers and runtime instructions around the message (ADAPTER:9133-9203). kiln lays out its own text
  as it does for every harness. What agy receives for attachments follows A36. kiln's installed-skills
  list goes in `systemPrompt.append` when agy advertises it (A31), and no prompt then carries it. A list
  that changes while the session runs goes with the next prompt, as for every harness. When agy doesn't
  advertise it, the list stays where kiln puts it today.
- **A65.** Every read kiln makes of agy's databases follows upstream's limits. Today these are A40's
  outcome reads, and A35's ownership check reads the same way. The path proof is also A39's and A67's.
  - Prove the path first. From the profile's realpath, every component must exist with the expected
    type and none may be a link, and the file's realpath must be its literal path (PATHS:6-37).
  - Open the database read-only and set `PRAGMA busy_timeout = 100`. Close it right after the read,
    with no transaction left open.
  - Select only what the check needs, with `LIMIT`, and cap payloads: 16 KiB of a step's payload,
    1 MiB of a metadata blob.

  OUTCOME:68-110; FILES:57-103. Upstream's other reads of agy's data are features kiln lacks (Not
  copied).

## Settings and models

- **A42.** Write settings only with `session/set_config_option {sessionId, configId, value}`, adding
  `"type":"boolean"` last for a boolean option (RT:2248-2308;
  `packages/effect-acp/src/_generated/schema.gen.ts:2962-2980`). Skip a write whose value is already
  current. Refuse an unlisted value locally with `-32602`. The one exception is an unlisted model id
  that starts with a listed id plus `-`. It is sent as it is, and the longest such listed id wins.
  The example is 1.3's `gemini-3.8-flash-high` against `gemini-3.8-flash` (RT:1902-1958;
  ACP:254-266, 303-314). Never `session/set_model`. Send `session/set_mode {sessionId, modeId}` only
  when agy reported modes but offers no `category: "mode"` select option, and skip the current mode
  there too (RT:2948-2978).
- **A43.** Order: model, then the other options in order (thinking level), then mode, then a plan
  switch (ADAPTER:8176-8453). They go when a session opens. After that they go only as a turn starts,
  before its prompt, and only when what is picked isn't what was written last. A turn agy opens by itself
  (A39) starts so too. A steer writes none, and waits for them (ADAPTER:8455-8462, 9563-9589, 9951-9971).
- **A44.** Modes: full access and auto-accept edits are sent as `default` ("the agy CLI rejects
  yolo and auto_edit"), Auto as `auto` only when offered (else `default`), approval required as
  `default`. kiln answers approvals itself from the chosen mode (A47). A mode agy leaves by itself, such
  as plan mode once the plan was approved, is taken as picked and not written back (ADAPTER:8633-8664).
  ACP:156-184.
- **A45.** The model list is the `model` option's choices, flattened; thinking levels are the
  option with category `thought_level`. A model the account doesn't offer fails with
  "unavailable for this Google account". The default model is A57's. ACP:238-252, 315-322.
- **A46.** A helper process sets every listed model in turn and then the current one again, to learn
  each model's thinking levels, and ignores each write's error. It runs only when the session has a
  `thought_level` select option and a string current model (DRV:496-525). It runs after each sign-in,
  inside the 300 s sign-in limit (AUTH:371), and on a catalog refresh, within 90 s (DRV:663-689). It
  also runs after a managed install succeeds, once for every enabled account without a configured
  path (PINST:139-185).
- **A57.** Not copied (Decisions, scope): upstream's default chat model, `gemini-3.8-flash-high`,
  from its model manifest (MAN:951-954; DRV:621; ADAPT:260-272). kiln leaves agy's own default model
  unless the person picks one. agy 1.5.14 accepts that id as an unlisted value, as A42 sends it: the
  model becomes `gemini-3.8-flash` at thinking level `high` (probe-1.5.14.md).
## Requests from agy

- **A47.** `session/request_permission` (ADAPTER:7390-7575):
  - A request for another session gets `cancelled` (ADAPTER:7392-7398).
  - A `toolCallId` starting `interaction_` is a question. Its options are the choices, and the answer
    picks an option by id, else by a unique label. kiln shows each choice by its label, with its id where
    two share one, and sends back the id of the one picked. No usable answer gets `cancelled` (PROTO:68-73,
    138-185; ADAPTER:7408-7427).
  - Otherwise policy decides. A deny always wins. In Auto and in Auto-accept edits, kiln's own MCP
    tools are allowed when there is no approval policy or it is `never`. In Auto, everything else
    asks, reads included. Otherwise reads, searches and thinking are allowed, full access allows,
    Auto-accept edits allows edit, delete and move and asks the rest, and approval required asks
    (ACP:204-220; `packages/provider-acp/src/server/clientPolicy.ts:77-202`).
  - A tool is one of kiln's own when `rawInput.ServerName` is `kiln` and `rawInput.ToolName` is one
    of kiln's tools. Without `ServerName` and without a `CommandLine` string, its title must match
    `^Run mcp_kiln_<tool>\??$`. Upstream's rule names `t3-code` (ACP:186-202).
  - An automatic allow picks `allow_once`, else `allow_always`, else `cancelled`. An automatic deny
    picks `reject_once`, else `cancelled` (ADAPTER:1644-1665, 7460-7479).
  - When kiln asks, it offers Allow once only with an `allow_once` option, and Allow for the
    conversation only with `allow_always`, showing that option's `_meta["agy.security.warning"]`
    message or title, cut to 512 characters. It offers Deny only with `reject_once`, and always
    Cancel (PROTO:76-122). Allow picks `allow_once`. Allow for the conversation picks
    `allow_always`, else `allow_once`, and counts as Allow once when it wasn't offered. Deny picks
    `reject_once`. An answer with no such option, and Cancel, send `cancelled` (ADAPTER:7532-7557).

  Tests: `apps/server/src/provider/acp/AntigravityAcpSupport.test.ts:104, 137-153`.
- **A48.** Serve `fs/read_text_file` for conversations. The allowed folders are the current turn's
  working folder and kiln's attachments folder, whatever `sessionId` the request names
  (ADAPT:150-151, 275-283; ADAPTER:7363-7369). Resolve the path by canonicalizing its deepest existing
  ancestor. A dangling link or an unreadable entry counts as outside. Read at most 8 MiB, as strict
  UTF-8 with no NUL, dropping a byte-order mark. `line` is 1-indexed and `limit` counts lines. Answer
  `{"content"}`. Errors: `-32602` outside the folders, `-32002` not found, `-32602` not text or too
  large, `-32603` a failed read. Params the request's schema refuses, such as a `line` or a `limit` that
  isn't a whole number of 0 or more, get `-32603` "Internal error"
  (`packages/effect-acp/src/_generated/schema-v1.gen.ts:2121-2162`;
  `packages/effect-acp/src/protocol.test.ts:837-841`). A subagent reads through a `client_view_file` call
  that agy never completes, and then fails with the next step's error. One kiln served counts as
  completed (PROTO:298-377; ADAPT:165-199). CLIENTFILES:8-111.
- **A49.** `fs/write_text_file`, `terminal/*` and unknown requests get `-32601` with the message
  `Method not found: <method>`. Unknown notifications are ignored. CLIENT:869-893;
  `packages/effect-acp/src/_internal/shared.ts:48-50`; `packages/effect-acp/src/errors.ts:379-384`.
- **A50.** Elicitation (ADAPTER:7576-7700; CLIENT:956-1006):
  - `elicitation/create` with a mode the client didn't advertise gets `-32602` "Elicitation mode
    '<mode>' was not advertised by the client." Conversations advertise only `form`, so a URL
    elicitation is refused. Helpers advertise neither mode.
  - A reply to `session/elicitation` or `_session/elicitation` nests the result, as in
    `{"action":{"action":"decline"}}`.
  - A URL elicitation that comes through those methods is declined. A form without
    `requestedSchema`, or one kiln can't parse, is declined. An unanswered form gets
    `{"action":"cancel"}`, and an answered one gets `{"action":"accept","content":{...}}`. One sent after
    Stop and before the next prompt gets `{"action":"cancel"}` (A38).
  - Upstream answers any `elicitation/create` payload its schema refuses with `-32602` "Invalid payload
    for ACP extension method 'elicitation/create'.", and a `data` that counts its issues (CLIENT:980-987).
    kiln answers so only for a payload with no `mode`, without the `data`, and declines the others. agy
    sends neither.
- **A51.** Handle `config_option_update`, `available_commands_update`, `current_mode_update`,
  `plan`, `plan_update`, `plan_removed`, `tool_call`, `tool_call_update`, `agent_message_chunk`,
  `agent_thought_chunk`, `compaction_update`, `compaction_summary_chunk`, `usage_update`,
  `session_info_update` and `notice`, only for the conversation's own session; `user_message_chunk`
  only in loaded history. Sum `PromptResponse.usage` per turn.
  `packages/provider-acp/src/server/runtimeModel.ts:1438-1702`; RT:1823-1857.

## Usage limits

- **A52.** Only for `oauth-personal` and `oauth-business`, only with a token present that isn't
  expiring within 60 s. LIM:353-383.
- **A53.** Each read with agy's own token first sends
  `GET https://www.googleapis.com/oauth2/v2/userinfo` with `Authorization: Bearer <token>`. It keys
  the account as `sha256("google-account\0" + id)`, else `sha256("antigravity-cli\0" + (refresh_token
  || access_token))` when userinfo fails (LIM:245-247, 385-392). Then it sends
  `POST <host>/v1internal:retrieveUserQuotaSummary` to `https://daily-cloudcode-pa.googleapis.com` and
  `https://cloudcode-pa.googleapis.com` at the same time, with the token and body `{}` (LIM:434-470).
  Upstream's User-Agent there is
  `antigravity/hub/2.24.0 (aidev_client; os_type=<platform>; arch=<arch>; cl=963137146)`, and kiln
  sends its own (A56). No redirects are followed, each request has 10 s, and the read 30 s
  (LIM:20-36, 343-349, 485-497). A Google account takes the daily host's figures first, Gemini
  Enterprise the other's (A54). With no windows, the same calls go to `v1internal:fetchAvailableModels`.
  The other headers are A56's.
- **A54.** Compute the windows as LIM does: used percent from `remainingFraction`, the families by
  bucket id, weekly and 5-hour windows, and untouched resets hidden (LIM:103-137, 249-318). Across the
  two hosts, the first host in A53's order wins each window, and the other host only adds windows the
  first lacks (LIM:464-468). Within one `fetchAvailableModels` answer, the higher use wins across a
  family's models (LIM:313-314). Test: `apps/server/src/provider/antigravityUsageLimits.test.ts:486`.
- **A55.** When to read is kiln's own (Decisions, scope): at a session start when limits are
  missing or unavailable, and wherever kiln already asks a harness for its usage (its pause at a usage
  limit, the account page). One read runs at a time, sign-in and sign-out interrupt it, and the last
  good result is kept (PROV:264-303, 379, 459). Upstream's cadence, after each health check under its
  background-activity settings, is t3code's product and not copied
  (`packages/shared/src/backgroundActivitySettings.ts:23-56`; `apps/server/src/background/BackgroundPolicy.ts:121-162`).
- **A56.** Every request kiln makes to Google carries the headers upstream's carry, over HTTP/1.1,
  except User-Agent (Decisions). These are A13's manifest GET, A14's asset GET, and A53's userinfo GET
  and quota POSTs. Upstream sends them with Node's `fetch` (`apps/server/src/server.ts:1427`) through
  Effect's HTTP client, which lower-cases header names (`.repos/effect/packages/effect/src/http/Headers.ts:164-180`).
  In wire order, measured on Node 24.21.0 against a local listener with the headers in the order
  Effect builds them:
  - quota POST: `host`, `connection: keep-alive`, `authorization: Bearer <token>`, `user-agent`,
    `content-type: application/json`, `b3`, `traceparent`, `accept: */*`, `accept-language: *`,
    `sec-fetch-mode: cors`, `accept-encoding: gzip, deflate`, `content-length: 2`;
  - userinfo GET: `host`, `connection: keep-alive`, `authorization: Bearer <token>`, `b3`,
    `traceparent`, `accept: */*`, `accept-language: *`, `sec-fetch-mode: cors`, `user-agent`,
    `accept-encoding: gzip, deflate`;
  - manifest and asset GETs: as userinfo, without `authorization`.

  `b3` is `<trace id>-<span id>-1-<parent span id>`, and `traceparent` is
  `00-<trace id>-<span id>-01`. The trace id is 32 lowercase hex characters, and the span ids are 16.
  Each request has a new span id, and its trace id and parent are those of the span the request runs
  in (`.repos/effect/packages/effect/src/http/HttpClient.ts:745-767, 2220-2222`;
  `.repos/effect/packages/effect/src/http/HttpTraceContext.ts:44-53`;
  `.repos/effect/packages/effect/src/Tracer.ts:744-749`). The flag is 1 because upstream samples
  spans at its default trace level, Info (`apps/server/src/cli/config.ts:107`;
  `.repos/effect/packages/effect/src/Tracer.ts:590-622`). User-Agent is kiln's own on all four,
  `kiln/<kiln version> (os_type=<platform>; arch=<arch>)`. It sits where upstream's sits. On the
  POSTs that is after `authorization`, where upstream sets the hub string. On the GETs it is after
  `sec-fetch-mode`, where Node adds `node`. The quota and userinfo requests follow no redirects (A53). The
  manifest and asset GETs follow them, as `fetch` does by default (INST:959-961, 1238;
  `.repos/effect/packages/effect/src/http/FetchHttpClient.ts:119-140`). Upstream's server allows
  Node `^22.16 || ^23.11 || >=24.10`, and its development pin is 26.13.1
  (`apps/server/package.json:105-107`; `package.json:76-78`). Other Node versions weren't measured.
- **A66.** kiln ignores `<profile>/antigravity-acp/acp_token.json` and never calls
  `https://oauth2.googleapis.com/token`. When that file exists, upstream refreshes a token there with
  the file's `client_id`, `client_secret` and `refresh_token`, then sends `{"project":<project_id>}` to
  both quota hosts (LIM:331, 360, 393-433, 455). agy 1.5 never writes the file (LIM:43-44).

## Windows

- **W1.** The managed executable is `agy.exe`. `agy.cmd` and `agy.bat` count as agy on `PATH`. An
  `agy.cmd` or `agy.bat` runs through cmd.exe, as `shell: true` with an escaped command line, because
  the ACP spawn leaves `shell` unset (`packages/shared/src/shell.ts:1201-1216`; RT:1454-1460;
  AUTHSUP:546-573). The `--login` process passes `shell: false` (DRV:445-453). The child isn't
  detached, and its window is hidden (SPAWNOPT:9-15).
- **W2.** `TEMP` and `TMP` instead of `TMPDIR` (A5, A6).
- **W3.** The two skill folders are junctions (A8).
- **W4.** `AGENTS.md`, `GEMINI.md` and `config/skills.json` are copied instead of linked, on every
  launch. The record of copies is `.t3-rule-copies.json` upstream (kiln names its own file). It maps
  each `/`-joined path to the full contents last copied. A profile copy that differs from its record
  is left alone and dropped from the record. When the source is gone, an unedited copy is removed.
  AUTHSUP:335-391, 540-542.
- **W5.** Home is `USERPROFILE`, else `HOMEDRIVE` plus `HOMEPATH`, else the OS home folder. Linux and
  macOS use `$HOME`, else the OS home (`apps/server/src/provider/Drivers/AntigravitySkills.ts:10-24`).
- **W6.** `PATH` splits on `;`. Environment names compare case-insensitively, and the last `PATH` key
  wins (INST:624-629).
- **W7.** Stop the process tree with `taskkill /pid <pid> /T /F`, its window hidden. Every stop on
  Windows is this forced one, with no SIGTERM step. SPAWN:152-166, 503-518, 527-535.
- **W8.** Gemini Enterprise's keyring entry is the credential `gemini:antigravity`, read with
  `CredReadW("gemini:antigravity", CRED_TYPE_GENERIC = 1, 0, ...)`, on x64 and arm64 only. Error 1168
  means no token. The read happens only when the profile's token file is absent (A28). go-keyring's
  `go-keyring-base64:` (base64) and `go-keyring-encoded:` (hex) prefixes are decoded here, as on
  every platform. LIM:147-158, 172-243, 360-367.

## Not copied

- `clientInfo` `t3-code` or `zed`, the MCP server name `t3-code` with t3code's tools, and t3code's
  variables in agy's environment: `T3CODE_THREAD_ID`, `T3_ACP_MCP_ENDPOINT`,
  `T3_ACP_MCP_AUTHORIZATION`, `T3_ACP_MCP_NODE`, `T3_ACP_MCP_ENTRYPOINT` and `T3_ACP_MCP_CALL`
  (ADAPTER:1125-1136). kiln uses its own (Decisions, identity).
- Effect RPC's `traceId`, `spanId` and `sampled` fields, and ids from 2^30 (Decisions).
- Upstream's User-Agent on its requests to Google (A56), and Node's TLS handshake and ALPN offer,
  which kiln's HTTP stack can't match (Decisions).
- On Linux, upstream's wrapper around agy. It launches agy through `/bin/sh -c` that raises
  `/proc/self/oom_score_adj` to 800. When the user's systemd manager answers, the same shell runs
  `systemd-run --user --scope --quiet --slice=<slice> --unit=t3code-acp-<8 hex>.scope` with memory
  limits on the slice, and the scope is stopped when the session ends
  (`packages/shared/src/AgentScope.ts:61-121`; `apps/server/src/process/agentScope.ts:101-103, 425-460`;
  RT:1497-1514). kiln keeps its own rule, with no scope and no OOM score change for agy (Decisions).
- `t3-runtime-modes.json` in the profile (DRV:189-200, 596-604). kiln keeps its own state outside the
  profile (Decisions).
- A10's 16 MiB stdout line cap (AUTHSUP:38, 689-693). kiln never cuts a harness's line
  (`crates/kiln/src/harness/session.rs`, `whole_lines`), and neither agy nor Google can observe the cap.
- t3code's own prompt wrappers (`<t3_code_instructions>`, `<runtime_info>`, `<external_*>`) and
  product names, and their layout (A64). kiln uses its own text, laid out as for every harness.
- t3code's product machinery around agy (Decisions, scope): its model manifest fetched from GitHub
  (A12), its default model (A57), its background-activity cadence (A55) and its idle close (A58).
- Upstream's typed `/logout`, which signs out in place of a person's message that is exactly `/logout`
  and refuses anyone else's (AUTH:690; `apps/server/src/provider/ProviderAuthService.ts:308-330`), with
  its rule that an agent can't edit a waiting message into one
  (`apps/server/src/mcp/toolkits/thread/handlers.ts:355-367`). A person signs out with `/logout` in kiln's
  composer or on the account card, as for every harness, and kiln refuses a `/logout` message (A30). agy
  and Google see the same either way (Decisions, scope, Ada 2026-11-24).
- One-shot text generation through agy, with its reads of `<profile>/config/hooks.json` and
  `mcp_config.json` (`apps/server/src/textGeneration/AntigravityTextGeneration.ts:77-87`). kiln has no
  such feature.
- Upstream's other reads of agy's data, for features kiln lacks. The cost summary holds a read
  transaction on every `*.db` under the profile, `~/.gemini/antigravity*` and `~/.config/antigravity`
  (`apps/server/src/provider/Drivers/AntigravityUsage.ts:40-97`;
  `apps/server/src/provider/Drivers/antigravityUsageReader.ts:257, 338, 513-516`). The subagent view
  opens the live conversation database with no busy timeout (CHILD:455-469). kiln makes none of these
  reads. One it adds follows A65.
- Quota reads through a CLIProxyAPI hub, which reach Google through a third-party hub with the hub's
  token (`apps/server/src/usage/cliproxyApi.ts:367-395`). kiln has no hub.
- A rollback that starts a replacement agy before the old one closes, retried once
  (ADAPTER:7864-7874, 10966-10975), and a transcript read that sends `session/load` with no prompt
  after it (ADAPTER:10896-10910). kiln has neither feature. Copy upstream's behaviour if kiln builds
  one. kiln's rewind and its moves come closest. A rewind starts agy again on a new session and sends
  the conversation so far as the next prompt (`crates/kiln/src/harness/session.rs`). A move sends the
  conversation it carried as the first text block of the next prompt (`crates/kiln/src/harness/acp.rs`).
