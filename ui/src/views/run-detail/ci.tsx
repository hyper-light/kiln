/** The CI engine's part of the run page (docs/ci.md W21-R04): attempts, reruns, and what a run
 * leaves behind (summaries, annotations, artifacts, the actions it pinned). */
import * as React from "react";
import { RotateCcw, Square } from "lucide-react";
import {
  ci,
  reviewOf,
  waitSentence,
  type CiAnnotation,
  type CiArtifact,
  type CiCacheMeta,
  type CiCacheStatus,
  type CiFlow,
  type CiGraph,
  type CiLeg,
  type CiMetric,
  type CiPendingDeployment,
  type CiRunDetail,
  type CiSummary,
  type CiTest,
  type RerunMode,
} from "@/api/ci";
import type { Run, ServerEvent, Status } from "@/api/types";
import { Button } from "@/components/ui/button";
import { Confirm, Panel, SelectField, TextField } from "@/components/ui/misc";
import { useAuth } from "@/lib/auth";
import { labelOf, useLabels } from "@/lib/data";
import { Link } from "@/lib/router";
import { toast } from "@/components/ui/toast";
import { useActions, useHold } from "@/lib/action";
import { formatBytes, formatDuration, isActive, isTerminal, shortIds } from "@/lib/format";
import { invalidate, preload, useSuspenseResource, type ResourceOptions } from "@/lib/resource";
import { cn } from "@/lib/utils";
import { DataFlow } from "./flow";

/** Subscribe any resource scoped to run `id` to WS `run` and `job` events for that run alone (Bugbash #7). */
export function runResourceOpts(id: string, pollMs?: number): Pick<ResourceOptions, "on" | "relevant" | "pollMs"> {
  return {
    on: ["run", "job"],
    relevant: (ev) => (ev.type === "run" && ev.run.id === id) || (ev.type === "job" && ev.job.run_id === id),
    ...(pollMs ? { pollMs } : {}),
  };
}

/** Subscribe a leg-scoped resource to WS `job` events for that leg alone (Bugbash #7). */
export function legResourceOpts(legId: string): Pick<ResourceOptions, "on" | "relevant"> {
  return {
    on: ["job"],
    relevant: (ev) => ev.type === "job" && ev.job.id === legId,
  };
}

const pick = <T,>(next: T | undefined, prev: T): T => (next !== undefined ? next : prev);

/** Fallback on 403/404/405/501 so one unsupported optional CI endpoint never hides the rest of the run. */
function optionalCi<T>(p: Promise<T>, empty: T): Promise<T> {
  return p.catch((e: unknown) => {
    const status = (e as { status?: number } | null)?.status;
    if (status === 403 || status === 404 || status === 405 || status === 501) return empty;
    throw e;
  });
}

/** Map a live WS `Status` to its normalized CI conclusion without waiting on a refetch. */
export function conclusionForStatus(status: string, current: string | null): string | null {
  if (status === "succeeded") return "success";
  if (status === "failed") return "failure";
  if (status === "cancelled") return "cancelled";
  if (status === "skipped") return "skipped";
  if (status === "timed_out") return "timed_out";
  if (status === "queued" || status === "pending" || status === "running") return null;
  return current;
}

/** Whether a CI run is still active (shows Cancel rather than Rerun), derived from live run & leg state (Bugbash #7). */
export function isCiRunActive(detail: CiRunDetail, liveRun?: Pick<Run, "status" | "finished_at"> | null): boolean {
  const status = liveRun?.status ?? detail.run.status;
  const finished = liveRun ? liveRun.finished_at : detail.run.finished_at;
  if (isTerminal(status as Status)) return false;
  if (finished != null) return false;
  if (isActive(status as Status)) return true;
  return detail.legs.some((l) => isActive(l.status as Status));
}

/** Patch `CiRunDetail` in place from a live WS `run` or `job` event so Cancel/Rerun flip without waiting on SQLite polling (Bugbash #7). */
export function applyCiRunEvent(detail: CiRunDetail | null, ev: ServerEvent, runId: string): CiRunDetail | null {
  if (!detail) return detail;
  if (ev.type === "run" && ev.run.id === runId) {
    const nextConclusion = conclusionForStatus(ev.run.status, detail.run.conclusion);
    return {
      ...detail,
      run: {
        ...detail.run,
        status: ev.run.status,
        conclusion: nextConclusion,
        started_at: pick(ev.run.started_at, detail.run.started_at),
        finished_at: pick(ev.run.finished_at, detail.run.finished_at),
        error: pick(ev.run.error, detail.run.error),
      },
    };
  }
  if (ev.type === "job" && ev.job.run_id === runId) {
    const idx = detail.legs.findIndex((l) => l.id === ev.job.id);
    if (idx === -1) return detail;
    const prev = detail.legs[idx]!;
    const updated: CiLeg = {
      ...prev,
      status: ev.job.status,
      conclusion: conclusionForStatus(ev.job.status, prev.conclusion),
      runner: pick(ev.job.agent, prev.runner),
      executor: pick(ev.job.executor, prev.executor),
      attempt: pick(ev.job.attempt, prev.attempt),
      queued_at: pick(ev.job.queued_at, prev.queued_at),
      started_at: pick(ev.job.started_at, prev.started_at),
      finished_at: pick(ev.job.finished_at, prev.finished_at),
      exit_code: pick(ev.job.exit_code, prev.exit_code),
      error: pick(ev.job.error, prev.error),
      wait_reason: isTerminal(ev.job.status) ? null : prev.wait_reason,
    };
    const legs = detail.legs.slice();
    legs[idx] = updated;
    return { ...detail, legs };
  }
  return detail;
}

/** Patch `CiGraph` in place from a live WS `job` event (Bugbash #7). */
export function applyCiGraphEvent(graph: CiGraph, ev: ServerEvent, runId: string): CiGraph {
  if (ev.type !== "job" || ev.job.run_id !== runId) return graph;
  let changed = false;
  const nodes = graph.nodes.map((node) => {
    const idx = node.legs.findIndex((l) => l.id === ev.job.id);
    if (idx === -1) return node;
    changed = true;
    const prev = node.legs[idx]!;
    const legs = node.legs.slice();
    legs[idx] = {
      ...prev,
      status: ev.job.status,
      conclusion: conclusionForStatus(ev.job.status, prev.conclusion),
      wait_reason: isTerminal(ev.job.status) ? null : prev.wait_reason,
    };
    const started_at = ev.job.started_at != null && (node.started_at == null || ev.job.started_at < node.started_at) ? ev.job.started_at : node.started_at;
    const finished_at = ev.job.finished_at != null && (node.finished_at == null || ev.job.finished_at > node.finished_at) ? ev.job.finished_at : node.finished_at;
    return { ...node, legs, started_at, finished_at };
  });
  return changed ? { ...graph, nodes } : graph;
}

export interface CacheBadgeInfo {
  kind: CiCacheStatus;
  label: string;
  title: string;
}

/** Normalized provider-agnostic cache explainability badge for a leg or step. */
export function cacheBadgeOf(meta: (CiCacheMeta & { reused_from?: string | null; work?: (CiCacheMeta & { summary?: string | null }) | null }) | null | undefined): CacheBadgeInfo | null {
  if (!meta) return null;
  const status = meta.cache_status ?? meta.work?.cache_status ?? null;
  const reason = meta.cache_reason ?? meta.work?.cache_reason ?? meta.work?.summary ?? null;
  if (meta.quarantined === true || meta.work?.quarantined === true || status === "quarantined") {
    return { kind: "quarantined", label: "Quarantined", title: reason ?? "Excluded from cache reuse after nondeterminism verification mismatch" };
  }
  if (meta.early_cutoff === true || meta.work?.early_cutoff === true || status === "cutoff") {
    return { kind: "cutoff", label: "Early cutoff", title: reason ?? "Output digest matched prior run; downstream work skipped" };
  }
  if (status === "hit" || meta.cache_hit === true || meta.work?.cache_hit === true || Boolean(meta.reused_from)) {
    return { kind: "hit", label: "Cache hit", title: reason ?? "Reused verified cached result" };
  }
  if (status === "miss") {
    return { kind: "miss", label: "Cache miss", title: reason ?? "Executed fresh; no matching verified cache entry" };
  }
  return null;
}

const CACHE_BADGE_TONE: Record<CiCacheStatus, string> = {
  hit: "border-[#3c635c] bg-[#13221f] text-[#b8d9d2]",
  cutoff: "border-[#465b75] bg-[#141d28] text-[#a6c4ed]",
  quarantined: "border-[#6b4d34] bg-[#241a12] text-[#e0b87a]",
  miss: "border-[#2c313b] bg-[#121418] text-[#93a1b4]",
};

/** Inline explainability badge for leg/step cache hit, early cutoff, miss, or nondeterminism quarantine. */
export function CacheBadge({
  meta,
  className,
}: {
  meta: (CiCacheMeta & { reused_from?: string | null; work?: (CiCacheMeta & { summary?: string | null }) | null }) | null | undefined;
  className?: string;
}) {
  const badge = cacheBadgeOf(meta);
  if (!badge) return null;
  return (
    <span
      data-cache-status={badge.kind}
      title={badge.title}
      className={cn("inline-flex shrink-0 items-center rounded-full border px-2 py-0.5 font-mono text-[9.5px] tracking-[0.04em] uppercase", CACHE_BADGE_TONE[badge.kind], className)}
    >
      {badge.label}
    </span>
  );
}

/** Merge normalized pending deployments from `/pending`, inline `pending_deployments`, and leg `wait_reason`. */
export function pendingEnvsOf(detail: CiRunDetail, pending?: readonly CiPendingDeployment[]): CiPendingDeployment[] {
  const byEnv = new Map<string, CiPendingDeployment>();
  for (const item of [...(pending ?? []), ...(detail.pending_deployments ?? [])]) {
    if (!item.environment) continue;
    const prev = byEnv.get(item.environment);
    byEnv.set(item.environment, prev ? { ...prev, ...item } : item);
  }
  for (const leg of detail.legs) {
    const env = reviewOf(leg.wait_reason);
    if (env && !byEnv.has(env)) byEnv.set(env, { environment: env });
  }
  return [...byEnv.values()];
}

const flowOpts = (id: string): ResourceOptions<CiFlow> => runResourceOpts(id, 30_000);

const Markdown = React.lazy(() => import("@/lib/markdown").then((m) => ({ default: m.MarkdownBody })));
const TerminalSession = React.lazy(() => import("@/views/terminal/session").then((m) => ({ default: m.TerminalSession })));

/** A leg's key, as the graph groups it: a matrix leg's job, without its values. */
export function nodeKey(legKey: string): string {
  const i = legKey.indexOf(" (");
  return i > 0 ? legKey.slice(0, i) : legKey;
}

/** The graph nodes on the run's critical path, by the keys the graph uses. */
export function criticalKeys(detail: CiRunDetail, path: string[]): Set<string> {
  const on = new Set(path);
  return new Set(detail.legs.filter((l) => l.job && on.has(l.job)).map((l) => nodeKey(l.key)));
}

/** The attempt shown, and the run's attempts to choose from. */
export function AttemptSelect({ current, shown, onChange }: { current: number; shown: number; onChange: (n: number) => void }) {
  if (current < 2) return null;
  const options = Array.from({ length: current }, (_, i) => current - i).map((n) => ({ value: String(n), label: n === current ? `Attempt ${n} (latest)` : `Attempt ${n}` }));
  return <SelectField label="Attempt" hideLabel value={String(shown)} onChange={(v) => onChange(Number(v))} options={options} className="w-44" />;
}

/** "Edit workflow": the run's workflow in the editor, at the run's branch (W21-R06). */
export function EditWorkflowLink({ detail }: { detail: CiRunDetail }) {
  const { run } = detail;
  const to = `/workflows?repo=${encodeURIComponent(run.repo)}&path=${encodeURIComponent(run.workflow)}&ref=${encodeURIComponent(run.branch)}`;
  return (
    <Link to={to} className="text-link font-mono text-[11px]">
      Edit workflow
    </Link>
  );
}

/** The run's workflow in Insights: its durations, success and where its time goes (W21-R12). */
export function WorkflowInsightsLink({ detail }: { detail: CiRunDetail }) {
  const { run } = detail;
  return (
    <Link to={`/insights?repo=${encodeURIComponent(run.repo)}&workflow=${encodeURIComponent(run.workflow)}`} className="text-link font-mono text-[11px]">
      Workflow insights
    </Link>
  );
}

/** The run against the last green run of its workflow and branch (W19-R03). */
export function CompareLink({ detail }: { detail: CiRunDetail }) {
  return (
    <Link to={`/runs/${encodeURIComponent(detail.run.id)}/compare`} className="text-link font-mono text-[11px]">
      Compare with last green
    </Link>
  );
}

/** Rerun (all, failed, one job; with debug logging) and Cancel, where the run's header is. */
export function CiRunActions({
  detail,
  liveRun,
  jobs,
  pending,
}: {
  detail: CiRunDetail;
  liveRun?: Pick<Run, "status" | "finished_at"> | null;
  jobs: string[];
  /** Normalized pending deployments when already supplied (otherwise read live via `/pending`). */
  pending?: CiPendingDeployment[];
}) {
  const { run } = detail;
  const active = isCiRunActive(detail, liveRun);
  const failed = detail.legs.some(
    (l) => l.conclusion === "failure" || l.conclusion === "cancelled" || l.conclusion === "timed_out" || l.status === "failed" || l.status === "cancelled" || l.status === "timed_out",
  );
  const [pickedMode, setPickedMode] = React.useState<string | null>(null);
  const [debug, setDebug] = React.useState(false);
  const [keepFailed, setKeepFailed] = React.useState(false);
  const [fresh, setFresh] = React.useState(false);
  const [confirm, setConfirm] = React.useState(false);
  const debugId = React.useId();
  const keepId = React.useId();
  const freshId = React.useId();

  // Cancel and Rerun each say their own request is on its way (W21-R15).
  const [go, going] = useActions(async (_: string, fn: () => Promise<unknown>, ok: string) => {
    try {
      await fn();
      toast({ title: ok, tone: "info" });
      invalidate(`run/${run.id}`);
      invalidate(`ci-run/${run.id}`);
      invalidate("runs/");
    } finally {
      setConfirm(false);
    }
  }, "Action failed");

  if (active) {
    return (
      <div className="flex flex-col items-start gap-3 md:items-end">
        <RunApproval detail={detail} />
        {pending !== undefined ? (
          <DeployReview detail={detail} pending={pending} />
        ) : (
          <React.Suspense fallback={<DeployReview detail={detail} />}>
            <LiveDeployReview detail={detail} />
          </React.Suspense>
        )}
        <Button variant="danger" aria-expanded={confirm} pending={going("cancel") && !confirm} disabled={going("cancel")} onClick={() => setConfirm(!confirm)}>
          <Square /> Cancel
        </Button>
        {confirm && (
          <Confirm
            label={`Cancel ${run.repo} #${run.number}?`}
            tone="danger"
            actions={
              <>
                <Button size="xs" variant="danger" pending={going("cancel")} disabled={going("cancel")} onClick={() => go("cancel", () => ci.cancel(run.id), "Cancellation requested")}>
                  Cancel run
                </Button>
                <Button size="xs" variant="ghost" onClick={() => setConfirm(false)}>
                  Keep running
                </Button>
              </>
            }
          >
            <p className="font-medium text-[#e4e5e7]">{`Cancel ${run.repo} #${run.number}?`}</p>
            <p>Running steps are interrupted; steps that run always (and post steps) still run.</p>
          </Confirm>
        )}
      </div>
    );
  }

  const options = [...(failed ? [{ value: "failed", label: "Failed jobs" }] : []), { value: "all", label: "All jobs" }, ...jobs.map((j) => ({ value: `job:${j}`, label: `Job: ${j}` }))];
  const defaultMode = failed ? "failed" : "all";
  const effectiveMode = pickedMode && options.some((o) => o.value === pickedMode) ? pickedMode : defaultMode;
  const [m, job] = effectiveMode.startsWith("job:") ? (["job", effectiveMode.slice(4)] as const) : ([effectiveMode as RerunMode, null] as const);
  return (
    <div className="flex flex-wrap items-center gap-2 md:justify-end">
      <SelectField label="What to rerun" hideLabel value={effectiveMode} onChange={setPickedMode} options={options} className="w-48" />
      <label htmlFor={debugId} className="inline-flex min-h-9 items-center gap-2 text-[12.5px] text-[#b0b4be]">
        <input id={debugId} type="checkbox" className="check" checked={debug} onChange={(e) => setDebug(e.target.checked)} />
        Debug logging
      </label>
      <label htmlFor={keepId} className="inline-flex min-h-9 items-center gap-2 text-[12.5px] text-[#b0b4be]" title="A leg that fails is kept for 30 minutes to look into, with a terminal">
        <input id={keepId} type="checkbox" className="check" checked={keepFailed} onChange={(e) => setKeepFailed(e.target.checked)} />
        Keep failed legs
      </label>
      {detail.actions.length > 0 && (
        <label htmlFor={freshId} className="inline-flex min-h-9 items-center gap-2 text-[12.5px] text-[#b0b4be]" title="The actions' versions looked up again, instead of the ones this run pinned">
          <input id={freshId} type="checkbox" className="check" checked={fresh} onChange={(e) => setFresh(e.target.checked)} />
          Fresh actions
        </label>
      )}
      <Button variant="primary" pending={going("rerun")} onClick={() => go("rerun", () => ci.rerun(run.id, m, job, debug, keepFailed, fresh), `Attempt ${run.attempt + 1} started`)}>
        <RotateCcw /> Rerun
      </Button>
    </div>
  );
}

/** An approval's two answers. */
type Answer = "approved" | "rejected";

/** An outside contributor's run, waiting for a maintainer before any job starts: approved or
 * rejected in place, in one step (W18-R06). */
function RunApproval({ detail }: { detail: CiRunDetail }) {
  const { run } = detail;
  // Approve and Reject are one decision (W21-R15): the one pressed says it's on its way, the other
  // held until it's back.
  const decision = useHold("Approval failed");
  const decide = (state: Answer) =>
    decision.change(state, async () => {
      await ci.approve(run.id, [], state, "");
      toast({ title: state === "approved" ? "Approved: the run starts" : "Rejected: the run is cancelled", tone: "info" });
      invalidate(`run/${run.id}`);
      invalidate(`ci-run/${run.id}`);
    });
  const hold = (state: Answer) => ({ pending: decision.doing(state), disabled: decision.held(state) });
  if (run.approval !== "required") return null;
  return (
    <Confirm
      label="Approve the run"
      className="w-full md:w-96"
      actions={
        <>
          <Button size="xs" variant="primary" {...hold("approved")} onClick={() => decide("approved")}>
            Approve and run
          </Button>
          <Button size="xs" variant="ghost" {...hold("rejected")} onClick={() => decide("rejected")}>
            Reject
          </Button>
        </>
      }
    >
      <p className="font-medium text-[#e4e5e7]">{`Waiting for a maintainer: ${shortIds(run.actor)} is an outside contributor`}</p>
      <p className="text-[12.5px] text-[#b0b4be]">Approved, it runs untrusted: no secrets, a read-only token, its network contained.</p>
    </Confirm>
  );
}

/** Reads normalized pending deployments from `/api/ci/runs/:id/pending` live on WS `run`/`job` events. */
function LiveDeployReview({ detail }: { detail: CiRunDetail }) {
  const id = detail.run.id;
  const pending = useSuspenseResource(`ci-run/${id}/pending`, (s) => ci.pending(id, s).catch(() => ({ pending: [] as CiPendingDeployment[] })), runResourceOpts(id)).data.pending;
  return <DeployReview detail={detail} pending={pending} />;
}

/** The deployments a run waits on a review for, decided in place in one step (W15-R04, provider-agnostic). */
export function DeployReview({ detail, pending }: { detail: CiRunDetail; pending?: readonly CiPendingDeployment[] }) {
  const { run } = detail;
  const items = pendingEnvsOf(detail, pending);
  const envs = items.map((p) => p.environment);
  const canApprove = items.some((p) => p.can_approve !== false);
  const [comment, setComment] = React.useState("");
  // One decision, as the run's approval is.
  const decision = useHold("Review failed");
  const decide = (state: Answer) =>
    decision.change(state, async () => {
      await ci.approve(run.id, envs, state, comment);
      toast({ title: state === "approved" ? `Approved: deploying to ${envs.join(", ")}` : "Deployment rejected", tone: "info" });
      invalidate(`run/${run.id}`);
      invalidate(`ci-run/${run.id}`);
    });
  const hold = (state: Answer) => ({ pending: decision.doing(state), disabled: !canApprove || decision.held(state) });
  if (envs.length === 0) return null;
  const label = `Review the deployment to ${envs.join(", ")}`;
  return (
    <Confirm
      label={label}
      className="w-full md:w-96"
      actions={
        <>
          <Button size="xs" variant="primary" {...hold("approved")} onClick={() => decide("approved")}>
            Approve and deploy
          </Button>
          <Button size="xs" variant="ghost" {...hold("rejected")} onClick={() => decide("rejected")}>
            Reject
          </Button>
        </>
      }
    >
      <p className="font-medium text-[#e4e5e7]">{`Waiting for a review to deploy to ${envs.join(", ")}`}</p>
      {!canApprove && <p className="text-[12px] text-[#a6b2c6]">Waiting on required reviewers with approval permission.</p>}
      <TextField label="Comment" placeholder="Optional" value={comment} onChange={(e) => setComment(e.target.value)} />
    </Confirm>
  );
}

/** Run artifacts with direct download links and inline delete when authorized (provider-agnostic). */
export function ArtifactsPanel({ runId, artifacts, canDelete }: { runId: string; artifacts: CiArtifact[]; canDelete?: boolean }) {
  const me = useAuth((s) => (s.kind === "authed" ? s.me : null));
  const allowDelete = canDelete ?? (!me?.can || Boolean(me.can["artifacts.write"]));
  const [confirmId, setConfirmId] = React.useState<number | null>(null);
  const [remove, removing] = useActions(async (_key: string, artifact: CiArtifact) => {
    try {
      await ci.deleteArtifact(runId, artifact.id);
      toast({ title: `Deleted artifact ${artifact.name}`, tone: "info" });
      invalidate(`ci-run/${runId}/artifacts`);
    } finally {
      setConfirmId((cur) => (cur === artifact.id ? null : cur));
    }
  }, "Could not delete artifact");

  if (artifacts.length === 0) return null;
  return (
    <Panel eyebrow={`Artifacts · ${artifacts.length}`} title="Artifacts" bodyClassName="px-0 pb-1">
      <ul className="row-list">
        {artifacts.map((a) => {
          const idKey = String(a.id);
          const asking = confirmId === a.id;
          return (
            <li key={a.id} className="flex min-h-11 flex-wrap items-center gap-x-4 gap-y-1 px-5 py-2">
              <span className="min-w-0 flex-1 truncate text-[13px] text-[#d4dde8]" title={a.digest ? `${a.name} (${a.digest})` : a.name}>
                {a.name}
              </span>
              <span className="font-mono text-[11px] text-[#93a1b4] tabular-nums">{formatBytes(a.size)}</span>
              <span className={cn("font-mono text-[10px]", a.expired ? "text-[#d1aaad]" : "text-[#7f8a9a]")}>
                {a.expired ? "expired" : a.expires_at ? `kept until ${new Date(a.expires_at * 1000).toLocaleDateString()}` : "kept"}
              </span>
              <span className="inline-flex items-center gap-2">
                {!a.expired && (
                  <a
                    href={ci.artifactDownloadUrl(runId, a.id)}
                    download={a.name}
                    aria-label={`Download ${a.name}`}
                    className="inline-flex min-h-8 items-center font-mono text-[11px] text-[#b8d9d2] hover:text-white"
                  >
                    Download
                  </a>
                )}
                {allowDelete &&
                  (asking ? (
                    <>
                      <Button size="xs" variant="danger" pending={removing(idKey)} onClick={() => remove(idKey, a)}>
                        Delete
                      </Button>
                      <Button size="xs" variant="ghost" onClick={() => setConfirmId(null)}>
                        Keep
                      </Button>
                    </>
                  ) : (
                    <Button size="xs" variant="ghost" aria-label={`Delete ${a.name}`} onClick={() => setConfirmId(a.id)}>
                      Delete
                    </Button>
                  ))}
              </span>
            </li>
          );
        })}
      </ul>
    </Panel>
  );
}

/** What the run left: summaries, annotations, artifacts, and the actions it pinned. */
export function CiRunParts({ detail, attempt }: { detail: CiRunDetail; attempt: number | undefined }) {
  const id = detail.run.id;
  const a = attempt ?? "";
  const liveOpts = runResourceOpts(id);
  const readSummaries = (s: AbortSignal) => optionalCi(ci.summaries(id, attempt, s), { summaries: [] as CiSummary[] });
  const readAnnotations = (s: AbortSignal) => optionalCi(ci.annotations(id, attempt, s), { annotations: [] as CiAnnotation[] });
  const readArtifacts = (s: AbortSignal) => optionalCi(ci.artifacts(id, s), { artifacts: [] as CiArtifact[] });
  const readTests = (s: AbortSignal) => optionalCi(ci.tests(id, attempt, s), { counts: {} as Record<string, number>, tests: [] as CiTest[] });
  const readMetrics = (s: AbortSignal) => optionalCi(ci.metrics(id, s), { metrics: [] as CiMetric[] });
  const readFlow = (s: AbortSignal) => optionalCi(ci.flow(id, attempt, s), { outputs: [], exports: [] } as CiFlow);
  // Each read below suspends before the next would start: fetched at once instead.
  preload(`ci-run/${id}/summary/${a}`, readSummaries, liveOpts);
  preload(`ci-run/${id}/annotations/${a}`, readAnnotations, liveOpts);
  preload(`ci-run/${id}/artifacts`, readArtifacts, liveOpts);
  preload(`ci-run/${id}/tests/${a}`, readTests, liveOpts);
  preload(`ci-run/${id}/metrics`, readMetrics, liveOpts);
  preload(`ci-run/${id}/flow/${a}`, readFlow, flowOpts(id));
  const summaries = useSuspenseResource(`ci-run/${id}/summary/${a}`, readSummaries, liveOpts).data.summaries;
  const annotations = useSuspenseResource(`ci-run/${id}/annotations/${a}`, readAnnotations, liveOpts).data.annotations;
  const artifacts = useSuspenseResource(`ci-run/${id}/artifacts`, readArtifacts, liveOpts).data.artifacts;
  const tests = useSuspenseResource(`ci-run/${id}/tests/${a}`, readTests, liveOpts).data;
  const metrics = useSuspenseResource(`ci-run/${id}/metrics`, readMetrics, liveOpts).data.metrics;
  const flow = useSuspenseResource(`ci-run/${id}/flow/${a}`, readFlow, flowOpts(id)).data;
  return (
    <div className="mt-6 flex flex-col gap-4">
      {tests.tests.length > 0 && <Tests list={tests.tests} counts={tests.counts} />}
      {metrics.length > 0 && <Metrics list={metrics} repo={detail.run.repo} />}
      {summaries.length > 0 && (
        <Panel eyebrow={`Summaries · ${summaries.length}`} title="Job summaries">
          <div className="flex flex-col gap-6">
            {summaries.map((s) => (
              <section key={`${s.leg}-${s.step}`} aria-label={`Summary of ${s.leg_key}`}>
                <div className="label mb-2">{s.leg_key}</div>
                <React.Suspense fallback={<p className="empty-line">Rendering…</p>}>
                  <Markdown text={s.markdown} />
                </React.Suspense>
              </section>
            ))}
          </div>
        </Panel>
      )}
      {annotations.length > 0 && <Annotations list={annotations} />}
      <ArtifactsPanel runId={id} artifacts={artifacts} />
      {flow.outputs.length + flow.exports.length > 0 && <DataFlow flow={flow} run={id} />}
      {detail.actions.length > 0 && (
        <Panel
          eyebrow={`Actions · ${detail.actions.length}`}
          title="Pinned actions"
          description="Resolved when the run started; every leg and rerun of it uses these commits."
          bodyClassName="px-0 pb-1"
        >
          <ul className="row-list">
            {detail.actions.map((a) => (
              <li key={a.uses} className="flex min-h-10 flex-wrap items-center gap-x-4 gap-y-1 px-5 py-2 font-mono text-[11.5px]">
                <span className="min-w-0 flex-1 [overflow-wrap:anywhere] text-[#d4dde8]">{a.uses}</span>
                <span className="text-[#a6b2c6]" title={a.sha ?? ""}>
                  {a.sha?.slice(0, 12)}
                </span>
              </li>
            ))}
          </ul>
        </Panel>
      )}
    </div>
  );
}

const OUTCOME_DOT: Record<CiTest["outcome"], string> = { failed: "failed", error: "failed", passed: "succeeded", skipped: "skipped" };

const VERDICT_RANK: Record<string, number> = { regressed: 0, improved: 1, no_clear_difference: 2 };

/** A metric's value, short. */
function metricValue(v: number, unit: string): string {
  const n = Math.abs(v) >= 100 ? v.toFixed(0) : Math.abs(v) >= 1 ? v.toFixed(2) : v.toPrecision(3);
  return unit ? `${n} ${unit}` : n;
}

const pct = (x: number) => `${(x * 100).toFixed(1)}%`;

/** The run's benchmark metrics (W16-R07, R08): clear changes first, each with its interval
 * against the baseline (the default branch's last runs on the same kind of runner), and a link to
 * its trend. */
function Metrics({ list, repo }: { list: CiMetric[]; repo: string }) {
  const sorted = [...list].sort((a, b) => (VERDICT_RANK[a.comparison?.verdict ?? ""] ?? 3) - (VERDICT_RANK[b.comparison?.verdict ?? ""] ?? 3) || a.name.localeCompare(b.name));
  const regressed = list.filter((m) => m.comparison?.verdict === "regressed").length;
  const improved = list.filter((m) => m.comparison?.verdict === "improved").length;
  const eyebrow = [`${list.length} metric${list.length === 1 ? "" : "s"}`, regressed ? `${regressed} regressed` : "", improved ? `${improved} improved` : ""].filter(Boolean).join(" · ");
  return (
    <Panel eyebrow={eyebrow} title="Benchmarks" bodyClassName="px-0 pb-1">
      <ul className="row-list">
        {sorted.map((m, i) => {
          const c = m.comparison;
          const status = c?.verdict === "regressed" ? "failed" : c?.verdict === "improved" ? "succeeded" : "pending";
          return (
            <li key={i} className="flex flex-col gap-1 px-5 py-2.5">
              <span className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
                <i className="dot" data-status={status} aria-hidden="true" />
                <Link to={`/insights?repo=${encodeURIComponent(repo)}&metric=${encodeURIComponent(m.name)}`} className="text-link min-w-0 font-mono text-[12px] [overflow-wrap:anywhere]">
                  {m.name}
                </Link>
                <span className="font-mono text-[12px] text-[#a6b2c6] tabular-nums">{metricValue(m.value, m.unit)}</span>
                <span className="ml-auto font-mono text-[10.5px] text-[#7f8a9a]">{m.leg_key}</span>
              </span>
              <span className="text-[12px] text-[#c5cdd8]">
                {c == null
                  ? "No baseline yet: three runs of the default branch on this kind of runner make one."
                  : c.verdict === "regressed"
                    ? `${pct(c.change)} worse than the baseline (95% interval ${pct(c.low)} to ${pct(c.high)}, ${c.runs} runs)`
                    : c.verdict === "improved"
                      ? `${pct(-c.change)} better than the baseline (95% interval ${pct(-c.high)} to ${pct(-c.low)}, ${c.runs} runs)`
                      : `No clear difference from the baseline (${pct(c.low)} to ${pct(c.high)}, ${c.runs} runs)`}
              </span>
              <span className="font-mono text-[10.5px] [overflow-wrap:anywhere] text-[#7f8a9a]">{m.fingerprint}</span>
            </li>
          );
        })}
      </ul>
    </Panel>
  );
}

/** A test's time, short. */
function testTime(ms: number | null): string {
  if (ms == null) return "";
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
}

/** The run's tests (W16-R03): failures first, each with its message, where it is, its trace, and
 * whether it's quarantined or flaky; what passed folds under one line. */
function Tests({ list, counts }: { list: CiTest[]; counts: Record<string, number> }) {
  const failing = list.filter((t) => t.outcome === "failed" || t.outcome === "error" || t.flaky);
  const rest = list.filter((t) => !failing.includes(t));
  const summary = ["failed", "error", "passed", "skipped"]
    .filter((o) => counts[o])
    .map((o) => `${counts[o]} ${o}`)
    .join(" · ");
  return (
    <Panel eyebrow={summary} title="Tests" bodyClassName="px-0 pb-1">
      <ul className="row-list">
        {failing.map((t) => (
          <TestRow key={`${t.leg}-${t.id}`} t={t} />
        ))}
      </ul>
      {rest.length > 0 && (
        <details className="px-5 py-2">
          <summary className="cursor-pointer font-mono text-[11px] text-[#93a1b4]">{`${rest.length} more: ${rest.filter((t) => t.outcome === "passed").length} passed, ${rest.filter((t) => t.outcome === "skipped").length} skipped`}</summary>
          <ul className="row-list mt-2">
            {rest.map((t) => (
              <TestRow key={`${t.leg}-${t.id}`} t={t} />
            ))}
          </ul>
        </details>
      )}
    </Panel>
  );
}

/** A test's last results on the branch, oldest first (W16-R03): a bar each, a failure taller. */
function Spark({ history }: { history: string }) {
  const n = (of: string) => [...history].filter((o) => of.includes(o)).length;
  const said = [`${n("p")} passed`, n("fe") ? `${n("fe")} failed` : "", n("s") ? `${n("s")} skipped` : ""].filter(Boolean).join(", ");
  return (
    <span className="test-spark" role="img" aria-label={`Its last ${history.length} results: ${said}`} title={`Its last ${history.length} results: ${said}`}>
      {[...history].map((o, i) => (
        <i key={i} data-o={o} />
      ))}
    </span>
  );
}

function TestRow({ t }: { t: CiTest }) {
  return (
    <li className="flex flex-col gap-1 px-5 py-2.5">
      <span className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
        <i className="dot" data-status={OUTCOME_DOT[t.outcome] ?? "pending"} aria-hidden="true" />
        <span className="min-w-0 text-[13px] [overflow-wrap:anywhere] text-[#d4dde8]">
          {t.suite ? <span className="text-[#93a1b4]">{t.suite} </span> : null}
          {t.name}
        </span>
        {t.quarantined && <span className="font-mono text-[10px] tracking-[0.06em] text-[#c9a86a] uppercase">quarantined</span>}
        {t.flaky && (
          <span className="font-mono text-[10px] tracking-[0.06em] text-[#c9a86a] uppercase" title={t.flaky.why}>
            {t.flaky.class === "flaky" ? "flaky" : "probably flaky"}
          </span>
        )}
        {t.history && t.history.length > 1 && <Spark history={t.history} />}
        <span className="ml-auto font-mono text-[10.5px] text-[#7f8a9a] tabular-nums">
          {t.leg_key}
          {t.duration_ms != null ? ` · ${testTime(t.duration_ms)}` : ""}
        </span>
      </span>
      {t.message && <span className="text-[12.5px] leading-[1.55] [overflow-wrap:anywhere] whitespace-pre-wrap text-[#c5cdd8]">{t.message}</span>}
      {t.file && (
        <span className="font-mono text-[11px] text-[#a6b2c6]">
          {t.file}
          {t.line ? `:${t.line}` : ""}
        </span>
      )}
      {t.flaky && <span className="text-[11.5px] text-[#8c8f98]">{t.flaky.why}</span>}
      {t.trace && (
        <details>
          <summary className="cursor-pointer font-mono text-[11px] text-[#93a1b4]">Trace</summary>
          <pre className="mt-1.5 max-h-80 overflow-auto rounded border border-[#22262d] bg-[#0d0f13] px-3 py-2 font-mono text-[11px] leading-[1.5] whitespace-pre-wrap text-[#a6b2c6]">{t.trace}</pre>
        </details>
      )}
    </li>
  );
}

const LEVEL_RANK: Record<string, number> = { error: 0, warning: 1, notice: 2 };

/** An annotation's level as a status dot: errors red, warnings amber, notices hollow. */
function levelDot(level: string): string {
  return level === "error" ? "failed" : level === "warning" ? "timed_out" : "pending";
}

/** Annotations, errors first, each with where it points. */
export function Annotations({ list, title = "Annotations" }: { list: CiAnnotation[]; title?: string }) {
  const sorted = [...list].sort((a, b) => (LEVEL_RANK[a.level] ?? 3) - (LEVEL_RANK[b.level] ?? 3));
  const counts = sorted.reduce<Record<string, number>>((m, a) => ((m[a.level] = (m[a.level] ?? 0) + 1), m), {});
  const summary = Object.entries(counts)
    .map(([l, n]) => `${n} ${l}${n === 1 ? "" : "s"}`)
    .join(" · ");
  return (
    <Panel eyebrow={summary} title={title} bodyClassName="px-0 pb-1">
      <ul className="row-list">
        {sorted.map((a, i) => (
          <li key={i} className="flex flex-col gap-1 px-5 py-2.5">
            <span className="flex min-w-0 items-center gap-2.5">
              <i className="dot" data-status={levelDot(a.level)} aria-hidden="true" />
              <span className="font-mono text-[10px] tracking-[0.06em] text-[#8c8f98] uppercase">{a.level}</span>
              <span className="min-w-0 truncate font-mono text-[10.5px] text-[#93a1b4]">{a.leg_key}</span>
            </span>
            <span className="text-[13px] leading-[1.55] [overflow-wrap:anywhere] whitespace-pre-wrap text-[#d4dde8]">
              {a.title ? <strong className="font-medium">{a.title}: </strong> : null}
              {a.message}
            </span>
            {a.file && (
              <span className="font-mono text-[11px] text-[#a6b2c6]">
                {a.file}
                {a.line ? `:${a.line}` : ""}
                {a.col ? `:${a.col}` : ""}
              </span>
            )}
          </li>
        ))}
      </ul>
    </Panel>
  );
}

/** A CI leg's own notes on its panel: a kept result, its annotations, and why it waits or where it
 * would run (W21-R05, W05-R20). */
/** A leg's attempts when it took more than one, or its one ended with a failure class (each
 * attempt's end, why it failed, and where it ran), and its outputs (W21-R05). */
function Attempts({ legId }: { legId: string }) {
  useLabels();
  const d = useSuspenseResource(`ci-leg/${legId}/detail`, (s) => ci.legDetail(legId, s), legResourceOpts(legId)).data;
  const list = d.attempts ?? [];
  const outputs = Object.entries(d.outputs ?? {});
  return (
    <>
      {(list.length > 1 || list.some((a) => a.class)) && (
        <ul className="row-list" aria-label="Attempts">
          {list.map((a) => {
            const took = a.started_at && a.finished_at ? formatDuration(a.finished_at - a.started_at) : null;
            return (
              <li key={a.number} className="flex flex-wrap items-center gap-x-2.5 gap-y-1 px-5 py-2">
                <i className="dot" data-status={a.conclusion === "success" ? "succeeded" : a.conclusion ? "failed" : a.status} aria-hidden="true" />
                <span className="font-mono text-[11px] text-[#d4dde8]">Attempt {a.number}</span>
                <span className="font-mono text-[11px] text-[#a6b2c6]">{a.conclusion ?? a.status}</span>
                {a.class && <span className="font-mono text-[10px] tracking-[0.06em] text-[#c9a86a] uppercase">{a.class}</span>}
                <span className="ml-auto font-mono text-[10.5px] text-[#7f8a9a]">
                  {[a.runner && labelOf(a.runner), a.executor, took, a.exit_code !== null && a.exit_code !== 0 ? `exit ${a.exit_code}` : null].filter(Boolean).join(" · ")}
                </span>
                {a.error && <span className="w-full font-mono text-[10.5px] [overflow-wrap:anywhere] text-[#d1aaad]">{a.error}</span>}
              </li>
            );
          })}
        </ul>
      )}
      {outputs.length > 0 && (
        <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1 border-t border-[#28313d] px-5 py-3 font-mono text-[11px]" aria-label="Outputs">
          {outputs.map(([k, v]) => (
            <React.Fragment key={k}>
              <dt className="text-[#93a1b4]">{k}</dt>
              <dd className="[overflow-wrap:anywhere] text-[#d4dde8]">{v}</dd>
            </React.Fragment>
          ))}
        </dl>
      )}
    </>
  );
}

export function CiLegExtras({
  runId,
  attempt,
  legId,
  status,
  reused,
  keptUntil,
  leg,
}: {
  runId: string;
  attempt: number | undefined;
  legId: string;
  status: string;
  /** The leg whose result it took over, and that leg's run. */
  reused: { leg: string; run: string | null; number: number | null } | null;
  keptUntil?: number | null;
  leg?: CiLeg | null;
}) {
  const annotations = useSuspenseResource(
    `ci-run/${runId}/annotations/${attempt ?? ""}`,
    (s) => optionalCi(ci.annotations(runId, attempt, s), { annotations: [] as CiAnnotation[] }),
    runResourceOpts(runId),
  ).data.annotations.filter((a) => a.leg === legId);
  const cacheBadge = cacheBadgeOf(leg);
  return (
    <div className="border-t border-[#28313d]">
      <LegDebug runId={runId} legId={legId} running={status === "running"} keptUntil={keptUntil ?? null} />
      {cacheBadge && (
        <div className="flex flex-wrap items-center gap-2.5 border-b border-[#1d2128] px-5 py-2.5">
          <CacheBadge meta={leg} />
          <span className="font-mono text-[11px] text-[#a6b2c6]">{cacheBadge.title}</span>
        </div>
      )}
      {reused && (reused.run === null || reused.run === runId) && <p className="px-5 py-3 font-mono text-[11px] text-[#a6b2c6]">Kept from the last attempt: this rerun didn't run it again.</p>}
      {reused && reused.run !== null && reused.run !== runId && (
        <p className="px-5 py-3 font-mono text-[11px] text-[#a6b2c6]">
          Reused from{" "}
          <Link to={`/runs/${encodeURIComponent(reused.run)}/jobs/${encodeURIComponent(reused.leg)}`} className="text-link font-mono text-[11px]">
            run #{reused.number ?? "?"}
          </Link>
          : its inputs were the same, so it didn't run again.
        </p>
      )}
      {(status === "failed" || status === "timed_out") && (
        <p className="px-5 py-3">
          <Link to={`/runs/${encodeURIComponent(runId)}/compare?leg=${encodeURIComponent(legId)}`} className="text-link font-mono text-[11px]">
            What changed since the last green run
          </Link>
        </p>
      )}
      <React.Suspense fallback={null}>
        <Attempts legId={legId} />
      </React.Suspense>
      {status === "queued" && (
        <React.Suspense fallback={<p className="px-5 py-3 font-mono text-[11px] text-[#7f8a9a]">Asking the scheduler why it waits…</p>}>
          <WhyWaiting legId={legId} />
        </React.Suspense>
      )}
      {annotations.length > 0 && (
        <ul className="row-list">
          {annotations.map((a, i) => (
            <li key={i} className="flex flex-col gap-1 px-5 py-2.5">
              <span className="flex items-center gap-2.5">
                <i className="dot" data-status={levelDot(a.level)} aria-hidden="true" />
                <span className="font-mono text-[10px] tracking-[0.06em] text-[#8c8f98] uppercase">{a.level}</span>
                {a.step !== null && <span className="font-mono text-[10px] text-[#6d7078]">step {String(a.step + 1).padStart(2, "0")}</span>}
              </span>
              <span className="text-[13px] leading-[1.55] [overflow-wrap:anywhere] whitespace-pre-wrap text-[#d4dde8]">{a.message}</span>
              {a.file && (
                <span className="font-mono text-[11px] text-[#a6b2c6]">
                  {a.file}
                  {a.line ? `:${a.line}` : ""}
                  {a.col ? `:${a.col}` : ""}
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/** Why a queued leg waits, and each runner's checks against it. */
const noop = () => {};

/** A running or kept leg's terminal, and a kept one's time left with Extend and Release (W17-R01, R02). */
function LegDebug({ runId, legId, running, keptUntil }: { runId: string; legId: string; running: boolean; keptUntil: number | null }) {
  const [open, setOpen] = React.useState(false);
  // Keep and Release change one leg's time: one at a time (W21-R15), the other held meanwhile.
  const time = useHold("Action failed");
  const act = (what: "keep" | "release", fn: () => Promise<unknown>, ok: string) =>
    time.change(what, async () => {
      await fn();
      toast({ title: ok, tone: "info" });
      invalidate(`run/${runId}`);
      invalidate(`ci-run/${runId}`);
    });
  const hold = (what: "keep" | "release") => ({ pending: time.doing(what), disabled: time.held(what) });
  const [state, setState] = React.useState<string | null>(null);
  const kept = keptUntil !== null && keptUntil * 1000 > Date.now();
  if (!running && !kept) return null;
  const minutes = kept ? Math.max(1, Math.round((keptUntil * 1000 - Date.now()) / 60000)) : 0;
  return (
    <div className="border-b border-[#28313d]">
      <div className="flex flex-wrap items-center gap-2 px-5 py-3">
        <span className="mr-auto font-mono text-[11px] text-[#a6b2c6]">{kept ? `Kept to look into for ${minutes} more minute${minutes === 1 ? "" : "s"}` : "Running"}</span>
        <Button size="xs" variant={open ? "ghost" : "primary"} aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Close terminal" : "Open terminal"}
        </Button>
        {kept && (
          <>
            <Button size="xs" variant="ghost" {...hold("keep")} onClick={() => act("keep", () => ci.keep(legId, 30), "Kept 30 more minutes")}>
              Keep 30 more minutes
            </Button>
            <Button size="xs" variant="ghost" {...hold("release")} onClick={() => act("release", () => ci.release(legId), "Released")}>
              Release
            </Button>
          </>
        )}
      </div>
      {open && (
        <div className="leg-terminal">
          <React.Suspense fallback={<p className="px-5 py-3 font-mono text-[11px] text-[#7f8a9a]">Opening the terminal…</p>}>
            <TerminalSession
              tabId={legId}
              sessionId={null}
              target=""
              endpoint={`/api/ci/legs/${encodeURIComponent(legId)}/terminal`}
              active
              fontSize={13}
              copyOnSelect={false}
              deviceKeyboard
              onState={(_, s) => setState(s.kind === "error" ? s.message : s.kind === "exited" ? "The shell exited." : null)}
              onTitle={noop}
              onSession={noop}
              onClosed={() => setOpen(false)}
            />
          </React.Suspense>
        </div>
      )}
      {open && state && <p className="px-5 py-2 font-mono text-[11px] text-[#d1aaad]">{state}</p>}
    </div>
  );
}

function WhyWaiting({ legId }: { legId: string }) {
  const r = useSuspenseResource(`ci-routing/${legId}`, (s) => ci.routing(legId, s), { on: ["job"] }).data;
  const labels = useLabels();
  const why = waitSentence(r.wait_reason, labels);
  return (
    <div className="px-5 py-3">
      {why && <p className="text-[13px] text-[#d4dde8]">{why}</p>}
      {r.runners.length > 0 && (
        <ul className="mt-2 flex flex-col gap-1.5">
          {r.runners.map((x) => {
            const failing = x.checks.filter((c) => !c.pass);
            return (
              <li key={x.runner} className="font-mono text-[11px] leading-[1.6] text-[#a6b2c6]">
                <span className={x.eligible ? "text-[#b8d9d2]" : "text-[#d1aaad]"}>{labelOf(x.name, labels)}</span>
                {x.eligible ? (x.room ? " — can take it" : " — eligible, busy") : ` — ${failing.map((c) => `needs ${c.requirement}, has ${c.value || "nothing"}`).join("; ")}`}
                {!x.connected && " (offline)"}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
