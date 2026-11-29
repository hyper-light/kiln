/**
 * Which Agentfile an agent's microVM is made from, chosen as it starts (kiln plan
 * 01a1cd8e862e7169a074db3d5fa33f3d, step 31): kiln's for its harness or one of the person's own, kept
 * per harness and per project (the folder it starts in), so the next agent of that harness there
 * starts the same way. None kept is the host: the composer's Engine row picks Host or microVM per
 * session (the person's decision, 2026-11-23). Pure but for the list it reads, so the composer
 * (views/harness/new-agent.tsx) and its tests share one reading; apart from the Agentfiles pages' own
 * code (api/agentfiles.ts), so Mission control loads none of it.
 */
import { request } from "@/api/client";
import { microvmsOf } from "@/api/microvms";
import type { LeanAgent } from "@/api/types";
import type { AgentfileBuiltin, AgentfileListing } from "@/api/wire";
import type { Res } from "@/lib/data";
import { tildify } from "@/views/harness/derive";

/** What a start chooses from: yours and kiln's. */
type Listed = Pick<AgentfileListing, "agentfiles" | "builtin">;

/**
 * The list as a start chooses from it (`GET /api/agentfiles?lean=1`): yours and kiln's by their names,
 * kiln's without their texts (most of what the list carries, and a start shows none of them), or none
 * where it can't be had (a server from before Agentfiles), so a start never waits on it failing.
 */
export const agentfileChoicesRes: Res<Listed> = {
  key: "agentfiles/choices",
  fetch: (signal) =>
    request<AgentfileListing>("GET", "/api/agentfiles?lean=1", undefined, { signal }).catch((e: unknown) => {
      if (signal.aborted) throw e;
      return { agentfiles: [], builtin: [] };
    }),
  opts: { on: ["agentfile"] },
};

/**
 * The Agentfile an agent's microVM is made from, as its start names it (`Spec.isolation.image`,
 * docs/api.md "Agentfiles"): one kiln ships by its name (`harness-claude`: an image's, so it never
 * has a `:`), or one of the person's own by its id (`agentfile:<id>`), at the version it has when
 * the microVM is made.
 */
export const builtinImage = (b: Pick<AgentfileBuiltin, "name">): string => b.name;
export const keptImage = (id: string): string => `agentfile:${id}`;

/** One to choose: the image the start names (`Spec.isolation.image`), its name, and whose it is. */
export interface AgentfileChoice {
  image: string;
  name: string;
  /** `kiln`: one kiln ships, for this harness; `yours`: one of the person's own. */
  whose: "kiln" | "yours";
}

/** What harness `kind` can start from: kiln's for it, then yours, newest change first. */
export function choicesFor(listing: Listed, kind: string): AgentfileChoice[] {
  return [
    ...listing.builtin.filter((b) => b.harness === kind).map((b): AgentfileChoice => ({ image: builtinImage(b), name: b.name, whose: "kiln" })),
    ...listing.agentfiles.map((a): AgentfileChoice => ({ image: keptImage(a.id), name: a.name, whose: "yours" })),
  ];
}

/** The project an agent starts in, as its choice is kept: its folder as typed, without a trailing `/`; none (its home, or a shell's folder) is "". */
export function projectOf(cwd: string, shell: string): string {
  const d = cwd.trim();
  const folder = d.length > 1 ? d.replace(/\/+$/, "") : d;
  return shell || folder === "~" ? "" : folder;
}

/** Where a choice is kept: per harness and per project. */
const keyOf = (kind: string, project: string) => `${kind}\n${project}`;

/** The choice kept for harness `kind` in `project`, while it's still one to choose; else none. */
export function chosenFor(kept: Readonly<Record<string, string>>, choices: AgentfileChoice[], kind: string, project: string): AgentfileChoice | null {
  const image = kept[keyOf(kind, project)];
  return choices.find((c) => c.image === image) ?? null;
}

/**
 * The Agentfile a past conversation that ran in a microVM goes on in, picked up again in its own folder `cwd` (kiln plan
 * 01a1d2c16eb074f19cf7ae7f1025c0be step 5): the one kept for its harness there (as typed, or under `~`), else kiln's for its
 * harness. Never none, which would be a process; none known (a server from before Agentfiles), and the server takes kiln's.
 */
export function resumedImage(listing: Listed, kept: Readonly<Record<string, string>>, kind: string, cwd: string, ranImage?: string | null): string | undefined {
  const choices = choicesFor(listing, kind);
  const ran = ranImage ? choices.find((c) => c.image === ranImage)?.image : undefined;
  if (ran) return ran;
  const keptThere = [cwd, tildify(cwd)].map((folder) => chosenFor(kept, choices, kind, projectOf(folder, ""))).find((c): c is AgentfileChoice => c !== null);
  return (keptThere ?? choices.find((c) => c.whose === "kiln"))?.image;
}

/** The choices kept, with `image` (none: the host) now harness `kind`'s in `project`. */
export function withChoice(kept: Readonly<Record<string, string>>, kind: string, project: string, image: string | null): Record<string, string> {
  const key = keyOf(kind, project);
  const rest = Object.fromEntries(Object.entries(kept).filter(([k]) => k !== key));
  return image ? { ...rest, [key]: image } : rest;
}

/**
 * Whether machine `target` (`local`, `agent:<name>`) runs microVMs now, and why not where its runner says
 * (`facts.virt.microvm`, `facts.isolation.why_not`), as the server holds a start there
 * (`harness::lineage::isolation_on`): a runner runs them once it says so; kiln's server runs none itself.
 */
export function microvmsOn(target: string, machines: readonly Pick<LeanAgent, "name" | "facts">[]): { can: boolean; why: string | null } {
  const name = target.startsWith("agent:") ? target.slice("agent:".length) : null;
  const said = name ? microvmsOf(machines.find((m) => m.name === name)?.facts) : null;
  return { can: said?.can ?? false, why: said?.why ?? null };
}
