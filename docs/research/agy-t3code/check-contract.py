"""Checks the agy-t3code contract against the upstream checkout and kiln's worktree.

Run: python3 -I check-contract.py <t3code checkout at f58085a1c2>
Needs node for the header measurement (fetch-headers.mjs, beside this file).
"""

import json
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
README = HERE / "README.md"
KILN = HERE.parents[2]
MEASURE = HERE / "fetch-headers.mjs"
if len(sys.argv) != 2:
    sys.exit("usage: check-contract.py <t3code checkout at f58085a1c2>")
UPSTREAM = Path(sys.argv[1]).resolve()

text = README.read_text()
failures = []


def fail(message):
    failures.append(message)


def resolve(path):
    base = KILN if path.startswith(("crates/", "docs/")) else UPSTREAM
    return base / path


def line_count(path):
    return len(path.read_text(errors="replace").splitlines())


# Short names from the header: NAME `path`, with `.../` meaning apps/server/src/provider/.
header = text.split("## Decisions", 1)[0]
short = {}
for name, path in re.findall(r"\b([A-Z]{2,})\s+`([^`]+)`", header):
    short[name] = path.replace(".../", "apps/server/src/provider/")
for name, path in short.items():
    if not resolve(path).is_file():
        fail(f"short name {name} -> {path} is not a file")

RANGES = r"(\d+(?:-\d+)?(?:,\s+\d+(?:-\d+)?)*)"


def check_ranges(label, path, ranges):
    file = resolve(path)
    if not file.is_file():
        fail(f"{label}: {path} is not a file")
        return
    total = line_count(file)
    for part in re.split(r",\s+", ranges):
        start, _, end = part.partition("-")
        lo, hi = int(start), int(end or start)
        if lo < 1 or hi < lo or hi > total:
            fail(f"{label}: {path}:{part} is outside 1-{total}")


names = sorted(short, key=len, reverse=True)
short_cites = re.findall(r"\b(" + "|".join(names) + r"):" + RANGES, text)
for name, ranges in short_cites:
    check_ranges(f"{name}:{ranges}", short[name], ranges)

full_cites = re.findall(r"`([\w.][\w./-]*\.(?:ts|rs|json|log)):" + RANGES, text)
basenames = {}
for path, ranges in full_cites:
    check_ranges(f"{path}:{ranges}", path, ranges)
    basenames.setdefault(Path(path).name, set()).add(path)

# A bare file name with lines must name a file the contract cites in full elsewhere.
for name, ranges in re.findall(r"(?<![\w./`-])([A-Za-z][\w-]*\.(?:ts|rs|json|log)):" + RANGES, text):
    paths = basenames.get(name, set())
    if len(paths) != 1:
        fail(f"bare cite {name}:{ranges} resolves to {sorted(paths) or 'nothing'}")
    else:
        check_ranges(f"{name}:{ranges}", next(iter(paths)), ranges)

# kiln's code is cited by file, with no lines.
for path in set(re.findall(r"`(crates/[\w./-]+\.rs)`", text)):
    if not resolve(path).is_file():
        fail(f"kiln cite {path} is not a file")

# IDs: A1-A67 and W1-W8, each defined exactly once.
for prefix, last in (("A", 67), ("W", 8)):
    for n in range(1, last + 1):
        count = len(re.findall(rf"\*\*{prefix}{n}\.\*\*", text))
        if count != 1:
            fail(f"{prefix}{n} is defined {count} times")
extra = set(re.findall(r"\*\*([AW]\d+)\.\*\*", text)) - {f"A{n}" for n in range(1, 68)} - {f"W{n}" for n in range(1, 9)}
if extra:
    fail(f"unexpected IDs {sorted(extra)}")
# Every ID the text refers to exists.
for ref in set(re.findall(r"\b([AW]\d+)\b", text)):
    kind, n = ref[0], int(ref[1:])
    if (kind == "A" and not 1 <= n <= 67) or (kind == "W" and not 1 <= n <= 8):
        fail(f"reference to missing item {ref}")

for bad in ("—", "–"):
    if bad in text:
        fail(f"long dash {bad!r} at offset {text.index(bad)}")

# Literals the contract states, at the lines it cites. kiln's own are anywhere in their file (no lines).
ASSERT = [
    ("AUTHSUP", 27, 28, "Open the following link to authenticate the ACP server: "),
    ("AUTHSUP", 38, 38, "16 * 1024 * 1024"),
    ("AUTHSUP", 60, 60, "https://example.invalid/t3-antigravity-browser-preflight"),
    ("AUTHSUP", 233, 233, '"127.0.0.1 0 127.0.0.1 0"'),
    ("AUTHSUP", 584, 584, "Antigravity returned an invalid Google sign-in URL."),
    ("AUTHSUP", 429, 435, '"%s"'),
    ("DRV", 190, 190, "t3-runtime-modes.json"),
    ("DRV", 447, 447, '"--login"'),
    ("DRV", 621, 621, "defaultChatModel"),
    ("MAN", 93, 93, '">=1.5.12 <2"'),
    ("MAN", 953, 953, '"gemini-3.8-flash-high"'),
    ("RT", 89, 89, "Duration.seconds(90)"),
    ("RT", 91, 91, "Duration.seconds(15)"),
    ("RT", 2594, 2594, 'forceKillAfter: "1 second"'),
    ("ADAPTER", 147, 147, "acp.ndjson-jsonrpc"),
    ("ADAPTER", 875, 875, "supportsNativeResume: false"),
    ("ADAPTER", 2040, 2040, "10_000"),
    ("ADAPTER", 10144, 10144, '"10 seconds"'),
    ("ADAPTER", 1096, 1096, '"t3-code"'),
    ("ADAPT", 161, 161, "PULL_REQUEST_LINKING_INSTRUCTIONS"),
    ("ADAPT", 251, 251, '"30 minutes"'),
    ("ADAPT", 301, 301, '"15 minutes"'),
    ("ACP", 75, 77, "[1, 5, 1]"),
    ("ACP", 75, 77, "[1, 5, 0]"),
    ("ACP", 188, 188, "mcp_t3-code_"),
    ("PROTO", 50, 50, '"Run schedule", "Running schedule"'),
    ("LIM", 21, 21, "antigravity/hub/2.24.0 (aidev_client; os_type=${platform}; arch=${architecture}; cl=963137146)"),
    ("LIM", 466, 466, "if (!windows.has(window.id))"),
    ("OUTCOME", 29, 29, "QUOTA_EXHAUSTED"),
    ("OUTCOME", 73, 73, "PRAGMA busy_timeout = 100"),
    ("FILES", 75, 75, "PRAGMA busy_timeout = 100"),
    ("CHILD", 38, 38, "MAX_MESSAGE_FILES = 256"),
    ("CHILD", 654, 654, "64 * 1024"),
    ("CB", 20, 20, "16_384"),
    ("INST", 403, 403, "stale: 30_000"),
    ("INST", 937, 937, "MAX_DOWNLOAD_BYTES + MAX_EXECUTABLE_BYTES + FREE_SPACE_MARGIN"),
    ("REL", 4, 4, "antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests"),
    ("WIRE", 194, 195, "A malformed agent line has to end the"),
    ("CLIENT", 995, 995, "was not advertised by the client."),
    ("SPAWNOPT", 9, 9, 'platform !== "win32"'),
    ("SPAWN", 162, 162, '"/T", "/F"'),
    ("SPAWN", 198, 198, "endOnDone: true"),
    ("packages/effect-acp/src/errors.ts", 382, 382, "Method not found: ${method}"),
    ("packages/contracts/src/providerInstance.ts", 107, 108, "ProviderInstanceId.make(driver)"),
    ("packages/provider-acp/src/server/clientPolicy.ts", 191, 191, 'toolKind === "edit"'),
    ("apps/server/src/orchestration-v2/ProviderSessionManager.ts", 83, 84, "30 * 60 * 1000"),
    ("apps/server/src/orchestration-v2/ProviderSessionManager.ts", 84, 84, "4 * 60 * 60 * 1000"),
    ("apps/server/src/orchestration-v2/Orchestrator.ts", 1716, 1716, "Antigravity accepts /goal followed by an objective."),
    ("apps/server/src/cli/config.ts", 107, 107, 'withDefault("Info")'),
    ("packages/shared/src/AgentScope.ts", 61, 61, "800"),
    (".repos/effect/packages/effect/src/http/HttpTraceContext.ts", 46, 46, "b3:"),
    (".repos/effect/packages/effect/src/http/HttpTraceContext.ts", 52, 52, "traceparent: `00-"),
    (".repos/effect/packages/effect/src/Tracer.ts", 745, 745, "Hex.random(32)"),
    (".repos/effect/packages/effect/src/Tracer.ts", 749, 749, "Hex.random(16)"),
    (".repos/effect/packages/effect/src/http/HttpClient.ts", 2221, 2221, "defaultValue: constTrue"),
    ("INST", 346, 346, "0o500"),
    ("apps/server/package.json", 105, 107, '"node": "^22.16 || ^23.11 || >=24.10"'),
    ("package.json", 76, 78, '"node": "26.13.1"'),
    ("apps/server/src/orchestration-v2/UsageLimitRecoveryWorker.ts", 57, 78, "Continue where you left off."),
    ("packages/contracts/src/settings.ts", 1481, 1481, "autoResumeLimitedThreads"),
    ("apps/server/src/orchestration-v2/ProviderTurnStartService.ts", 1739, 1769, "Recovering provider context in a fresh native session"),
    ("apps/server/src/orchestration-v2/ProviderTurnControlService.ts", 311, 317, "requestRuntimeRestart: true"),
    ("apps/server/src/orchestration-v2/CommandPolicy.ts", 117, 119, "so commands wait"),
    ("packages/shared/src/composerTrigger.ts", 164, 170, "/^\\/[\\w:-]+(?:\\s|$)/u"),
    ("ADAPT", 254, 256, "so only Stop sends it once the prompt"),
    ("ADAPT", 309, 314, "readAntigravityChildrenAtWork"),
    ("ADAPTER", 150, 150, '"3000 millis"'),
    ("ADAPTER", 152, 152, '"2 minutes"'),
    ("ADAPTER", 1783, 1783, "Duration.seconds(5)"),
    ("ADAPTER", 10614, 10616, "context?.providerTurnId !== turnInput.providerTurnId"),
    ("CHILD", 39, 39, "MAX_DETACHED_CHILDREN = 64"),
    ("CHILD", 807, 807, '"SUBAGENT_STATE_KILLED"'),
    ("PROTO", 549, 556, '"Run invoke_subagent"'),
    ("PROTO", 571, 571, "is_mcp_tool_call === true"),
    ("PROV", 411, 419, 'state.draft.auth.status === "unauthenticated"'),
    ("PROV", 462, 471, 'state.draft.auth.status !== "authenticated"'),
    ("PROV", 508, 538, "thinkingLevels.clear()"),
    ("PROV", 525, 525, "models: []"),
    ("PROV", 531, 531, "usageLimits: undefined"),
    ("PROV", 590, 590, "onSignedOut: clearAccountMetadata()"),
    ("PROV", 591, 591, "onAuthRequired: clearAccountMetadata()"),
    ("DRV", 369, 371, "runtimeInput.onAuthorizationUrl === undefined"),
    ("AUTH", 620, 621, "options.onSignedOut"),
    ("apps/server/src/provider/ProviderAuthService.ts", 314, 320, "if (!input.sentByPerson)"),
    ("apps/server/src/provider/ProviderAuthService.ts", 318, 318, "Only a person can sign out of a provider from chat. Sign out in Settings."),
    ("apps/server/src/orchestration-v2/ProviderTurnStartService.ts", 774, 777, "providerMessage.scheduledTaskId === undefined"),
    ("apps/server/src/mcp/toolkits/thread/handlers.ts", 355, 355, "An agent must not turn a person's queued message into a provider sign-out."),
    ("apps/server/src/orchestration-v2/CommandPolicy.ts", 71, 71, 'message.text.trim().toLowerCase() === "/logout"'),
    ("apps/server/src/provider/providerStatusCache.ts", 77, 95, "auth: input.cachedProvider.auth"),
    ("apps/server/src/provider/ProviderRegistry.ts", 302, 302, "preserve previously verified Google auth across restarts"),
    ("apps/server/src/provider/ProviderRegistry.ts", 313, 313, 'previousProvider.auth.status !== "authenticated"'),
    ("apps/server/src/provider/ProviderRegistry.ts", 314, 316, "!nextProvider.installed"),
    ("apps/server/src/provider/ProviderRegistry.ts", 314, 316, "nextProvider.auth.type !== previousProvider.auth.type"),
    ("crates/kiln/src/harness/pause.rs", None, None, "pub const CONTINUE"),
    ("crates/kiln/src/harness/session.rs", None, None, "never cut or dropped"),
    ("crates/kiln/src/harness/survivors.rs", None, None, 'pub const MARK: &str = "KILN_AGENT"'),
    ("crates/kiln/src/harness/kinds.rs", None, None, 'screen: &["agy"]'),
    ("crates/kiln/src/harness/kinds.rs", None, None, '"KILN_RUNNER_SOCK"'),
    ("crates/kiln/src/harness/acp.rs", None, None, "super::pause::CONTINUE"),
    ("crates/kiln/src/reach/mcp.rs", None, None, 'json!({"name": "kiln"'),
    ("docs/research/agy-acp/live-1.5.14-macos-arm64.log", 10, 10, '"close":{}'),
    ("docs/research/agy-acp/live-1.5.14-macos-arm64.log", 10, 10, '"audio":false'),
    ("docs/research/agy-acp/live-1.5.14-macos-arm64.log", 12, 12, '"value":"gemini-3.8-flash"'),
    ("docs/research/agy-acp/live-1.5.14-macos-arm64.log", 14, 14, '"name":"compact"'),
    ("docs/research/agy-acp/live-1.5.14-macos-arm64.log", 14, 14, '"name":"goal"'),
]
for where, lo, hi, needle in ASSERT:
    path = short.get(where, where)
    lines = resolve(path).read_text(errors="replace").splitlines()
    if lo is not None:
        lines = lines[lo - 1 : hi]
    if needle not in "\n".join(lines):
        fail(f"{where}:{lo}-{hi} lacks {needle!r}" if lo is not None else f"{where} lacks {needle!r}")

# A31, A33, A36, A42: the order upstream's schemas declare the keys in, which is the order they go in.
ORDERS = [
    ("packages/effect-acp/src/_generated/schema.gen.ts", 5082, 5106, ["cwd", "additionalDirectories", "mcpServers", "_meta"]),
    ("packages/effect-acp/src/_generated/schema.gen.ts", 5160, 5193, ["sessionId", "cwd", "additionalDirectories", "mcpServers", "_meta"]),
    ("packages/effect-acp/src/_generated/schema-v1.gen.ts", 5363, 5388, ["mcpServers", "cwd", "additionalDirectories", "sessionId", "_meta"]),
    ("packages/effect-acp/src/_generated/schema.gen.ts", 5343, 5388, ["type", "name", "uri", "mimeType", "size"]),
    ("packages/effect-acp/src/_generated/schema.gen.ts", 2418, 2438, ["text", "uri", "mimeType"]),
    ("packages/effect-acp/src/_generated/schema.gen.ts", 2962, 2980, ["sessionId", "configId", "value", "type"]),
]
for path, lo, hi, keys in ORDERS:
    declared = [line.strip() for line in resolve(path).read_text().splitlines()[lo - 1 : hi]]
    at = [next((i for i, line in enumerate(declared) if line.startswith(f"{key}: ")), None) for key in keys]
    if None in at or at != sorted(at):
        fail(f"{path}:{lo}-{hi} doesn't declare {keys} in that order")
live = resolve("docs/research/agy-acp/live-1.5.14-macos-arm64.log").read_text().splitlines()[9]
if "mcpCapabilities" in live:
    fail("agy 1.5.14's initialize answer advertises mcpCapabilities after all (A32)")

# A56: the wire order the contract lists, against a fresh measurement.
EXPECTED = {
    "/v1internal:retrieveUserQuotaSummary": ["host", "connection", "authorization", "user-agent", "content-type", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "accept-encoding", "content-length"],
    "/oauth2/v2/userinfo": ["host", "connection", "authorization", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "user-agent", "accept-encoding"],
    "/manifests/linux_amd64.json": ["host", "connection", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "user-agent", "accept-encoding"],
}
run = subprocess.run(["node", str(MEASURE)], capture_output=True, text=True, cwd=MEASURE.parent, timeout=60)
if run.returncode != 0:
    fail(f"measurement failed: {run.stderr.strip()}")
else:
    measured = json.loads(run.stdout)
    for request in measured["seen"]:
        names_seen = request["rawHeaders"][0::2]
        if names_seen != EXPECTED[request["url"]] or request["httpVersion"] != "1.1":
            fail(f"{request['url']} on {measured['node']}: {names_seen} over HTTP/{request['httpVersion']}")
    print(f"measured on Node {measured['node']}")

print(f"{len(short)} short names, {len(short_cites)} short cites, {len(full_cites)} full-path cites, {len(ASSERT)} literals, {len(ORDERS)} key orders")
if failures:
    print("\n".join(f"FAIL {f}" for f in failures))
    sys.exit(1)
print("contract checks pass")
