/**
 * Views over an agent's timeline: turns made of steps (not one row per tool call), the cumulative
 * changeset, the commands it ran. Pure functions of the event list, memoized by the caller.
 */
import { useState } from "react";
import type { FileDiff, FilePlace, HEvent, HeldLines, Task, ToolCall, ToolKind } from "@/api/harness";
import { isShowPage } from "./page-of";
import { isShowLive } from "./live-of";

export type ToolEvent = Extract<HEvent, { kind: "tool" }>;

/** A run of related tool calls shown as one line ("Read 6 files", "Edited 3 files +42 −7"). */
export interface Step {
  type: "step";
  key: string;
  group: StepGroup;
  calls: ToolEvent[];
}

export type StepGroup = "explore" | "edit" | "shell" | "web" | "agent" | "plan" | "ask" | "tool";

export type Item =
  | Step
  /** A page the agent showed (`show_page`): the page itself, not a row of a step. */
  | { type: "page"; key: string; event: ToolEvent }
  /** A page streamed live from the agent's machine (`show_live`). */
  | { type: "live"; key: string; event: ToolEvent }
  | { type: "note"; key: string; event: Extract<HEvent, { kind: "assistant" }> }
  | { type: "thought"; key: string; event: Extract<HEvent, { kind: "thinking" }>; more?: Extract<HEvent, { kind: "thinking" }>[] }
  /** `repeats`: the same notice said again right after itself, shown once with a count. */
  | { type: "notice"; key: string; event: Extract<HEvent, { kind: "notice" }>; repeats?: number }
  /** A compaction's marker: the boundary where its conversation was summarized. */
  | { type: "compaction"; key: string; event: Extract<HEvent, { kind: "notice" }> };

export interface Turn {
  key: string;
  /** What the person asked (null for what happened before the first message). */
  prompt: Extract<HEvent, { kind: "user" }> | null;
  items: Item[];
  /** The agent's last words in the turn: its answer. */
  outcome: Extract<HEvent, { kind: "assistant" }> | null;
  started: number;
  ended: number | null;
  /** The harness that answered (a conversation switched between harnesses keeps who said what). */
  by?: string;
  /** Not a turn: the line where the conversation went on in another harness, on another machine, or with another setting its harness starts with. */
  divider?: Extract<HEvent, { kind: "notice" }>;
  /**
   * A turn kiln began only to have the agent pass a person's message on to one of its subagents:
   * drawn as nothing, the message being in that subagent's thread. One where the agent also did its
   * own work shows that work.
   */
  relay?: boolean;
  /** Its events the conversation doesn't show: what kiln wrote the agent to pass a message on, and the agent's call that did. */
  hidden?: string[];
}

/** What kiln writes an agent so it passes a person's message on to its subagent: `kiln-relay-` then that message's id (harness/subagent.rs `RELAY_ID`). */
const RELAY_ID = "kiln-relay-";
const isRelay = (e: HEvent): e is Extract<HEvent, { kind: "user" }> => e.kind === "user" && !!e.client_id?.startsWith(RELAY_ID);

/**
 * What agents say to each other, and kiln's news to an agent of the agents and runs it started:
 * `from-agent-` and `news-` ids (harness/queued.rs `FROM_AGENT`, `NEWS`). Internal: the
 * conversation shows what the agent did with them, not the messages.
 */
const INTERNAL_IDS = ["from-agent-", "news-"];
export const isInternal = (id: string | undefined): boolean => !!id && INTERNAL_IDS.some((p) => id.startsWith(p));

/** The subagent a relay is for, as kiln names it to the agent ("… (agent id a575), …": `subagent::relay_words`). */
const relayFor = (e: Extract<HEvent, { kind: "user" }>): string | null => /\(agent id ([^)\s]+)\)/.exec(e.text)?.[1] ?? null;

/**
 * Whether `e` is the agent passing a message on to its subagent `to` (null: to any), as each
 * harness does it, and as kiln follows it there (`relaying` in harness/claude.rs, `relayed` in
 * codex.rs): Claude Code's SendMessage; Codex's agent tools (send_input, send_message,
 * followup_task), or its v2 interaction.
 */
function passesOn(e: HEvent, to: string | null): boolean {
  if (e.kind !== "tool") return false;
  const input = e.input && typeof e.input === "object" && !Array.isArray(e.input) ? e.input : {};
  const codex =
    (e.name === "collabAgentToolCall" && (input.tool === "sendInput" || input.tool === "sendMessage" || input.tool === "followupTask")) ||
    (e.name === "subAgentActivity" && input.kind === "interacted");
  const target = e.name === "SendMessage" ? (typeof input.to === "string" ? input.to : "") : codex ? (e.task ?? "") : null;
  return target !== null && (to === null || target === to || target.includes(to));
}

/** The notice kiln puts where a conversation went on in another harness, on another machine, or with another setting its harness starts with (`harness-switch:` ids). */
const switchOf = (e: HEvent): Extract<HEvent, { kind: "notice" }> | null => (e.kind === "notice" && e.id.startsWith("harness-switch:") ? e : null);

/** A compaction's marker (`compaction:` ids), or what kiln said of one before it had them. */
export const isCompaction = (e: Extract<HEvent, { kind: "notice" }>): boolean => e.id.startsWith("compaction:") || /^Conversation compacted\b/.test(e.text);

const GROUP: Record<ToolKind, StepGroup> = {
  read: "explore",
  search: "explore",
  edit: "edit",
  shell: "shell",
  web: "web",
  agent: "agent",
  todo: "plan",
  plan: "plan",
  question: "ask",
  skill: "tool",
  mcp: "tool",
  other: "tool",
};

/** Kinds where consecutive calls read as one step. */
const MERGES: Partial<Record<StepGroup, boolean>> = { explore: true, edit: true, shell: true, web: true, tool: true, plan: true };

/**
 * The main thread's timeline as turns of steps. Subagent events (`parent` set) stay with their task.
 * `openLast`: the last turn is still going, so it has no answer yet (its latest note stays where it
 * is instead of jumping to the answer slot and back as the turn goes on).
 */
export function turnsOf(events: HEvent[], parent?: string, openLast = false, thread?: string): Turn[] {
  return turnsFrom(null, events, parent, openLast, thread).turns;
}

/** Turns worked out from `events` (for `parent`, `openLast`), and where in `events` each began. */
export interface TurnsMemo {
  events: HEvent[];
  parent: string | undefined;
  thread: string | undefined;
  openLast: boolean;
  turns: Turn[];
  starts: number[];
}

/**
 * `turnsOf`, from what was worked out before (`was`): the turns before the one the first changed
 * event is in (and the one before it, whose end and answer the next can change) are kept as they
 * were, and only the rest is read again. A conversation streaming into its last turn costs that
 * turn, not the thousands of events before it.
 */
export function turnsFrom(was: TurnsMemo | null, events: HEvent[], parent?: string, openLast = false, thread?: string): TurnsMemo {
  let from = 0;
  if (was && was.parent === parent && was.thread === thread) {
    if (was.events === events && was.openLast === openLast) return was;
    let k = 0;
    const n = Math.min(events.length, was.events.length);
    while (k < n && events[k] === was.events[k]) k++;
    // W21-R02: a streamed leaf changes its containing row, not every row of a long turn.
    // Anything that can change grouping or thread/relay boundaries takes the ordinary path.
    const leaf = replaceLastLeaf(was, events, k, openLast);
    if (leaf) return leaf;
    if (k === events.length && k === was.events.length) {
      if (was.openLast === openLast) return was;
      // Only whether the last turn goes on changed: that turn is worked out again.
      k = was.starts.at(-1) ?? 0;
    }
    // The turn event `k` is in, and the one before it.
    let t = was.starts.length - 1;
    while (t >= 0 && was.starts[t]! > k) t--;
    from = Math.max(0, t - 1);
  }
  const turns = was && from > 0 ? was.turns.slice(0, from) : [];
  const starts = was && from > 0 ? was.starts.slice(0, from) : [];
  readTurns(events, was && from > 0 ? (was.starts[from] ?? events.length) : 0, parent, thread, turns, starts);
  // The last assistant note of a finished turn, if nothing but thoughts follow it, is its answer.
  for (let ti = from; ti < turns.length; ti++) {
    const t = turns[ti]!;
    if (openLast && ti === turns.length - 1) break;
    if (t.divider) continue;
    for (let i = t.items.length - 1; i >= 0; i--) {
      const it = t.items[i];
      if (!it || it.type === "thought" || it.type === "notice" || it.type === "compaction") continue;
      if (it.type === "note" && !it.event.streaming) {
        t.outcome = it.event;
        t.items.splice(i, 1);
      }
      break;
    }
  }
  return { events, parent, thread, openLast, turns, starts };
}

/** A conservative immutable replacement; the full derivation remains the oracle and fallback. */
function replaceLastLeaf(was: TurnsMemo, events: HEvent[], changed: number, openLast: boolean): TurnsMemo | null {
  if (was.openLast !== openLast || events.length !== was.events.length || changed !== events.length - 1) return null;
  const before = was.events[changed];
  const after = events[changed];
  const turn = was.turns.at(-1);
  if (
    !before ||
    !after ||
    !turn ||
    turn.divider ||
    turn.relay ||
    before.kind !== after.kind ||
    before.id !== after.id ||
    before.at !== after.at ||
    before.by !== after.by ||
    before.parent !== after.parent
  )
    return null;
  let next: Turn;
  if (before.kind === "assistant" && after.kind === "assistant") {
    // Finishing a note can move it into the answer slot. Keep that boundary on the full path.
    if (!openLast && Boolean(before.streaming) !== Boolean(after.streaming)) return null;
    if (turn.outcome === before) next = { ...turn, outcome: after };
    else {
      const item = turn.items.at(-1);
      if (item?.type !== "note" || item.event !== before) return null;
      next = { ...turn, items: [...turn.items.slice(0, -1), { ...item, event: after }] };
    }
  } else if (before.kind === "user" && after.kind === "user" && turn.prompt === before && !isRelay(after)) next = { ...turn, prompt: after };
  else if (before.kind === "tool" && after.kind === "tool") {
    const item = turn.items.at(-1);
    // Relays and page/live tools have structural semantics beyond replacing a call's result.
    if (
      item?.type !== "step" ||
      item.calls.at(-1) !== before ||
      before.tool !== after.tool ||
      before.name !== after.name ||
      before.task !== after.task ||
      ["SendMessage", "collabAgentToolCall", "subAgentActivity"].includes(before.name) ||
      isShowPage(after) ||
      isShowLive(after)
    )
      return null;
    next = { ...turn, items: [...turn.items.slice(0, -1), { ...item, calls: [...item.calls.slice(0, -1), after] }] };
  } else return null;
  return { ...was, events, turns: [...was.turns.slice(0, -1), next] };
}

/**
 * The turns of `events` from index `at` (where a turn begins) on, onto `turns`, with where each begins onto `starts`.
 * `thread`: a Codex child's thread, whose own events (`child:<thread>:…`) are its whatever call they hang from.
 */
function readTurns(events: HEvent[], at: number, parent: string | undefined, thread: string | undefined, turns: Turn[], starts: number[]) {
  const own = thread ? `child:${thread}:` : null;
  // In the main thread, kiln's relays of a person's messages to subagents aren't the conversation's.
  const main = parent === undefined && !thread;
  // The subagents each turn has yet to pass a relay's message on to, in the order kiln asked; and
  // those it has (Codex says so again in an interaction of its own, which is the relay's too).
  const relayTo = new Map<Turn, (string | null)[]>();
  const relayed = new Map<Turn, Set<string>>();
  // The last of this thread's events read: whether the agent had answered (it was idle) or was at work.
  let prev: HEvent | null = null;
  let cur: Turn | null = null;
  let i = at;
  const open = (prompt: Turn["prompt"], at: number, key: string) => {
    cur = { key, prompt, items: [], outcome: null, started: at, ended: null };
    turns.push(cur);
    starts.push(i);
    return cur;
  };
  for (; i < events.length; i++) {
    const e = events[i]!;
    if ((e.parent ?? undefined) !== parent && !(own && e.id.startsWith(own))) continue;
    const before = prev;
    prev = e;
    if (e.kind === "user") {
      if (main && isRelay(e)) {
        const steered = cur !== null && !(before?.kind === "assistant" && !before.streaming);
        // Steered into the agent's work (a harness takes it after a tool's result), it's no turn of
        // its own; after the agent answered, it is one, drawn as nothing while all the agent does in
        // it is pass the message on.
        let t: Turn;
        if (steered) t = cur as unknown as Turn;
        else {
          if (cur) (cur as Turn).ended = e.at;
          t = open(null, e.at, e.id);
          t.relay = true;
        }
        t.hidden = [...(t.hidden ?? []), e.id];
        relayTo.set(t, [...(relayTo.get(t) ?? []), relayFor(e)]);
        continue;
      }
      // Another agent's message (its id says so, or its origin: the opening prompt of an agent
      // another agent started), or kiln's news: steered into the agent's work, part of that turn;
      // after the agent answered, a turn of the agent's with no prompt shown.
      if (isInternal(e.client_id) || e.origin === "agent") {
        const steered = cur !== null && !(before?.kind === "assistant" && !before.streaming);
        let t: Turn;
        if (steered) t = cur as unknown as Turn;
        else {
          if (cur) (cur as Turn).ended = e.at;
          t = open(null, e.at, e.id);
        }
        t.hidden = [...(t.hidden ?? []), e.id];
        continue;
      }
      if (cur) (cur as Turn).ended = e.at;
      open(e, e.at, e.id);
      continue;
    }
    // A switch to another harness is a line between turns, not part of the one before it.
    const divider = switchOf(e);
    if (divider) {
      turns.push({ key: e.id, prompt: null, items: [], outcome: null, started: e.at, ended: null, divider });
      starts.push(i);
      cur = null;
      continue;
    }
    const t: Turn = cur ?? open(null, e.at, `start-${e.id}`);
    t.ended = e.at;
    // The call passing a relay's message on is kiln's, not the agent's work: one for each relay.
    const waiting = relayTo.get(t);
    const which = waiting?.findIndex((to) => passesOn(e, to)) ?? -1;
    const echo = e.kind === "tool" && e.name === "subAgentActivity" && !!e.task && !!relayed.get(t)?.has(e.task);
    if ((waiting && which >= 0) || echo) {
      if (waiting && which >= 0) waiting.splice(which, 1);
      if (e.kind === "tool" && e.task) relayed.set(t, (relayed.get(t) ?? new Set()).add(e.task));
      t.hidden?.push(e.id);
      continue;
    }
    if (e.by && !t.by && e.kind !== "notice") t.by = e.by;
    // Its own work in a relay's turn: the turn shows, its words with it.
    if (t.relay && e.kind !== "assistant" && e.kind !== "thinking") t.relay = false;
    if (e.kind === "tool" && isShowPage(e)) {
      t.items.push({ type: "page", key: e.id, event: e });
    } else if (e.kind === "tool" && isShowLive(e)) {
      t.items.push({ type: "live", key: e.id, event: e });
    } else if (e.kind === "tool") {
      const g = GROUP[e.tool] ?? "tool";
      const last = t.items.at(-1);
      if (last && last.type === "step" && last.group === g && MERGES[g]) last.calls.push(e);
      else t.items.push({ type: "step", key: e.id, group: g, calls: [e] });
    } else if (e.kind === "assistant") {
      t.items.push({ type: "note", key: e.id, event: e });
    } else if (e.kind === "thinking") {
      // A run of thoughts is one row.
      const last = t.items.at(-1);
      if (last && last.type === "thought" && !last.event.streaming && !e.redacted) (last.more ??= []).push(e);
      else t.items.push({ type: "thought", key: e.id, event: e });
    } else if (isCompaction(e)) {
      t.items.push({ type: "compaction", key: e.id, event: e });
    } else {
      const last = t.items.at(-1);
      if (last && last.type === "notice" && last.event.level === e.level && last.event.text === e.text) last.repeats = (last.repeats ?? 1) + 1;
      else t.items.push({ type: "notice", key: e.id, event: e });
    }
  }
}

/** The events an item shows. */
const idsOf = (it: Item): string[] => (it.type === "step" ? it.calls.map((c) => c.id) : it.type === "thought" ? [it.event.id, ...(it.more ?? []).map((m) => m.id)] : [it.event.id]);

/** The main thread's events that kiln's relays put there and the conversation doesn't show (`Turn.relay`, `Turn.hidden`): what finding in it leaves out. */
export function relayHidden(events: HEvent[]): Set<string> {
  const turns: Turn[] = [];
  readTurns(events, 0, undefined, undefined, turns, []);
  const out = new Set<string>();
  for (const t of turns) {
    for (const id of t.hidden ?? []) out.add(id);
    if (t.relay) for (const it of t.items) for (const id of idsOf(it)) out.add(id);
  }
  return out;
}

const sameList = <T>(a: readonly T[] | undefined, b: readonly T[] | undefined) => (a ?? []).length === (b ?? []).length && (a ?? []).every((x, i) => x === b?.[i]);

/** Whether two items show the same events (the session keeps an event's object while it doesn't change). */
function sameItem(a: Item, b: Item): boolean {
  if (a.type !== b.type || a.key !== b.key) return false;
  if (a.type === "step") return b.type === "step" && a.group === b.group && sameList(a.calls, b.calls);
  if (a.type === "thought") return b.type === "thought" && a.event === b.event && sameList(a.more, b.more);
  if (a.type === "notice") return b.type === "notice" && a.event === b.event && (a.repeats ?? 1) === (b.repeats ?? 1);
  return "event" in b && a.event === b.event;
}

/**
 * `next` with every turn and item that shows what it showed before kept as the object it was
 * (`kept`: the last turns, by key; updated here), so a conversation that grows renders only what
 * changed.
 */
export function shareTurns(kept: Map<string, Turn>, next: Turn[]): Turn[] {
  const out = next.map((t) => {
    const was = kept.get(t.key);
    if (!was || was === t) return t;
    const before = new Map(was.items.map((it) => [it.key, it]));
    const items = t.items.map((it) => {
      const b = before.get(it.key);
      return b && sameItem(b, it) ? b : it;
    });
    const same = was.prompt === t.prompt && was.outcome === t.outcome && was.started === t.started && was.ended === t.ended && sameList(was.items, items);
    return same && was.by === t.by && was.divider === t.divider && was.relay === t.relay && sameList(was.hidden, t.hidden) ? was : { ...t, items };
  });
  kept.clear();
  for (const t of out) kept.set(t.key, t);
  return out;
}

export function diffStats(diffs: (Pick<FileDiff, "hunks"> & Partial<HeldLines>)[] | undefined): { add: number; del: number } {
  let add = 0;
  let del = 0;
  for (const d of diffs ?? []) {
    // A lean call's diff (docs/wire.md, "Windows"): its lines held back, their counts said.
    if (d.hunks.length === 0 && (d.add !== undefined || d.del !== undefined)) {
      add += d.add ?? 0;
      del += d.del ?? 0;
      continue;
    }
    for (const h of d.hunks)
      for (const l of h.lines) {
        if (l.startsWith("+")) add++;
        else if (l.startsWith("-")) del++;
      }
  }
  return { add, del };
}

export interface ChangedFile {
  path: string;
  /** Its working tree's top, `path` being relative to it (the server's changeset). */
  tree?: string;
  created: boolean;
  deleted?: boolean;
  truncated?: boolean;
  add: number;
  del: number;
  /** Every edit to the file, in order, with the call that made it (one cumulative diff, call null, from the server). */
  edits: { call: ToolEvent | null; diff: FileDiff }[];
  /** Who changed it, in the order they first did: `main` (the agent itself) or a subagent run by its spawning call's id. */
  by?: string[];
  /** Whose it is; none (an older runner) is this project's. */
  place?: FilePlace;
  /** Unix ms of its last change (the server's). */
  at?: number;
}

/** Everything the agent changed (or proposed and was refused), file by file. */
export function changesetOf(events: HEvent[]): ChangedFile[] {
  const files = new Map<string, ChangedFile>();
  for (const e of events) {
    if (e.kind !== "tool" || e.tool !== "edit" || e.status === "denied") continue;
    for (const d of e.diffs ?? []) {
      let f = files.get(d.path);
      if (!f) {
        f = { path: d.path, created: Boolean(d.created), add: 0, del: 0, edits: [] };
        files.set(d.path, f);
      }
      const s = diffStats([d]);
      f.add += s.add;
      f.del += s.del;
      f.edits.push({ call: e, diff: d });
    }
  }
  return [...files.values()].sort((a, b) => a.path.localeCompare(b.path));
}

/** The main agent's commands; child work stays in its own thread. */
export function runsOf(events: HEvent[]): ToolEvent[] {
  return events.filter((e): e is ToolEvent => !e.parent && e.kind === "tool" && e.tool === "shell");
}

/** The main agent's edits (or proposals); its children's edits stay with them. */
export function editsOf(events: HEvent[]): ToolEvent[] {
  return events.filter((e): e is ToolEvent => !e.parent && e.kind === "tool" && e.tool === "edit");
}

/**
 * `list`, or the list last returned here while it holds the same items: what's worked out from it
 * (and what shows it) stays as it was while the rest of the conversation streams.
 */
export function useSameList<T>(list: T[]): T[] {
  const [kept] = useState(() => ({ list }));
  if (kept.list !== list && (kept.list.length !== list.length || kept.list.some((x, i) => x !== list[i]))) kept.list = list;
  return kept.list;
}

/** What a group of calls did, in a few words. */
export function stepSummary(group: StepGroup, calls: ToolCall[]): string {
  const n = calls.length;
  const plural = (k: number, one: string, many = `${one}s`) => `${k} ${k === 1 ? one : many}`;
  switch (group) {
    case "explore": {
      const reads = calls.filter((c) => c.tool === "read").length;
      const searches = n - reads;
      const parts = [];
      if (reads) parts.push(`read ${plural(reads, "file")}`);
      if (searches) parts.push(`searched ${plural(searches, "time")}`);
      const s = parts.join(", ");
      return s.charAt(0).toUpperCase() + s.slice(1);
    }
    case "edit": {
      const files = new Set(calls.flatMap((c) => (c.diffs ?? []).map((d) => d.path)));
      return `Edited ${plural(files.size || n, "file")}`;
    }
    case "shell":
      return n === 1 ? "Ran a command" : `Ran ${n} commands`;
    case "web":
      return n === 1 ? "Looked something up" : `Looked up ${n} things`;
    case "agent": {
      const call = calls[0];
      const input = call?.input as { kind?: string; tool?: string } | undefined;
      if (call?.name === "subAgentActivity") {
        switch (input?.kind) {
          case "started":
            return "Started a subagent";
          case "interacted":
            return "Subagent interaction";
          case "interrupted":
            return "Interrupted a subagent";
          case "completed":
            return "Subagent finished";
          default:
            return "Subagent activity";
        }
      }
      if (call?.name === "collabAgentToolCall") {
        switch (input?.tool) {
          case "spawnAgent":
            return "Started a subagent";
          case "sendInput":
          case "sendMessage":
            return "Sent a message to a subagent";
          case "followupTask":
            return "Assigned follow-up work";
          case "resumeAgent":
            return "Resumed a subagent";
          case "interruptAgent":
            return "Interrupted a subagent";
          case "wait":
            return "Waited for subagents";
          case "closeAgent":
            return "Closed a subagent";
          case "listAgents":
            return "Checked subagents";
          default:
            return "Subagent activity";
        }
      }
      return "Started a subagent";
    }
    case "plan":
      return calls.some((c) => c.tool === "plan") ? "Proposed a plan" : "Updated the plan";
    case "ask":
      return "Asked you";
    default: {
      const servers = [...new Set(calls.map((c) => c.server).filter(Boolean))];
      const skills = [...new Set(calls.map((c) => c.skill).filter(Boolean))];
      if (skills.length && skills.length === calls.length) return skills.length === 1 ? `Used the ${skills[0]} skill` : `Used ${skills.length} skills`;
      if (servers.length === 1 && calls.every((c) => c.server)) return n === 1 ? `Used ${servers[0]}` : `Used ${servers[0]} ${n} times`;
      return n === 1 ? `Used ${calls[0]?.tool_short ?? calls[0]?.name ?? "a tool"}` : `Used ${n} tools`;
    }
  }
}

/** The worst status among calls (for the step's dot). */
export function stepStatus(calls: ToolCall[]): ToolCall["status"] {
  const order: ToolCall["status"][] = ["error", "denied", "pending", "running", "cancelled", "done"];
  for (const s of order) if (calls.some((c) => c.status === s)) return s;
  return "done";
}

/** A collaboration call can address an existing child or report several children at once. */
export function taskOfCall(call: Pick<ToolCall, "task" | "tool_id"> | undefined, tasks: Task[]): Task | undefined {
  if (!call) return undefined;
  return tasks.find((task) => task.id === call.task) ?? tasks.find((task) => task.tool_id === call.tool_id);
}

/** Pausing for an approval does not finish a child's turn or its elapsed time. */
export function taskLive(task: Pick<Task, "status">): boolean {
  return task.status === "running" || task.status === "pending" || task.status === "paused";
}

/** A child has its own lifecycle; a successful spawn does not mean its work succeeded. */
export function taskDot(task: Task): string {
  switch (task.status) {
    case "completed":
      return "succeeded";
    case "failed":
      return "failed";
    case "running":
      return "running";
    case "pending":
      return "queued";
    case "paused":
      return "pending";
    case "stopped":
    case "killed":
    case "cancelled":
      return "cancelled";
    default:
      return "unknown";
  }
}

/** Older snapshots report zero duration even when they include a task's end time. */
export function taskDuration(task: Task): number | undefined {
  return task.duration_ms || (task.ended !== undefined ? Math.max(0, task.ended - task.started) : undefined);
}

export function tildify(path: string): string {
  return path.replace(/^\/(?:home|Users)\/[^/]+(?=\/|$)/, "~");
}

/** A path relative to the agent's folder when it is inside it. */
export function relPath(path: string, cwd: string): string {
  if (cwd && path.startsWith(`${cwd}/`)) return path.slice(cwd.length + 1);
  return tildify(path);
}

export function duration(ms: number): string {
  if (ms < 1000) return `${Math.max(0, Math.round(ms))}ms`;
  const s = ms / 1000;
  if (s < 60) return `${s < 10 ? s.toFixed(1) : Math.round(s)}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${Math.round(s % 60)}s`;
  return `${Math.floor(m / 60)}h ${m % 60}m`;
}

export function money(usd: number): string {
  if (!usd) return "$0";
  return usd < 0.01 ? "<$0.01" : usd < 10 ? `$${usd.toFixed(2)}` : `$${Math.round(usd)}`;
}

/**
 * What a harness's cost figure is: Claude Code and Codex report their own estimate at API list
 * prices. On a subscription nobody is billed that; on an API key it's an estimate of the bill.
 */
export function costText(usd: number, plan?: string | null): { text: string; title: string } {
  const m = money(usd);
  const p = (plan ?? "").toLowerCase();
  if (/api|bedrock|vertex|foundry|azure/.test(p)) return { text: `≈${m} est.`, title: "The agent's own estimate of the cost at API list prices." };
  if (p && !/signed out|unknown/.test(p))
    return { text: `≈${m} API value`, title: `The agent's estimate at API list prices. Your ${plan} plan isn't billed per token; its limits are under Tools → Usage.` };
  return { text: `≈${m}`, title: "The agent's own estimate at API list prices." };
}

/** "claude-opus-5-5[1m]" → "Opus 5.5 (1M)", "claude-opus-4-6-thinking" → "Opus 4.6 (Thinking)", "claude-sonnet-5" → "Sonnet 5"; anything else is shown as it is. */
export function modelLabel(id: string): string {
  const m = id.match(/^claude-(opus|sonnet|haiku|fable)-(\d+)(?:-(\d{1,2}))?(?:-\d{8})?(-thinking)?(\[1m\])?$/i);
  if (m) {
    return `${m[1]!.charAt(0).toUpperCase()}${m[1]!.slice(1).toLowerCase()} ${m[2]}${m[3] ? `.${m[3]}` : ""}${m[4] ? " (Thinking)" : ""}${m[5] ? " (1M)" : ""}`;
  }
  const alias = id.match(/^(opus|sonnet|haiku|fable|default)(\[1m\])?$/i);
  if (alias) return `${alias[1]!.charAt(0).toUpperCase()}${alias[1]!.slice(1).toLowerCase()}${alias[2] ? " (1M)" : ""}`;
  return id;
}

export function tokens(n: number | undefined): string {
  if (!n) return "0";
  return n < 1000 ? String(n) : n < 1_000_000 ? `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)}k` : `${(n / 1_000_000).toFixed(1)}M`;
}

/** Markdown as one line of plain text (card previews). */
export function plain(md: string): string {
  return md
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/(^|\s)[*_]([^*_\s][^*_]*)[*_]/g, "$1$2")
    .replace(/^\s*(#{1,6}|[-*]|\d+[.)])\s+/gm, "")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
}

type Labelled = { name: string; kind_name: string; title?: string; goal?: string };

/** Whether a person (or a launch) gave the agent a name of its own, not just its harness's. */
export function hasOwnName(a: Pick<Labelled, "name" | "kind_name">): boolean {
  const n = a.name.trim();
  return n !== "" && n.toLowerCase() !== a.kind_name.trim().toLowerCase();
}

/**
 * What an agent is called: the name it was given; else its conversation's own title; else the
 * first line of what it was first asked; else its harness ("Claude Code"). Agents nobody named
 * still read apart.
 */
export function agentLabel(a: Labelled): string {
  if (hasOwnName(a)) return a.name.trim();
  const title = a.title?.trim();
  if (title) return title;
  const first = (a.goal ?? "")
    .split("\n")
    .map((l) => l.trim())
    .find(Boolean);
  return first || a.name || a.kind_name;
}
