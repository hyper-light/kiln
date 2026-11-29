/**
 * The server data more than one page shows, read through Suspense (lib/resource.ts) under one key
 * each, so a page that comes back is there at once and every page shows the same thing. Each one
 * stays live: events the server sends are applied in place (cheaper than reading it all again),
 * and a slow poll and every reconnection read it again in case one was missed.
 *
 * A section that reads several of them `warm`s them all first, so they load at once.
 */
import * as React from "react";
import { create } from "zustand";
import { api } from "@/api/client";
import { events, useServerEvents } from "@/api/events";
import { isWaitingAgent, listAgentFamily, listAgents, listed, listWaiting } from "@/api/agents-list";
import type { AgentInfo } from "@/api/wire";
import type { Agent, AiSession, HostSample, LeanAgent, MetricsHistory, Overview, Repo, Run, ServerEvent, TerminalSessionInfo, UpdateJob, UpdatesOverview } from "@/api/types";
import { change, loaded, preload, recent, useSuspenseResource, type ResourceOptions, type ResourceFetcher } from "./resource";

/** What a key loads, and how. */
export interface Res<T> {
  key: string;
  fetch: ResourceFetcher<T>;
  opts?: ResourceOptions<T>;
}

/** Start loading these now, without waiting (a section's keys, before it reads the first). */
export function warm(...list: Res<unknown>[]) {
  for (const r of list) preload(r.key, r.fetch, r.opts);
}

/** Settles once one has its first data: a route's loader, so its page shows no fallback. */
export function ready<T>(r: Res<T>) {
  return loaded(r.key, r.fetch, r.opts);
}

/** Read one (suspends until its first data is in). */
export function useRes<T>(r: Res<T>) {
  return useSuspenseResource(r.key, r.fetch, r.opts);
}

/** Merge or insert an entity into a list by key. */
export function upsert<T>(list: T[] | undefined, item: T, key: (t: T) => string, prepend = true): T[] {
  const arr = list ?? [];
  const k = key(item);
  const i = arr.findIndex((x) => key(x) === k);
  if (i === -1) return prepend ? [item, ...arr] : [...arr, item];
  const copy = arr.slice();
  copy[i] = item;
  return copy;
}

/** Name → label, for the machines that have one. */
export type Labels = Readonly<Record<string, string>>;

/**
 * The names people see for the machines kiln knows by their machine id (docs/machines.md): name →
 * label, from every load of the agents and from their events. Kept outside any page (as
 * `useUpdateJobs` is), so words made outside a component (`labelOf`) can say a machine's label,
 * where all they have is its name.
 */
export const useMachineLabels = create<Labels>(() => ({}));
events.on(["agent"], (ev) => {
  // A machine renamed: its event carries it whole, its label too.
  noteLabels([ev.agent]);
});

/** Keeps the labels of the agents that have one; the labels change (and what shows them re-renders) only when one did. */
export function noteLabels(agents: readonly { name: string; label?: string | null }[]) {
  const was = useMachineLabels.getState();
  let now: Record<string, string> | null = null;
  for (const a of agents) {
    if (!a.label || labelOf(a.name, now ?? was) === a.label) continue;
    now ??= { ...was };
    now[a.name] = a.label;
  }
  if (now) useMachineLabels.setState(now, true);
}

/** The name people see for machine `name`: its label, or (one known by its name, or not known here yet) the name itself. */
export function labelOf(name: string, labels: Labels = useMachineLabels.getState()): string {
  return (Object.hasOwn(labels, name) ? labels[name] : undefined) ?? name;
}

/**
 * Words a machine wrote naming another by the id kiln knows it by ("Moved here from <id>": a runner
 * has only the ids): each runner's id in them, the name it's shown by now (docs/machines.md). Other
 * ids (a session's, a plan's) have no label, and stay.
 */
export function withLabels(text: string, labels: Labels = useMachineLabels.getState()): string {
  return text.replace(/\b[0-9a-f]{32}\b/g, (id) => labelOf(id, labels));
}

/** Machines' names in the order people read them: by the names they're shown by. */
export const byLabel =
  (labels: Labels = useMachineLabels.getState()) =>
  (a: string, b: string): number =>
    labelOf(a, labels).localeCompare(labelOf(b, labels));

/** The name people see for a machine (an agent, or reach's runner): its label, else its name. Its `name` stays its key. */
export const shownName = (m: { name: string; label?: string | null }): string => m.label || m.name;

/**
 * The labels, for a component that shows machines by name only: it re-renders as they come. They
 * come with the agents, loaded here when no page has loaded them yet.
 */
export function useLabels(): Labels {
  warm(agentsRes);
  return useMachineLabels();
}

/** The agents as `read` lists them, their labels noted on the way (`labelOf`). */
const agentsNoted =
  <A extends LeanAgent>(read: (signal?: AbortSignal) => Promise<A[]>) =>
  (signal?: AbortSignal) =>
    read(signal).then((list) => {
      noteLabels(list);
      return list;
    });

export const overviewRes: Res<Overview> = { key: "overview", fetch: (s) => api.overview(s), opts: { pollMs: 30_000 } };
/** The machines that have joined, lean (W21-R02): what the pages that list them by name and what they're doing read. */
export const agentsRes: Res<LeanAgent[]> = { key: "agents", fetch: agentsNoted(api.agents), opts: { pollMs: 30_000 } };
/** The machines that have joined, each with all its facts: the Runners page, which shows each one's hardware. */
export const agentsWholeRes: Res<Agent[]> = { key: "agents/whole", fetch: agentsNoted(api.agentsWhole), opts: { pollMs: 30_000 } };
export const historyRes: Res<MetricsHistory> = { key: "metrics/history", fetch: (s) => api.metricsHistory(undefined, s), opts: { pollMs: 120_000 } };
export const reposRes: Res<Repo[]> = { key: "repos", fetch: (s) => api.repos(s), opts: { pollMs: 30_000 } };
export const recentRunsRes = (limit: number): Res<Run[]> => ({ key: `runs/recent/${limit}`, fetch: (s) => api.runs({ limit }, s), opts: { pollMs: 60_000 } });

/** The overview: counts, the queue, the server's subsystems and its latest sample. */
export function useOverview() {
  const ov = useRes(overviewRes);
  useServerEvents(["queue", "sample"], (ev) => {
    // `queue` also says where a land queue's entry is: the counts are the scheduler's.
    if (ev.type === "queue" && "queued" in ev) ov.setData((d) => ({ ...d, queue: { queued: ev.queued, running: ev.running } }));
    else if (ev.type === "sample" && ev.agent === "server") ov.setData((d) => ({ ...d, system: { ...d.system, sample: ev.sample } }));
  });
  return ov;
}

/**
 * Coalesce staggered multi-runner host telemetry samples into at most one React state update per
 * second: matches `resource.ts`'s `EVENT_GAP_MS` (1,000 ms event-driven UI cadence) and is 1/5th
 * of the 5 s per-host sampling interval (`HISTORY_CAP`: 720 samples/hr at 5 s).
 */
const SAMPLE_BATCH_MS = 1_000;

const noopSnapshot = () => 0;
const identity = <T>(value: T): T => value;

/**
 * Subscribe a batched `agent`/`sample` listener to a machine-list resource. Clears any queued
 * stale sample when a newer full `agent` event arrives for that machine, writes through `change`
 * so sign-out clearing never passes `undefined`, and cancels any pending timer on teardown.
 */
export function bindMachinesLive<A extends LeanAgent>(key: string, as: (whole: Agent) => A, apply: (fn: (prev: A[]) => A[]) => void = (fn) => change<A[]>(key, fn)): () => void {
  let pending = new Map<string, HostSample>();
  let timer: number | null = null;
  const off = events.on(["agent", "sample"], (ev) => {
    if (ev.type === "agent") {
      pending.delete(ev.agent.name);
      apply((l) => upsert<A>(l, as(ev.agent), (a) => a.name, false));
    } else if (ev.type === "sample" && ev.agent !== "server") {
      pending.set(ev.agent, ev.sample);
      if (timer === null) {
        timer = window.setTimeout(() => {
          timer = null;
          if (pending.size === 0) return;
          const batch = pending;
          pending = new Map();
          apply((l) => {
            let changed = false;
            const next = l.map((a) => {
              const s = batch.get(a.name);
              if (!s) return a;
              changed = true;
              return { ...a, sample: s };
            });
            return changed ? next : l;
          });
        }, SAMPLE_BATCH_MS);
      }
    }
  });
  return () => {
    off();
    if (timer !== null) {
      window.clearTimeout(timer);
      timer = null;
    }
    pending.clear();
  };
}

/** The machines `res` lists as their events change them: an `agent` event carries its machine whole, which `as` takes as one of the list's. */
function useMachinesLive<A extends LeanAgent>(res: Res<A[]>, as: (whole: Agent) => A) {
  const agents = useRes(res);
  const subscribe = React.useCallback(() => bindMachinesLive(res.key, as), [res.key, as]);
  React.useSyncExternalStore(subscribe, noopSnapshot, noopSnapshot);
  return agents;
}

/** Every machine that has joined (Kubernetes job pods included: callers leave them out), lean ([`agentsRes`]). */
export const useAgentsLive = () => useMachinesLive(agentsRes, identity);

/** Every machine that has joined, each with all its facts ([`agentsWholeRes`]): the Runners page. */
export const useAgentsWholeLive = () => useMachinesLive(agentsWholeRes, identity);

/** Samples kept per machine (the last hour at 5 s is 720). */
const HISTORY_CAP = 800;

/**
 * Subscribe a batched `sample` listener to `historyRes`, applying via `change` so sign-out
 * clearing never throws or resurrects cleared state, and cancelling pending timers on teardown.
 */
export function bindMetricsHistory(apply: (fn: (prev: MetricsHistory) => MetricsHistory) => void = (fn) => change<MetricsHistory>(historyRes.key, fn)): () => void {
  let pending = new Map<string, HostSample[]>();
  let timer: number | null = null;
  const off = events.on(["sample"], (ev) => {
    const list = pending.get(ev.agent);
    if (list) list.push(ev.sample);
    else pending.set(ev.agent, [ev.sample]);
    if (timer === null) {
      timer = window.setTimeout(() => {
        timer = null;
        if (pending.size === 0) return;
        const batch = pending;
        pending = new Map();
        apply((h) => {
          const next: MetricsHistory = { ...h };
          for (const [agent, samples] of batch) {
            next[agent] = [...(next[agent] ?? []), ...samples].slice(-HISTORY_CAP);
          }
          return next;
        });
      }, SAMPLE_BATCH_MS);
    }
  });
  return () => {
    off();
    if (timer !== null) {
      window.clearTimeout(timer);
      timer = null;
    }
    pending.clear();
  };
}

/** Every machine's last hour of samples (the server's under "server"), growing as they arrive. */
export function useMetricsHistory() {
  const hist = useRes(historyRes);
  const subscribe = React.useCallback(() => bindMetricsHistory(), []);
  React.useSyncExternalStore(subscribe, noopSnapshot, noopSnapshot);
  return hist;
}

/** The newest `limit` runs, newest first, kept current by run events. */
export function useRecentRuns(limit: number) {
  const runs = useRes(recentRunsRes(limit));
  useServerEvents(["run"], (ev) => {
    runs.setData((list) =>
      upsert<Run>(list, ev.run, (r) => r.id)
        .sort((a, b) => b.created_at - a.created_at)
        .slice(0, limit),
    );
  });
  return runs;
}

/** The repositories kiln builds. */
export function useRepos() {
  return useRes(reposRes);
}

/** The last `n` samples of a machine. */
export function lastSamples(h: MetricsHistory, name: string, n: number): HostSample[] {
  const all = h[name] ?? [];
  return all.length > n ? all.slice(-n) : all;
}

/** System → Updates: the server's build, each runner's, the binaries handed out. */
export const updatesRes: Res<UpdatesOverview> = { key: "updates", fetch: (s) => api.updates(s), opts: { pollMs: 30_000, on: ["updates"] } };

/** The fuller of two snapshots of one job (events and refetches can cross). */
export function fuller(a: UpdateJob | undefined, b: UpdateJob): UpdateJob {
  if (!a) return b;
  const rank = (j: UpdateJob) => (j.state === "running" ? 0 : 1) * 1e6 + j.log.length;
  return rank(b) >= rank(a) ? b : a;
}

/**
 * Upgrades as they go (their output, their end), from `update_job` events: kept outside any page,
 * so a page opened mid-upgrade shows all of it, and its output doesn't make every page read
 * System → Updates again.
 */
export const useUpdateJobs = create<Record<string, UpdateJob>>(() => ({}));
events.on(["update_job"], (ev) => {
  useUpdateJobs.setState((m) => ({ ...m, [ev.job.id]: fuller(m[ev.job.id], ev.job) }), true);
});

/** Upgrade jobs: the overview's and the live ones merged, newest first. */
export function mergeJobs(data: UpdatesOverview, live: Record<string, UpdateJob>): UpdateJob[] {
  const all: Record<string, UpdateJob> = { ...live };
  for (const j of data.jobs) all[j.id] = fuller(all[j.id], j);
  return Object.values(all).sort((a, b) => b.started_at - a.started_at);
}

/** A topology change can bring in relatives outside this compact result. Re-read its authoritative family in that case. */
export function familyAgentsWith(id: string, list: AgentInfo[], events: readonly ServerEvent[]): AgentInfo[] | undefined {
  const members = new Map(list.map((a) => [a.id, a]));
  const parent = members.get(id)?.parent;
  const updates: ServerEvent[] = [];
  for (const event of events) {
    if (event.type === "harness_closed") {
      if (members.has(event.id) || event.id === id) return undefined;
    } else if (event.type === "harness") {
      const next = event.info;
      const previous = members.get(next.id);
      if (previous) {
        if (previous.parent !== next.parent || !listed(next)) return undefined;
        updates.push(event);
      } else if (next.id === id || next.id === parent || (next.parent && (next.parent === id || (next.parent !== parent && members.has(next.parent))))) {
        return undefined;
      }
    } else {
      return undefined;
    }
  }
  return updates.length ? agentsWith(list, updates) : list;
}

/** Only the agents currently showing shell-level cards (approvals, held goals, stops, usage limits). */
export const harnessWaitingRes: Res<AgentInfo[]> = {
  key: "harness/waiting",
  fetch: (signal) => {
    const kept = recent<AgentInfo[]>("harness/sessions", 5_000) ?? recent<AgentInfo[]>("harness/agents", 5_000);
    return kept ? Promise.resolve(kept.filter(isWaitingAgent)) : listWaiting(signal);
  },
  opts: {
    on: ["harness", "harness_closed"],
    applyMany: (list, evs) => agentsWith(list, evs, isWaitingAgent),
  },
};

/** One session, its immediate parent, and its descendants, kept live without fetching all 10k sessions. */
export const harnessFamilyRes = (id: string): Res<AgentInfo[]> => ({
  key: `harness/family/${id}`,
  fetch: (signal) => listAgentFamily(id, signal),
  opts: {
    on: ["harness", "harness_closed"],
    applyMany: (list, evs) => familyAgentsWith(id, list, evs),
  },
});

/** The agents kiln runs (an older server without them: none), as their events change them. */
export const harnessSessionsRes: Res<AgentInfo[]> = {
  key: "harness/sessions",
  fetch: (signal) => {
    const kept = recent<AgentInfo[]>("harness/agents", 5_000);
    return kept
      ? Promise.resolve(kept)
      : listAgents(signal).catch((error: unknown) => {
          if (signal.aborted) throw error;
          return [];
        });
  },
  // Each event carries the agent's whole entry (or says it closed): applied, the list isn't loaded again.
  opts: {
    on: ["harness", "harness_closed"],
    applyMany: agentsWith,
  },
};

/**
 * The agents `list` with what `events` say of them, in the order they came: each agent's newest
 * entry in its place (one that isn't listed, or closed, gone), new ones after the rest in the order
 * they first came. One pass over the list whatever the events (W26-R15): applied one by one, a burst
 * of E events to N agents looked each up among the N and copied the list E times. An agent no event
 * names keeps its very entry, and a list no event changes is the list itself.
 */
export function agentsWith(list: AgentInfo[], events: readonly ServerEvent[], include: (a: AgentInfo) => boolean = listed): AgentInfo[] | undefined {
  // Each agent's last word: its entry, or null once it's gone.
  const news = new Map<string, AgentInfo | null>();
  for (const ev of events) {
    if (ev.type === "harness") news.set(ev.info.id, listed(ev.info) && include(ev.info) ? ev.info : null);
    else if (ev.type === "harness_closed") news.set(ev.id, null);
    else return undefined;
  }
  if (news.size === 0) return list;
  let changed = false;
  const next: AgentInfo[] = [];
  for (const a of list) {
    if (!news.has(a.id)) {
      next.push(a);
      continue;
    }
    const now = news.get(a.id);
    news.delete(a.id);
    if (now) next.push(now);
    if (now !== a) changed = true;
  }
  for (const now of news.values())
    if (now) {
      next.push(now);
      changed = true;
    }
  return changed ? next : list;
}

/** The terminal sessions the server keeps (any device can attach to them). */
export const terminalSessionsRes: Res<TerminalSessionInfo[]> = { key: "terminal/sessions", fetch: (s) => api.terminalSessions(s).catch(() => []), opts: { on: ["terminals"] } };

/** The AI sessions the machines report (in kiln's terminals or not). */
export const aiSessionsRes: Res<AiSession[]> = { key: "ai-sessions", fetch: (s) => api.aiSessions(s).catch(() => []), opts: { on: ["ai_sessions"] } };
