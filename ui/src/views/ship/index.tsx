/**
 * Ship (docs/ci.md W26-R01, R02, R29; the CI/CD Integration agent's page, after its f-ship
 * prototype): every commit of each repository on its way from push to production, changes among
 * them. Each row is a repository (Ada, 2026-11-01), drawn as Ship's own row of its newest commit:
 * that commit's stand and the one line saying what it's doing, its journey strip, who and when,
 * its paired actions; opened, the repository's commits a page at a time, and under them the picked
 * one's sections (Files with the Conversation, Output, Jobs, Lanes). The facets narrow by host and
 * kind, and a change's kind is how to see only changes: no toggle of its own (Ada, 2026-10-28).
 * Data through Suspense, changes through the endpoints the row names; no effects.
 */
import * as React from "react";
import { ChevronDown } from "lucide-react";
import { shipApi, type ShipAction, type ShipCommit, type ShipPace, type ShipQuery } from "@/api/ship";
import { SHIP_ROWS } from "@/api/ship-first";
import { Button } from "@/components/ui/button";
import { FacetBox, type Chosen } from "@/components/ui/facet-box";
import { Loadable, Loading } from "@/components/ui/loading";
import { EmptyState, PageIntro, SelectField, TextField } from "@/components/ui/misc";
import { JourneyStrip, StatusGlyph } from "@/components/ui/status-glyph";
import { toast } from "@/components/ui/toast";
import { useAction, useActions } from "@/lib/action";
import { errorMessage } from "@/lib/hooks";
import { Link, useNavigate, useSearchParams } from "@/lib/router";
import { invalidate, useResourceData, useSuspenseResource } from "@/lib/resource";
import type { CiWorkflowFile } from "@/api/ci";
import { browserSigns } from "@/lib/signing";
import { warm } from "@/lib/data";
import { RelTime } from "../shared";
import { ACTION_WORD, FACET_KEYS, HOSTS, KINDS, optionsOf, order, projectOf, SHIP_STANDS, SORTS, sortOf, standCounts, standWord, strip, type Item } from "./model";
import "./ship.css";
import { ShipViews } from "./views";
import { Stands } from "@/views/harness/stands";
import { Shimmer } from "@/views/harness/signals";
import { whoSaid } from "@/api/review";
import { useGlide, useListHold } from "@/lib/list-hold";
import { ShipCommitsSlot, type Narrow } from "./commits";
import { warmReview } from "./review/warm";
import { sectionsRes } from "./sections-load";
import { counted } from "./review/perf";
import { pageOpts, shipCommits } from "./live";

/**
 * An opened row's code (its commits, Files with the Conversation, Jobs, Output, Lanes: the markdown
 * and syntax renderers among them) comes when it's wanted, not with the list: the list's first
 * load waits on half as many files. It starts coming as the pointer or the focus comes onto a row,
 * with that row's review; a row opened before it's in shows the stand-ins its sections show while
 * they load.
 */
const dropdown = () => import("./dropdown");
const RepoDropdown = React.lazy(() => dropdown().then((m) => ({ default: m.RepoDropdown })));
function warmRow(item: ShipCommit) {
  warm(sectionsRes);
  warmReview(item);
  void dropdown().catch(() => undefined);
}

/** Compact structural signature for a Ship row avoiding full `JSON.stringify(it)` on every render. */
function itemSig(it: Item): string {
  const c = it.head;
  const acts = c.actions?.map((a) => `${a.name}:${a.path}`).join(",") ?? "";
  const envs = c.environments?.map((e) => `${e.environment}:${e.production ? 1 : 0}`).join(",") ?? "";
  const tags = c.tags?.join(",") ?? "";
  const pips = c.pips.map((p) => `${p.stage}:${p.state}:${p.p ?? ""}`).join(",");
  return `${c.repo}\u0000${c.sha}\u0000${c.stand}\u0000${c.line}\u0000${c.message}\u0000${c.at}\u0000${c.author}\u0000${c.change?.name ?? ""}\u0000${c.change?.title ?? ""}\u0000${acts}\u0000${envs}\u0000${tags}\u0000${pips}\u0000${it.riders.length}`;
}

/** A row's key: its repository, the same as its newest commit changes (docs/ci.md W26-R29). */
const rowKey = (it: Item) => it.head.repo;

/** The stands under way, whose word shimmers as Mission control's working agents' do (f-ship's). */
const UNDER_WAY = new Set(["landing", "checking", "building", "shipping", "replanting"]);

type ShipCiMode = "run" | "init";

export default function ShipPage() {
  const [ciMode, setCiMode] = React.useState<ShipCiMode | null>(null);
  return (
    <div className="container-console page ship">
      <title>Ship · kiln</title>
      <PageIntro
        index={2}
        label="Ship"
        title="Ship."
        lead="Every commit and change on its way from review to production, and what it needs of you."
        actions={
          <>
            <Button size="sm" variant="primary" aria-expanded={ciMode === "run"} onClick={() => setCiMode((m) => (m === "run" ? null : "run"))}>
              Run workflow
            </Button>
            <Button size="sm" variant="secondary" aria-expanded={ciMode === "init"} onClick={() => setCiMode((m) => (m === "init" ? null : "init"))}>
              Initialize CI
            </Button>
          </>
        }
      />
      <ShipViews />
      {ciMode && (
        <Loadable label={ciMode === "run" ? "Loading workflows" : "Loading repositories"} fallback={<Loading label="Loading repositories" block />}>
          <ShipCiPanel mode={ciMode} onMode={setCiMode} onClose={() => setCiMode(null)} />
        </Loadable>
      )}
      <Loadable label="Loading commits">
        <ShipList onOpenCi={setCiMode} />
      </Loadable>
    </div>
  );
}

/** Inline Run workflow & Initialize CI panel on `/ship` (Bugbash #4); lazily imports CI client only when opened. */
function ShipCiPanel({ mode, onMode, onClose }: { mode: ShipCiMode; onMode: (m: ShipCiMode) => void; onClose: () => void }) {
  const navigate = useNavigate();
  const repos = useSuspenseResource("repos", (s) => import("@/api/client").then((m) => m.api.repos(s)), { pollMs: 30_000 }).data;
  const [repo, setRepo] = React.useState(repos[0]?.name ?? "");
  const chosenRepo = repo || repos[0]?.name || "";
  const [gitRef, setGitRef] = React.useState("");
  const [committedRef, setCommittedRef] = React.useState("");
  const [workflow, setWorkflow] = React.useState("");
  const [note, setNote] = React.useState<{ tone?: "error"; text: string; link?: { to: string; label: string } } | null>(null);

  const [submit, busy] = useAction(
    async () => {
      if (!chosenRepo) return;
      setNote(null);
      const { ci, resolveDispatchRef } = await import("@/api/ci");
      const repoObj = repos.find((r) => r.name === chosenRepo);
      if (mode === "init") {
        const res = await ci.initRepo(chosenRepo, { branch: gitRef.trim() || undefined });
        const roots = res.roots.map((r) => r.ecosystem).join(", ");
        toast({ title: `Initialized CI for ${chosenRepo}`, description: `Created ${res.path}`, tone: "info" });
        invalidate(`ci-workflows/${chosenRepo}`);
        invalidate("ship/pipelines");
        setWorkflow(res.path);
        setNote({
          text: `Created ${res.path}${roots ? ` (${roots})` : ""}${res.branch ? ` on ${res.branch}` : ""}.`,
          link: { to: `/workflows?repo=${encodeURIComponent(chosenRepo)}&path=${encodeURIComponent(res.path)}`, label: "Open in Workflows" },
        });
        return;
      }
      const wf = workflow.trim();
      if (!wf) {
        if (!repoObj) return;
        const { api } = await import("@/api/client");
        const runs = await api.triggerRepo(repoObj.id, { branch: gitRef.trim() || undefined });
        invalidate("ship/");
        invalidate("runs/");
        const first = runs[0];
        if (first) {
          await navigate(`/runs/${encodeURIComponent(first.id)}`);
          return;
        }
        setNote({ text: `No workflow of ${chosenRepo} matched that branch. Initialize CI to scaffold .kiln/ci.yaml.` });
        return;
      }
      const dispatchRef = resolveDispatchRef(gitRef, repoObj?.branches);
      const res = (await ci.dispatch(chosenRepo, { workflow: wf, ref: dispatchRef })) as { id?: string; run?: string } | null | undefined;
      invalidate("ship/");
      invalidate("runs/");
      const runId = res?.run ?? res?.id;
      toast({ title: `Dispatched ${wf}`, description: chosenRepo, tone: "info" });
      if (runId) {
        await navigate(`/runs/${encodeURIComponent(runId)}`);
      } else {
        setNote({ text: `Dispatched ${wf} on ${chosenRepo} (${dispatchRef}).`, link: { to: "/ship/pipelines", label: "Open Pipelines" } });
      }
    },
    (e) => setNote({ tone: "error", text: errorMessage(e) }),
  );

  if (repos.length === 0) {
    return (
      <div className="mb-5 flex flex-wrap items-center justify-between gap-3 rounded-md border border-white/10 bg-[#0b0c0e] p-4 text-[13px] text-[#aab3c1]">
        <span>No repositories registered yet. Add or register a local repository first.</span>
        <div className="flex gap-2">
          <Button asChild size="xs" variant="primary">
            <Link to="/repos">Open Repositories</Link>
          </Button>
          <Button size="xs" variant="ghost" onClick={onClose}>
            Close
          </Button>
        </div>
      </div>
    );
  }

  return (
    <form
      aria-label={mode === "run" ? "Run a workflow" : "Initialize CI"}
      className="mb-5 space-y-3 rounded-md border border-white/10 bg-[#0b0c0e] p-4"
      onSubmit={(e) => {
        e.preventDefault();
        setCommittedRef(gitRef.trim());
        submit();
      }}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="font-mono text-[11px] tracking-[0.06em] text-[#b8d9d2] uppercase">{mode === "run" ? "Run workflow" : "Initialize CI"}</span>
        <div className="flex gap-2">
          <Button size="xs" type="button" variant="ghost" onClick={() => onMode(mode === "run" ? "init" : "run")}>
            {mode === "run" ? "Initialize CI instead" : "Run workflow instead"}
          </Button>
          <Button size="xs" type="button" variant="ghost" onClick={onClose}>
            Close
          </Button>
        </div>
      </div>
      <div className="grid gap-3 sm:grid-cols-3">
        <SelectField
          label="Repository"
          value={chosenRepo}
          onChange={(v) => {
            setRepo(v);
            setWorkflow("");
            setNote(null);
          }}
          options={repos.map((r) => ({ value: r.name, label: r.name }))}
        />
        <TextField label="Branch or ref (optional)" value={gitRef} onChange={(e) => setGitRef(e.target.value)} onBlur={() => setCommittedRef(gitRef.trim())} placeholder="default branch" />
        {mode === "run" && chosenRepo && <ShipWorkflowField repo={chosenRepo} gitRef={committedRef} value={workflow} onChange={setWorkflow} />}
      </div>
      {note && (
        <p role={note.tone === "error" ? "alert" : "status"} className={`font-mono text-[12px] ${note.tone === "error" ? "text-[#d1aaad]" : "text-[#b8d9d2]"}`}>
          {note.text}{" "}
          {note.link && (
            <Link to={note.link.to} className="text-link">
              {note.link.label}
            </Link>
          )}
        </p>
      )}
      <div className="flex flex-wrap gap-2">
        <Button size="sm" type="submit" variant="primary" disabled={!chosenRepo} pending={busy}>
          {mode === "run" ? "Run workflow" : "Initialize CI"}
        </Button>
      </div>
    </form>
  );
}

function ShipWorkflowField({ repo, gitRef, value, onChange }: { repo: string; gitRef: string; value: string; onChange: (v: string) => void }) {
  const data = useResourceData({
    key: `ci-workflows/${repo}/${gitRef}`,
    fetch: (s) => import("@/api/ci").then((m) => m.ci.workflows(repo, gitRef, s).catch(() => ({ ref: gitRef, sha: "", workflows: [] }))),
  });
  const [prev, setPrev] = React.useState<{ repo: string; list: CiWorkflowFile[] }>({ repo, list: [] });
  if (data && (prev.repo !== repo || prev.list !== data.workflows)) setPrev({ repo, list: data.workflows });
  const list = data ? data.workflows : prev.repo === repo ? prev.list : [];
  if (list.length === 0) {
    return <TextField label="Workflow (optional)" value={value} onChange={(e) => onChange(e.target.value)} placeholder=".kiln/ci.yaml" />;
  }
  return (
    <SelectField
      label="Workflow"
      value={value}
      onChange={onChange}
      options={[{ value: "", label: "All matching workflows" }, ...list.map((w) => ({ value: w.path, label: w.name && w.name !== w.path ? `${w.name} (${w.path})` : w.path }))]}
    />
  );
}

function ShipList({ onOpenCi }: { onOpenCi: (mode: ShipCiMode) => void }) {
  const [params, setParams] = useSearchParams();
  const sort = sortOf(params.get("sort"));
  const chosen: Chosen = Object.fromEntries(FACET_KEYS.map((k): [string, string[]] => [k, (params.get(k) ?? "").split(",").filter(Boolean)]).filter(([, v]) => v.length > 0));
  // One value of a facet is the server's to narrow by; several are narrowed here.
  const one = (k: string) => (chosen[k]?.length === 1 ? chosen[k][0] : undefined);
  // Ship's rows are repositories, each its newest commit (docs/ci.md W26-R29); an opened one pages
  // through its commits itself.
  const q: ShipQuery = { by: "repo", repo: one("repo"), host: one("host"), kind: one("kind"), limit: SHIP_ROWS };
  // What the server narrows by narrows an opened row's commits too, so its newest is their first.
  const narrow: Narrow = { host: q.host, kind: q.kind };
  const key = `ship/repos/${JSON.stringify(q)}`;
  // Every stage it shows moves on its own event: a run or a leg (checks, build), review, comments and
  // conflicts, an app's sync and a rollout (staging, production), a runner's update (replant). The
  // server turns them into `ship` frames of the rows that changed, each taken in place (W21-R15).
  const page = useSuspenseResource(key, (s) => shipCommits(q, s), pageOpts(q));
  const all = page.data.commits;
  // What each facet reads of a commit; every facet chosen must hold.
  const value: Record<string, (c: (typeof all)[number]) => string> = {
    repo: (c) => c.repo,
    project: (c) => projectOf(c.repo),
    author: (c) => c.author,
    stand: (c) => String(c.stand),
    host: (c) => c.host ?? "",
    kind: (c) => c.kind ?? "commit",
  };
  const commits = all.filter((c) => Object.entries(chosen).every(([k, vs]) => vs.length === 0 || vs.includes(value[k]?.(c) ?? "")));
  // Holding still (step 6): while the list is in use or a row is open, the rows keep their places,
  // each with its latest data, and what arrives waits for the release; then the rows glide.
  const [opened, setOpened] = React.useState<ReadonlySet<string>>(() => new Set());
  const toggle = (k: string, o: boolean) =>
    setOpened((was) => {
      const next = new Set(was);
      if (o) next.add(k);
      else next.delete(k);
      return next;
    });
  // A row each repository, its newest commit at its head: nothing folds under it, its commits are
  // its first section.
  const items = order(
    commits.map((c): Item => ({ head: c, riders: [] })),
    sort,
  );
  const hold = useListHold(opened.size > 0);
  const { ref: holdRef, ...holdProps } = hold.bind;
  // Your own change of view (sort, filter) applies at once; only what arrives waits.
  const view = `${sort}|${JSON.stringify(chosen)}`;
  const [kept] = React.useState(() => ({ order: [] as string[], last: new Map<string, { it: Item; sig: string }>(), view, pace: undefined as ShipPace | undefined }));
  // What a refetch brings that reads the same isn't a change (W26-R15): the item keeps its last
  // reference, so its memoized row doesn't render again; a changed item keeps its key and is
  // patched in place, never remounted.
  const stable = items.map((it) => {
    const k = rowKey(it);
    const sig = itemSig(it);
    const was = kept.last.get(k);
    // Held, a row keeps the commit it shows: a newer one in its repository waits for the release, as
    // a new row does, so the line you're reading never turns into another's (docs/ci.md W26-R29).
    if (hold.held && kept.view === view && was && was.it.head.sha !== it.head.sha) return was.it;
    const same = was && was.sig === sig ? was.it : it;
    kept.last.set(k, { it: same, sig });
    return same;
  });
  if (!hold.held || kept.order.length === 0 || kept.view !== view) {
    kept.order = items.map(rowKey);
    kept.view = view;
  }
  const shown = hold.held ? kept.order.flatMap((k) => kept.last.get(k)?.it ?? []) : stable;
  if (!hold.held) kept.last = new Map(stable.map((it) => [rowKey(it), { it, sig: itemSig(it) }]));
  // The pace line holds with the rows: what it counts waits for the release too, so nothing beside
  // the row you're reading moves (plan 01a1856fe81375b1bd1d1d86f270a45b, step 5).
  if (!hold.held || kept.pace === undefined) kept.pace = page.data.pace;
  const glide = useGlide(shown.map(rowKey).join("\n"));

  const set = (k: string, v: string | null) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (v) next.set(k, v);
        else next.delete(k);
        return next;
      },
      { replace: true },
    );

  return (
    <>
      <Stands counts={standCounts(shown.map((it) => it.head))} every={SHIP_STANDS} />
      <div className="ship-tools">
        <FacetBox
          className="ship-facet"
          label="Filter commits"
          placeholder="Repository, project, author, stand…"
          facets={[
            { id: "repo", label: "Repository", options: optionsOf(all.map((c) => c.repo)) },
            { id: "project", label: "Project", options: optionsOf(all.map((c) => projectOf(c.repo))) },
            { id: "author", label: "Author", options: optionsOf(all.map((c) => c.author)) },
            {
              id: "stand",
              label: "Stand",
              options: optionsOf(
                all.map((c) => String(c.stand)),
                standWord,
              ),
            },
            { id: "host", label: "Host", options: HOSTS },
            { id: "kind", label: "Kind", options: KINDS },
          ]}
          chosen={chosen}
          onChosen={(next) =>
            setParams(
              (prev) => {
                const p = new URLSearchParams(prev);
                for (const k of FACET_KEYS) {
                  const v = next[k] ?? [];
                  if (v.length) p.set(k, v.join(","));
                  else p.delete(k);
                }
                return p;
              },
              { replace: true },
            )
          }
        />
        <SelectField className="ship-sort" label="Sort commits" hideLabel value={sort} onChange={(v) => set("sort", v === "needs" ? null : v)} options={SORTS} />
      </div>
      <Pace pace={kept.pace} />
      {items.length === 0 ? (
        <EmptyState
          title="No commits yet"
          action={
            <div className="flex flex-wrap justify-center gap-2">
              <Button size="sm" variant="primary" onClick={() => onOpenCi("run")}>
                Run workflow
              </Button>
              <Button size="sm" variant="secondary" onClick={() => onOpenCi("init")}>
                Initialize CI
              </Button>
            </div>
          }
        >
          Commits show here from their first push: their runs, their review, their way to production.
        </EmptyState>
      ) : (
        <ul
          className="ship-list"
          aria-label="Repositories"
          {...holdProps}
          ref={(el) => {
            glide(el);
            holdRef(el);
          }}
        >
          {shown.map((it) => (
            <Row key={rowKey(it)} item={it} narrow={narrow} reload={page.reload} open={opened.has(rowKey(it))} onOpen={(o) => toggle(rowKey(it), o)} />
          ))}
        </ul>
      )}
    </>
  );
}

/**
 * The pace line under the list bar, as f-ship draws it (plan 01a1856fe81375b1bd1d1d86f270a45b, step
 * 5): what's in flight and the agents behind it, what each environment runs and how far production
 * is behind, and the runners on production's commit. One line, scrolling sideways when it doesn't
 * fit; it keeps its height when the server sends none.
 */
function Pace({ pace }: { pace?: ShipPace }) {
  const repos = new Set(pace?.envs.map((e) => e.repo) ?? []);
  return (
    <p className="ship-pace" aria-label="Pace">
      {pace ? (
        <>
          <span>
            <b>{pace.in_flight}</b> in flight · <b>{pace.agents}</b> agent{pace.agents === 1 ? "" : "s"}
          </span>
          {pace.envs.map((e) => (
            <span key={`${e.repo} ${e.environment}`}>
              {repos.size > 1 ? `${e.repo.split("/").pop() ?? e.repo} ` : ""}
              {e.environment} <span className="ship-pace__sha">{e.short}</span>
              {e.behind !== null && (
                <>
                  {" "}
                  · <b>{e.behind}</b> behind
                </>
              )}
            </span>
          ))}
          {pace.runners && (
            <span>
              runners <b>{pace.runners.on}</b>/{pace.runners.of}
            </span>
          )}
        </>
      ) : (
        "\u00a0"
      )}
    </p>
  );
}

const Row = React.memo(
  function Row({ item, narrow, reload, open, onOpen }: { item: Item; narrow: Narrow; reload: () => void; open: boolean; onOpen: (open: boolean) => void }) {
    counted("ship/row");
    const c = item.head;
    // Each press of the Diff (Review) button, counted, so a press with the row open asks again.
    const [reveal, setReveal] = React.useState(0);
    // One environment flag: production when it runs there, else the first it runs in.
    const env = c.environments?.find((e) => e.production) ?? c.environments?.[0];
    // Hover-intent gate (150ms) so fast cursor sweeps across rows don't flood low-bandwidth links.
    const warmTimer = React.useRef<number | undefined>(undefined);
    const scheduleWarm = () => {
      if (warmTimer.current !== undefined) window.clearTimeout(warmTimer.current);
      warmTimer.current = window.setTimeout(() => {
        warmTimer.current = undefined;
        warmRow(c);
      }, 150);
    };
    const cancelWarm = () => {
      if (warmTimer.current !== undefined) {
        window.clearTimeout(warmTimer.current);
        warmTimer.current = undefined;
      }
    };
    return (
      // Its review starts loading on deliberate hover or focus into the row (W26-R15).
      <li className="ship-row" data-stand={c.stand} data-glide={rowKey(item)} onPointerEnter={scheduleWarm} onPointerLeave={cancelWarm} onFocus={() => warmRow(c)}>
        <div className="ship-r">
          <button type="button" className="ship-main" aria-expanded={open} onClick={() => onOpen(!open)}>
            <span className="ship-name">{c.repo}</span>
            <span className="ship-line">
              <span className="ship-stand" data-stand={c.stand}>
                <Shimmer on={UNDER_WAY.has(c.stand)} flow={rowKey(item)}>
                  {standWord(c.stand)}
                </Shimmer>
              </span>
              {/* Its newest commit's message, then what that commit is doing (W26-R29). */}
              <span className="ship-text">{[c.message || c.change?.title, c.line].filter(Boolean).join(" · ")}</span>
            </span>
          </button>
          <span className="ship-pips">
            <JourneyStrip pips={strip(c.pips)} />
          </span>
          <span className="ship-metas">
            <span>
              <span className="ship-who">
                <StatusGlyph state={c.author.startsWith("agent:") ? "agent" : "person"} size={12} />
                <span>{whoSaid(c.author)}</span>
              </span>{" "}
              ·{" "}
              <span className="ship-ago">
                <RelTime ts={c.at} />
              </span>
            </span>
            <span className="ship-m2">
              {c.change && <span className="ship-change">{c.change.name}</span>}
              {c.tags?.map((t) => (
                <span key={t} className="ship-tag">
                  {t}
                </span>
              ))}
              {env && (
                <span className="ship-env" data-env={env.production ? "production" : "staging"}>
                  <StatusGlyph state="flag" size={12} />
                  {env.environment}
                </span>
              )}
              <span className="ship-sha">{c.short}</span>
            </span>
          </span>
          <Actions
            commit={c}
            reload={reload}
            onReview={() => {
              onOpen(true);
              setReveal((n) => n + 1);
            }}
          />
          <button type="button" className="ship-go" aria-expanded={open} aria-label={`${open ? "Close" : "Open"} ${c.repo}`} onClick={() => onOpen(!open)}>
            <ChevronDown size={16} />
          </button>
        </div>
        {open && (
          <Loadable
            label="Loading its commits"
            fallback={
              <div className="ship-open">
                <ShipCommitsSlot repo={c.repo} />
                <Loading label="Loading its review" block />
              </div>
            }
          >
            <RepoDropdown head={c} narrow={narrow} reveal={reveal} />
          </Loadable>
        )}
      </li>
    );
  },
  // A row renders only when its item does (a stable reference while it reads the same), its open
  // state flips, the facets its commits narrow by change, or its own state does (the Diff button's
  // count); reload and onOpen are made each render but always do the same thing (W26-R15, AC06).
  (a, b) => a.item === b.item && a.open === b.open && a.narrow.host === b.narrow.host && a.narrow.kind === b.narrow.kind,
);

/**
 * The row's paired actions, each through the endpoint it names; Review opens the item at its files.
 * One on its way says so, holding neither the other nor another row's (W21-R15).
 */
function Actions({ commit, reload, onReview }: { commit: ShipCommit; reload: () => void; onReview: () => void }) {
  const navigate = useNavigate();
  const send = async (a: ShipAction) => {
    try {
      // A hand-off is signed in this browser, with its own key; one kiln signed for you says why,
      // and, on a page that isn't secure, how to sign your own (docs/ci.md W27-R08).
      const { answer, unsigned } = a.name === "hand_off" ? await shipApi.handOff(a) : { answer: await shipApi.act(a), unsigned: undefined };
      const signedForYou = (answer as { custody?: { kiln_signed_for_you?: boolean } } | null)?.custody?.kiln_signed_for_you === true;
      const how = browserSigns() ? "" : " Over https, this browser signs its own.";
      toast({
        title: `${ACTION_WORD[a.name] ?? a.name}: ${commit.change?.name ?? commit.short}`,
        description: signedForYou ? `kiln signed the hand-off for you: ${unsigned ?? "it didn't take this browser's signature"}.${how}` : undefined,
        tone: "succeeded",
      });
      invalidate("ship/");
      reload();
    } catch (e) {
      toast({ title: `${ACTION_WORD[a.name] ?? a.name} didn't go`, description: errorMessage(e), tone: "failed" });
    }
  };
  const [act, acting] = useActions((_name: string, a: ShipAction) => (a.name === "review" && commit.change ? onReview() : send(a)));
  const acts = (commit.actions ?? []).slice(0, 2);
  // Always a pair of one width: a slot no action fills keeps its place, unseen.
  const slot = (k: number) => (
    <span key={`slot-${k}`} className="ship-act-slot" aria-hidden="true">
      <Button size="xs" variant="secondary" tabIndex={-1} disabled>
        ·
      </Button>
    </span>
  );
  if (acts.length === 0) return <span className="ship-acts">{[slot(0), slot(1)]}</span>;
  return (
    <span className="ship-acts">
      {acts.map((a, i) => (
        <Button
          key={a.name}
          size="xs"
          variant={i === 0 ? "primary" : "secondary"}
          pending={acting(a.name)}
          onClick={() => (a.method === "GET" && !commit.change ? navigate(a.path.replace(/^\/api/, "")) : act(a.name, a))}
        >
          {ACTION_WORD[a.name] ?? a.name}
        </Button>
      ))}
      {acts.length === 1 && slot(1)}
    </span>
  );
}
