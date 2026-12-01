/**
 * Ship's list, the pure part (docs/ci.md W26-R01, R02): a change's folded commits under its tip,
 * the needs-you-first order by stand, the words of each stand and action, and the facets.
 */
import type { ShipCommit, ShipDetail, ShipPip } from "@/api/ship";
import { GLYPHS, STAGE_WORD, type GlyphState, type Pip, type Stage } from "@/components/ui/status-glyph-spec";
import { labelOf } from "@/lib/data";
import type { ShipLane, ShipLaneGroup } from "./review/lanes";
import { shortIds } from "@/lib/format";

/** Each stand's place in the needs-you-first order, and its word. */
export const STANDS: { id: string; word: string }[] = [
  { id: "needs_you", word: "Needs you" },
  { id: "failing", word: "Failing" },
  { id: "rolled_back", word: "Rolled back" },
  { id: "landing", word: "Landing" },
  { id: "checking", word: "Checking" },
  { id: "building", word: "Building" },
  { id: "in_staging", word: "In staging" },
  { id: "shipping", word: "Shipping" },
  { id: "replanting", word: "Replanting" },
  { id: "waiting", word: "Waiting" },
  { id: "fixed", word: "Fixed" },
  { id: "shipped", word: "Shipped" },
  { id: "superseded", word: "Superseded" },
];

export function standWord(stand: string): string {
  return STANDS.find((s) => s.id === stand)?.word ?? stand.replace(/_/g, " ");
}

function rank(stand: string): number {
  const i = STANDS.findIndex((s) => s.id === stand);
  return i === -1 ? STANDS.length : i;
}

export const ACTION_WORD: Record<string, string> = {
  approve: "Approve",
  hold: "Hold",
  retry: "Retry",
  hand_off: "Hand off",
  review: "Review",
  ready: "Ready",
  retry_runner: "Retry runner",
};

/** A row: a commit, and the commits of its change folded under it. */
export interface Item {
  head: ShipCommit;
  riders: ShipCommit[];
  /** What folds under it: its change's other commits, the commits riding with its approval, or the shipped ones after it. */
  folds?: "change" | "rides" | "shipped";
}

/** A row's key, stable as it changes: a change by its name (a new revision patches it in place), a commit by its sha. */
export const keyOf = (it: Item) => (it.head.change ? `${it.head.repo}/${it.head.change.name}` : `${it.head.repo}/${it.head.sha}`);

/**
 * The page's commits as rows: each folds under its change's tip when the page has the tip. A row
 * open on the page (its key in `open`) never folds under another: it keeps its row and its latest
 * data (opened commit's step 3, plan 01a175b7f21b7455bcdcd71e94ecdce0).
 */
export function fold(commits: readonly ShipCommit[], open: ReadonlySet<string> = new Set()): Item[] {
  const tips = new Set(commits.filter((c) => !c.fold_under).map((c) => c.sha));
  const items: Item[] = [];
  const at = new Map<string, Item>();
  for (const c of commits) {
    if (c.fold_under && tips.has(c.fold_under)) continue;
    const item = { head: c, riders: [] };
    items.push(item);
    at.set(c.sha, item);
  }
  for (const c of commits) {
    const it = c.fold_under ? at.get(c.fold_under) : undefined;
    if (it) {
      it.riders.push(c);
      it.folds = "change";
    }
  }
  // Riders fold under the approval they ride with (the commit production waits on in their repository),
  // and a run of shipped commits under its newest (plan 01a175b7f20b7277b15bddd2ad001bcc, step 5).
  const approval = new Map<string, Item>();
  for (const it of items) if (it.head.actions?.some((a) => a.name === "approve")) approval.set(it.head.repo, it);
  const plain = (it: Item) => !it.head.change && it.riders.length === 0 && !open.has(keyOf(it));
  const out: Item[] = [];
  let shipped: Item | null = null;
  for (const it of items) {
    const to = approval.get(it.head.repo);
    if (to && to !== it && it.head.stand === "waiting" && plain(it)) {
      to.riders.push(it.head);
      to.folds ??= "rides";
      continue;
    }
    if (it.head.stand === "shipped" && plain(it)) {
      if (shipped && shipped.head.repo === it.head.repo) {
        shipped.riders.push(it.head);
        shipped.folds = "shipped";
        continue;
      }
      shipped = it;
    } else shipped = null;
    out.push(it);
  }
  return out;
}

export type Sort = "needs" | "newest" | "trunk" | "stage" | "author" | "oldest";

/** Ship's sorts, offered as Mission control's list bar offers its own (plan 01a175b7f20b7277b15bddd2ad001bcc, step 4). */
export const SORTS: { value: Sort; label: string }[] = [
  { value: "needs", label: "Needs you first" },
  { value: "newest", label: "Newest" },
  { value: "trunk", label: "Trunk order" },
  { value: "stage", label: "By stage" },
  { value: "author", label: "By author" },
  { value: "oldest", label: "Oldest" },
];
export const sortOf = (s: string | null): Sort => SORTS.find((x) => x.value === s)?.value ?? "needs";

/** How far an item has come: its furthest stage begun (Review 0 to Replant 6), -1 for none. */
const reached = (it: Item) => it.head.pips.reduce((far, p, i) => (p.state !== "none" ? i : far), -1);

/** The items in `sort`'s order; ties keep Ship's own (trunk) order. */
export function order(items: readonly Item[], sort: Sort): Item[] {
  const by: Record<Sort, (a: Item, b: Item) => number> = {
    needs: (a, b) => rank(a.head.stand) - rank(b.head.stand),
    newest: (a, b) => b.head.at - a.head.at,
    trunk: (a, b) => b.head.cursor - a.head.cursor,
    stage: (a, b) => reached(b) - reached(a),
    author: (a, b) => a.head.author.localeCompare(b.head.author),
    oldest: (a, b) => a.head.at - b.head.at,
  };
  return items
    .map((it, i) => ({ it, i }))
    .sort((a, b) => by[sort](a.it, b.it) || a.i - b.i)
    .map((x) => x.it);
}

/** A repository's project: its owner, the part before the slash (the read model links it to no other). */
export const projectOf = (repo: string) => repo.split("/")[0] ?? repo;

/** A facet's options from what the list holds: each value once, sorted. */
export const optionsOf = (values: readonly string[], label: (v: string) => string = shortIds) => [...new Set(values.filter(Boolean))].sort().map((id) => ({ id, label: label(id) }));

/** The facets Ship filters by, in the list bar's order. */
export const FACET_KEYS = ["repo", "project", "author", "stand", "host", "kind"] as const;

/** A state as its glyph: one the page has no glyph for yet (a change's "landed") shows as not yet, never a crash. */
export const glyphOf = (state: string): GlyphState => (state in GLYPHS ? (state as GlyphState) : "none");

/** The pips the journey strip draws, Review first, every one the server sends; a state the page has no glyph for yet shows as not yet. */
export function strip(pips: readonly ShipPip[]): Pip[] {
  return pips.map((p) => ({ stage: p.stage as Pip["stage"], state: (p.state in GLYPHS ? p.state : "none") as GlyphState, p: p.p }));
}

export const HOSTS = [
  { id: "kiln", label: "kiln" },
  { id: "github", label: "GitHub" },
  { id: "gitlab", label: "GitLab" },
  { id: "bitbucket", label: "Bitbucket" },
];

export const KINDS = [
  { id: "diff", label: "Diff" },
  { id: "request", label: "Pull or change request" },
  { id: "commit", label: "Commit" },
];

/** The stands Ship counts, in Mission control's words and order (plan 01a175b7f20b7277b15bddd2ad001bcc, step 3). */
export const SHIP_STANDS = ["needs", "crashed", "paused", "working", "finished"] as const;
type ShipShown = (typeof SHIP_STANDS)[number];

/** Ship's stands on Mission control's: needs you; failing and rolled back as stopped; in staging and
 * waiting as paused; in flight and shipping as working; shipped, fixed and superseded as finished. */
const STAND_OF: Record<string, ShipShown> = {
  needs_you: "needs",
  failing: "crashed",
  rolled_back: "crashed",
  in_staging: "paused",
  waiting: "paused",
  landing: "working",
  checking: "working",
  building: "working",
  shipping: "working",
  replanting: "working",
  shipped: "finished",
  fixed: "finished",
  superseded: "finished",
};

/** How many of the list's items stand each way (a commit folded under its change's tip isn't one). */
export function standCounts(commits: readonly ShipCommit[]): Record<ShipShown, number> {
  const out: Record<ShipShown, number> = { needs: 0, crashed: 0, paused: 0, working: 0, finished: 0 };
  for (const c of commits) {
    const s = c.fold_under ? undefined : STAND_OF[c.stand];
    if (s) out[s] += 1;
  }
  return out;
}

/** States a card's job is under way in, and those it failed in (opened commit's Output, step 2). */
const UNDER_WAY = new Set(["running", "soaking", "guard", "replanting"]);
const FELL = new Set(["failed", "error", "rolledback", "partial"]);

/** Whether a state is a failure: failed, kiln's own error, rolled back, partly. */
export const fell = (state: string) => FELL.has(state);

/**
 * The card picked first, as kiln's stepToShow picks a step: the running one, else the one that
 * failed, else the last that ran (the first when none has).
 */
export function pickCard(cards: readonly { state: string }[]): number {
  const running = cards.findIndex((c) => UNDER_WAY.has(c.state));
  if (running >= 0) return running;
  const failed = cards.findIndex((c) => FELL.has(c.state));
  if (failed >= 0) return failed;
  for (let i = cards.length - 1; i >= 0; i--) {
    const st = cards[i]?.state;
    if (st && st !== "none" && st !== "queued") return i;
  }
  return 0;
}

/** A deployment's state as a glyph's (W26-R14's lanes). */
const DEPLOY_GLYPH: Record<string, string> = { success: "passed", failure: "failed", error: "failed", inactive: "superseded", in_progress: "running", pending: "queued", queued: "queued" };

/** A job's states counted done in its stage's "n/m" (f-ship's). */
const DONE_JOB = new Set(["passed", "reused", "flaky", "replanted"]);
/** Staging's soak as the staging pip has it. */
const SOAK: Record<string, string> = { soaking: "soaking", healthy: "passed", passed: "passed", rode: "rode", superseded: "superseded" };
/** Production's guard as the production pip has it: watching, held, or what came instead. */
const GUARD: Record<string, string> = { guard: "guard", healthy: "passed", passed: "passed", rode: "rode", rolledback: "rolledback" };
/** How long kiln's guard watches production after a deploy (ship.rs's GUARD_MS). */
const GUARD_S = 600;

/**
 * Ship's stages as f-ship's job cards and the Lanes' groups (plan 01a1856fe81375b1bd1d1d86f270a45b,
 * step 8; W26-R14), in the journey's order after Review: each its pip's state, the word its card's
 * head says (how many of its jobs are done, or how it stands), and every job it has listed from the
 * start, so nothing grows as they begin: the land queue; each Checks leg as "pipeline · leg", with
 * the job Output shows once it has run; each platform the build makes and its image; staging's sync
 * and soak; production's approval, deploy and guard; the server and each runner replanted.
 */
export function shipGroups(detail: ShipDetail): ShipLaneGroup[] {
  const pip = (stage: Stage) => detail.pips.find((p) => p.stage === stage)?.state ?? "none";
  const glyph = (state: string) => (state in GLYPHS ? state : "none");
  const word = (stage: Stage) => GLYPHS[glyphOf(pip(stage))].word;
  const done = (lanes: ShipLane[]) => `${lanes.filter((l) => DONE_JOB.has(l.state)).length}/${lanes.length}`;
  const seenIds = new Set<string>();
  const uniqueId = (base: string, fallback?: string): string => {
    if (!seenIds.has(base)) {
      seenIds.add(base);
      return base;
    }
    if (fallback && !seenIds.has(`${base}#${fallback}`)) {
      const id = `${base}#${fallback}`;
      seenIds.add(id);
      return id;
    }
    let n = 2;
    while (seenIds.has(`${base}#${n}`)) n++;
    const id = `${base}#${n}`;
    seenIds.add(id);
    return id;
  };
  // Keyed by the leg, not its job: a leg tried again keeps its lane (opened commit's step 3).
  const legs: ShipLane[] = (detail.checks ?? []).flatMap((c) =>
    c.legs.map((l) => ({
      id: uniqueId(`${c.pipeline}/${l.name}`, l.job ?? l.leg_id),
      name: `${c.pipeline} · ${l.name}`,
      state: l.state,
      start: l.start ?? null,
      end: l.end ?? null,
      ...(l.note ? { note: l.note } : {}),
      ...(l.job ? { job: l.job } : {}),
      ...(l.leg_id ? { legId: l.leg_id } : {}),
    })),
  );
  const built = detail.build;
  const build: ShipLane[] = built
    ? [
        // As its newest release run has it: once it has run, its job (Output) and its times (its lane).
        ...built.platforms.map((p) => ({
          id: uniqueId(`platform/${p.name}`, p.job ?? p.leg_id),
          name: p.name,
          state: glyph(p.state),
          start: p.start ?? null,
          end: p.end ?? null,
          ...(p.note ? { note: p.note } : {}),
          ...(p.job ? { job: p.job } : {}),
          ...(p.leg_id ? { legId: p.leg_id } : {}),
        })),
        { id: "image", name: "image", state: glyph(built.image.state), start: null, end: null, ...(built.image.note ? { note: built.image.note } : {}) },
      ]
    : [];
  // An environment's newest deploy of this commit, and a lane for it (not yet without one).
  const newest = (production: boolean) =>
    (detail.deployments ?? []).filter((d) => d.production === production).reduce<NonNullable<ShipDetail["deployments"]>[number] | null>((a, d) => (a && a.at > d.at ? a : d), null);
  const deployed = (id: string, name: string, d: ReturnType<typeof newest>): ShipLane => ({
    id,
    name,
    state: d ? (DEPLOY_GLYPH[d.state ?? ""] ?? "none") : "none",
    start: d?.at ?? null,
    end: d?.at ?? null,
    ...(d?.description ? { note: d.description } : {}),
  });
  const st = newest(false);
  const soak = SOAK[pip("staging")] ?? "none";
  const staging: ShipLane[] = [deployed("staging/sync", "sync", st), { id: "staging/soak", name: "soak", state: soak, start: soak !== "none" ? (st?.at ?? null) : null, end: null }];
  const pr = newest(true);
  const prod = pip("production");
  const guard = GUARD[prod] ?? "none";
  const released = (detail.releases ?? []).slice(-1)[0];
  // A commit that rode with another's deploy had none of its own: each of its three says so.
  const production: ShipLane[] =
    prod === "rode"
      ? ["approval", "deploy", "guard"].map((n) => ({ id: `production/${n}`, name: n, state: "rode", start: null, end: null }))
      : [
          { id: "production/approval", name: "approval", state: prod === "needs" ? "needs" : released && released.state !== "waiting" ? "passed" : "none", start: null, end: null },
          deployed("production/deploy", "deploy", pr),
          { id: "production/guard", name: "guard", state: guard, start: pr && guard !== "none" ? pr.at : null, end: pr && guard !== "none" && guard !== "guard" ? pr.at + GUARD_S : null },
        ];
  // Each runner by the name people see (its label, docs/machines.md); its lane by its name.
  const runners: ShipLane[] = (detail.replant ?? []).map((r) => ({
    id: `runner/${r.name}`,
    name: labelOf(r.name),
    state: replantGlyph(r.state),
    start: null,
    end: null,
    ...(r.why ? { note: r.why } : {}),
  }));
  // The server restarts into the build production runs before its runners replant onto it.
  const replant: ShipLane[] = runners.length ? [{ id: "replant/server", name: "server", state: "replanted", start: null, end: null }, ...runners] : [];
  const group = (stage: Stage, lanes: ShipLane[], note: string): ShipLaneGroup => ({ group: stage, label: STAGE_WORD[stage], state: pip(stage), note, lanes });
  return [
    group("land", [{ id: "land", name: "land queue", state: glyph(pip("land")), start: null, end: null }], word("land")),
    group("checks", legs, legs.length ? done(legs) : word("checks")),
    group("build", build, build.length ? done(build) : word("build")),
    group("staging", staging, word("staging")),
    group("production", production, word("production")),
    group("replant", replant, runners.length ? done(runners) : word("replant")),
  ];
}

/** What failed in a commit, each with its stage, its words and where its log is (the commit page's Errors, its step 2). */
export interface Failure {
  stage: Stage;
  name: string;
  note: string;
  /** Its job's page, or its run's; null where it has no log of its own. */
  href: string | null;
}

/** Everything that failed: each Checks leg, the build's platforms and image, each deploy, each runner replanted. */
export function failuresOf(detail: ShipDetail): Failure[] {
  const legs = (detail.checks ?? []).flatMap((c) =>
    c.legs.filter((l) => fell(l.state)).map((l): Failure => ({ stage: "checks", name: l.name, note: l.note, href: l.run && l.job ? `/runs/${l.run}/jobs/${l.job}` : l.run ? `/runs/${l.run}` : null })),
  );
  const built = detail.build;
  const build: Failure[] = built
    ? [...built.platforms.filter((p) => p.state === "failed").map((p) => p.name), ...(built.image.state === "failed" ? ["image"] : [])].map((name) => ({ stage: "build", name, note: "", href: null }))
    : [];
  const deploys = (detail.deployments ?? [])
    .filter((d) => fell(DEPLOY_GLYPH[d.state ?? ""] ?? "none"))
    .map((d): Failure => ({ stage: d.production ? "production" : "staging", name: d.environment, note: d.description ?? "", href: null }));
  const runners = (detail.replant ?? []).filter((r) => fell(r.state)).map((r): Failure => ({ stage: "replant", name: r.name, note: r.why, href: null }));
  return [...legs, ...build, ...deploys, ...runners];
}

/** One span of the commit's trace: a lane, named with its group. */
export type Span = ShipLane & { group: string };

/** Every lane of every group as one trace, failures first, then by when each started (those not yet started last). */
export function traceOf(groups: readonly ShipLaneGroup[]): Span[] {
  const spans = groups.flatMap((g) => g.lanes.map((l): Span => ({ ...l, id: `${g.group}/${l.id}`, name: `${g.label} · ${l.name}`, group: g.group })));
  return spans
    .map((s, i) => ({ s, i }))
    .sort((a, b) => Number(fell(b.s.state)) - Number(fell(a.s.state)) || (a.s.start ?? Infinity) - (b.s.start ?? Infinity) || a.i - b.i)
    .map((x) => x.s);
}

/** What ships with a commit (the commit page's step 3): the commits folded with it, and how. */
export interface Rides {
  /** It leads them (the approval they ride with, its change's tip, the newest shipped), rides with `head`, or ships alone. */
  as: "head" | "rider" | "alone";
  head: ShipCommit | null;
  /** The others that ship with it. */
  with: ShipCommit[];
  folds: Item["folds"];
}

/** What ships with `sha`, from the list's commits as Ship folds them. */
export function ridesOf(commits: readonly ShipCommit[], sha: string): Rides {
  for (const it of fold(commits)) {
    if (it.head.sha === sha) return it.riders.length ? { as: "head", head: null, with: it.riders, folds: it.folds } : { as: "alone", head: null, with: [], folds: undefined };
    if (it.riders.some((r) => r.sha === sha)) return { as: "rider", head: it.head, with: it.riders.filter((r) => r.sha !== sha), folds: it.folds };
  }
  return { as: "alone", head: null, with: [], folds: undefined };
}

/** Where an environment stands from a commit: its latest deploy of it, and whether it runs it now. */
export interface Standing {
  environment: string;
  production: boolean;
  state: string;
  description: string;
  at: number | null;
  /** It runs this commit now. */
  now: boolean;
}

/** Each environment the commit was deployed to or runs in, staging before production, as it stands from it. */
export function environmentsOf(detail: ShipDetail): Standing[] {
  const by = new Map<string, Standing>();
  for (const d of [...(detail.deployments ?? [])].sort((a, b) => a.at - b.at))
    by.set(d.environment, { environment: d.environment, production: d.production, state: DEPLOY_GLYPH[d.state ?? ""] ?? "none", description: d.description ?? "", at: d.at, now: false });
  for (const e of detail.environments ?? []) {
    const was = by.get(e.environment);
    by.set(e.environment, was ? { ...was, now: true } : { environment: e.environment, production: e.production, state: "passed", description: "", at: null, now: true });
  }
  return [...by.values()].sort((a, b) => Number(a.production) - Number(b.production) || a.environment.localeCompare(b.environment));
}

/** A platform's build of a commit, in words (the commit page's Build; Build and replant plan, step 1). */
const BUILD_WORD: Record<string, string> = {
  passed: "built",
  running: "building",
  queued: "queued",
  blocked: "blocked",
  failed: "failed",
  superseded: "superseded by a newer push",
  none: "not built",
};
export const buildWord = (state: string) => BUILD_WORD[state] ?? state;

/** A binary System keeps for a platform, as far as a commit goes: runners get it, or a newer build replaced it. */
export interface KeptBuild {
  label: string;
  target: string;
  state: "current" | "replaced";
}

/**
 * From System's builds (the binaries kiln keeps for its runners, as the Builds section reads them):
 * for a commit of kiln's own, each platform whose binary runners get is built from it, and each
 * whose binary from it is kept but replaced by a newer build.
 */
export function keptBuildsOf(platforms: readonly { label: string; target: string; binary: { sha?: string } | null; shadowed: readonly { sha?: string }[] }[], sha: string): KeptBuild[] {
  const of = (b: { sha?: string } | null | undefined) => {
    const a = b?.sha?.toLowerCase();
    const c = sha.toLowerCase();
    return !!a && (c.startsWith(a) || a.startsWith(c));
  };
  return platforms.flatMap((p): KeptBuild[] =>
    of(p.binary) ? [{ label: p.label, target: p.target, state: "current" }] : p.shadowed.some(of) ? [{ label: p.label, target: p.target, state: "replaced" }] : [],
  );
}

/** A runner's replant as the read model says it (on, waiting, failed, offline), as a glyph and in words (Build and replant plan, step 2). */
const REPLANT: Record<string, [string, string]> = { on: ["replanted", "replanted"], waiting: ["replanting", "replanting"], failed: ["failed", "didn't replant"], offline: ["offline", "offline"] };
export const replantGlyph = (state: string) => REPLANT[state]?.[0] ?? (state in GLYPHS ? state : "none");
export const replantWord = (state: string) => REPLANT[state]?.[1] ?? state;
