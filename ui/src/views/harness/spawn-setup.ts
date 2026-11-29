/**
 * Starting an agent, decided: the harnesses your machines have, where the one picked runs, its
 * folder, its permissions, model, effort and speed, and the spec that starts it. Pure, so Mission
 * control's composer (new-agent.tsx) and its tests share one reading.
 */
import type { ControlOption, KindInfo, ModeOption, PastSession, Spec } from "@/api/harness";
import type { LeanAgent, ReachRunner } from "@/api/types";
import { labelOf, shownName } from "@/lib/data";

/** Each harness's own permission modes, as its agents' pages name them (claude.rs and codex.rs `modes`), for runners that don't report them (what the machine reports wins). */
const MODES: Record<string, ModeOption[]> = {
  claude: [
    { id: "default", label: "Ask", description: "Ask before edits and commands" },
    { id: "acceptEdits", label: "Accept edits", description: "Edit files without asking; ask before commands" },
    { id: "plan", label: "Plan", description: "Read and plan only; change nothing" },
    { id: "auto", label: "Auto", description: "A classifier approves safe actions; risky ones still ask" },
    { id: "dontAsk", label: "Allowed only", description: "Never asks: refuses anything not already allowed" },
    { id: "bypassPermissions", label: "Bypass", description: "Skips every permission check", dangerous: true },
  ],
  codex: [
    { id: "auto", label: "Auto", description: "Works in its folder; asks before going beyond it" },
    { id: "read-only", label: "Read only", description: "Reads and plans; asks before any change" },
    { id: "untrusted", label: "Ask", description: "Asks before running anything it does not trust" },
    { id: "full-access", label: "Full access", description: "No sandbox, never asks", dangerous: true },
  ],
};
export const modesFor = (k: KindInfo | undefined): ModeOption[] => k?.modes ?? MODES[k?.id ?? ""] ?? [];

/** Every harness any machine has, once each: those installed somewhere first. */
export function harnessesOf(byTarget: Record<string, KindInfo[]>): KindInfo[] {
  const m = new Map<string, KindInfo>();
  for (const ks of Object.values(byTarget))
    for (const k of ks) {
      const cur = m.get(k.id);
      m.set(k.id, cur ? { ...cur, available: cur.available || k.available, verified: cur.verified || k.verified } : k);
    }
  return [...m.values()].sort((a, b) => Number(b.available) - Number(a.available));
}

/** The harness wanted, unless no machine has it: then the first one that some machine has. */
export function kindOf(all: KindInfo[], wanted: string): string {
  const installed = all.filter((k) => k.available);
  return installed.length > 0 && !installed.some((k) => k.id === wanted) ? (installed[0]?.id ?? wanted) : wanted;
}

/** The machines that run any harness, in the order they're listed. */
export const machinesWithAny = (byTarget: Record<string, KindInfo[]>): string[] =>
  Object.entries(byTarget)
    .filter(([, ks]) => ks.some((x) => x.available))
    .map(([t]) => t);

/**
 * The harness on a machine, with its models: the machine's own list, else (no session of it has
 * listed them there yet) the list another machine has for it, so its models can be chosen before.
 */
export function onMachine(byTarget: Record<string, KindInfo[]>, target: string, kind: string): KindInfo | undefined {
  const k = byTarget[target]?.find((x) => x.id === kind);
  if (!k || (k.models?.length ?? 0) > 0) return k;
  const elsewhere = Object.values(byTarget)
    .map((ks) => ks.find((x) => x.id === kind)?.models ?? [])
    .find((ms) => ms.length > 0);
  return elsewhere ? { ...k, models: elsewhere } : k;
}

/** The machines that have harness `kind`. */
export const machinesWith = (byTarget: Record<string, KindInfo[]>, kind: string): string[] =>
  Object.entries(byTarget)
    .filter(([, ks]) => ks.some((x) => x.id === kind && x.available))
    .map(([t]) => t);

/** The first of `wanted` (picked, handed over, used last) that has the harness, else the first that does. */
export const targetOf = (where: string[], wanted: (string | null | undefined)[]): string => wanted.find((t): t is string => Boolean(t) && where.includes(t ?? "")) ?? where[0] ?? "";

/** A machine as the composer's slot says it, short: the name it's shown by without its domain, and its host's when that's another ("kiln-a094a12d (fedora-2)"). */
export function shortMachineLabel(target: string, machines: LeanAgent[]): string {
  if (target === "local") return "kiln server";
  const n = target.replace(/^agent:/, "");
  const first = (s: string) => s.split(".")[0] || s;
  const m = machines.find((x) => x.name === n);
  const shown = m ? shownName(m) : labelOf(n);
  return m?.hostname && first(m.hostname).toLowerCase() !== first(shown).toLowerCase() ? `${first(shown)} (${first(m.hostname)})` : first(shown);
}

/** A machine as people know it: the kiln server, or the name it's shown by (with its hostname when that differs). */
export function machineLabel(target: string, machines: LeanAgent[]): string {
  if (target === "local") return "kiln server";
  const n = target.replace(/^agent:/, "");
  const m = machines.find((x) => x.name === n);
  const shown = m ? shownName(m) : labelOf(n);
  return m?.hostname && m.hostname !== shown ? `${shown} (${m.hostname})` : shown;
}

/**
 * The permissions a new agent starts in: a mode that turns checks off only as confirmed for this
 * start (`unchecked`, never remembered); a remembered or handed-over one if it's safe; else the
 * harness's default; else its first safe one.
 */
export function modeOf(modes: ModeOption[], { unchecked, remembered, fallback }: { unchecked: string; remembered?: string; fallback?: string }): string {
  if (unchecked && modes.some((m) => m.id === unchecked)) return unchecked;
  const safe = (id: string | undefined): id is string => Boolean(id) && modes.some((m) => m.id === id && !m.dangerous);
  if (safe(remembered)) return remembered;
  if (safe(fallback)) return fallback;
  return modes.find((m) => !m.dangerous)?.id ?? "";
}

/** A permission mode as chosen: its id, and the harness whose id it is. */
export interface Chosen {
  kind: string;
  id: string;
}

/**
 * How much each harness's modes let the agent do by itself, as a switch to another harness carries
 * them (handoff.rs `latitude`; Devin's and Antigravity's as lineage.rs `level` places them): 0 reads
 * only, 1 asks, 2 edits files without asking, 3 goes ahead with what's safe, 4 skips every check.
 */
const LATITUDE: Record<string, Record<string, number>> = {
  claude: { plan: 0, dontAsk: 0, default: 1, acceptEdits: 2, auto: 3, bypassPermissions: 4 },
  codex: { "read-only": 0, untrusted: 1, auto: 2, "full-access": 4 },
  devin: { plan: 0, ask: 1, "accept-edits": 2, smart: 3, bypass: 4 },
  antigravity: { plan: 0, default: 1, "accept-edits": 2, auto: 3, "kiln-bypass": 4 },
};
/** Claude Code's and Codex's mode at each latitude, as kiln names it (handoff.rs `mode_at`); another harness's is the first it offers there. */
const AT: Record<string, string[]> = {
  claude: ["plan", "default", "acceptEdits", "auto", "bypassPermissions"],
  codex: ["read-only", "untrusted", "auto", "auto", "full-access"],
};

/**
 * The mode harness `to` starts in for `mode` of harness `from`, of those it offers, as an agent's
 * switch carries it (handoff.rs `mode_for`): the same one in the same harness; else the same
 * latitude, never more, skipping every check only from a mode that already did, and the next one
 * down where it has none there. A mode kiln doesn't know asks. "": none that low (its own default).
 */
export function carryMode(from: string, mode: string, to: string, offered: string[]): string {
  if (from === to && offered.includes(mode)) return mode;
  const named = AT[to];
  for (let l = LATITUDE[from]?.[mode] ?? 1; l >= 0; l--) {
    const at = named ? named[l] : offered.find((m) => LATITUDE[to]?.[m] === l);
    if (at && offered.includes(at)) return at;
    if (l <= 1) break;
  }
  return "";
}

/** Effort levels by rank, lowest first (handoff.rs `effort_rank`). */
const EFFORT_RANKS = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/**
 * The level of `levels` for effort `effort`, as an agent's switch carries it (handoff.rs
 * `effort_for`): the same one where it's there, else the nearest by rank (the lower of two as
 * near). "": none, the model's own.
 */
export function carryEffort(effort: string, levels: string[]): string {
  if (!effort || levels.includes(effort)) return effort;
  const want = EFFORT_RANKS.indexOf(effort);
  if (want < 0) return "";
  let best = { level: "", far: Infinity, rank: Infinity };
  for (const level of levels) {
    const rank = EFFORT_RANKS.indexOf(level);
    const far = Math.abs(rank - want);
    if (rank >= 0 && (far < best.far || (far === best.far && rank < best.rank))) best = { level, far, rank };
  }
  return best.level;
}

/** The model chosen, if the harness on that machine offers it (else none: the harness's own), and the one the line shows. */
export function modelOf(k: KindInfo | undefined, chosen: string): { chosen: string; shown: string } {
  const models = k?.models ?? [];
  const ok = models.some((m) => m.id === chosen) ? chosen : "";
  return { chosen: ok, shown: ok || models.find((m) => m.default)?.id || models[0]?.id || "" };
}

/** Claude Code's fast mode (claude.rs `fast_speed`). */
const CLAUDE_FAST: ControlOption = { id: "fast", label: "Fast", description: "Up to 2.5x faster, at a higher price per token" };

/**
 * The speeds past standard the model runs at; with none chosen, its default model's (as the line
 * shows it). A machine whose runner lists no model's speeds (before they came with its models) is
 * taken to give Claude Code's Opus models fast mode, as their agents' pages show it.
 */
export function speedsFor(k: KindInfo | undefined, model: string): ControlOption[] {
  const models = k?.models ?? [];
  const m = model ? models.find((x) => x.id === model) : (models.find((x) => x.default) ?? models[0]);
  if (m?.speeds?.length) return m.speeds;
  const said = models.some((x) => x.speeds !== undefined);
  const opus = Boolean(m) && [m?.id, m?.label, m?.id === "default" ? m.description : ""].some((t) => /(^|[-\s])opus\b/i.test(t ?? ""));
  return !said && k?.id === "claude" && opus ? [CLAUDE_FAST] : [];
}

/** A remembered choice, if it's still one of these; else none. */
export const oneOf = (options: { id: string }[], v: string | undefined): string => (v && options.some((o) => o.id === v) ? v : "");

export interface Choices {
  kind: string;
  cwd: string;
  shell: string;
  mode: string;
  model: string;
  effort: string;
  speed: string;
  name: string;
  prompt: string;
  reach: string;
  /** A Slates volume of its own over the folder (the person's choice, where the machine can make one). */
  volume: boolean;
  /** Its folder itself, as the person chose; neither: what the server gives (a volume where the machine can make one, else its folder, saying why). */
  folder?: boolean;
  /** The Agentfile its microVM is made from (`Spec.isolation.image`); none: a process on its machine. */
  agentfile?: string;
  /** The person's environments it runs with, top first (`Spec.agentenvs`); none: its machine's user's. */
  agentenvs?: string[];
}

/** The spec that starts it. In a shell it starts where the shell is; "~" (or nothing) is the machine's home. */
export function specOf(c: Choices): Spec {
  const cwd = c.cwd.trim();
  return {
    kind: c.kind,
    cwd: c.shell || !cwd || cwd === "~" ? undefined : cwd,
    mode: c.mode || undefined,
    model: c.model.trim() || undefined,
    effort: c.effort || undefined,
    speed: c.speed || undefined,
    name: c.name.trim() || undefined,
    prompt: c.prompt.trim() || undefined,
    shell: c.shell || undefined,
    reach: c.reach || undefined,
    // A shell's agent works on a volume too (its folder and environment moved onto the mount): its choice goes as any other's.
    workspace: c.volume ? { kind: "volume" } : c.folder ? { kind: "folder" } : undefined,
    // A microVM of its own, made from its Agentfile (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 31).
    ...(c.agentfile ? { isolation: { kind: "microvm", image: c.agentfile } } : {}),
    // Its environment (docs/agents.md, "Environments").
    ...(c.agentenvs?.length ? { agentenvs: c.agentenvs } : {}),
  };
}

/**
 * The spec that picks up past conversation `p` where it ended: its harness, its folder and its conversation, named by its title.
 * One that ran in a microVM (`p.isolation`) goes on in one, made from `image` (none known: kiln's for its harness, as the server
 * takes it), never as a process on its machine (kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5).
 */
export function resumeSpecOf(p: PastSession, c: { mode: string; effort?: string; image?: string }): Spec {
  return {
    kind: p.kind,
    cwd: p.cwd || undefined,
    resume: p.id,
    mode: c.mode || undefined,
    effort: c.effort,
    name: (p.title || "").slice(0, 80) || undefined,
    ...(p.isolation ? { isolation: { kind: p.isolation.kind, ...(c.image ? { image: c.image } : {}) } } : {}),
  };
}

/** The folders used on each machine, most recent first (eight at most), with `cwd` now the latest on `target`. */
export function withDir(dirs: Record<string, string[]>, target: string, cwd: string): Record<string, string[]> {
  const d = cwd.trim();
  if (!d || d === "~") return dirs;
  return { ...dirs, [target]: [d, ...(dirs[target] ?? []).filter((x) => x !== d)].slice(0, 8) };
}

/** Where an agent's commands can run, besides its own machine: each other runner that takes them, and each platform they make up. */
export function reachChoices(runners: ReachRunner[], target: string): { value: string; label: string }[] {
  const others = runners.filter((r) => `agent:${r.name}` !== target);
  const platforms = [...new Set(others.map((r) => `${r.os}/${r.arch}`))].sort();
  return [...platforms.map((p) => ({ value: p, label: `Prefer any ${p}` })), ...others.map((r) => ({ value: r.name, label: `Prefer ${shownName(r)} (${r.os}/${r.arch})` }))];
}
