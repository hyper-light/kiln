/**
 * kiln as the harness: the normalized agent-session model (mirrors crates/kiln/src/harness/model.rs),
 * the API to list, start and stop agents, and a live session store fed by its websocket.
 * Nothing here is specific to one harness: Claude Code, Codex and the rest all speak this.
 */
import { KINDS_READ } from "./launch-reads";
import { call, listAgents } from "./agents-list";
import * as React from "react";
import { ownAgentAction } from "@/lib/own-agent-action";
import { ApiError, identifiedMailScope, mailScope, onAuthChange, onMailScopeChange, request, setAuthed } from "@/api/client";
import { apiPath } from "@/lib/peer-base";
import { events } from "@/api/events";
import { readFrame, unread } from "./frames";
import { sessionSocketUrl, storesHere, takeSessionSocket, type EarlySocket } from "./session-socket";
import type { TerminalSessionInfo } from "./types";
import { stateAtOpen } from "./session-availability";
import { heldCommand, heldFrom, publicationReceipt, useHeld, type Held, type PublicationReceipt } from "./held";
import type {
  AgentInfo,
  Attachment,
  Command,
  CommitLog,
  CompareRefs,
  Compared,
  ControlOption,
  FileChange,
  Event as HEvent,
  HeldBack,
  Isolation,
  KeptFile,
  Meta,
  ModelOption,
  ModeOption,
  PickedCommits,
  SendMode,
  SessionDown,
  SessionUp,
  SlashCommand,
  AgentState as State,
  SessionStatus as Status,
  EventsWindow,
  TimelinePage,
  UnreadFrame,
} from "./wire";
export type {
  Account,
  AccountFlow,
  AccountMethod,
  AgentInfo,
  AlwaysOption,
  Approval,
  ApprovalBrief,
  Attachment,
  ChoiceAnswer,
  Command,
  CommitLog,
  Compacting,
  CompareRefs,
  Compared,
  Control,
  ControlOption,
  Decision,
  Delivery,
  ExitInfo,
  FileChange,
  FileDiff,
  FileMeta,
  FilePlace,
  HeldGoals as Held,
  HeldBack,
  HeldLines,
  Event as HEvent,
  HookInfo,
  Hunk,
  JsonValue,
  KeptFile,
  Known,
  Level,
  Limit,
  LoggedCommit,
  McpServer,
  Meta,
  ModelOption,
  ModeOption,
  MovePlan,
  Pause,
  PickedCommits,
  PickNeeds,
  Plugin,
  Question,
  QuestionOption,
  QueueItem,
  SendMode,
  SessionDown,
  SessionUp,
  Skill,
  SlashCommand,
  AgentState as State,
  SessionStatus as Status,
  StatusItem,
  StreamDown,
  StreamUp,
  SubagentBrief,
  Task,
  Todo,
  ToolCall,
  ToolKind,
  ToolStatus,
  TurnEnd,
  Usage,
  WebrtcDown,
  WebrtcUp,
} from "./wire";

/* ------------------------------------------------------------------ model */

/** An event found in a conversation: its agent, the name and machine the server knows it by (none: it ended and is forgotten), the event. */
export interface SaidHit {
  agent: string;
  name: string | null;
  machine: string | null;
  event: HEvent;
}

/** A slice of a task's output (`since` → `offset`); `gone` once the harness deleted it. */
export interface TaskOutput {
  data?: string;
  /** A transcript snapshot replaces previously read output instead of appending to it. */
  reset?: boolean;
  pending?: boolean;
  offset?: number;
  live?: boolean;
  truncated?: boolean;
  path?: string;
  gone?: boolean;
  error?: string;
}

/** One file's change since the agent first touched it (the server keeps it cumulative). */

/** A conversation's kept files with these added (each path and message once). */
function withFiles(was: KeptFile[], added: KeptFile[]): KeptFile[] {
  const fresh = added.filter((a) => !was.some((w) => w.path === a.path && w.seq === a.seq));
  return fresh.length ? [...was, ...fresh] : was;
}

/** One goal of an agent's goal stack. */
export interface GoalItem {
  id: string;
  text: string;
  status: "pending" | "active" | "met" | "unmet" | "skipped";
  reason?: string;
  /** How it went to the agent: its harness's /goal, its goal control, or a message. */
  how?: "goal" | "goal_control" | "message";
  started_at?: number;
  ended_at?: number;
  /** Times it was sent again, in a row, because the agent stopped short of it (no real work since). */
  reminders?: number;
  /** When it was last sent (unix ms). */
  reminded_at?: number;
  /** The goal it's a part of (split into parts: that one comes back after them). */
  part_of?: string;
  /** The plan step it was made from (`n` from 1). */
  step?: { plan: string; version: number; n: number; run?: string };
  /** The agent it's under way on, handed to it (a program's coordinator's goal, its track's worker's: docs/programs.md). */
  on?: string;
  /** Who made it a part: the agent (`own`: its goal comes back for its own check), or kiln (`checks`, `plan`, `planning`, `run`: its goal is met once they all are). */
  part_kind?: "own" | "checks" | "plan" | "planning" | "run";
  /** The plan it became. */
  planned_as?: string;
  /** The plan run it waits for. */
  waits_on?: string;
  /** The subagent a plan's step was handed to, side by side with the plan's other steps (docs/goals.md, "A plan's steps side by side"): under way there while it's still to go here; once met, who met it. */
  subagent?: string;
}

/** An agent's goals, one after another: each goes once the one before is met. */
export interface GoalStack {
  agent: string;
  state: "running" | "paused" | "done";
  reason?: string;
  items: GoalItem[];
  updated_at: number;
  /** How many goals the last clear kept, to bring back (`restore`). */
  cleared?: number;
  /** Paused for a while: when it resumes by itself (unix ms). */
  resume_at?: number;
  /** Its big goals planned first (docs/goals.md, "Big goals, planned first"): on unless turned off. */
  plan_big?: boolean;
  /** Paused by its agent for a person: "" for any such pause, a plan's id when it waits on your review of that plan. */
  held_for?: string;
}

/** A terminal beside an agent, in its folder on its machine: its shell, or its harness's own screen. */
export interface BesideTerminal {
  terminal: TerminalSessionInfo;
  what: "shell" | "screen";
  /** The screen's slash command, when it was opened on one. */
  command?: string;
  /** That command is for you to type there (the harness can't start on one). */
  to_type?: boolean;
}

/** Which agents a broadcast picks: `ids` exactly; else `all`, or filters that must all match (none: nothing). */
export interface BroadcastTo {
  all?: boolean;
  ids?: string[];
  machines?: string[];
  kinds?: string[];
  status?: string[];
}

export interface BroadcastBody {
  to: BroadcastTo;
  text?: string;
  /** Files with the prompt (uploaded first), each agent its own copy. */
  attachments?: Attachment[];
  mode?: SendMode;
  command?: Command;
  approvals?: "allow" | "deny";
  /** An idempotency key: sent again with it, each agent's message is the same one, delivered once. */
  key?: string;
}

export interface BroadcastOutcome {
  id: string;
  name: string;
  machine: string;
  kind: string;
  result: "sent" | "retained" | "skipped" | "failed";
  reason?: string;
}

export interface BroadcastReport {
  id: string;
  sent: number;
  retained?: number;
  skipped: number;
  failed: number;
  results: BroadcastOutcome[];
}

/** An entry of the agents' merged catalogs: how many of them have it, and which. */
type Counted<T> = T & { count: number; agents?: string[] };

export interface BroadcastPreview {
  agents: { id: string; name: string; machine: string; kind: string; status: Status }[];
  machines: string[];
  commands: Counted<SlashCommand>[];
  modes: Counted<ModeOption>[];
  models: Counted<ModelOption>[];
  efforts: Counted<ControlOption>[];
  /** The speeds past standard their models run at (servers before this leave it out). */
  speeds?: Counted<ControlOption>[];
}

/** An agent session as lists show it. */

/** What writing an agent's workspace back to its folder would do (`agents.land` without a landing). */
export interface LandingPlan {
  plan: {
    grant_required: boolean;
    landing?: number;
    manifest?: string;
    summary?: { by_action: { action: string; count: number }[]; bytes: number; filtered_out: number };
    conflicts?: string[];
    outcome?: unknown;
  };
  /** Left out, from the top: git's own directory. */
  excludes: string[];
  /** Whether this machine's Slates can take a person's go-ahead from kiln (not on Linux yet), and why not. */
  can_write: boolean;
  why_not?: string;
}

/** What a person asks about a piece of code in an agent's conversation (`agents.about`). */
export interface AboutAsk {
  path: string;
  /** The code around it. */
  code: string;
  line?: number;
  /** The last of the lines, when they're several. */
  end_line?: number;
  /** The name tapped; none: the whole line. */
  selection?: string;
  /** It's about the change on that line. */
  change?: boolean;
  question?: string;
  /** An agent answering itself does between its steps. */
  now?: boolean;
}

/** An agent as kiln's operations brief it. */
export interface AgentBrief {
  id: string;
  name: string;
  kind: string;
  status: string;
  /** How it stands: working, needs, ready, finished, stopped, paused, offline, ended. */
  stand?: string;
  /** What it's doing now. */
  doing?: string;
  model?: string;
}

/** What an agent concluded (`agents.result`). */
export interface AgentResult {
  agent: AgentBrief;
  reply?: { text: string; at: number } | null;
  last_turn?: unknown;
  cost_usd?: number;
}

/** An agent's children that still run (and theirs), as `agents.children` gives them. */
export interface AgentChild {
  id: string;
  name: string;
  kind: string;
  status: Status;
  parent?: string;
}

export interface KindInfo {
  id: string;
  name: string;
  verified: boolean;
  available: boolean;
  /** Its permission modes; those that turn checks off are `dangerous` (runners before this left them out). */
  modes?: ModeOption[];
  default_mode?: string;
  /** Effort levels a new agent can start at, lowest first (older runners don't say). */
  efforts?: ControlOption[];
  /** The models it offers on that machine (older runners don't say). */
  models?: ModelOption[];
  /** An agent in another harness can go on in this one, its conversation carried over. */
  switch?: boolean;
}

/** What to start. */
/** A conversation that ended on a machine, to continue with `spec.resume`. */
export interface PastSession {
  kind: string;
  id: string;
  title: string;
  cwd: string;
  branch?: string;
  model?: string;
  /** Unix seconds. */
  last_activity: number;
  last_prompt?: string;
  /** It ran in a microVM of yours (`microvm`), its conversation kept in your volume there: it goes on in one again, never as a process (kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5). None: one of the machine's own. */
  isolation?: Isolation;
}

export interface Spec {
  kind: string;
  cwd?: string;
  model?: string;
  mode?: string;
  resume?: string;
  prompt?: string;
  name?: string;
  shell?: string;
  allow_bypass?: boolean;
  /** The effort level to start at (none: the model's own default). */
  effort?: string;
  /** The speed to start at ("" standard, else one of the model's `speeds`; none: the harness's own). */
  speed?: string;
  /** Commands on other runners (kiln reach): unset, it may use any; "off", only its own machine; else where it prefers them (a runner, or `linux/x86_64`). */
  reach?: string;
  /** Where it works: a Slates volume of its own laid over the folder (`volume`), or its folder itself (`folder`); none: a volume where its machine can make one, else its folder, saying why. */
  workspace?: { kind: "folder" | "volume" };
  /** How it's held when not as a process on its machine: a microVM of its own (`microvm`), made from the Agentfile `image` names (api/agentfiles.ts; kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 31). */
  isolation?: Isolation;
  /** The person's environments it runs with (`agentenvs`, docs/agents.md, "Environments"), a stack by id, top first; none: its machine's user's (those applied on their own join under them). */
  agentenvs?: string[];
}

/** Where agents can have workspaces of their own, by target (`local`, `agent:<name>`). */
/** Per target: a workspace mounted on its host, and under `served` a volume served to its microVMs (W8 piece 4). */
export type WorkspacesAvailable = Record<string, { available: boolean; why_not?: string; served?: { available: boolean; why_not?: string } }>;

export { listed } from "./agents-list";

/* ------------------------------------------------------------------ REST */

/** A port an agent's machine listens on (`crate::browser::apps::Listening`). */
export interface Listening {
  port: number;
  address: string;
  pid?: number;
  command: string;
  /** One of the session's own processes. */
  agents: boolean;
}

/** A device a live page can be laid out as (`crate::browser::devices`). */
export interface Device {
  name: string;
  width: number;
  height: number;
  scale: number;
  mobile: boolean;
  agent?: string;
}

/** What a person may open live from a session (`GET .../preview`): its machine's ports, its
 *  project's app, the engines it has, the devices kiln knows. */
export interface PreviewLook {
  ports: Listening[];
  app: { configured: boolean; start?: string; port?: number; path?: string; running?: string | null; error?: string };
  engines?: { chromium?: boolean; firefox?: boolean; webkit?: boolean; ios?: boolean };
  devices?: Device[];
  /** The machine's system (`macos`, `linux`, `windows`). */
  platform?: string;
  /** Whether the one asking may open pages in a profile of their own, and why not. */
  personal?: { ok: boolean; why?: string | null };
}

/** A live page of a session, as the server relays it (`crate::harness::streams::Live::view`). */
export interface StreamView {
  id: string;
  session: string;
  machine: string;
  spec: { url?: string; title?: string; profile?: string; engine?: string; device?: string };
  by: string;
  at: number;
  viewers: number;
  said: { opened?: unknown; navigated?: { url?: string }; loaded?: { title?: string } };
}

/** An agent's app opened on this person's own devices (`crate::harness::opened`): `url` (when
 *  just opened) its link, good once for ten minutes. */
export interface Opened {
  id: string;
  session: string;
  port: number;
  path: string;
  by: string;
  at: number;
  until: number;
  url?: string;
}

/** A recording of one of a session's streams (`crate::harness::streams::Recording`): its video,
 *  its log of what was done, and that as a Playwright test, on its machine. */
export interface Recording {
  id: string;
  stream: string;
  at: number;
  seconds: number;
  bytes: number;
  pictures: number;
  video: string;
  inputs: string;
  test: string;
}

/** Where a recording's file is read (`video`, `inputs`, `test`). */
export const recordingUrl = (session: string, id: string, what: "video" | "inputs" | "test") => apiPath(`/api/harness/sessions/${encodeURIComponent(session)}/recordings/${id}/${what}`);

/** The kinds each target offers as a server that knows `shared` writes them: each distinct list once, and which is each target's. */
export interface SharedKinds {
  lists: KindInfo[][];
  targets: Record<string, number>;
}

/** What each target offers, by target: targets that offer alike hold the one list. A server from before `shared` answers by target already. */
export function kindsByTarget(read: Record<string, KindInfo[]> | SharedKinds): Record<string, KindInfo[]> {
  const { lists, targets } = read as Partial<SharedKinds>;
  // A target is `local` or `agent:<machine>`: never one of these two names.
  if (!Array.isArray(lists) || typeof targets !== "object" || targets === null || Array.isArray(targets)) return read as Record<string, KindInfo[]>;
  return Object.fromEntries(Object.entries(targets).map(([target, at]) => [target, lists[at] ?? []]));
}

/** What `agents.start` answers: its agents, briefly; `queued`, the words of a start that waits for room on its machine. */
export interface StartSlot {
  id: string;
  outcome: "started" | "forwarded" | "held" | "refused";
  why: string;
}
interface StartBrief {
  id: string;
  name?: string;
  kind?: string;
  kind_name?: string;
  kindName?: string;
  target?: string;
  machine?: string;
  cwd?: string;
  tree?: string;
  status?: Status;
  mode?: string;
  model?: string;
  title?: string;
  summary?: string;
  goal?: string;
  doing?: string;
  parent?: string | null;
  subagent?: boolean;
  helper?: AgentInfo["helper"];
  pause?: AgentInfo["pause"];
  exit?: AgentInfo["exit"];
  workspace?: AgentInfo["workspace"];
  isolation?: AgentInfo["isolation"];
  container?: AgentInfo["container"];
  queued?: number;
  tasks_running?: number;
  cost_usd?: number;
  files_changed?: number;
  lines_added?: number;
  lines_removed?: number;
  created_at?: number;
  last_activity?: number;
  harness_session?: string;
}
interface StartAnswer {
  slots?: StartSlot[];
  agents: StartBrief[];
  parent?: string | null;
  queued?: string;
}

/** Builds a full `AgentInfo` from `POST /api/harness/agents`'s confirmed brief without a redundant serial `GET /api/harness/sessions/:id`. */
function infoFromStartBrief(brief: StartBrief, target: string, spec: Spec, now: number, answerParent?: string | null): AgentInfo {
  const kind = brief.kind ?? spec.kind;
  const resolvedTarget = brief.target ?? (brief.machine ? (brief.machine === "local" ? "local" : `agent:${brief.machine}`) : target);
  const parent = brief.parent ?? answerParent ?? undefined;
  return {
    id: brief.id,
    kind,
    kind_name: brief.kind_name ?? brief.kindName ?? kind,
    target: resolvedTarget,
    name: brief.name ?? (spec.name?.trim() || kind),
    cwd: brief.cwd ?? spec.cwd ?? "",
    ...(brief.tree ? { tree: brief.tree } : {}),
    created_at: brief.created_at ?? now,
    status: brief.status ?? "starting",
    title: brief.title ?? "",
    model: brief.model ?? spec.model ?? "",
    mode: brief.mode ?? spec.mode ?? "",
    harness_session: brief.harness_session ?? spec.resume,
    ...(parent ? { parent } : {}),
    ...(brief.subagent !== undefined ? { subagent: brief.subagent } : {}),
    ...(brief.doing ? { doing: brief.doing } : {}),
    ...(brief.pause !== undefined ? { pause: brief.pause } : {}),
    ...(brief.exit !== undefined ? { exit: brief.exit } : {}),
    ...(brief.helper !== undefined ? { helper: brief.helper } : {}),
    ...(brief.workspace !== undefined ? { workspace: brief.workspace } : {}),
    ...(brief.isolation !== undefined ? { isolation: brief.isolation } : {}),
    ...(brief.container !== undefined ? { container: brief.container } : {}),
    approvals: [],
    queued: brief.queued ?? 0,
    tasks_running: brief.tasks_running ?? 0,
    cost_usd: brief.cost_usd ?? 0,
    last_activity: brief.last_activity ?? now,
    goal: brief.goal ?? (spec.prompt ?? "").slice(0, 200),
    summary: brief.summary ?? "",
    todos_done: 0,
    todos_total: 0,
    starts: [],
    files_changed: brief.files_changed ?? 0,
    lines_added: brief.lines_added ?? 0,
    lines_removed: brief.lines_removed ?? 0,
  };
}

/** A start asked as `agents.start` takes it, of the console's spec on its machine (`local`, `agent:<machine>`). */
export function startAsk(target: string, spec: Spec, count: number, ids?: string[]) {
  return {
    kind: spec.kind,
    on: target,
    ...(spec.cwd ? { cwd: spec.cwd } : {}),
    ...(spec.prompt ? { prompt: spec.prompt } : {}),
    ...(spec.model ? { model: spec.model } : {}),
    ...(spec.effort ? { effort: spec.effort } : {}),
    ...(spec.mode ? { mode: spec.mode } : {}),
    ...(spec.name ? { name: spec.name } : {}),
    count,
    ...(spec.workspace ? { workspace: spec.workspace.kind } : {}),
    ...(spec.isolation ? { isolation: "microvm", ...(spec.isolation.image ? { image: spec.isolation.image } : {}) } : {}),
    ...(spec.resume ? { resume: spec.resume } : {}),
    ...(ids ? { ids } : {}),
    ...(spec.speed !== undefined ? { speed: spec.speed } : {}),
    ...(spec.reach !== undefined ? { reach: spec.reach } : {}),
    ...(spec.shell ? { shell: spec.shell } : {}),
    ...(spec.agentenvs?.length ? { agentenvs: spec.agentenvs } : {}),
  };
}

/** How long a start waiting for room is waited on here before its page goes on without it (it starts all the same). */
const QUEUED_MS = 10 * 60_000;

/**
 * The agents `answer` started: when `POST /api/harness/agents` already confirmed them in
 * `answer.agents` (non-queued starts), builds `AgentInfo` directly with zero redundant serial
 * `GET /api/harness/sessions/:id` round-trips; only polls `session(id)` when queued for room or
 * when confirmed slot IDs are absent from `answer.agents`.
 */
async function startedOf(answer: StartAnswer, ids: string[], target: string, spec: Spec): Promise<AgentInfo[]> {
  const wanted = answer.slots
    ? answer.slots.filter((slot) => slot.outcome === "started" || slot.outcome === "forwarded").map((slot) => slot.id)
    : answer.agents.length > 0
      ? answer.agents.map((a) => a.id)
      : ids;
  if (wanted.length === 0) return [];
  const byId = new Map(answer.agents.map((a) => [a.id, a]));
  const now = Date.now();
  if (!answer.queued) {
    const resolved = new Map<string, AgentInfo>();
    const missing: string[] = [];
    for (const id of wanted) {
      const brief = byId.get(id);
      if (brief) resolved.set(id, infoFromStartBrief(brief, target, spec, now, answer.parent));
      else missing.push(id);
    }
    if (missing.length > 0) {
      const fetched = (await Promise.all(missing.map((id) => harnessApi.session(id).catch(() => null)))).filter((a): a is AgentInfo => a !== null);
      for (const info of fetched) resolved.set(info.id, info);
    }
    return wanted.map((id) => resolved.get(id)).filter((a): a is AgentInfo => a !== undefined);
  }
  const until = Date.now() + QUEUED_MS;
  for (;;) {
    const there = (await Promise.all(wanted.map((id) => harnessApi.session(id).catch(() => null)))).filter((a): a is AgentInfo => a !== null);
    if (there.length === wanted.length || Date.now() > until) return there;
    await new Promise((r) => setTimeout(r, 1000));
  }
}

export const harnessApi = {
  /**
   * The page of a session's events just before number `before`, where what's shown begins
   * (docs/wire.md, "Windows"): oldest first, and where it begins in turn. `lean`: settled tool calls
   * without their bodies, as the socket sends them.
   */
  timeline: (id: string, before: number, lean = true) => call<TimelinePage>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/timeline?before=${before}${lean ? "&lean=1" : ""}`),
  /**
   * A subagent's thread: its events under the call `parent` that started it, from the server's conversation store, the
   * newest 200 before event number `before` (none: its newest), oldest first, lean. A viewer's window holds the newest
   * of the whole session, which a quiet subagent's work in a busy one is older than.
   */
  thread: (id: string, parent: string, before: number | null) =>
    call<ThreadPage>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/thread?parent=${encodeURIComponent(parent)}&lean=1${before === null ? "" : `&before=${before}`}`),
  /** One event of a session, whole: what a lean one held back (its number finds it in the conversation store, past what the server's copy holds). */
  event: (id: string, event: string, seq: number) => call<HEvent>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/events/${encodeURIComponent(event)}?seq=${seq}`),
  kinds: (target: string) => call<KindInfo[]>("GET", `/api/harness/kinds?target=${encodeURIComponent(target)}`),
  /** What a person may open live from it: the ports its machine serves (its agent's first), its project's app. */
  preview: (id: string) => call<PreviewLook>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/preview`),
  /** Stop the project's app kiln started. */
  stopApp: (id: string) => call<{ stopped: boolean }>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/preview/stop`),
  /** Its live pages. */
  streams: (id: string) => call<StreamView[]>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/streams`),
  /** Open a live page: an address, or (`start`) the project's app; in a profile. */
  openStream: (
    id: string,
    body: { url?: string; start?: boolean; profile?: string; engine?: string; device?: string; width?: number; height?: number; scale?: number; mobile?: boolean; title?: string },
  ) => call<StreamView>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/streams`, body),
  closeStream: (id: string, stream: string) => call<void>("DELETE", `/api/harness/sessions/${encodeURIComponent(id)}/streams/${stream}`),
  /** Open the app on a port of its machine on this person's own device: a link to follow there. */
  openOnDevice: (id: string, body: { port: number; path?: string }) => call<Opened>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/opened`, body),
  /** This person's apps of it open on their devices. */
  opened: (id: string) => call<Opened[]>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/opened`),
  endOpened: (id: string, opened: string) => call<void>("DELETE", `/api/harness/sessions/${encodeURIComponent(id)}/opened/${opened}`),
  /** Recordings of its streams. */
  recordings: (id: string) => call<Recording[]>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/recordings`),
  /** Every connected machine's harnesses, by target ("local", "agent:<name>"). */
  kindsAll: () => call<Record<string, KindInfo[]> | SharedKinds>("GET", KINDS_READ).then(kindsByTarget),
  /** Where agents can have workspaces of their own (Slates volumes), by target. */
  workspaces: () => call<WorkspacesAvailable>("GET", "/api/harness/workspaces"),
  /** An agent's workspace of its own, and the files under it changed on disk since it changed them. */
  workspace: (id: string) => call<{ workspace: AgentInfo["workspace"] | null; drift: string[] }>("GET", `/api/harness/agents/${encodeURIComponent(id)}/workspace`),
  /** Its branch's commits (or `branch`'s) since its trunk, its session's own marked; with `picks`, what those change together (`agents.commits`). */
  commits: (id: string, picks: readonly string[] = [], branch?: string) => {
    const q = new URLSearchParams();
    if (picks.length) q.set("picks", picks.join(","));
    if (branch) q.set("branch", branch);
    const qs = q.toString();
    return call<{ log: CommitLog; picked: PickedCommits | null }>("GET", `/api/harness/agents/${encodeURIComponent(id)}/commits${qs ? `?${qs}` : ""}`);
  },
  /** Its repository's branches, tags and latest commits, for Compare's pickers (`agents.refs`). */
  refs: (id: string) => call<{ refs: CompareRefs }>("GET", `/api/harness/agents/${encodeURIComponent(id)}/refs`),
  /** What changes from one point to another (`agents.compare`): `now`, `began`, `agent:<who>`, or a branch, tag or commit; `path`, one file's lines. */
  compare: (id: string, from: string, to: string, split: boolean, path?: string) => {
    const q = new URLSearchParams({ from, to, split: String(split) });
    if (path) q.set("path", path);
    return call<{ compared: Compared }>("GET", `/api/harness/agents/${encodeURIComponent(id)}/compare?${q.toString()}`);
  },
  /** What writing its workspace to its folder would do. */
  planLanding: (id: string) => call<LandingPlan>("POST", `/api/harness/agents/${encodeURIComponent(id)}/land`, {}),
  /** Write it exactly as the plan whose manifest this is (a person's go-ahead); if it changed since, nothing is written and the new plan comes back. */
  land: (id: string, manifest: string) => call<{ landed?: unknown } & Partial<LandingPlan> & { changed?: boolean }>("POST", `/api/harness/agents/${encodeURIComponent(id)}/land`, { manifest }),
  /** The agents, as the list tells them (agents-list.ts). */
  list: listAgents,
  /** One agent, or null when there's none under `id` (yet, or any more). */
  session: (id: string) =>
    call<AgentInfo>("GET", `/api/harness/sessions/${encodeURIComponent(id)}`).catch((e: unknown) => {
      if (e instanceof ApiError && e.status === 404) return null;
      throw e;
    }),
  /** An agent's goal stack. */
  goals: (id: string, signal?: AbortSignal) => call<GoalStack>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/goals`, undefined, signal),
  /** Its goals still to go, as they should be (existing ones by id; the one under way among them puts it back or rewords it). */
  setGoals: (id: string, goals: { id?: string; text: string }[]) => call<GoalStack>("PUT", `/api/harness/sessions/${encodeURIComponent(id)}/goals`, { goals }),
  /** Goals after its others; `start` runs the stack. */
  /** `key` (CP-T3.2): asked again under it, its goals are added once. */
  addGoals: (id: string, goals: string[], start = false, key?: string) => call<GoalStack>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/goals`, { goals, start, key }),
  /** Start (or resume), pause, skip the goal under way, clear, or bring back the goals cleared last. */
  /** `goal`: for a skip, the goal under way it's for (asked again once it's skipped, nothing more is: CP-T3.2). */
  /** `key` (CP-T3.2): asked again under it (its answer lost), it does nothing more, whatever changed since. */
  goalAction: (id: string, action: "start" | "pause" | "skip" | "clear" | "restore", goal: string | undefined, key: string) =>
    ownAgentAction(call<GoalStack>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/goals/${action}`, goal ? { id: goal, key } : { key }), [id]),
  /** One of its goals turned into a plan: planning it (research, its steps, ready) goes first, then its steps (`goals_plan`). */
  /** Whether its stack plans its big goals first (a person's setting, not the agent's). */
  goalSettings: (id: string, settings: { plan_big: boolean }) => call<GoalStack>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/goals/settings`, settings),
  /** `dispatched`: a subagent of its agent plans it now (else `why` not: its planning waits its turn). */
  planGoal: (id: string, goal: string) =>
    call<{ plan: string; research: string; goal: string; part: string; dispatched?: boolean; why?: string | null }>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/goals/plan`, { id: goal }),
  /** The terminals beside an agent (its shell, its harness's own screen), live ones first. */
  terminals: (id: string) => call<BesideTerminal[]>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/terminals`),
  /** Open one beside it: its shell (the one already open, with `command` run in it), or its harness's own screen on `command`. */
  openTerminal: (id: string, body: { what: "shell" | "screen"; command?: string; cols?: number; rows?: number }) =>
    call<BesideTerminal>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/terminals`, body),
  /** A machine's recent ended conversations (newest first), for one harness or all. */
  history: (target: string, kind?: string, limit = 40) =>
    call<PastSession[]>("GET", `/api/harness/history?target=${encodeURIComponent(target)}${kind ? `&kind=${encodeURIComponent(kind)}` : ""}&limit=${limit}`),
  /** A task's output: its tail, or what came after byte `since`. */
  taskOutput: (id: string, task: string, since?: number, signal?: AbortSignal) =>
    call<TaskOutput>("GET", `/api/harness/sessions/${encodeURIComponent(id)}/tasks/${encodeURIComponent(task)}/output${since !== undefined ? `?since=${since}` : ""}`, undefined, signal),
  /** End the terminal a found session runs in and continue its conversation as an agent here. */
  /** `stop`: it runs outside kiln, so it is stopped on its machine first. */
  takeover: (machine: string, pid: number, opts?: { stop?: boolean }) =>
    call<AgentInfo[]>("POST", `/api/ai-sessions/${encodeURIComponent(machine)}/${pid}/takeover`, opts?.stop ? { stop: true } : undefined),
  /** Continue a copy of a found session's conversation as an agent; the session keeps running. */
  fork: (machine: string, pid: number) => call<AgentInfo[]>("POST", `/api/ai-sessions/${encodeURIComponent(machine)}/${pid}/fork`),
  /**
   * The op an agent in chat starts one with (`agents.start`, kiln plan 01a1dd2e…, P5.6 S8): one start, whatever asks
   * it. `ids`: one made here for each (`clientId`), so its page can open before it has started (W21-R15); asked again
   * under them with the same spec, kiln returns their original start. Each started one read whole, as the lists show it; one that
   * waits for room on its machine starts there under its id, read once it has.
   */
  start: (target: string, spec: Spec, count = 1, ids?: string[], report?: (slots: StartSlot[]) => void) =>
    ownAgentAction(
      call<StartAnswer>("POST", "/api/harness/agents", startAsk(target, spec, count, ids), undefined, { "idempotency-key": ids?.[0] ?? clientId() })
        .catch((e: unknown) => {
          if (e instanceof ApiError && e.body && typeof e.body === "object" && "slots" in e.body && Array.isArray(e.body.slots)) return { agents: [], slots: e.body.slots as StartSlot[] };
          throw e;
        })
        .then((answer) => {
          if (answer.slots) report?.(answer.slots);
          return startedOf(answer, ids ?? [], target, spec);
        }),
      ids ?? [],
      (started) => started.map((a) => a.id),
    ),
  /** Remove an agent (`agents.remove`): ended for good and taken off kiln's lists. */
  stop: (id: string) => ownAgentAction(call<void>("DELETE", `/api/harness/agents/${encodeURIComponent(id)}`), [id]),
  /** End an agent for good; with `children`, the agents it started (and theirs) end first. */
  end: (id: string, children: boolean) => ownAgentAction(call<{ ended: string[] }>("POST", `/api/harness/agents/${encodeURIComponent(id)}/stop`, { children }), [id], (r) => r.ended),
  /**
   * Reset an agent (`agents.reset`, docs/agents.md "Reset"): everything it has pending ends (the messages waiting for it are
   * cancelled, each sender told so; its queue, approvals and tasks), its intake opens again, and its harness starts again
   * fresh on the same conversation. `why` is said in its timeline beside who reset it; `cancelled` is how many of the
   * messages kiln held for it were.
   */
  reset: (id: string, why?: string) =>
    ownAgentAction(call<{ agent: string; reset: boolean; cancelled: number }>("POST", `/api/harness/agents/${encodeURIComponent(id)}/reset`, why ? { why } : {}), [id]),
  /** Ask about a piece of code in its conversation: a child of it answers, reading only; with no subagents, it does, in its conversation (`itself`). */
  about: (id: string, ask: AboutAsk) => call<{ agents: AgentBrief[]; itself: boolean; sent?: { sent: boolean; message?: string } }>("POST", `/api/harness/agents/${encodeURIComponent(id)}/about`, ask),
  /** What an agent last said, and how it stands. */
  result: (id: string, signal?: AbortSignal) => call<AgentResult>("GET", `/api/harness/agents/${encodeURIComponent(id)}/result`, undefined, signal),
  /** The agents an agent started that still run (and theirs). */
  children: (id: string) => call<{ children: AgentChild[] }>("GET", `/api/harness/agents/${encodeURIComponent(id)}/children`),
  /** Move an agent to another runner (`agent:<name>`): it goes on there once its turn is over. */
  /** Move an agent to runner `to`: once its turn is over, or `now` (the turn stops here and goes on there). */
  move: (id: string, to: string, now = false, kind?: string, model?: string) =>
    call<{ moving: string }>("POST", `/api/harness/agents/${encodeURIComponent(id)}/move`, { to, now, ...(kind ? { kind } : {}), ...(model ? { model } : {}) }),
  /** Resume a crashed agent in place: a fresh harness under its id, its conversation, plans, goals and subagents its own. */
  resume: (id: string) => call<{ resumed: unknown; subagents: string[] }>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/resume`),
  /** Every agent of `machine`, which is gone, goes on elsewhere from the server's copy of its conversation: each on the machine that suits it, or all on `to`. */
  recover: (machine: string, to?: string) =>
    call<{ moved: { id: string; name: string; to?: string; error?: string }[] }>("POST", `/api/harness/machines/${encodeURIComponent(machine)}/recover`, to ? { to } : {}),
  /**
   * A command without opening the session's socket (inbox answers). It goes under an id, as on the
   * socket: a message's own (its id is its key), else `key`, one made now unless given, taken once
   * however often it's sent under it (docs/wire.md, "The UI's sockets").
   */
  command: (id: string, c: Command, key: string = clientId(), target?: string): Promise<CommandAnswer> => {
    const headers = {
      ...(c.type === "send" || c.type === "skill_run" ? {} : { "idempotency-key": key }),
      ...(target ? { "x-kiln-target": target } : {}),
    };
    return ownAgentAction<CommandAnswer>(
      // An interrupt, a control and a restart are operations of their own (agents.interrupt, agents.control, agents.restart: kiln plan
      // 01a1dd2e8618733a87f2793aab1322a8 P5.6, S2); the rest go as commands.
      c.type === "interrupt" || c.type === "restart"
        ? call<CommandAnswer>("POST", `/api/harness/agents/${encodeURIComponent(id)}/${c.type}`, {}, undefined, headers)
        : c.type === "control"
          ? call<CommandAnswer>("POST", `/api/harness/agents/${encodeURIComponent(id)}/control`, { control: c.id, value: c.value ?? null }, undefined, headers)
          : call<CommandAnswer>("POST", `/api/harness/sessions/${encodeURIComponent(id)}/command`, c, undefined, headers),
      [id],
    );
  },
  /** Events whose words hold every word of `q`, across conversations (one agent's with `agent`; those before `until`, unix ms), newest first, from the server's conversation store. */
  said: (p: { q: string; agent?: string; until?: number; beforeSeq?: number; limit?: number }) => {
    const qs = new URLSearchParams({ q: p.q });
    if (p.agent) qs.set("agent", p.agent);
    if (p.until !== undefined) qs.set("until", String(p.until));
    if (p.beforeSeq !== undefined) qs.set("before_seq", String(p.beforeSeq));
    if (p.limit !== undefined) qs.set("limit", String(p.limit));
    return call<{ hits: SaidHit[] }>("GET", `/api/conversations/search?${qs}`);
  },
  /** Upload a file for a later message (the agent's socket caps a message at 16 MB). */
  upload: async (blob: Blob, name: string, mime: string): Promise<string> => {
    const res = await fetch(`/api/harness/files?name=${encodeURIComponent(name)}&mime=${encodeURIComponent(mime)}`, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": mime || "application/octet-stream" },
      body: blob,
    });
    if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
    const j = (await res.json()) as { file_id?: string };
    if (!j.file_id) throw new Error("no file id");
    return j.file_id;
  },
  /** One thing to many agents on every machine: a prompt or slash command, a command, or answers to what waits. */
  broadcastTo: (body: BroadcastBody) => ownAgentAction(call<BroadcastReport>("POST", "/api/harness/broadcast", body), body.to.ids ?? [], (r) => r.results.map((x) => x.id)),
  /** Who a broadcast to `to` would reach, and their catalogs merged (each entry with how many have it). */
  broadcastPreview: (to: BroadcastTo) => call<BroadcastPreview>("POST", "/api/harness/broadcast/preview", { to }),
};

/**
 * A client-made id for a message or request (delivery state is reported under it): a UUIDv7, 48
 * bits of the time and 74 random, as 32 hex digits. A message's id is made once and every retry
 * carries it, and the agent's inbox takes each id once (CP-T3.2), so it mustn't meet another's.
 */
export const clientId = (): string => {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  const ms = Date.now();
  b[0] = Math.floor(ms / 2 ** 40) & 0xff;
  b[1] = Math.floor(ms / 2 ** 32) & 0xff;
  b[2] = (ms >>> 24) & 0xff;
  b[3] = (ms >>> 16) & 0xff;
  b[4] = (ms >>> 8) & 0xff;
  b[5] = ms & 0xff;
  b[6] = ((b[6] ?? 0) & 0x0f) | 0x70;
  b[8] = ((b[8] ?? 0) & 0x3f) | 0x80;
  return Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
};

/* ------------------------------------------------------------------ live session */

export type Conn = "connecting" | "open" | "reconnecting" | "gone";

/** A command this page sent under an id it made (docs/wire.md, "The UI's sockets"): waiting for its answer (sent again on the next socket until it comes), or refused, saying how and why. */
export interface Asked {
  id: string;
  command: Command;
  /** When it was first sent (ms). */
  at: number;
  state: "pending" | "refused";
  code?: string;
  why?: string;
  /** How many times it was answered for now (parked, or to send again), and sent again for it. */
  tries?: number;
  /** Durable mail waits for owner events, never the legacy retry timer. */
  mail?: boolean;
  waiting?: boolean;
}

/** How long a command waits for an answer, sent again on each socket meanwhile: past it, it's said to have had none. One answered for now (parked, or to send again) has had one, and goes on. */
export const ASKED_FOR_MS = 10 * 60_000;
export type CommandAnswer = void | {
  retained?: boolean;
  publication?: PublicationReceipt;
  message?: string;
  parked?: boolean;
  sent?: boolean;
  accepted?: unknown;
};

/**
 * Bounded per-offer ack wait on an open WebSocket: if the server neither acks nor nacks a mail
 * offer within this window (e.g. a stalled/half-open link), `mailInFlight` clears and `later()`
 * transitions honestly to `"waiting"` and schedules retry under the exact same message id.
 */
export let MAIL_OFFER_TIMEOUT_MS = 15_000;
export function setMailOfferTimeoutForTest(ms: number) {
  MAIL_OFFER_TIMEOUT_MS = ms;
}
const MAIL_RETRY_MS = [500, 1000, 2000, 4000, 8000, 8000];
const PERMANENT_HTTP_REFUSAL = new Set([400, 403, 404, 422]);
/** How long a refused command stays shown. */
export const REFUSED_FOR_MS = 15_000;
/** How long a command answered for now (parked, or a nack the server says to send `again`) waits before it goes again under its id: doubling from the first, to the last at most. */
export const AGAIN_AFTER_MS = [10_000, 20_000, 40_000, 60_000];

/** The id a command goes under: a message's own (its inbox takes it once under it), else one made now. */
export function commandId(c: Command): string {
  if (c.type === "send" && c.id) return c.id;
  if (c.type === "skill_run" && c.id) return c.id;
  return clientId();
}

/** W21-R02: cursor-bound, explicitly requested history in the canonical session store. */
export interface SessionHistory {
  cursor: string;
  before: number | null;
  hasMore: boolean;
  oversized: boolean;
  loading: boolean;
  error: string | null;
  /** What's held is its window's first part (`FIRST_BYTES`): the rest of the window follows on the socket, and nothing before the window is asked for until it's in. */
  filling: boolean;
}
interface HistoryWire {
  cursor: string;
  before: number | null;
  has_more: boolean;
  oversized: boolean;
}
interface HistoryRead {
  controller: AbortController;
  ids: Set<string>;
  seqs: Set<number>;
  promise: Promise<void>;
}
/** A page of a subagent's thread (api.rs `harness_thread`): `before`, the number of its first event; `more`, whether there are more before it. */
export interface ThreadPage {
  events: HEvent[];
  before: number | null;
  more: boolean;
}
/** What of a subagent's thread has come from the server's store ({@link SessionStore.thread}): from where, whether more is before it, whether it's on its way. */
export interface ThreadHistory {
  before: number | null;
  more: boolean;
  loading: boolean;
  error: string | null;
}
/** An older page as the server answers it (api.rs `conversation_events_for`). */
interface HistoryPage {
  events: HEvent[];
  history: HistoryWire;
  revision?: number;
}
/** An older page's size (W21-R02; the server clamps it, api.rs `conversation_events_for`): `limit` events at most, about `bytes` of them. */
export type OlderPage = { limit: number; bytes: number };
/** What "Earlier messages" asks for at a time. */
const OLDER_PAGE: OlderPage = { limit: 100, bytes: 256 * 1024 };

export interface Snapshot {
  conn: Conn;
  info: AgentInfo | null;
  meta: Meta | null;
  state: State | null;
  /** In timeline order. */
  events: HEvent[];
  /** Null on legacy servers; earlier events are loaded only on request. */
  history: SessionHistory | null;
  /** The changeset, file by file (null until the server sends one). */
  changes: FileChange[] | null;
  /** Files its finished messages mention, as the server kept them. */
  files: KeptFile[];
  error: string | null;
  /** The first snapshot is in: until then there's nothing to show but a loader. */
  ready: boolean;
  /** A stop asked of the turn under way: which turn, and when (ms). Done with once none runs. */
  stopAsked: { turn: number | undefined; at: number } | null;
  /** When the turn under way began, kept once it ends: between turns the clock holds the last one's length. */
  ranFrom: number | null;
  /** The commands this page sent that haven't been answered, and those refused a moment ago. */
  asked: Asked[];
  /** Messages sent from this page that the session doesn't show yet, in the order they went. */
  outgoing: Outgoing[];
  /** There are events before those it holds: they come a page at a time as the person reads back to them ({@link SessionStore.older}). */
  more: boolean;
  /** Subagents' threads read from the server's store, by the call that started each ({@link SessionStore.thread}). */
  threads: Readonly<Record<string, ThreadHistory>>;
}

/** What a lean tool call held back (docs/wire.md, "Windows"): its bodies' sizes; none when it's whole. Its whole self comes with {@link SessionStore.body}. */
export const heldOf = (e: HEvent): HeldBack | undefined => (e.kind === "tool" ? (e as { held?: HeldBack }).held : undefined);

/**
 * A message sent from this page, shown in the conversation at once until its session shows it
 * there or in a queue: on its way (`sending`, sent again under its id until it's answered:
 * `Snapshot.asked`), taken by its machine (`sent`), or refused for good (`failed`, `why`). Part of
 * CP-T3.4: nothing sent is out of sight while it goes.
 */
export interface Outgoing {
  id: string;
  text: string;
  /** Its files, by name. */
  attachments: string[];
  reply_to?: string;
  /** The subagent it's for (its task's id). */
  task?: string;
  mode?: SendMode;
  /** When it was sent (ms). */
  at: number;
  state: "sending" | "waiting" | "retained" | "sent" | "failed";
  why?: string;
  /**
   * Refused for good by the server, which keeps that answer under its id: a retry is a new message.
   * Failed with no answer, or its agent ending first, it may have got there: a retry goes again under
   * its own id, which its inbox takes once (CP-T3.2).
   */
  fresh?: boolean;
}

const ENDED = "the agent ended before it got there";

/** A message on its way from here, and what was sent (a retry sends it again, as a new message). */
interface Going {
  o: Outgoing;
  c: Extract<Command, { type: "send" }>;
  publication?: PublicationReceipt;
}

/**
 * When the last turn began, for the clock between turns: as this page saw it start, else (opened
 * since, or the start went by unseen) when it was last asked something before it ended. Null while
 * a turn runs, and before one has ended.
 */
export function lastTurnFrom(s: Snapshot): number | null {
  const end = s.state?.last_turn?.at;
  if (end == null || s.state?.turn_started != null) return null;
  let asked = 0;
  for (let i = s.events.length - 1; i >= 0; i--) {
    const e = s.events[i];
    if (e?.kind === "user" && e.at <= end) {
      asked = e.at;
      break;
    }
  }
  const seen = s.ranFrom != null && s.ranFrom <= end ? s.ranFrom : 0;
  // What it saw start, unless a later ask began a turn it didn't see.
  return seen && seen + 2000 >= asked ? seen : asked || null;
}

/** A promise React reads as settled without waiting (its `status`, as React marks the ones it tracks). */
const READY: Promise<void> = Object.assign(Promise.resolve(), { status: "fulfilled", value: undefined });

const EMPTY: Snapshot = {
  conn: "connecting",
  info: null,
  meta: null,
  state: null,
  events: [],
  history: null,
  changes: null,
  files: [],
  error: null,
  ready: false,
  stopAsked: null,
  ranFrom: null,
  asked: [],
  outgoing: [],
  more: false,
  threads: {},
};
const BACKOFF = [250, 500, 1000, 2000, 4000];
/**
 * The snapshot sent as the socket opens ends with the server's "synced"; one sent later (a machine
 * sending its sessions again) doesn't, and is taken as complete once its frames pause this long…
 */
const QUIET_MS = 300;
/** …or this long while none of its events came yet (a big first batch takes a while on a slow link). */
const QUIET_FIRST_MS = 1500;
/** What's shown is never held longer than this while a snapshot comes (a server without "synced": this long). */
const HOLD_MS = 5000;
/** A session the server doesn't know (yet) is tried this many times before it's taken as ended… */
const UNKNOWN_TRIES = 6;
/** …or, when it was here before (the server restarted and its machine isn't back yet), for this long. */
const UNKNOWN_KNOWN_MS = 60_000;
/** An ended session is looked for again this often, in case it was only away. */
const ENDED_RETRY_MS = 10_000;
/** A conversation left stays live this long: back in a moment, there's nothing to catch up on. */
const LINGER_MS = 30_000;
/** Conversations kept in memory once left (the latest ones). */
const KEEP = 8;
/** Match the server mirror's rolling event window (harness/core.rs and registry.rs). */
const MAX_EVENTS = 4000;
/** A speculative snapshot is stopped while decoding, before allocating its whole expanded text. */
async function gunzip(data: ArrayBuffer, take: (bytes: number) => boolean, own: (reader: ReadableStreamDefaultReader<Uint8Array> | null) => void): Promise<string> {
  const reader = new Blob([data]).stream().pipeThrough(new DecompressionStream("gzip")).getReader();
  const decoder = new TextDecoder();
  const text: string[] = [];
  own(reader);
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!take(value.byteLength)) {
        await reader.cancel();
        return "";
      }
      text.push(decoder.decode(value, { stream: true }));
    }
    text.push(decoder.decode());
    return text.join("");
  } finally {
    own(null);
    reader.releaseLock();
  }
}

/** W21-R02: data-only speculation owns no UI subscriptions and cannot outlive its intent budget. */
export interface SessionPrefetchLease {
  readonly ready: Promise<boolean>;
  cancel(): void;
}

interface Speculation {
  limit: number;
  bytes: number;
  resolve: (ready: boolean) => void;
}
let sessionEpoch = 0;

/**
 * What came, with every part equal to what was there kept as it was (the whole of it when it's all
 * equal), so whatever shows a part that didn't change doesn't render again.
 */
function share<T>(was: T, now: T): T {
  if (was === now || typeof was !== "object" || typeof now !== "object" || was === null || now === null) return now;
  if (Array.isArray(now)) {
    if (!Array.isArray(was)) return now;
    let equal = was.length === now.length;
    const out = now.map((x: unknown, i) => {
      const y = share(was[i] as unknown, x);
      if (y !== was[i]) equal = false;
      return y;
    });
    return (equal ? was : out) as T;
  }
  if (Array.isArray(was)) return now;
  const a = was as Record<string, unknown>;
  const b = now as Record<string, unknown>;
  const keys = Object.keys(b);
  let equal = keys.length === Object.keys(a).length;
  const out: Record<string, unknown> = {};
  for (const k of keys) {
    const y = share(a[k], b[k]);
    if (y !== a[k] || !Object.hasOwn(a, k)) equal = false;
    out[k] = y;
  }
  return (equal ? was : out) as T;
}

/** The agent's info with its state's words (a new name included), the same object while they're the same. */
const withState = (info: AgentInfo | null, s: State): AgentInfo | null => {
  const name = s.name || info?.name;
  const admission = share(info?.admission, s.admission);
  return !info || (info.status === s.status && info.title === s.title && info.model === s.model && info.mode === s.mode && info.name === name && info.admission === admission)
    ? info
    : { ...info, name: name ?? info.name, status: s.status, title: s.title, model: s.model, mode: s.mode, admission };
};

/** The state with a patch applied: what it sets, without what's gone, every other field the same object. */
const patched = (was: State | null, u: { set: Partial<State>; gone?: string[] }): State => {
  const now: Record<string, unknown> = { ...was, ...u.set };
  for (const k of u.gone ?? []) delete now[k];
  return now as unknown as State;
};

/** The messages the state shows: queued (its own or a subagent's), handed to its harness, or with a delivery said. */
const shownIds = (s: State | null): Set<string> => {
  const ids = new Set<string>();
  for (const q of s?.queue ?? []) ids.add(q.id);
  for (const t of s?.tasks ?? []) for (const q of t.queue ?? []) ids.add(q.id);
  for (const g of s?.given ?? []) ids.add(g.id);
  for (const id of Object.keys(s?.delivery ?? {})) ids.add(id);
  return ids;
};

/** A changeset's file's key: its path, and the top of its working tree when it's in one. */
const fileKey = (f: { path: string; tree?: string | null }) => `${f.tree ?? ""}\u0000${f.path}`;

/**
 * `was` with a changeset's patch taken in as the server's copy takes it (`merge_changes`): each file
 * set in place of the one with its key, or after the rest when new; each gone, out. The list keeps the
 * server's order, and its files that didn't change stay the same objects.
 */
export const changesPatched = (was: FileChange[] | null, u: { set?: FileChange[]; gone?: { path: string; tree?: string }[] }): FileChange[] => {
  const out = new Set((u.gone ?? []).map(fileKey));
  const now = (was ?? []).filter((f) => !out.has(fileKey(f)));
  const at = new Map(now.map((f, i) => [fileKey(f), i]));
  for (const f of u.set ?? []) {
    const i = at.get(fileKey(f));
    if (i === undefined) {
      at.set(fileKey(f), now.length);
      now.push(f);
    } else now[i] = f;
  }
  return now;
};

/** The session socket's frames, by tag: a frame with another isn't applied (`frames.ts`). */
const SESSION_FRAMES = {
  mail_flow: true,
  open: true,
  resumed: true,
  meta: true,
  state: true,
  state_patch: true,
  changes: true,
  changes_patch: true,
  files: true,
  events: true,
  stream: true,
  reply: true,
  inbox: true,
  reset: true,
  closed: true,
  synced: true,
  error: true,
  ack: true,
  nack: true,
  history: true,
  earlier: true,
  archived: true,
} satisfies Record<SessionDown["t"], true>;

/** A snapshot on its way: gathered here and swapped in at once, so what's shown never empties. */
interface Incoming {
  info: AgentInfo | null;
  meta: Meta | null;
  state: State | null;
  changes: FileChange[] | null;
  files: KeptFile[] | null;
  byId: Map<string, HEvent>;
  history: SessionHistory | null;
  /** Some of its events came. */
  events: boolean;
  /** It ends with the server's "synced". */
  told: boolean;
  /** Where its events begin (`SessionStore.floor`) and whether there's more before them, once it's in. */
  floor: number | null;
  more: boolean;
  /** It adds to what's held (`resumed`), rather than replacing it. */
  resumed: boolean;
  /** Its window's first part is in and its rest awaited: it takes the place of what's shown with the rest, in one change. */
  parted?: boolean;
  /** Source revision captured by its header; later live lifecycle must not wait behind it. */
  revision?: number;
}

/** What a message the server didn't take into custody waits for, by the refusal's `code`. */
export function waitingFor(code: string): string {
  if (code === "mail_backpressure") return "Waiting for the agent to take the messages before it";
  if (code === "mail_capacity") return "Waiting for room on kiln's server";
  return "Waiting for the agent's machine to take messages";
}

/**
 * One agent session, live: a websocket that receives the session's snapshot and then its updates,
 * and sends commands.
 * - A snapshot (on connect, after a reconnect, when its machine came back) is gathered while what's
 *   shown stays, and swapped in at once when it's complete; what didn't change keeps its objects,
 *   so nothing re-renders for it and nothing moves.
 * - Updates are batched to one notification per animation frame, so a streaming reply re-renders
 *   at most once a frame however fast it arrives.
 * - It reconnects by itself, at once when the server's event stream says the server or the
 *   session is back. A session the server doesn't know right now (it restarted and the session's
 *   machine hasn't reconnected yet) is tried again rather than taken as ended.
 * - Left, it stays live a while (coming back shows it as it is, at once), then closes and keeps
 *   what it had for the next visit.
 */
export class SessionStore {
  private epoch = sessionEpoch;
  private disposed = false;
  private speculation: Speculation | null = null;
  private reader: ReadableStreamDefaultReader<Uint8Array> | null = null;
  private snap: Snapshot = EMPTY;
  private byId = new Map<string, HEvent>();
  private bySeq = new Map<number, string>();
  /** Whole paged rows may be ahead of queued WS deltas; this canonical index is per event only. */
  private pageThrough = new Map<string, number>();
  /** Request-scoped guards, not a second event cache. */
  private historyRead: HistoryRead | null = null;
  private loadedHistory = false;
  /** A replacement snapshot invalidates pending body hydration, even if it shares event ids. */
  private snapshotGeneration = 0;
  /** Where each event is in `snap.events`. */
  private pos = new Map<string, number>();
  /** Since the last notification: events replaced, new ones, a new snapshot. */
  private touched = new Set<string>();
  private grew = false;
  /** Ids of the events new since the last notification, as they came. */
  private fresh: string[] = [];
  private reorder = false;
  private incoming: Incoming | null = null;
  private listeners = new Set<() => void>();
  private ws: WebSocket | null = null;
  private wsAt = 0;
  /** The socket there is brought its snapshot (or what it missed) whole. */
  private held = false;
  /** Frames on this connection so far. */
  private frames = 0;
  /** How far what's shown goes in the server's copy (docs/wire.md, "Revisions"): its process's
   * incarnation and the copy's revision. A reconnect asks for only what came after. */
  private born = 0;
  private rev = 0;
  /** What an "open" or "resumed" said, taken once what follows it is in. */
  private pending: { born: number; rev: number } | null = null;
  /** Something shows it (or will in a moment): the socket stays up. */
  private wanted = false;
  private unhook: (() => void)[] = [];
  /** This connection has said "open": a "closed" before it means the server doesn't know the session now. */
  private opened = false;
  /** It was here before. */
  private known = false;
  /** The server said it ended. */
  private ended = false;
  private misses = 0;
  private missingSince = 0;
  private attempt = 0;
  /** When the current initial-load connection attempt sequence began (0 once ready). */
  private initialWaitAt = 0;
  /** Deduplicates auth/status probes when an initial WS handshake closes before `open`. */
  private probingAuth = false;
  private timer = 0;
  private quiet = 0;
  private hold = 0;
  private linger = 0;
  private raf = 0;
  private dirty = false;
  /** When nothing showed it any more. */
  idleSince = 0;
  private replies = new Map<string, (v: unknown) => void>();
  /** The commands sent and not answered yet, and those refused a moment ago, by id. */
  private asked = new Map<string, Asked>();
  private waiting: { promise: Promise<void>; resolve: () => void } | null = null;
  /** Packed messages being unpacked, and the chain they (and what came after them) are taken in. */
  private unpacking = 0;
  private inbox: Promise<void> = Promise.resolve();
  private packedBytes = 0;
  /** Messages sent from here that the session doesn't show yet, in the order they went (`Snapshot.outgoing`). */
  private out = new Map<string, Going>();
  /**
   * Where what it holds of the session's events begins, when the server sent a window of them
   * (docs/wire.md, "Windows"): the number of the first. What's before it comes a page at a time
   * ({@link older}); a live event from before it that isn't here waits for its page (taken now, it
   * would show alone above a gap). Null: it holds them all.
   */
  private floor: number | null = null;
  /** What the "open" being taken said of its window (undefined: it said nothing, a resume). */
  private windowed: EventsWindow | null | undefined = undefined;
  /** An older page on its way. */
  private paging: Promise<void> | null = null;
  /** Some older pages came: what's held goes back further than the window, and isn't let go of. */
  private paged = false;
  /** Subagents' threads on their way from the server's store, by the call that started each. */
  private threadReads = new Map<string, Promise<void>>();
  /** The whole events asked for, by id, with the lean one each was asked for. */
  private bodies = new Map<string, { e: HEvent; p: Promise<HEvent | string> }>();
  /** Every lean event's body, being asked for (find in the conversation reads them all). */
  private wholes: Promise<void> | null = null;

  private mailConnection = "";
  /** Pending per-command bounded-backoff retry timers (`later()`), cleared on settle/close/dispose. */
  private retryTimers = new Map<string, number>();
  /** Connection token on which `later()` scheduled a bounded-backoff retry (prevents a stale `open` `retryMail(true)` on the same connection from prematurely overriding backoff, while allowing any new connection or capacity wake to fire immediately). */
  private backoffOn = new Map<string, string>();
  /** Mail ids currently in flight on `this.mailConnection` (prevents a racing `retryMail()` from double-sending a message before its ack/nack returns). */
  private mailInFlight = new Map<string, string>();
  /** Bounded per-offer ack timers so a silent/stalled open WS clears `mailInFlight` and transitions honestly to `"waiting"` instead of hanging in `"sending…"`. */
  private offerTimers = new Map<string, number>();

  private clearRetryTimer(id?: string) {
    if (id !== undefined) {
      this.backoffOn.delete(id);
      const timer = this.retryTimers.get(id);
      if (timer !== undefined) {
        window.clearTimeout(timer);
        this.retryTimers.delete(id);
      }
      const offerTimer = this.offerTimers.get(id);
      if (offerTimer !== undefined) {
        window.clearTimeout(offerTimer);
        this.offerTimers.delete(id);
      }
      return;
    }
    this.backoffOn.clear();
    for (const timer of this.retryTimers.values()) window.clearTimeout(timer);
    this.retryTimers.clear();
    for (const timer of this.offerTimers.values()) window.clearTimeout(timer);
    this.offerTimers.clear();
  }

  constructor(readonly id: string) {
    this.restoreMail();
    void useHeld
      .getState()
      .ready()
      .then((ready) => {
        if (ready && !this.disposed) {
          this.restoreMail();
          this.schedule();
        }
      });
  }

  private saveMail(write: Promise<boolean>) {
    void write.then((saved) => {
      if (!saved && !this.disposed) this.patch({ error: useHeld.getState().error });
    });
  }

  private originals(): Held[] {
    const owner = mailScope();
    return owner ? (useHeld.getState().held[this.id] ?? []).filter((message) => message.owner === owner) : [];
  }

  /** Reconstruct original outgoing bodies from the same Held storage after a real reload. */
  private restoreMail() {
    let changed = false;
    for (const message of this.originals()) {
      if (!message.custody || message.uploading?.length) continue;
      const known = this.out.get(message.id);
      if (known) {
        if (known.o.state === "sending" && message.custody === "retained") {
          this.out.set(message.id, { ...known, publication: message.publication, o: { ...known.o, state: "retained", why: message.why } });
          changed = true;
        }
        continue;
      }
      if (this.shows(message.id)) {
        this.saveMail(useHeld.getState().settled(this.id, message.id));
        continue;
      }
      const c = heldCommand(message);
      const state = message.custody === "retained" ? "retained" : message.custody === "waiting" ? "waiting" : message.custody === "failed" ? "failed" : "sending";
      this.out.set(message.id, {
        c,
        publication: message.publication,
        o: { id: c.id, text: c.text, attachments: (c.attachments ?? []).map((file) => file.name), reply_to: c.reply_to, task: c.task, mode: c.mode, at: message.at, state, why: message.why },
      });
      this.asked.set(message.id, { id: message.id, command: c, at: message.at, state: "pending", mail: true, waiting: true, why: message.why });
      changed = true;
    }
    if (changed) {
      this.snap = { ...this.snap, outgoing: [...this.out.values()].map((message) => message.o), asked: [...this.asked.values()] };
    }
  }

  /** A concrete connection and pushed source generation, not elapsed time, authorize a retry. */
  private mailWake(): string | null {
    const capacity = this.snap.info?.admission;
    return capacity && capacity.epoch === (this.snap.info?.epoch ?? 0) ? `${this.mailConnection}:${capacity.epoch}:${capacity.generation}` : null;
  }

  private async retryMail(connection = false) {
    const owner = mailScope();
    await useHeld.getState().ready();
    if (owner !== mailScope()) return;
    if (this.disposed || this.speculation || this.ws?.readyState !== WebSocket.OPEN || !this.opened) return;
    this.restoreMail();
    const wake = this.mailWake();
    const originals = this.originals();
    const originalIds = new Set(originals.map((message) => message.id));
    for (const message of originals) {
      if (!message.custody || message.custody === "failed" || message.uploading?.length) continue;
      if ((message.custody === "retained" || this.out.get(message.id)?.publication) && !connection) continue;
      // Do not double-send a message that is already actively in flight on this exact WS connection.
      if (this.mailInFlight.get(message.id) === this.mailConnection) continue;
      // If `later()` already scheduled bounded backoff on this same connection, don't let a stale
      // `open` `retryMail(true)` fire prematurely; a live capacity wake or a new connection overrides it.
      if (connection && this.backoffOn.get(message.id) === this.mailConnection) continue;
      // On a fresh/reconnected WS (`connection === true`), ALWAYS retry offered/waiting mail even
      // when `info.admission` carries a stale epoch (`capacity.epoch !== info.epoch`).
      if (message.custody !== "retained" && !wake && !connection) continue;
      const stamp = wake ?? `connection:${this.mailConnection}`;
      if (message.wait === stamp) continue;
      // Persist the event already answered before transmission: a repeated unchanged event
      // cannot run the legacy retry timer or submit this same original again.
      if (!(await useHeld.getState().attempt(this.id, message.id, stamp))) continue;
      if (this.disposed || owner !== mailScope()) return;
      this.clearRetryTimer(message.id);
      const tries = this.asked.get(message.id)?.tries;
      this.offerMail(heldCommand(message), message.at, tries);
    }
    // Also retry any in-memory pending mail NOT backed by `useHeld` (e.g. without mailScope) on wake/connection.
    if (connection || wake) {
      for (const a of this.asked.values()) {
        if (!a.mail || a.state !== "pending" || originalIds.has(a.id) || a.command.type !== "send") continue;
        if (this.mailInFlight.get(a.id) === this.mailConnection) continue;
        if (connection && this.backoffOn.get(a.id) === this.mailConnection) continue;
        const going = this.out.get(a.id);
        if (!going || going.o.state === "sent" || (going.publication && !connection)) continue;
        this.clearRetryTimer(a.id);
        this.offerMail(a.command, a.at, a.tries);
      }
    }
  }

  private offerMail(c: Extract<Command, { type: "send" }>, at: number, tries?: number) {
    if (this.ws?.readyState !== WebSocket.OPEN || !this.opened) return;
    const prevOffer = this.offerTimers.get(c.id);
    if (prevOffer !== undefined) {
      window.clearTimeout(prevOffer);
      this.offerTimers.delete(c.id);
    }
    const conn = this.mailConnection;
    this.mailInFlight.set(c.id, conn);
    const prev = this.asked.get(c.id);
    this.asked.set(c.id, { id: c.id, command: c, at, state: "pending", mail: true, waiting: true, ...(tries ? { tries } : {}), ...(prev?.why ? { why: prev.why } : {}) });
    try {
      const target = this.snap.info?.target;
      this.ws.send(JSON.stringify({ t: "cmd", id: c.id, c, ...(target ? { target } : {}) } satisfies SessionUp));
      const timer = window.setTimeout(() => {
        this.offerTimers.delete(c.id);
        if (this.disposed || this.mailInFlight.get(c.id) !== conn) return;
        this.mailInFlight.delete(c.id);
        this.later(c.id, "No confirmation from the server yet; retrying under the same message id");
      }, MAIL_OFFER_TIMEOUT_MS);
      this.offerTimers.set(c.id, timer);
    } catch {
      this.mailInFlight.delete(c.id);
      this.patch({ error: "The connection ended; the original message and files remain saved here." });
    }
    this.patch({ asked: [...this.asked.values()] });
  }

  private mailWaiting(id: string, code: string) {
    this.clearRetryTimer(id);
    this.mailInFlight.delete(id);
    const original = this.originals().find((message) => message.id === id);
    const going = this.out.get(id);
    if (!going) return;
    const retained = going.publication ?? original?.publication;
    const why = retained ? "Queued in Kiln; it goes to the agent as soon as it takes messages" : `${waitingFor(code)}; the original message and files are saved here`;
    // Refused before the server took it: the sender's to keep (this browser's copy stays and is
    // offered again on the next wake). With a receipt the server has it, and the copy goes.
    if (retained) this.saveMail(useHeld.getState().settled(this.id, id));
    else if (original) {
      const stamp = this.mailWake() ?? `connection:${this.mailConnection}`;
      this.saveMail(useHeld.getState().hold(this.id, { ...original, custody: "waiting", why }));
      this.saveMail(useHeld.getState().attempt(this.id, id, stamp));
    }
    const asked = this.asked.get(id);
    if (asked) this.asked.set(id, { ...asked, mail: true, waiting: true, why });
    this.out.set(id, { ...going, o: { ...going.o, state: retained ? "retained" : "waiting", why } });
    this.outChanged();
    this.patch({ asked: [...this.asked.values()] });
  }

  private published(id: string, receipt: PublicationReceipt) {
    if (!publicationReceipt(receipt)) {
      this.patch({ error: "The server returned an invalid custody receipt; the original remains saved here." });
      return;
    }
    this.clearRetryTimer(id);
    this.mailInFlight.delete(id);
    const original = this.originals().find((message) => message.id === id);
    const going = this.out.get(id);
    if (!going || receipt.id !== id) return;
    const known = going.publication ?? original?.publication;
    if (known && (known.revision !== receipt.revision || known.generation > receipt.generation)) return;
    this.out.set(id, { ...going, publication: receipt });
    if (receipt.disposition === "admitted" || receipt.disposition === "consumed") {
      this.took(id);
      this.asked.delete(id);
      this.patch({ asked: [...this.asked.values()] });
      return;
    }
    const terminal = receipt.disposition === "cancelled" || receipt.disposition === "superseded";
    const why = terminal
      ? "This communication ended before model handoff; its original remains in Kiln history"
      : receipt.disposition === "transferred"
        ? "Queued in Kiln while the agent moves to another machine"
        : "Queued in Kiln; it goes to the agent as soon as it takes messages";
    // The server's receipt: it holds the message now, so this browser's copy goes (W20 custody).
    this.saveMail(useHeld.getState().settled(this.id, id));
    this.out.set(id, { ...going, publication: receipt, o: { ...going.o, state: terminal ? "failed" : "retained", why, fresh: terminal } });
    const asked = this.asked.get(id);
    if (terminal) this.asked.delete(id);
    else if (asked) this.asked.set(id, { ...asked, mail: true, waiting: true, why });
    this.outChanged();
    this.patch({ asked: [...this.asked.values()] });
  }

  private mailFlow(frame: Extract<SessionDown, { t: "mail_flow" }>) {
    const event = frame.event;
    const capacity = event.capacity;
    const info = this.snap.info;
    if (!info || capacity.epoch !== (info.epoch ?? 0)) return;
    const old = info.admission;
    if (event.event === "fault" || !old || old.epoch !== capacity.epoch || old.generation <= capacity.generation) {
      const admission = event.event === "fault" ? undefined : capacity;
      this.snap = { ...this.snap, info: { ...info, admission }, state: this.snap.state ? { ...this.snap.state, admission } : null };
    }
    if (frame.publication && frame.mail_scope === mailScope()) {
      this.published(frame.publication.id, frame.publication);
    } else if (!frame.publication && "token" in event) {
      for (const [id, going] of this.out) {
        const receipt = going.publication;
        if (!receipt || receipt.revision !== event.token.revision || receipt.generation > event.token.generation) continue;
        const disposition =
          event.event === "accepted"
            ? "admitted"
            : event.event === "consumed"
              ? "consumed"
              : event.event === "disposed" && event.disposition.disposition === "cancelled"
                ? "cancelled"
                : event.event === "disposed"
                  ? "transferred"
                  : "waiting";
        this.published(id, { ...receipt, generation: event.token.generation, disposition, repeat: false });
      }
    }
    this.retryMail();
    this.schedule();
  }

  subscribe = (fn: () => void) => {
    this.promote();
    this.listeners.add(fn);
    window.clearTimeout(this.linger);
    this.want();
    return () => {
      this.listeners.delete(fn);
      if (this.listeners.size === 0) this.leave();
    };
  };

  get = () => this.snap;

  private historyState(h: HistoryWire, filling = false): SessionHistory {
    return { cursor: h.cursor, before: h.before, hasMore: h.has_more, oversized: h.oversized, loading: false, error: null, filling };
  }

  /** A history page's events taken into what's held: never over an event held already, nor one corrected or deleted while `read` was on its way. */
  private takeHistory(read: HistoryRead, page: HistoryPage) {
    for (const e of page.events) {
      if (this.byId.has(e.id) || read.ids.has(e.id) || read.seqs.has(e.seq)) continue;
      // A different canonical id at the same sequence supersedes this durable row.
      if (this.bySeq.has(e.seq)) continue;
      this.byId.set(e.id, e);
      this.bySeq.set(e.seq, e.id);
      this.prepended.push(e);
      if (page.revision !== undefined) this.pageThrough.set(e.id, page.revision);
    }
    this.reorder = true;
  }

  /**
   * W21-R02: the rest of the window whose first part the snapshot was (`FIRST_BYTES`), which follows that snapshot on
   * its socket before anything live. Of the same copy as the part, so it's taken in as it is, beside what's held: the
   * two are the window a snapshot brought whole before, so it isn't history its reader asked for (`loadedHistory`).
   */
  private takeEarlier(u: Extract<SessionDown, { t: "earlier" }>) {
    const history = this.snap.history;
    // Of a snapshot that isn't what's held any more: not this window's.
    if (!history?.filling || history.cursor !== u.cursor) return;
    for (const e of u.events) {
      if (this.byId.has(e.id) || this.bySeq.has(e.seq)) continue;
      this.byId.set(e.id, e);
      this.bySeq.set(e.seq, e.id);
      this.prepended.push(e);
    }
    this.reorder = true;
    if (this.floor !== null) this.floor = u.before ?? this.floor;
    this.patch({ history: this.historyState({ ...u, before: u.before ?? history.before }), more: u.has_more });
    this.filledNow();
  }

  /** Those waiting for the window's rest ({@link filled}). */
  private fillWaits: (() => void)[] = [];

  private filledNow() {
    const waits = this.fillWaits;
    this.fillWaits = [];
    for (const done of waits) done();
  }

  /**
   * Settles once what's held is a whole window, or another snapshot took its place (its reader looks again): at once
   * when it is one already.
   */
  filled = (): Promise<void> => (this.snap.history?.filling && !this.disposed ? new Promise<void>((done) => this.fillWaits.push(done)) : READY);

  private cancelHistory() {
    const read = this.historyRead;
    this.historyRead = null;
    read?.controller.abort();
    if (this.snap.history?.loading) this.snap = { ...this.snap, history: { ...this.snap.history, loading: false } };
  }

  /** The visible history/restore action ended (Latest or navigation); late pages cannot land. */
  cancelOlder = (owned: Promise<void>) => {
    if (!this.historyRead || this.historyRead.promise !== owned) return;
    this.cancelHistory();
    this.schedule();
  };

  /** Do not advance the socket's global revision: a page says nothing about unseen state/meta.
   * A different queued id at this sequence is covered too (a deletion/replacement on the server).
   * Legacy unrevisioned live frames retain their append/upsert semantics without suppression. */
  private coveredByPage(e: HEvent, revision?: number): boolean {
    const atSeq = this.bySeq.get(e.seq);
    const through = Math.max(this.pageThrough.get(e.id) ?? -1, this.pageThrough.get(atSeq ?? "") ?? -1);
    if (typeof revision === "number" && revision <= through) return true;
    this.pageThrough.delete(e.id);
    if (atSeq) this.pageThrough.delete(atSeq);
    return false;
  }

  private historyChanged(e: HEvent) {
    const read = this.historyRead;
    if (!read) return;
    read.ids.add(e.id);
    read.seqs.add(e.seq);
    // A bounded request-scoped overlay. A very busy stream retries rather than permitting an
    // unbounded journal or merging a page whose delete/correction guards were discarded.
    if (read.ids.size + read.seqs.size > 4096) {
      this.cancelHistory();
      const history = this.snap.history;
      if (history) this.patch({ history: { ...history, loading: false, error: "The conversation changed quickly. Retry earlier history." } });
    }
  }

  /** W21-R02: one explicit older page, merged into this canonical live store. A response never
   * overwrites an event already held or one corrected/deleted while its request was in flight. */
  loadOlder = (size: OlderPage = OLDER_PAGE): Promise<void> => {
    if (this.historyRead) return this.historyRead.promise;
    const history = this.snap.history;
    // What's before a window is asked for once the window is whole.
    if (history?.filling) return this.filled();
    if (this.disposed || this.incoming || !history?.hasMore || history.before === null) return READY;
    const controller = new AbortController();
    const read: HistoryRead = { controller, ids: new Set(), seqs: new Set(), promise: READY };
    this.historyRead = read;
    this.patch({ history: { ...history, loading: true, error: null } });
    const qs = new URLSearchParams({ before: String(history.before), cursor: history.cursor, limit: String(size.limit), bytes: String(size.bytes) });
    read.promise = request<HistoryPage>("GET", apiPath(`/api/harness/sessions/${encodeURIComponent(this.id)}/events?${qs}`), undefined, {
      signal: controller.signal,
      // W21-R02: this visible action owns its network request. The page's shared plain-GET
      // reader strips individual signals; no-store bypasses it and preserves native cancellation.
      cache: "no-store",
    })
      .then((page) => {
        if (this.historyRead !== read || this.disposed || this.snap.history?.cursor !== history.cursor) return;
        const next = page.history;
        if (
          (page.revision !== undefined && (!Number.isSafeInteger(page.revision) || page.revision < 0)) ||
          !next ||
          next.cursor !== history.cursor ||
          !Array.isArray(page.events) ||
          typeof next.has_more !== "boolean" ||
          typeof next.oversized !== "boolean" ||
          (next.before !== null && (!Number.isSafeInteger(next.before) || next.before >= (history.before ?? 0))) ||
          (next.has_more && (next.before === null || page.events.length === 0)) ||
          page.events.some((e) => !e || typeof e.id !== "string" || !Number.isSafeInteger(e.seq) || e.seq < 0 || e.seq >= (history.before ?? 0))
        ) {
          throw new Error("Earlier history returned an invalid cursor. Retry after reconnecting.");
        }
        this.takeHistory(read, page);
        this.loadedHistory = true;
        this.historyRead = null;
        this.patch({ history: this.historyState(next), more: next.has_more });
      })
      .catch((error: unknown) => {
        if (this.historyRead !== read || controller.signal.aborted || this.disposed) return;
        this.historyRead = null;
        const current = this.snap.history;
        if (current) this.patch({ history: { ...current, loading: false, error: error instanceof Error ? error.message : "Earlier history could not be loaded." } });
        if (error instanceof ApiError && error.status === 409) {
          // This process/generation no longer owns the cursor. Keep the old view until a fresh
          // bounded snapshot commits atomically; never mix history from two generations.
          this.born = this.rev = 0;
          this.connect();
        }
      });
    return read.promise;
  };

  /** W21-R02: read one published event without scanning history or exposing a staged update. */
  event = (id: string): HEvent | undefined => {
    const index = this.pos.get(id);
    if (index === undefined) return undefined;
    const event = this.snap.events[index];
    return event?.id === id ? event : undefined;
  };

  /**
   * Resolves once the first snapshot is in (what Suspense waits on); connects if nothing has yet.
   * The same promise while it waits, and one already settled after (React reads it at once).
   */
  ready(): Promise<void> {
    this.promote();
    if (this.disposed) return READY;
    if (this.snap.ready) return READY;
    this.want();
    // Nothing shows it yet: it closes again unless something does soon.
    if (this.listeners.size === 0) this.leave();
    if (!this.waiting) {
      let resolve = () => {};
      const promise = new Promise<void>((r) => (resolve = r));
      this.waiting = { promise, resolve };
    }
    return this.waiting.promise;
  }

  /** Nothing shows it and nothing will: it can be dropped. */
  idle = () => !this.wanted && this.listeners.size === 0 && !this.speculation && this.asked.size === 0 && this.out.size === 0;

  /** Start only an unused store. Real renders promote this exact connection, without another read. */
  prefetch(limit: number): SessionPrefetchLease | null {
    if (this.disposed || this.wanted || this.snap.ready || this.listeners.size || this.asked.size || this.out.size || !Number.isFinite(limit) || limit <= 0) return null;
    let resolve = (_ready: boolean) => {};
    const ready = new Promise<boolean>((done) => (resolve = done));
    const spec: Speculation = { limit, bytes: 0, resolve };
    this.speculation = spec;
    this.want();
    return {
      ready,
      cancel: () => {
        if (this.speculation !== spec) return;
        this.speculation = null;
        spec.resolve(false);
        this.dispose();
        if (stores.get(this.id) === this) stores.delete(this.id);
      },
    };
  }

  promote() {
    if (this.epoch !== sessionEpoch) this.dispose();
    const spec = this.speculation;
    if (!spec) return;
    this.speculation = null;
    spec.resolve(false);
    if (this.wanted && !this.snap.ready && !this.opened && this.ws) this.armHold(this.ws);
    if (this.wanted && this.listeners.size === 0) this.leave();
  }

  /** Authentication ended or an unused cache entry expired: no late frame or retry may revive it. */
  dispose() {
    this.cancelHistory();
    this.clearRetryTimer();
    this.mailInFlight.clear();
    if (this.disposed) return;
    this.disposed = true;
    this.filledNow();
    this.snapshotGeneration += 1;
    this.speculation?.resolve(false);
    this.speculation = null;
    this.snap = EMPTY;
    this.byId.clear();
    this.bySeq.clear();
    this.pageThrough.clear();
    this.pos.clear();
    this.touched.clear();
    this.fresh = [];
    this.asked.clear();
    this.out.clear();
    this.pending = null;
    this.born = this.rev = 0;
    this.replies.forEach((reply) => reply(null));
    this.replies.clear();
    this.dirty = true;
    this.close();
  }

  private takeBytes(bytes: number): boolean {
    if (this.disposed) return false;
    const spec = this.speculation;
    if (!spec) return true;
    spec.bytes += bytes;
    if (spec.bytes <= spec.limit) return true;
    this.dispose();
    if (stores.get(this.id) === this) stores.delete(this.id);
    return false;
  }

  /** Connect now rather than at the next try (the tab is shown again, the network is back). */
  wake = () => this.kick("wake");

  /**
   * Connect again now, at a person's word (the head's reconnect control): a fresh socket even over
   * one still connecting or that looks open, its backoff from the start, and looked for again even
   * once taken as ended. What the server knows of it now comes with that socket's snapshot.
   */
  reconnect = () => {
    if (!this.wanted || this.disposed) return;
    this.ended = false;
    this.misses = 0;
    this.attempt = 0;
    if (this.snap.ready) this.patch({ conn: "reconnecting", error: null });
    this.connect();
  };

  /**
   * Send a command; false when the session isn't connected. It goes under an id ({@link commandId}),
   * taken once however often it's sent: kept until its answer comes, it's sent again on each socket
   * after this one, and shown as waiting meanwhile, or refused once it is (`Snapshot.asked`). A
   * message also shows in the conversation until the session has it (`Snapshot.outgoing`).
   */
  send = (c: Command): boolean => {
    this.promote();
    if (this.disposed) return false;
    if (this.ws?.readyState !== WebSocket.OPEN) return false;
    if (c.type === "send") return false;
    const id = commandId(c);
    this.asked.set(id, { id, command: c, at: Date.now(), state: "pending" });
    const target = this.snap.info?.target;
    this.ws.send(JSON.stringify({ t: "cmd", id, c, ...(target ? { target } : {}) } satisfies SessionUp));
    this.patch({ asked: [...this.asked.values()] });
    return true;
  };

  /**
   * Sends `c` to the server now: the server's durable waiting is its record (W20, docs/wire.md
   * "mail-flow"). This browser keeps a copy only until the server takes it, a backup and never a
   * gate (2026-11-13: saving it here first, every send, failed them all when it failed): the copy
   * goes into memory in the same moment the message goes out, and to IndexedDB after, unawaited.
   * A sign-in not identified yet is asked for first; one identity bound to other saved words or
   * files is refused, as the server would.
   */
  sendMail = async (c: Extract<Command, { type: "send" }>, originals?: Held["originals"]): Promise<boolean> => {
    this.promote();
    if (this.disposed) return false;
    const owner = mailScope() ?? (await identifiedMailScope());
    if (this.disposed) return false;
    const previous = owner ? this.originals().find((message) => message.id === c.id) : undefined;
    if (previous?.custody && JSON.stringify(heldCommand(previous)) !== JSON.stringify(c)) {
      this.patch({ error: "That message identity already belongs to different saved words or files. Keep the original and send the edit as a new message." });
      return false;
    }
    const at = previous?.at ?? Date.now();
    // Memory has the copy before the frame goes (its receipt finds it); the write isn't awaited.
    // Never pre-set `wait` before transmission: only `mailWaiting` or `retryMail`'s `attempt()`
    // stamps a capacity/connection wait token so a freshly sent message is never deadlocked.
    if (owner) this.saveMail(useHeld.getState().hold(this.id, heldFrom(c, at, { custody: "offered", publication: previous?.publication, originals })));
    this.track(c);
    if (this.ws?.readyState === WebSocket.OPEN && this.opened) {
      this.offerMail(c, at);
      return true;
    }
    // No opened socket: submit over HTTP and honor the server's exact custody answer
    // (202 retained -> publication receipt; 202 parked -> waiting + retry; 200 accepted/sent -> sent;
    // 204 without inbox receipt -> waiting + retry; permanent 4xx -> failed immediately).
    try {
      const res = await harnessApi.command(this.id, c, c.id, this.snap.info?.target);
      if (res && typeof res === "object" && res.retained && res.publication) {
        this.published(c.id, res.publication);
        this.want();
        return true;
      }
      if (res && typeof res === "object" && res.parked) {
        this.asked.set(c.id, { id: c.id, command: c, at, state: "pending", mail: true, waiting: true });
        this.later(c.id, "its machine is away, and it goes once that's back");
        this.want();
        return true;
      }
      if (res && typeof res === "object" && (res.accepted !== undefined || res.sent === true)) {
        this.took(c.id);
        if (this.asked.delete(c.id)) this.patch({ asked: [...this.asked.values()] });
        return true;
      }
      // HTTP 204 (or body without durable acceptance): keep backup intact and wait/retry honestly under exact c.id.
      this.asked.set(c.id, { id: c.id, command: c, at, state: "pending", mail: true, waiting: true });
      this.later(c.id, "Waiting for the agent's machine to confirm receipt");
      this.want();
      return true;
    } catch (e: unknown) {
      if (e instanceof ApiError && PERMANENT_HTTP_REFUSAL.has(e.status)) {
        this.fail([c.id], e.message, true);
        return false;
      }
      // Transient HTTP/network failure: populate `this.asked` and transition honestly to `"waiting"`
      // so `retryMail` retries on WS open/wake even when `owner` is null / `useHeld` is empty.
      const why = e instanceof ApiError ? e.message : "Waiting to reach the server; the original message and files remain saved here";
      this.asked.set(c.id, { id: c.id, command: c, at, state: "pending", mail: true, waiting: true, why });
      this.later(c.id, why);
      this.want();
      this.restoreMail();
      return !!owner;
    }
  };

  /**
   * Sends a message that didn't get there again: refused for good, as a new message with its words,
   * files and reply (its id's answer stays the refusal); with no answer, or its agent ended first,
   * under its own id, as it may have got there and its inbox takes it once (CP-T3.2). False while
   * the session isn't connected.
   */
  resend = async (id: string): Promise<boolean> => {
    const m = this.out.get(id);
    if (m?.o.state !== "failed") return false;
    if (!m.o.fresh) return this.sendMail(m.c);
    if (!(await this.sendMail({ ...m.c, id: clientId() }))) return false;
    this.out.delete(id);
    this.outChanged();
    return true;
  };

  /** Lets go of a message that didn't get there: it isn't sent again. */
  discard = async (id: string) => {
    if (!(await useHeld.getState().drop(this.id, id))) return;
    if (this.out.delete(id)) this.outChanged();
  };

  /** The socket's open: what was sent and not answered goes again under its id; what waited too long for any answer is said to have had none. */
  private sendAgain(ws: WebSocket) {
    const now = Date.now();
    let changed = false;
    for (const a of this.asked.values()) {
      if (a.state !== "pending") continue;
      if (a.mail) continue;
      if (!a.tries && now - a.at > ASKED_FOR_MS) {
        this.refuse(a.id, "unanswered", "no answer came");
        changed = true;
        continue;
      }
      const target = this.snap.info?.target;
      ws.send(JSON.stringify({ t: "cmd", id: a.id, c: a.command, ...(target ? { target } : {}) } satisfies SessionUp));
    }
    if (changed) this.patch({ asked: [...this.asked.values()] });
  }

  /** Command `id` was answered for now: it waits honestly, and goes again under its exact id on bounded backoff or reconnect/capacity wake. */
  private later(id: string, why?: string) {
    const a = this.asked.get(id);
    if (!a || a.state !== "pending") return;
    const tries = (a.tries ?? 0) + 1;
    const schedule = a.mail ? MAIL_RETRY_MS : AGAIN_AFTER_MS;
    const delay = schedule[Math.min(tries, schedule.length) - 1] ?? 8000;
    this.clearRetryTimer(id);
    this.mailInFlight.delete(id);
    if (a.mail) {
      const going = this.out.get(id);
      const original = this.originals().find((message) => message.id === id);
      const retained = Boolean(going?.publication ?? original?.publication);
      const reason = why ?? going?.o.why ?? (retained ? "Queued in Kiln; it goes to the agent as soon as it takes messages" : "Waiting to reach the agent's machine");
      this.asked.set(id, { ...a, tries, waiting: true, why: reason });
      if (going && going.o.state !== "sent") {
        this.out.set(id, { ...going, o: { ...going.o, state: retained ? "retained" : "waiting", why: reason } });
        this.outChanged();
      }
      // Explicitly clear `wait` via `useHeld.clearWait` on retryable nack / parked / pending so
      // reconnect, `open`, `state`, and `mail_flow` wakes are never blocked by an earlier stamp.
      if (retained) this.saveMail(useHeld.getState().settled(this.id, id));
      else if (original) {
        this.saveMail(useHeld.getState().hold(this.id, { ...original, custody: "waiting", wait: undefined, why: reason }));
        this.saveMail(useHeld.getState().clearWait(this.id, id));
      }
      this.patch({ asked: [...this.asked.values()] });
      // Bound timer retries per connection to `MAIL_RETRY_MS.length`: after exhausting automatic
      // backoff, remain honestly in `"waiting"` until reconnect, `mail_flow` wake, or manual retry.
      // Only arm the timer and mark `backoffOn` when the current WS is already `opened`; if `later()`
      // ran from an HTTP fallback before `{"t":"open"}` arrived, leave `backoffOn` unset so `open`'s
      // `retryMail(true)` retries immediately once the socket finishes its handshake.
      const ws = this.ws;
      if (!retained && ws && ws.readyState === WebSocket.OPEN && this.opened && tries <= MAIL_RETRY_MS.length) {
        this.backoffOn.set(id, this.mailConnection);
        const timer = window.setTimeout(() => {
          this.retryTimers.delete(id);
          this.backoffOn.delete(id);
          if (this.disposed) return;
          const now = this.asked.get(id);
          const still = this.out.get(id);
          if (!now || now.state !== "pending" || now.tries !== tries || !still || still.o.state === "sent" || still.publication) return;
          if (this.ws === ws && ws.readyState === WebSocket.OPEN && this.opened && now.command.type === "send") {
            this.offerMail(now.command, now.at, tries);
          }
        }, delay);
        this.retryTimers.set(id, timer);
      }
      return;
    }
    this.asked.set(id, { ...a, tries, why });
    this.patch({ asked: [...this.asked.values()] });
    const ws = this.ws;
    const timer = window.setTimeout(() => {
      this.retryTimers.delete(id);
      const now = this.asked.get(id);
      if (ws && this.ws === ws && ws.readyState === WebSocket.OPEN && now?.state === "pending" && !now.mail && now.tries === tries) {
        const target = this.snap.info?.target;
        ws.send(JSON.stringify({ t: "cmd", id, c: now.command, ...(target ? { target } : {}) } satisfies SessionUp));
      }
    }, delay);
    this.retryTimers.set(id, timer);
  }

  /** Command `id` was refused: shown so a moment, then let go of. A message refused so says so where it shows in the conversation, until it's sent again or let go of. */
  private refuse(id: string, code: string, why: string) {
    this.clearRetryTimer(id);
    this.mailInFlight.delete(id);
    const a = this.asked.get(id);
    if (!a) return;
    this.asked.set(id, { ...a, state: "refused", code, why });
    // Unanswered (no answer came, or the server's own word that none did), it may have got there.
    this.fail([id], why, code !== "unanswered");
    window.setTimeout(() => {
      if (this.disposed || this.asked.get(id)?.state !== "refused") return;
      this.asked.delete(id);
      this.patch({ asked: [...this.asked.values()] });
    }, REFUSED_FOR_MS);
  }

  /**
   * Stop the turn under way; `force` when asking didn't take (the harness starts again, the
   * conversation going on). Said over the socket, else over HTTP: a stop mustn't wait for a
   * reconnect. An ask is remembered, so every stop control shows it and can offer to force it.
   */
  stop = (force = false) => {
    if (this.disposed || this.epoch !== sessionEpoch) return;
    const c: Command = force ? { type: "force_stop" } : { type: "interrupt" };
    if (!force) this.patch({ stopAsked: { turn: this.snap.state?.turn_started, at: Date.now() } });
    if (!this.send(c))
      harnessApi.command(this.id, c).catch(() => {
        if (!this.disposed) this.patch({ error: "Couldn't reach the server to stop the turn; try again" });
      });
  };

  /** Ask for something answered by a `reply` update (file suggestions ...). */
  request = (make: (client: string) => Command, timeoutMs = 4000): Promise<unknown> =>
    new Promise((resolve) => {
      const client = clientId();
      const t = window.setTimeout(() => {
        this.replies.delete(client);
        resolve(null);
      }, timeoutMs);
      this.replies.set(client, (v) => {
        window.clearTimeout(t);
        resolve(v);
      });
      if (!this.send(make(client))) {
        window.clearTimeout(t);
        this.replies.delete(client);
        resolve(null);
      }
    });

  /**
   * The page of events before what's held (docs/wire.md, "Windows"), merged in by number: what's
   * shown doesn't move (the timeline keeps its place as the page joins above it). One at a time;
   * nothing when there's nothing more.
   */
  older = (): Promise<void> => {
    if (this.snap.history) return this.loadOlder();
    if (this.disposed || this.incoming) return READY;
    const before = this.floor;
    if (!this.snap.more || before === null) return Promise.resolve();
    if (this.paging) return this.paging;
    const epoch = this.epoch;
    const published = this.byId;
    this.paging = harnessApi
      .timeline(this.id, before)
      .then((page) => {
        // A new window came meanwhile: the page isn't what's before it.
        if (this.disposed || this.epoch !== epoch || this.byId !== published || this.floor !== before || this.snap.history) return;
        this.takePage(page);
      })
      .catch(() => {})
      .finally(() => {
        this.paging = null;
      });
    return this.paging;
  };

  /**
   * A subagent's thread, its events under the call `parent` that started it, from the server's conversation store: its
   * newest, or (`older`) the page before what came of it. Merged in by number as an older page is, never over an event
   * held; kept, as older pages are, until a snapshot replaces what's held. A viewer's window holds the newest of the
   * whole session (docs/wire.md, "Windows"): in a busy session a quiet subagent's work is older than all of it. Once
   * per thread, and one at a time.
   */
  thread = (parent: string, older = false): Promise<void> => {
    const going = this.threadReads.get(parent);
    if (going) return going;
    const was = this.snap.threads[parent];
    if (this.disposed || (older ? !was?.more : was !== undefined)) return READY;
    const generation = this.snapshotGeneration;
    const before = older ? (was?.before ?? null) : null;
    const set = (t: ThreadHistory) => this.patch({ threads: { ...this.snap.threads, [parent]: t } });
    set({ before: was?.before ?? null, more: was?.more ?? false, loading: true, error: null });
    const read = harnessApi
      .thread(this.id, parent, before)
      .then((page) => {
        if (this.disposed || this.snapshotGeneration !== generation) return;
        for (const e of page.events) {
          if (this.byId.has(e.id) || this.bySeq.has(e.seq)) continue;
          this.byId.set(e.id, e);
          this.bySeq.set(e.seq, e.id);
        }
        // What's held goes back further than the window now: it isn't let go of.
        this.paged = true;
        this.reorder = true;
        set({ before: page.before ?? before, more: page.more, loading: false, error: null });
      })
      .catch((error: unknown) => {
        if (this.disposed || this.snapshotGeneration !== generation) return;
        set({ before: was?.before ?? null, more: was?.more ?? false, loading: false, error: error instanceof Error ? error.message : "The thread could not be loaded." });
      })
      .finally(() => {
        if (this.threadReads.get(parent) === read) this.threadReads.delete(parent);
      });
    this.threadReads.set(parent, read);
    return read;
  };

  /** An older page, taken in: its events before what's held, by number; one held already is as new as it gets (live frames bring changes). */
  private takePage(page: TimelinePage) {
    for (const e of page.events) {
      if (this.byId.has(e.id) || this.bySeq.has(e.seq)) continue;
      this.byId.set(e.id, e);
      this.bySeq.set(e.seq, e.id);
      this.grew = true;
    }
    this.reorder = true;
    this.paged = true;
    this.floor = page.before ?? this.floor;
    this.snap = { ...this.snap, more: page.more };
    this.schedule();
  }

  /**
   * Event `e` whole, when it came lean ({@link heldOf}): asked for once (the same promise while `e`
   * is what's held, as Suspense needs), and put in its place, so whatever shows it shows it whole.
   * What it resolves to is the whole event, or why it couldn't be had.
   */
  body = (e: HEvent): Promise<HEvent | string> => {
    const had = this.bodies.get(e.id);
    if (had && had.e === e) return had.p;
    const p = harnessApi.event(this.id, e.id, e.seq).then(
      (whole) => {
        if (this.byId.get(e.id) === e) this.putWhole(whole);
        return whole;
      },
      (err: unknown) => (err instanceof Error ? err.message : String(err)),
    );
    this.bodies.set(e.id, { e, p });
    return p;
  };

  /** A whole event in place of the lean one held. */
  private putWhole(whole: HEvent) {
    this.byId.set(whole.id, whole);
    this.touched.add(whole.id);
    this.schedule();
  }

  /**
   * Every lean event held, whole: what find in the conversation looks through (a command's output,
   * an edit's lines). Asked for in pages of whole events, from the newest held lean to the oldest.
   */
  whole = (): Promise<void> => {
    if (this.wholes) return this.wholes;
    const held = new Map([...this.byId].filter(([, e]) => heldOf(e) !== undefined));
    const lean = [...held.values()].map((e) => e.seq);
    if (lean.length === 0) return Promise.resolve();
    const epoch = this.epoch;
    const generation = this.snapshotGeneration;
    const current = () => !this.disposed && this.epoch === epoch && epoch === sessionEpoch && this.snapshotGeneration === generation;
    let low = Infinity;
    let high = -Infinity;
    for (let i = 0; i < lean.length; i++) {
      const seq = lean[i]!;
      if (seq < low) low = seq;
      if (seq > high) high = seq;
    }
    let before = high + 1;
    const go = async () => {
      while (before > low && current()) {
        const page = await harnessApi.timeline(this.id, before, false);
        if (!current()) return;
        for (const e of page.events) {
          const expected = held.get(e.id);
          // As body(e) does: an older GET never replaces a newer lean correction or a reset.
          if (expected && this.byId.get(e.id) === expected && e.seq === expected.seq) this.putWhole(e);
        }
        if (page.before === undefined || page.before >= before) break;
        before = page.before;
      }
    };
    this.wholes = go()
      .catch(() => {})
      .finally(() => {
        this.wholes = null;
      });
    return this.wholes;
  };

  private want() {
    if (this.wanted || this.disposed) return;
    this.wanted = true;
    this.unhook = [
      // The server restarted, or the network came back: this socket may be gone too without having said so.
      events.onReopen(() => this.kick("fresh")),
      // The session is on the server again (its machine came back): no need to wait for the next try.
      // And what of its messages couldn't be read, which only the server says, as it changes.
      events.on(["harness"], (ev) => {
        if (ev.info.id !== this.id) return;
        this.refused(ev.info.refused);
        this.kick("event");
      }),
    ];
    this.connect();
  }

  /**
   * What of its messages couldn't be read (`crate::wire::unread`), as an event about it says: the
   * server keeps it, and the socket's open said it only as it was then. Shown at once.
   */
  private refused(refused: AgentInfo["refused"]) {
    const info = this.snap.info;
    if (!info || share(info.refused, refused) === info.refused) return;
    const next = { ...info, refused };
    if (!refused) delete next.refused;
    this.patch({ info: next });
  }

  /** Nothing shows it any more: it stays live a while, then closes. */
  private leave() {
    window.clearTimeout(this.linger);
    this.linger = window.setTimeout(() => {
      if (this.listeners.size === 0) this.close();
    }, LINGER_MS);
  }

  private close() {
    this.wanted = false;
    this.clearRetryTimer();
    this.mailInFlight.clear();
    this.unhook.forEach((f) => f());
    this.unhook = [];
    window.clearTimeout(this.timer);
    window.clearTimeout(this.quiet);
    window.clearTimeout(this.hold);
    window.clearTimeout(this.linger);
    const reader = this.reader;
    this.reader = null;
    if (reader) void reader.cancel().catch(() => {});
    // A snapshot half in is dropped: the next connection sends it again.
    this.incoming = null;
    this.initialWaitAt = 0;
    cancelAnimationFrame(this.raf);
    this.raf = 0;
    this.flush();
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    this.idleSince = Date.now();
    // Whatever still waits for its first snapshot renders again (and connects again if it's still shown).
    this.settle();
    prune();
  }

  private armHold(ws: WebSocket) {
    if (this.initialWaitAt === 0) this.initialWaitAt = Date.now();
    window.clearTimeout(this.hold);
    this.hold = window.setTimeout(() => {
      if (this.ws !== ws || this.opened || this.snap.ready || this.disposed) return;
      this.settleInterrupted("Connecting to this agent timed out — reconnecting…");
      this.probeInitialClose();
      this.connect();
    }, HOLD_MS);
  }

  private connect() {
    window.clearTimeout(this.timer);
    this.timer = 0;
    if (!this.wanted || isStartPending(this.id)) return;
    const reader = this.reader;
    this.reader = null;
    if (reader) void reader.cancel().catch(() => {});
    const old = this.ws;
    this.ws = null;
    old?.close();
    this.opened = false;
    this.frames = 0;
    this.incoming = null;
    if (!this.snap.ready && !this.speculation && this.initialWaitAt === 0) this.initialWaitAt = Date.now();
    let ws: WebSocket;
    // The socket its page's navigation opened already (session-socket.ts), when it asks for what this would.
    let early: EarlySocket | undefined;
    try {
      // What's shown already: only what came after it, when the server's copy can say. A window whose rest never came
      // (its socket closed first) is asked for again from its start: what came after it wouldn't bring the rest.
      const after = this.born && this.rev && !this.snap.history?.filling ? `&after=${this.born}.${this.rev}` : "";
      const url = sessionSocketUrl(this.id, !this.snap.ready, after);
      early = takeSessionSocket(this.id, url);
      ws = early?.ws ?? new WebSocket(url);
    } catch {
      if (!this.snap.ready && !this.speculation && (this.attempt >= 1 || Date.now() - this.initialWaitAt >= HOLD_MS)) {
        this.settleInterrupted("Could not open session connection — reconnecting…");
      }
      this.retry();
      return;
    }
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    this.mailConnection = clientId();
    for (const [id, a] of this.asked) {
      if (a.mail && a.tries) this.asked.set(id, { ...a, tries: 0 });
    }
    this.wsAt = Date.now();
    this.held = false;
    this.unpacking = 0;
    this.packedBytes = 0;
    if (!this.snap.ready && !this.speculation) this.armHold(ws);
    ws.onopen = () => {
      if (this.ws === ws) this.sendAgain(ws);
    };
    ws.onmessage = (ev) => {
      if (this.ws !== ws) return;
      if (typeof ev.data === "string") {
        this.receive(ws, ev.data);
        return;
      }
      // A packed snapshot (`?z=gzip`): unpacked, then its lines taken in order; what comes after
      // it waits its turn.
      const data = ev.data as ArrayBuffer;
      // The browser already received this frame; still avoid decoding a speculative giant frame.
      this.packedBytes += data.byteLength;
      if (this.speculation && this.packedBytes > this.speculation.limit) {
        this.takeBytes(this.speculation.limit + 1);
        return;
      }
      this.unpacking += 1;
      this.inbox = this.inbox
        .then(() => {
          if (this.ws !== ws) return "";
          return gunzip(
            data,
            (bytes) => this.ws === ws && this.takeBytes(bytes),
            (reader) => {
              if (this.ws === ws) this.reader = reader;
            },
          );
        })
        .then((text) => {
          for (const line of text.split("\n")) {
            if (this.ws !== ws) break;
            if (line) this.take1(line);
          }
        })
        .catch((e: unknown) => {
          if (this.ws === ws) this.told(unread("", `a packed snapshot that couldn't be unpacked: ${e instanceof Error ? e.message : String(e)}`).unread);
        })
        .finally(() => {
          if (this.ws === ws) {
            this.unpacking -= 1;
            this.packedBytes -= data.byteLength;
          }
        });
    };
    ws.onclose = (ev?: CloseEvent) => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.lost(ev);
    };
    // Taken open: what it said meanwhile, in order, as it would have come.
    if (early) {
      if (ws.readyState === WebSocket.OPEN) this.sendAgain(ws);
      for (const message of early.heard) ws.onmessage?.(message);
    }
  }

  /** A message as it came: at once, unless a packed one before it is still being unpacked. */
  private receive(ws: WebSocket, data: string) {
    if (this.speculation && !this.takeBytes(data.length > this.speculation.limit ? data.length : new TextEncoder().encode(data).byteLength)) return;
    if (this.unpacking === 0) {
      this.take1(data);
      return;
    }
    this.inbox = this.inbox.then(() => {
      if (this.ws === ws) this.take1(data);
    });
  }

  /** One update, as JSON: applied when it reads as the socket's frame; else not, and the server is told. */
  private take1(data: string) {
    const read = readFrame<SessionDown>(data, "t", SESSION_FRAMES);
    if ("unread" in read) return this.told(read.unread);
    const u = read.frame;
    const ready = this.snap.ready;
    this.frames += 1;
    this.apply(u);
    this.mark(u);
    // W21-R02: wake the first view as soon as its complete snapshot and revision are published.
    // Finish the whole frame first: "closed" also changes conn after committing its events.
    // Later streaming updates still share one notification per animation frame.
    if (!ready && this.snap.ready) {
      cancelAnimationFrame(this.raf);
      this.raf = 0;
      this.flush();
    }
  }

  /** A frame that came down and couldn't be read: the server, which sent it, is told (it notes it). */
  private told(f: UnreadFrame) {
    if (this.ws?.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(f satisfies SessionUp));
  }

  /** Where a frame says the server's copy is: an "open" or "resumed" once what follows it is in, a
   * live frame at once. */
  private mark(u: SessionDown) {
    const rev = (u as { rev?: unknown }).rev;
    if (u.t === "open" || u.t === "resumed") {
      const born = (u as { born?: unknown }).born;
      this.pending = typeof born === "number" && typeof rev === "number" ? { born, rev } : null;
      return;
    }
    if (!this.incoming && typeof rev === "number" && rev > this.rev) this.rev = rev;
  }

  /** Unblock Suspense with an explicit reconnecting state and error instead of hanging on <AgentLoading />. */
  private settleInterrupted(error: string) {
    if (!this.snap.ready) {
      this.patch({ conn: "reconnecting", error, ready: true });
      this.settle();
    } else {
      this.patch({ conn: "reconnecting", error });
    }
  }

  /**
   * Browsers hide HTTP 401/503 upgrade rejection status codes behind generic CloseEvent 1006.
   * Probe `/api/me` once when an initial handshake closes before `open` so auth expiry triggers
   * immediate sign-in redirect and 503/network outages surface a reconnect banner right away.
   */
  private probeInitialClose() {
    if (this.probingAuth || this.disposed || this.speculation || typeof window === "undefined" || typeof window.fetch !== "function") return;
    this.probingAuth = true;
    const epoch = this.epoch;
    void Promise.resolve()
      .then(() => window.fetch(apiPath("/api/me"), { credentials: "same-origin", cache: "no-store" }))
      .then(async (res) => {
        if (this.disposed || this.epoch !== epoch) return;
        if (res.status === 401) {
          setAuthed(false);
          this.dispose();
          return;
        }
        if (res.status >= 500) {
          this.settleInterrupted(`Server unavailable (HTTP ${res.status}) — reconnecting…`);
          return;
        }
        if (res.ok) {
          const me = (await res.json().catch(() => null)) as { authenticated?: boolean } | null;
          if (me && me.authenticated === false) {
            setAuthed(false);
            this.dispose();
          }
        }
      })
      .catch(() => {
        if (this.disposed || this.epoch !== epoch || this.snap.ready) return;
        this.settleInterrupted("Could not reach the server — reconnecting…");
      })
      .finally(() => {
        this.probingAuth = false;
      });
  }

  /** The socket closed: try again (rarely once it has ended, in case it was only away). */
  private lost(ev?: { code?: number; reason?: string }) {
    if (!this.wanted) return;
    if (this.speculation) {
      this.dispose();
      if (stores.get(this.id) === this) stores.delete(this.id);
      return;
    }
    window.clearTimeout(this.quiet);
    window.clearTimeout(this.hold);
    this.clearRetryTimer();
    this.mailInFlight.clear();
    // A snapshot or resume cut off isn't what's shown: a reconnect asks from what was before it.
    this.incoming = null;
    this.pending = null;
    if (this.ended) {
      this.retry(ENDED_RETRY_MS);
      return;
    }
    const code = ev?.code;
    if (code === 4403 || code === 4404) {
      const why = ev?.reason || (code === 4403 ? "You do not have access to this agent." : "This agent was not found.");
      this.ended = true;
      this.fail(this.sending(true), why, true, true);
      this.patch({
        conn: "gone",
        ready: true,
        error: why,
      });
      this.settle();
      return;
    }
    if (!this.snap.ready) {
      if (code === 4401) {
        setAuthed(false);
        this.dispose();
        return;
      }
      if (code === 1008 || code === 1011 || code === 4503) {
        this.settleInterrupted(ev?.reason || (code === 4503 ? "Server temporarily unavailable (503) — reconnecting…" : "Connection closed by server — reconnecting…"));
      } else {
        if (!this.opened) this.probeInitialClose();
        if (this.attempt >= 1 || (this.initialWaitAt > 0 && Date.now() - this.initialWaitAt >= HOLD_MS)) {
          this.settleInterrupted(this.opened ? "The conversation snapshot was interrupted — reconnecting…" : "Connection interrupted — reconnecting…");
        }
      }
    }
    if (this.snap.conn === "open") this.patch({ conn: "reconnecting" });
    // One that brought its snapshot whole and held as long as the first wait is was a connection, and what was lost is
    // the link: it's asked for again at once (W21-R02: that wait was half of a reconnect on a slow link). One cut
    // before its snapshot, or dropped sooner, waits as it did, so a server that drops them is asked no oftener.
    const held = this.held && Date.now() - this.wsAt >= (BACKOFF[0] ?? 250);
    this.retry(held ? 0 : undefined);
  }

  private retry(ms?: number) {
    if (!this.wanted || this.disposed) return;
    // Speculation never retries a missing/slow session in the background.
    if (this.speculation) {
      this.dispose();
      if (stores.get(this.id) === this) stores.delete(this.id);
      return;
    }
    window.clearTimeout(this.timer);
    const delay = ms ?? BACKOFF[Math.min(this.attempt, BACKOFF.length - 1)] ?? 4000;
    this.attempt += 1;
    this.timer = window.setTimeout(() => this.connect(), delay);
  }

  /**
   * Connect now, unless connected. `wake`: asked (the tab shown again, the network back): at once.
   * `fresh`: the server or the network is back, so even a socket that looks open goes again (it may
   * have died without saying so), each session at a moment of its own within its first backoff
   * ("full jitter": Brooker, "Exponential Backoff And Jitter", AWS Architecture Blog, 2015), as
   * every page's go at once. `event`: told the session is there (an event about it, which a turn
   * sends many of): news only to a store that took it as gone or not there yet, which goes at once;
   * any other waits out its backoff, a socket that just died not going again at each event.
   */
  private kick(how: "wake" | "fresh" | "event") {
    if (!this.wanted) return;
    if (this.speculation) return;
    const ws = this.ws;
    if (ws && ws.readyState === WebSocket.CONNECTING) return;
    if (ws && ws.readyState === WebSocket.OPEN && (how !== "fresh" || Date.now() - this.wsAt < 2000)) return;
    if (how === "event") {
      if (!this.ended && this.misses === 0) return;
      this.connect();
      return;
    }
    this.attempt = 0;
    if (how === "wake") {
      this.connect();
      return;
    }
    window.clearTimeout(this.timer);
    this.timer = window.setTimeout(() => this.connect(), Math.floor(Math.random() * (BACKOFF[0] ?? 250)));
  }

  private apply(u: SessionDown) {
    switch (u.t) {
      case "reply": {
        const r = this.replies.get(u.client);
        this.replies.delete(u.client);
        r?.(u.value);
        return;
      }
      case "error":
        this.patch({ error: u.error });
        return;
      case "ack":
        if (u.publication) {
          this.published(u.id, u.publication);
          return;
        }
        // Parked for its machine, which is away: it waits, asked again in a while.
        if (u.outcome === "parked") return this.later(u.id, "its machine is away, and it goes once that's back");
        // A message its inbox hasn't answered yet: asked again, its inbox answers a repeat if it took it.
        if (u.outcome === "pending") return this.later(u.id, "its inbox hasn't said it took it yet");
        // Its machine has it: a message shows as sent until the conversation shows it.
        this.took(u.id);
        if (this.asked.delete(u.id)) this.patch({ asked: [...this.asked.values()] });
        return;
      case "nack":
        if (u.id != null && ["mail_backpressure", "mail_capacity", "mail_unavailable"].includes(u.code)) {
          this.mailWaiting(u.id, u.code);
          return;
        }
        // Not this time (its machine away, its inbox full ...): it waits, and goes again.
        if (u.id != null && u.again) return this.later(u.id, u.why);
        // Its id was taken before, its inbox says: this page's own message got there (something of
        // it changed on the way since, such as a file whose upload left the server). It shows as
        // sent, never failed, so it's never sent again as a new message: a second prompt (CP-T3.2).
        if (u.id != null && u.code === "reused" && this.out.has(u.id)) {
          this.took(u.id);
          if (this.asked.delete(u.id)) this.patch({ asked: [...this.asked.values()] });
          return;
        }
        if (u.id != null && this.asked.has(u.id)) {
          this.refuse(u.id, u.code, u.why);
          this.patch({ asked: [...this.asked.values()], error: u.why });
        } else this.patch({ error: u.why });
        return;
      case "open":
      case "resumed":
        // What an open says of its window, taken with the snapshot it begins; a resume keeps what's held.
        this.windowed = u.t === "open" ? (u.window ?? null) : undefined;
        this.opened = true;
        this.ended = false;
        this.misses = 0;
        // Sent as the socket opens: the server's own snapshot, which it ends with "synced"; or
        // only what came after what's shown (resumed), taken in with it.
        {
          const revision = (u as { rev?: unknown }).rev;
          this.begin(u.info, this.frames === 1, u.t === "resumed", typeof revision === "number" ? revision : undefined);
        }
        if (this.snap.ready && this.snap.conn !== "open") this.patch({ conn: "open" });
        this.retryMail(true);
        return;
      case "mail_flow":
        this.mailFlow(u);
        return;
      case "synced": {
        // A window's first part shows at once where nothing is shown yet. Where a conversation is on the page (a viewer
        // that fell behind is sent a snapshot again), the part alone would take its place and the page shrink to it
        // until the rest came: there the part waits, and takes the place of what's shown together with its rest.
        const inc = this.incoming;
        if (inc?.history?.filling && !inc.resumed && this.snap.ready && this.snap.events.length > 0) {
          window.clearTimeout(this.hold);
          inc.parted = true;
          return;
        }
        this.commit();
        return;
      }
      case "earlier": {
        const inc = this.incoming;
        if (inc?.parted && inc.history?.cursor === u.cursor) {
          // The rest of the part that waited: the two are the window, and take the place of what's shown now.
          for (const e of u.events) if (!inc.byId.has(e.id)) inc.byId.set(e.id, e);
          inc.history = this.historyState({ ...u, before: u.before ?? inc.history.before });
          if (inc.floor !== null) inc.floor = u.before ?? inc.floor;
          inc.more = u.has_more;
          this.commit();
          return;
        }
        // It follows its snapshot's "synced"; one cut short is complete as far as it came.
        this.commit();
        this.takeEarlier(u);
        return;
      }
      case "closed":
      case "archived":
        if (!this.opened) {
          this.unknown();
          return;
        }
        this.commit();
        this.ended = true;
        this.patch({ conn: "gone", ready: true });
        this.fail(this.sending(true), ENDED, false, true);
        this.settle();
        return;
    }
    const inc = this.incoming;
    // The rest of a window comes before anything live (docs/wire.md, "A window in two parts"): something live first
    // means none is coming on this socket. What's before the part is then a page away, as before any window.
    if (!inc && this.snap.history?.filling) {
      this.snap = { ...this.snap, history: { ...this.snap.history, filling: false } };
      this.filledNow();
    }
    if (inc) {
      const revision = (u as { rev?: unknown }).rev;
      const laterState = (u.t === "state" || u.t === "state_patch") && inc.revision !== undefined && typeof revision === "number" && revision > inc.revision;
      // A snapshot holds nothing after its events but more events: anything else is live, so it's complete.
      if (!laterState && u.t !== "stream" && !(inc.events && u.t !== "events")) {
        this.gather(inc, u);
        return;
      }
      this.commit();
    }
    this.take(u);
    this.schedule();
  }

  private begin(info: AgentInfo | null, told: boolean, resumed = false, revision?: number) {
    window.clearTimeout(this.hold);
    this.cancelHistory();
    if (!resumed) {
      this.snapshotGeneration += 1;
      this.loadedHistory = false;
      this.pageThrough.clear();
    }
    // A resume adds to what's shown; a snapshot replaces it.
    const byId = resumed ? new Map(this.byId) : new Map<string, HEvent>();
    // A window begins where it says; a whole snapshot holds them all; a resume goes on from what's held.
    const w = resumed ? undefined : this.windowed;
    const floor = w === undefined ? (resumed ? this.floor : null) : (w?.before ?? null);
    const more = w === undefined ? (resumed ? this.snap.more : false) : (w?.more ?? false);
    this.windowed = undefined;
    const state = stateAtOpen(this.snap.state, info);
    this.incoming = {
      info,
      meta: this.snap.meta,
      state,
      changes: resumed ? this.snap.changes : null,
      files: null,
      byId,
      history: resumed ? this.snap.history : null,
      events: false,
      told,
      floor,
      more,
      resumed,
      revision,
    };
    // Owner lifecycle is control data: it must not wait behind pending detail/history.
    // The source snapshot's Info also fences a cached State's stale offline overlay below.
    if (info) this.patch({ info: share(this.snap.info, info), state });
    this.hold = window.setTimeout(() => {
      if (this.incoming?.history) {
        this.settleInterrupted("The conversation snapshot was interrupted; reconnecting.");
        this.connect();
      } else this.commit();
    }, HOLD_MS);
    this.wait();
  }

  private gather(inc: Incoming, u: SessionDown) {
    switch (u.t) {
      case "history":
        // Its window's first part (`part`, wire/ui.rs): the rest follows this snapshot.
        inc.history = this.historyState(u, u.part === true);
        break;
      case "reset":
        inc.byId.clear();
        break;
      case "meta":
        inc.meta = u.meta;
        break;
      case "state":
      case "state_patch":
        inc.state = stateAtOpen(u.t === "state" ? u.state : patched(inc.state, u), inc.info);
        if (!inc.state) break;
        inc.info = withState(inc.info, inc.state);
        break;
      case "changes":
        inc.changes = u.files;
        break;
      case "changes_patch":
        inc.changes = changesPatched(inc.changes, u);
        break;
      case "files":
        inc.files = withFiles(inc.files ?? [], u.files);
        break;
      case "events":
        inc.events = true;
        for (const e of u.events) {
          if (this.coveredByPage(e, this.pending?.rev)) continue;
          // Negotiated snapshots explicitly include sparse current-interaction context before
          // their contiguous suffix. Legacy windows still suppress gaps on resumed updates.
          if (!inc.history && inc.resumed && beforeWindow(inc.floor, inc.byId, e)) continue;
          inc.byId.set(e.id, e);
        }
        break;
    }
    this.wait();
  }

  /** Without "synced", the snapshot is taken as complete once its frames pause. */
  private wait() {
    window.clearTimeout(this.quiet);
    const inc = this.incoming;
    if (!inc || inc.told) return;
    this.quiet = window.setTimeout(() => this.commit(), inc.events ? QUIET_MS : QUIET_FIRST_MS);
  }

  /** The snapshot is complete: it replaces what's shown in one change. */
  private commit() {
    const inc = this.incoming;
    if (!inc) return;
    this.incoming = null;
    // A socket that brought its snapshot whole held: its backoff starts over. One that dies before
    // (or a server that keeps dropping it) waits longer each time, a snapshot each for the server.
    this.attempt = 0;
    this.initialWaitAt = 0;
    this.held = true;
    window.clearTimeout(this.quiet);
    window.clearTimeout(this.hold);
    const byId = new Map<string, HEvent>();
    for (const [id, e] of inc.byId) {
      const was = this.byId.get(id);
      byId.set(id, was ? share(was, e) : e);
    }
    this.byId = byId;
    this.bySeq = new Map([...byId.values()].map((e) => [e.seq, e.id]));
    this.reorder = true;
    // A snapshot (not a resume) is what's held now: the older pages taken before go with it, and the threads read.
    if (!inc.resumed) {
      this.paged = false;
      this.bodies.clear();
      this.threadReads.clear();
      this.snap = { ...this.snap, threads: {} };
    }
    this.floor = inc.floor;
    // What's shown goes as far as the open or resume said.
    if (this.pending) {
      this.born = this.pending.born;
      this.rev = this.pending.rev;
      this.pending = null;
    }
    const s = this.snap;
    this.snap = {
      ...s,
      // W21-R02: a completed speculative snapshot is readable, but its socket closes below.
      conn: this.speculation ? "reconnecting" : "open",
      info: share(s.info, inc.info),
      meta: share(s.meta, inc.meta),
      state: share(s.state, inc.state),
      ranFrom: inc.state?.turn_started ?? s.ranFrom,
      changes: share(s.changes, inc.changes),
      files: inc.files ? share(s.files, inc.files) : s.files,
      history: inc.history ? { ...inc.history, loading: false } : null,
      error: null,
      ready: true,
      more: inc.history?.hasMore ?? inc.more,
    };
    // Ready only with its events in order, so the first render has them all.
    this.snap = { ...this.snap, events: this.ordered() };
    this.known = true;
    this.arrived(this.byId.values());
    this.settle();
    this.schedule();
    if (this.speculation) {
      this.speculation.resolve(true);
      this.close();
    }
    // What's held is another snapshot's now: whoever waited for the last one's rest looks again.
    this.filledNow();
  }

  /** The server doesn't know the session right now: it restarted and the session's machine isn't back yet, or the session ended. */
  private unknown() {
    // Ended already: it stays so (and is looked for now and then).
    if (this.ended) return;
    this.misses += 1;
    if (this.misses === 1) this.missingSince = Date.now();
    const away = this.known ? Date.now() - this.missingSince < UNKNOWN_KNOWN_MS : this.misses < UNKNOWN_TRIES;
    if (away) {
      // Most likely back in a moment: what's shown stays (or the loader does), and it's tried again.
      if (this.snap.ready && this.snap.conn !== "reconnecting") this.patch({ conn: "reconnecting" });
      return;
    }
    // Taken as ended; still looked for now and then.
    this.ended = true;
    this.patch({ conn: "gone", ready: true });
    this.fail(this.sending(), ENDED);
    this.settle();
  }

  private take(u: SessionDown) {
    switch (u.t) {
      case "changes":
        this.snap = { ...this.snap, changes: share(this.snap.changes, u.files) };
        break;
      case "changes_patch":
        this.snap = { ...this.snap, changes: changesPatched(this.snap.changes, u) };
        break;
      case "files":
        this.snap = { ...this.snap, files: withFiles(this.snap.files, u.files) };
        break;
      case "state":
      case "state_patch": {
        const now = u.t === "state" ? u.state : patched(this.snap.state, u);
        const state = share<State | null>(this.snap.state, now) ?? now;
        // A stop asked of a turn holds while one runs; once none does, it's done with.
        const stopAsked = state.status === "running" || state.status === "waiting" ? this.snap.stopAsked : null;
        this.snap = { ...this.snap, state, info: withState(this.snap.info, state), stopAsked, ranFrom: state.turn_started ?? this.snap.ranFrom };
        this.retryMail();
        break;
      }
      case "meta":
        this.snap = { ...this.snap, meta: share(this.snap.meta, u.meta) };
        break;
      case "events":
        for (const e of u.events) {
          if (!this.snap.history && beforeWindow(this.floor, this.byId, e)) continue;
          if (this.coveredByPage(e, u.rev)) continue;
          this.historyChanged(e);
          // A runner can replace an id at the same sequence after changing course. Its old id
          // is deleted canonically, and the in-flight page's sequence guard keeps it deleted.
          const displaced = this.bySeq.get(e.seq);
          if (displaced && displaced !== e.id) {
            this.byId.delete(displaced);
            this.reorder = true;
          }
          const was = this.byId.get(e.id);
          if (was && heldOf(e)) this.bodies.delete(e.id);
          if (was && was.seq !== e.seq) this.bySeq.delete(was.seq);
          this.bySeq.set(e.seq, e.id);
          if (!was) {
            this.grew = true;
            this.fresh.push(e.id);
            this.byId.set(e.id, e);
            continue;
          }
          const now = share(was, e);
          if (now === was) continue;
          this.byId.set(e.id, now);
          this.touched.add(e.id);
        }
        break;
      case "stream": {
        const e = this.byId.get(u.id);
        if (e && (e.kind === "assistant" || e.kind === "thinking")) {
          if (this.coveredByPage(e, u.rev)) break;
          const now = { ...e, text: e.text + u.text };
          this.byId.set(u.id, now);
          this.historyChanged(now);
          this.touched.add(u.id);
        }
        break;
      }
      case "reset":
        // Only ever the start of a snapshot (after "open"); taken as one all the same.
        this.begin(this.snap.info, false);
        break;
    }
    if (u.t === "events") this.arrived(u.events);
    else if (u.t === "state" || u.t === "state_patch") this.arrived([]);
  }

  /* -------------------------------------------------------------- what's on its way from here */

  /** A message that went: shown as sending until the session has it (sent again, the same one, in its place and with its time). */
  private track(c: Extract<Command, { type: "send" }>) {
    if (this.shows(c.id)) return;
    const at = this.out.get(c.id)?.o.at ?? Date.now();
    const o: Outgoing = { id: c.id, text: c.text, attachments: (c.attachments ?? []).map((a) => a.name), reply_to: c.reply_to, task: c.task, mode: c.mode, at, state: "sending" };
    this.out.set(c.id, { o, c });
    this.outChanged();
  }

  /** Whether the session shows message `id`: in its conversation, or waiting in its queue or a subagent's. */
  private shows(id: string): boolean {
    if (shownIds(this.snap.state).has(id)) return true;
    if (this.byId.get(id)?.kind === "user") return true;
    for (const e of this.byId.values()) if (e.kind === "user" && e.client_id === id) return true;
    return false;
  }

  /** Lets go of the messages sent from here that the session shows now: among `events` (those that came; all of them, after a snapshot), or in its queues. */
  private arrived(events: Iterable<HEvent>) {
    if (this.out.size === 0 && this.originals().length === 0) return;
    const before = this.out.size;
    const present = new Set<string>();
    for (const e of events) {
      if (e.kind !== "user") continue;
      present.add(e.id);
      if (e.client_id) present.add(e.client_id);
      this.out.delete(e.id);
      if (e.client_id) this.out.delete(e.client_id);
    }
    for (const id of shownIds(this.snap.state)) present.add(id);
    for (const id of present) {
      this.clearRetryTimer(id);
      this.mailInFlight.delete(id);
      this.out.delete(id);
      this.asked.delete(id);
    }
    const settled = this.originals()
      .filter((message) => present.has(message.id))
      .map((message) => message.id);
    if (settled.length) this.saveMail(useHeld.getState().settled(this.id, ...settled));
    this.snap = { ...this.snap, asked: [...this.asked.values()] };
    if (this.out.size !== before) this.outChanged();
  }

  /** The messages still on their way: not taken by their machine yet (`includeRetained` for terminal close/4403/4404). */
  private sending(includeRetained = false): string[] {
    return [...this.out.values()].filter((m) => m.o.state === "sending" || m.o.state === "waiting" || (includeRetained && m.o.state === "retained")).map((m) => m.o.id);
  }

  /** Message `id`'s machine has it (its inbox took it, or its runner did): it shows as sent until the conversation shows it. */
  private took(id: string) {
    this.clearRetryTimer(id);
    this.mailInFlight.delete(id);
    const m = this.out.get(id);
    if (!m || m.o.state === "sent") return;
    this.saveMail(useHeld.getState().settled(this.id, id));
    this.out.set(id, { ...m, o: { ...m.o, state: "sent", why: undefined } });
    this.outChanged();
  }

  /** Messages `ids` didn't get there, `why` (one its machine took did, whatever's said after); `fresh`: refused for good ({@link Outgoing.fresh}). */
  private fail(ids: string[], why: string, fresh = false, terminal = false) {
    let changed = false;
    for (const id of ids) {
      this.clearRetryTimer(id);
      this.mailInFlight.delete(id);
      const m = this.out.get(id);
      if (!m || m.o.state === "sent") continue;
      const original = this.originals().find((message) => message.id === id);
      // The server holds what it gave a receipt for (its history keeps every original): this
      // browser's copy goes. One it never took stays here, the sender's to send again.
      if (original) this.saveMail(m.publication ? useHeld.getState().settled(this.id, id) : useHeld.getState().hold(this.id, { ...original, custody: "failed", why }));
      if (m.publication && !fresh && !terminal) {
        this.out.set(id, { ...m, o: { ...m.o, state: "retained", why: "Queued in Kiln; it goes once the agent's machine is back" } });
        changed = true;
        continue;
      }
      this.out.set(id, { ...m, o: { ...m.o, state: "failed", why, fresh } });
      changed = true;
    }
    if (changed) this.outChanged();
  }

  /** Settles a subscribed store whose pending `POST /api/harness/agents` failed or was held before any WS opened so `ready()` never strands Suspense. */
  abortPendingStart() {
    if (!this.wanted || this.ws || this.disposed) return;
    if (!this.snap.ready) {
      this.ended = true;
      this.patch({ conn: "gone", ready: true });
      this.settle();
    }
  }

  /** What's shown of the messages on their way changed. */
  private outChanged() {
    this.snap = { ...this.snap, outgoing: Array.from(this.out.values(), (m) => m.o) };
    this.schedule();
  }

  private settle() {
    const w = this.waiting;
    this.waiting = null;
    w?.resolve();
  }

  /** Older events staged by `takeHistory` / `takeEarlier` for O(K log K + N) prepend instead of O(N log N) full re-sort. */
  private prepended: HEvent[] = [];

  /**
   * The events in timeline order: the same array while they are, and the same objects. What's new
   * almost always comes after the last one, and joins at the end as it is (sorting thousands of
   * events for each new one stalled long conversations); older history pages prepend without a full
   * re-sort; only an out-of-order insertion sorts them all.
   */
  private ordered(): HEvent[] {
    const was = this.snap.events;
    if (this.grew && !this.reorder) {
      const add = this.fresh.map((id) => this.byId.get(id)).filter((e): e is HEvent => e !== undefined);
      add.sort((a, b) => a.seq - b.seq);
      const last = was.length ? (was[was.length - 1]?.seq ?? -Infinity) : -Infinity;
      if ((add[0]?.seq ?? Infinity) > last) {
        const next = was.slice();
        for (const id of this.touched) {
          const i = this.pos.get(id);
          const e = this.byId.get(id);
          if (i !== undefined && e) next[i] = e;
        }
        for (const e of add) {
          this.pos.set(e.id, next.length);
          next.push(e);
        }
        this.grew = false;
        this.fresh = [];
        this.touched.clear();
        return next;
      }
    }
    if (this.reorder && !this.grew && this.prepended.length > 0 && was.length > 0) {
      const pre = this.prepended.filter((e) => this.byId.get(e.id) === e);
      pre.sort((a, b) => a.seq - b.seq);
      const firstSeq = was[0]?.seq ?? Infinity;
      const lastPre = pre[pre.length - 1]?.seq ?? -Infinity;
      if (pre.length > 0 && lastPre < firstSeq && pre.length + was.length === this.byId.size) {
        const next = pre.concat(was);
        for (const id of this.touched) {
          const i = this.pos.get(id);
          const e = this.byId.get(id);
          if (i !== undefined && e) next[i + pre.length] = e;
        }
        this.reorder = false;
        this.prepended = [];
        this.touched.clear();
        this.pos = new Map(next.map((e, i) => [e.id, i]));
        return next;
      }
    }
    if (this.reorder || this.grew) {
      const next = [...this.byId.values()].sort((a, b) => a.seq - b.seq);
      this.reorder = false;
      this.grew = false;
      this.fresh = [];
      this.prepended = [];
      this.touched.clear();
      const out = next.length === was.length && next.every((e, i) => e === was[i]) ? was : next;
      this.pos = new Map(out.map((e, i) => [e.id, i]));
      return out;
    }
    if (this.touched.size === 0) return was;
    const next = was.slice();
    for (const id of this.touched) {
      const i = this.pos.get(id);
      const e = this.byId.get(id);
      if (i !== undefined && e) next[i] = e;
    }
    this.touched.clear();
    return next;
  }

  private patch(p: Partial<Snapshot>) {
    this.snap = { ...this.snap, ...p };
    this.schedule();
  }

  private schedule() {
    this.dirty = true;
    if (this.raf) return;
    this.raf = requestAnimationFrame(() => {
      this.raf = 0;
      this.flush();
    });
  }

  private flush() {
    if (!this.dirty) return;
    this.dirty = false;
    let events = this.ordered();
    // User-requested pages stay in this canonical store until it is retired; no background
    // history is acquired (a window's rest is its window, `takeEarlier`). Eviction on idle/auth still retires the whole store as before.
    if (!this.paged && !this.loadedHistory && events.length > MAX_EVENTS + MAX_EVENTS / 4) {
      for (const e of events.slice(0, -MAX_EVENTS)) {
        this.byId.delete(e.id);
        this.bySeq.delete(e.seq);
        this.pageThrough.delete(e.id);
      }
      events = events.slice(-MAX_EVENTS);
      if (this.snap.history && events[0]) {
        this.cancelHistory();
        this.snap = { ...this.snap, history: { ...this.snap.history, before: events[0].seq, hasMore: true, loading: false } };
      }
      this.pos = new Map(events.map((e, i) => [e.id, i]));
      // A window goes on from its oldest held: what's before it is a page away.
      if (this.floor !== null && events[0]) {
        this.floor = events[0].seq;
        this.snap = { ...this.snap, more: true };
      }
    }
    if (events !== this.snap.events) this.snap = { ...this.snap, events };
    this.listeners.forEach((l) => l());
  }
}

/**
 * Whether event `e` is from before a window that begins at `floor` and isn't among `held`: it comes
 * with its page, not alone above a gap (docs/wire.md, "Windows").
 */
export const beforeWindow = (floor: number | null, held: ReadonlyMap<string, HEvent>, e: HEvent): boolean => floor !== null && e.seq < floor && !held.has(e.id);

const stores = new Map<string, SessionStore>();
// A page's navigation readies its store itself from here on (session-socket.ts).
storesHere(readySession);
let currentMailScope = mailScope();
onMailScopeChange(() => {
  const next = mailScope();
  if (currentMailScope !== null && currentMailScope !== next) {
    sessionEpoch += 1;
    const previous = [...stores.values()];
    stores.clear();
    previous.forEach((store) => store.dispose());
  }
  currentMailScope = next;
});

/** Drops the conversations left longest ago beyond the few kept. */
function prune() {
  const idle = [...stores.values()].filter((s) => s.idle()).sort((a, b) => b.idleSince - a.idleSince);
  for (const s of idle.slice(KEEP)) stores.delete(s.id);
}

function getSessionStore(id: string): SessionStore {
  let s = stores.get(id);
  if (!s) {
    s = new SessionStore(id);
    stores.set(id, s);
  }
  return s;
}

/** Session IDs whose `POST /api/harness/agents` is still in flight; suppresses premature WS opens (and 250ms closed-backoff) until POST registers the session. */
const pendingStarts = new Set<string>();

export function markStartPending(ids: readonly string[]) {
  for (const id of ids) pendingStarts.add(id);
}

export function isStartPending(id: string): boolean {
  return pendingStarts.has(id);
}

export function clearStartPending(ids: readonly string[], wake = true) {
  for (const id of ids) {
    pendingStarts.delete(id);
    const store = stores.get(id);
    if (!store) continue;
    if (wake) store.wake();
    else store.abortPendingStart();
  }
}

export function sessionStore(id: string): SessionStore {
  const store = getSessionStore(id);
  // Acquisition itself is foreground intent: rendering can suspend before ready()/subscribe().
  store.promote();
  return store;
}

/** Session `id`'s store held until its first snapshot is in, or `signal` says its page was left: what opening its page reads first. */
export function readySession(id: string, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.resolve();
  const store = sessionStore(id);
  return new Promise<void>((resolve) => {
    const release = store.subscribe(() => {});
    let released = false;
    const stop = () => {
      if (released) return;
      released = true;
      release();
      signal?.removeEventListener("abort", stop);
      resolve();
    };
    signal?.addEventListener("abort", stop, { once: true });
    void store.ready().then(stop, stop);
  });
}

export function prefetchSession(id: string, budget: number): SessionPrefetchLease | null {
  return getSessionStore(id).prefetch(budget);
}

// W21-R02: private snapshots and command retries do not cross an authentication boundary.
onAuthChange((authed) => {
  if (authed) return;
  sessionEpoch += 1;
  const old = [...stores.values()];
  stores.clear();
  old.forEach((store) => store.dispose());
});

// Back at once when the tab is shown again or the network returns, not at the next try.
if (typeof window !== "undefined") {
  const wake = () => stores.forEach((s) => s.wake());
  window.addEventListener("online", wake);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) wake();
  });
}

/**
 * A part of an agent's live session; re-renders only when that part changes. `pick` returns a part
 * as it is (`s => s.state`) or a plain value (`s => s.state?.status`), never a new object.
 */
export function useSession<T>(store: SessionStore, pick: (s: Snapshot) => T): T {
  return React.useSyncExternalStore(
    store.subscribe,
    () => pick(store.get()),
    () => pick(store.get()),
  );
}

/** How long a stop has to take before it can be forced. */
export const FORCE_STOP_AFTER_MS = 8000;

/** When a stop was asked of the turn under way (ms), or null. */
export function useStopAt(store: SessionStore): number | null {
  return useSession(store, (s) => (s.stopAsked && s.stopAsked.turn === s.state?.turn_started ? s.stopAsked.at : null));
}

/** Waits (Suspense) until the session's first snapshot is in. */
export function useSessionReady(store: SessionStore) {
  // Read on every render (settled once it's in), as React expects of what a render suspended on.
  useSession(store, (s) => s.ready);
  React.use(store.ready());
}
