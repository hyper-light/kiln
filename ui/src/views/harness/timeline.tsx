/**
 * An agent's work as turns: what you asked, the steps it took (grouped: "Read 6 files",
 * "Edited 3 files +42 −7", "Ran cargo test — 2 failed"), its notes along the way, and its answer.
 * Every step opens into a view made for its kind: real diffs, command output with exit codes,
 * the files it read, the subagent it started.
 */
import * as React from "react";
import {
  ArrowDown,
  ArrowUpLeft,
  ArrowUpRight,
  ChevronRight,
  CircleAlert,
  Copy,
  CornerDownRight,
  Download,
  FileDown,
  GitBranch,
  GitFork,
  Info,
  Pencil,
  Reply,
  SquarePlus,
  TriangleAlert,
  Undo2,
  X,
} from "lucide-react";
import { useSession, type Approval, type Command, type Compacting, type Delivery, type HEvent, type Meta, type Outgoing, type QueueItem, type SessionStore, type Task } from "@/api/harness";
import { labelOf, useLabels, withLabels } from "@/lib/data";
import { Link, useNavigate } from "@/lib/router";
import { useNow } from "@/lib/hooks";
import { cn } from "@/lib/utils";
import { saysSignedOut } from "./signed-out";
import {
  changesetOf,
  diffStats,
  duration,
  relPath,
  shareTurns,
  stepStatus,
  stepSummary,
  taskDot,
  taskDuration,
  taskLive,
  taskOfCall,
  tokens,
  turnsFrom,
  turnsOf,
  type Item,
  type Step,
  type ToolEvent,
  type Turn,
  type TurnsMemo,
} from "./derive";
import type { Decide } from "./approval";
import { DiffStat, FileDiffView } from "./diff";
import { MsgMenu, type MenuGroup, type MenuRow } from "./msgmenu";
import { startFrom } from "./new-agent-draft";
import { fileUrl, keptFor, kindOf, resolvePath } from "./files";
import { toast } from "@/components/ui/toast";
import { Button } from "@/components/ui/button";
import { bringIntoView, elementOf, FindNowContext, mark, useRevealed, type FindNow } from "./find";
import { Output, ToolIcon } from "./parts";
import { Prose } from "./prose";
import { FilesContext, type ConversationFiles } from "./files";
import { PageView } from "./page";
import { pageOf } from "./page-of";
import { LiveView } from "./live";
import { liveOf } from "./live-of";
import { SavePlan, todosAsPlan } from "@/views/plans/save";
import { researchCall } from "@/api/research";
import { defCall } from "./definition-parts";
import { Loadable } from "@/components/ui/loading";
import { RowsHold } from "@/components/ui/hold";
import { Skeleton } from "@/components/ui/misc";
import { copyText } from "@/views/terminal/clipboard";
import { Beam, Condense, formatThought, LoadingMark, Optic, PrismLabel, ThinkingBody, ThinkingHead, ThinkingLabel, type BeamStatus } from "./signals";
import { latestThought, thinkingStarted, thoughtIsLive, thoughtShown, type ThoughtItem } from "./thinking";
import { usePlaces, type Place } from "./state";
import { stillAsked, useAnswered } from "./answered";
import { useHeld, useRecent } from "./dom";
import { unsending } from "./unsend";
import { KindGlyph } from "./kind-glyph";
import { parentWrote, type ThreadFrom } from "./subagent-tree";
import { KeepButton } from "./subagent-branch";
import { Highlighted } from "@/components/code/highlighted";
import { BodiesContext, Whole } from "./whole";
import { SessionEvents, useSessionEvent } from "./session-event";
import { pageInGap, revealRow, rowWindow, survivingPosition, type RowPosition, type WindowPart } from "./row-window";
import { useRowPins } from "./row-pins";
import { RestoringPlace } from "./restoring-place";

// Cards a conversation shows only for some calls and notices: loaded as one shows, not with the page (goal 8).
const AccountCard = React.lazy(() => import("./account-card").then((m) => ({ default: m.AccountCard })));
const ResearchCard = React.lazy(() => import("@/views/research/research").then((m) => ({ default: m.ResearchCard })));
const DefinitionCard = React.lazy(() => import("./definitions").then((m) => ({ default: m.DefinitionCard })));
// What it asks of you (choices, plans, diffs to allow): loaded as it asks.
const ApprovalCard = React.lazy(() => import("./approval").then((m) => ({ default: m.ApprovalCard })));

/** Tool calls the agent is asking you about right now (the rest of the pending ones wait their turn). */
const Asking = React.createContext<ReadonlySet<string>>(new Set());

/** The calls that last touched each piece of research in the conversation: their steps open on it, as the agent reports it. */
const Researched = React.createContext<ReadonlySet<string>>(new Set());

/** The concrete row being read, including a call inside one very long grouped step. */
const Reading = React.createContext<string | null>(null);

/** The notice saying the harness isn't signed in (the latest, unless it has worked since), and where to sign it in. */
const SignIn = React.createContext<{ notice: string; target: string; kind: string } | null>(null);

const NO_TASKS: Task[] = [];

/** The agent's tasks: only the steps that started a subagent read them (so the rest don't re-render as they change). */
const Tasks = React.createContext<Task[]>(NO_TASKS);

function Contexts({
  store,
  asking,
  researched,
  signIn,
  findNow,
  tasks,
  files,
  children,
}: {
  store: SessionStore;
  asking: ReadonlySet<string>;
  researched: ReadonlySet<string>;
  signIn: React.ContextType<typeof SignIn>;
  findNow: FindNow | null;
  tasks: Task[];
  /** The files its messages mention (files.tsx). */
  files: ConversationFiles;
  children: React.ReactNode;
}) {
  return (
    <SessionEvents.Provider value={store}>
      <Asking.Provider value={asking}>
        <Researched.Provider value={researched}>
          <SignIn.Provider value={signIn}>
            <Tasks.Provider value={tasks}>
              <FilesContext.Provider value={files}>
                <FindNowContext.Provider value={findNow}>{children}</FindNowContext.Provider>
              </FilesContext.Provider>
            </Tasks.Provider>
          </SignIn.Provider>
        </Researched.Provider>
      </Asking.Provider>
    </SessionEvents.Provider>
  );
}

const STEP_ICON: Record<Step["group"], Parameters<typeof ToolIcon>[0]["kind"]> = {
  explore: "read",
  edit: "edit",
  shell: "shell",
  web: "web",
  agent: "agent",
  plan: "todo",
  ask: "question",
  tool: "other",
};

const beamFor = (s: ToolEvent["status"]): BeamStatus => (s === "running" || s === "done" || s === "error" || s === "denied" || s === "pending" || s === "cancelled" ? s : "done");
const dotFor = (s: ToolEvent["status"]) =>
  s === "done" ? "succeeded" : s === "error" ? "failed" : s === "running" ? "running" : s === "pending" ? "queued" : s === "denied" ? "timed_out" : "cancelled";

function Elapsed({ from, to }: { from: number; to?: number | null }) {
  return to ? <span className="hx-meta-num">{duration(to - from)}</span> : <Ticking from={from} />;
}

/** Counts by itself (the shared clock), so only this text re-renders each second. */
function Ticking({ from }: { from: number }) {
  const now = useNow();
  return <span className="hx-meta-num">{duration(now - from)}</span>;
}

/** A live child keeps counting even when the harness has reported an earlier duration. */
export function TaskElapsed({ task }: { task: Task }) {
  if (task.ended === undefined && taskLive(task)) return <Elapsed from={task.started} />;
  const ms = taskDuration(task);
  return ms !== undefined ? <span className="hx-meta-num">{duration(ms)}</span> : null;
}

/* ------------------------------------------------------------------ step bodies */

function ExploreBody({ calls, cwd }: { calls: ToolEvent[]; cwd: string }) {
  return (
    <ul className="hx-list">
      {calls.map((c) => (
        <li key={c.id} className="hx-list-row" data-ev={c.id}>
          <ToolIcon kind={c.tool} size={12} className="text-[var(--color-subtle)]" />
          <span className="hx-mono hx-trunc">{c.tool === "read" ? relPath(c.title, cwd) : c.title}</span>
          {c.detail && <span className="hx-dim hx-trunc">{c.tool === "read" ? c.detail : relPath(c.detail, cwd)}</span>}
          {c.status === "error" && <span className="hx-bad">failed</span>}
        </li>
      ))}
    </ul>
  );
}

function EditBody({ calls, cwd, many: grouped }: { calls: ToolEvent[]; cwd: string; many?: boolean }) {
  const many = grouped ?? calls.reduce((n, c) => n + (c.diffs?.length ?? 0), 0) > 3;
  const now = React.useContext(FindNowContext);
  return (
    <div className="hx-stack">
      {calls.map((c) =>
        (c.diffs?.length ?? 0) > 0 ? (
          (c.diffs ?? []).map((d, i) => (
            <div key={`${c.id}-${i}`} className={cn(c.status === "denied" && "opacity-60")} data-ev={c.id}>
              {c.status === "denied" && <div className="hx-dim mb-1 text-[11px]">Refused — not applied</div>}
              {/* Lean, its lines come once it shows (whole.tsx); its head says the file and the counts meanwhile. */}
              <Whole e={c} fallback={<FileDiffView diff={d} label={relPath(d.path, cwd)} defaultOpen={false} />}>
                {(w) => <FileDiffView diff={w.diffs?.[i] ?? d} label={relPath(d.path, cwd)} defaultOpen={!many} reveal={now?.id === c.id ? now.n : 0} />}
              </Whole>
            </div>
          ))
        ) : (
          <div key={c.id} className="hx-list-row" data-ev={c.id}>
            <ToolIcon kind="edit" size={12} />
            <span className="hx-mono hx-trunc">{relPath(c.title, cwd)}</span>
            {c.status === "error" && c.output && <span className="hx-bad hx-trunc">{c.output}</span>}
          </div>
        ),
      )}
    </div>
  );
}

/** A command that ran (or runs) on another machine (kiln reach). */
const elsewhere = (c: ToolEvent) => typeof c.runner === "string";

/** Where it ran, as a chip: the runner (as people know it), what it must be until one is picked, or "another runner". */
function Where({ runner, title }: { runner: string; title?: string }) {
  return (
    <span className="hx-where" title={title ?? (runner ? `Ran on ${runner}, not this agent's machine` : "Runs on another runner")}>
      <ArrowUpRight size={11} aria-hidden="true" />
      <span className="hx-trunc">{runner || "another runner"}</span>
    </span>
  );
}

/**
 * Where a step's commands ran, for its head: the machine when all ran there ("adacachy"), how many
 * when only some did ("1 on adacachy"), and how many machines when several ("2 on 3 machines").
 */
function whereOfStep(calls: ToolEvent[], remote: string[]): string {
  const n = calls.filter(elsewhere).length;
  const machines = remote.length === 1 ? (remote[0] ? labelOf(remote[0]) : "another runner") : `${remote.length} machines`;
  return n === calls.length && remote.length === 1 ? machines : `${n} on ${machines}`;
}

function CommandRow({ c, open: initial }: { c: ToolEvent; open?: boolean }) {
  useLabels();
  const [open, setOpen] = React.useState(Boolean(initial));
  useRevealed(
    (id) => id === c.id,
    () => setOpen(true),
  );
  const failed = c.status === "error" || (c.exit_code !== undefined && c.exit_code !== 0);
  // Nothing to show while it runs without output yet: the dot and the clock say it's running.
  const outOf = (x: ToolEvent) => (x.output ? x.output : x.status === "running" ? null : "(no output)");
  const out = outOf(c);
  return (
    <div className="hx-cmd" data-failed={failed || undefined} data-remote={elsewhere(c) || undefined} data-ev={c.id}>
      <button type="button" className="hx-cmd-head" aria-expanded={open} onClick={() => setOpen(!open)}>
        <i className="dot" data-status={dotFor(failed ? "error" : c.status)} aria-hidden="true" />
        {typeof c.runner === "string" && <Where runner={labelOf(c.runner)} />}
        <code className="hx-cmd-line">
          <Highlighted text={c.title} lang="bash" />
        </code>
        <span className="hx-cmd-meta">
          {c.exit_code !== undefined && <span className={failed ? "hx-bad" : "hx-good"}>exit {c.exit_code}</span>}
          {c.status === "running" ? <Elapsed from={c.started} /> : c.ended ? <span className="hx-meta-num">{duration(c.ended - c.started)}</span> : null}
        </span>
      </button>
      {c.detail && !(elsewhere(c) && c.detail === `on ${c.runner}`) && <div className="hx-cmd-why">{c.detail}</div>}
      {open && out !== null && (
        // Lean, its output comes once it's opened (whole.tsx).
        <Whole e={c} fallback={<Output text="" truncated={c.truncated} error={failed} />}>
          {(w) => <Output text={outOf(w) ?? ""} truncated={w.truncated} error={failed} />}
        </Whole>
      )}
    </div>
  );
}

function ShellBody({ calls, single = calls.length === 1 }: { calls: ToolEvent[]; single?: boolean }) {
  return (
    <div className="hx-stack">
      {calls.map((c) => (
        <CommandRow key={c.id} c={c} open={single || c.status === "error" || (c.exit_code ?? 0) !== 0} />
      ))}
    </div>
  );
}

function PlanBody({ calls }: { calls: ToolEvent[] }) {
  const last = calls.at(-1);
  if (!last) return null;
  if (last.tool === "plan") {
    const plan = (last.input as { plan?: string } | null)?.plan ?? last.output ?? last.title;
    return (
      <>
        <Prose text={plan} className="hx-plan-text" ev={last.id} />
        <SavePlan body={plan} />
      </>
    );
  }
  const todos = last.todos ?? [];
  return (
    <div data-ev={last.id}>
      <TodoList todos={todos} />
      {todos.length > 0 && <SavePlan body={todosAsPlan(todos)} title={todos[0]?.text.slice(0, 80)} />}
    </div>
  );
}

export function TodoList({ todos }: { todos: { text: string; status: string }[] }) {
  if (todos.length === 0) return <div className="hx-dim text-[12px]">No plan yet.</div>;
  return (
    <ul className="hx-todos">
      {todos.map((t, i) => (
        <li key={i} data-status={t.status}>
          <span className="hx-check" aria-hidden="true" />
          <span>{t.text}</span>
        </li>
      ))}
    </ul>
  );
}

function AskBody({ calls }: { calls: ToolEvent[] }) {
  return (
    <div className="hx-stack">
      {calls.map((c) => {
        const qs = ((c.input as { questions?: { question: string }[] } | null)?.questions ?? []).map((q) => q.question);
        return (
          <div key={c.id} className="hx-ask" data-ev={c.id}>
            {(qs.length ? qs : [c.title]).map((q, i) => (
              <div key={i} className="hx-ask-q">
                {q}
              </div>
            ))}
            {c.output && (
              <div className="hx-ask-a">
                <CornerDownRight size={12} /> {c.output}
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

function ToolBody({ calls, lastResearch }: { calls: ToolEvent[]; lastResearch?: ReadonlySet<string> }) {
  // Research the agent records or reads shows as the research, as it stands, once in the step: where it last touched it.
  const research = calls.map((c) => (c.status === "error" ? null : researchCall(c)));
  const lastOf = new Map(research.flatMap((r, i) => (r?.id ? [[r.id, i] as const] : [])));
  return (
    <div className="hx-stack">
      {calls.map((c, i) => {
        const r = research[i];
        const input = c.input && typeof c.input === "object" && Object.keys(c.input as object).length ? JSON.stringify(c.input, null, 2) : null;
        return (
          <div key={c.id} className="hx-generic" data-ev={c.id}>
            <div className="hx-list-row">
              <ToolIcon kind={c.tool} size={12} />
              {c.server ? (
                <span className="hx-mono">
                  <span className="hx-dim">{c.server} · </span>
                  {c.tool_short ?? c.name}
                </span>
              ) : c.skill ? (
                <span className="hx-mono">/{c.skill}</span>
              ) : (
                <span className="hx-mono">{c.name}</span>
              )}
              <span className="hx-dim hx-trunc">{c.title}</span>
            </div>
            {r?.id ? (
              (lastResearch ? lastResearch.has(c.id) : lastOf.get(r.id) === i) && (
                <Loadable label="its research" fallback={<RowsHold rows={1} rowHeight={56} />}>
                  <ResearchCard id={r.id} />
                </Loadable>
              )
            ) : defCall(c) ? (
              <Loadable label="Loading the agent" fallback={null}>
                <DefinitionCard id={defCall(c)!} at={c.ended ?? c.started} />
              </Loadable>
            ) : (
              <>
                {input && (c.server || c.tool === "other" || c.tool === "mcp") && (
                  <pre className="hx-pre hx-tool-input">
                    <Highlighted text={input} lang="json" />
                  </pre>
                )}
                {c.output && <Output text={c.output} truncated={c.truncated} error={c.status === "error"} />}
              </>
            )}
          </div>
        );
      })}
    </div>
  );
}

function AgentBody({ calls, tasks, onOpenTask }: { calls: ToolEvent[]; tasks: Task[]; onOpenTask?: (t: string) => void }) {
  return (
    <div className="hx-stack">
      {calls.map((c) => {
        const task = taskOfCall(c, tasks);
        const codexActivity = c.name === "collabAgentToolCall" || c.name === "subAgentActivity";
        const thread = task?.tool_id ?? (c.task || !codexActivity ? c.tool_id : undefined);
        const live = task ? taskLive(task) : false;
        return (
          <div key={c.id} className="hx-sub" data-ev={c.id}>
            <div className="hx-sub-head">
              <i className="dot" data-status={task ? taskDot(task) : dotFor(c.status)} aria-hidden="true" />
              <span className="hx-sub-title min-w-0 break-words">{task?.description ?? c.title}</span>
              {task?.kind && <span className="hx-tag shrink-0">{task.kind}</span>}
            </div>
            <div className="hx-sub-meta">
              {task && <span>{task.status}</span>}
              {task?.tool_uses ? <span>{task.tool_uses} steps</span> : null}
              {task && <TaskElapsed task={task} />}
              {task?.last_tool && live && <span className="hx-trunc">{task.last_tool}</span>}
              {onOpenTask && thread && (
                <button type="button" className="hx-link" onClick={() => onOpenTask(thread)}>
                  Open its work →
                </button>
              )}
            </div>
            {(task?.summary ?? c.output) && <Prose text={task?.summary ?? c.output ?? ""} className="hx-sub-result" />}
          </div>
        );
      })}
    </div>
  );
}

/* ------------------------------------------------------------------ step */

/**
 * A step opens by itself while it runs once it has run this long: calls that come and go faster (an
 * agent reading, searching and running at full speed) don't open and close it on each one.
 */
const OPEN_AFTER_MS = 500;
/** A call that had been running this long when the page saw it first (by this device's clock, with room for another's) opens at once. */
const RUNNING_BEFORE_MS = 2000;

/** These are row pages, not estimated-height scroll spacers (W21-R02). */
const CALL_ROWS = 60;

function RowGap({ keys, gap, size, from, noun, onPage }: { keys: string[]; gap: WindowPart; size: number; from: number; noun: string; onPage: (key: string | null) => void }) {
  const n = gap.to - gap.from;
  return (
    <button type="button" className="hx-earlier-steps" onClick={() => onPage(pageInGap(keys, gap, size, from))}>
      {n} {gap.to <= from ? "earlier" : "later"} {noun}
      {n === 1 ? "" : "s"}
    </button>
  );
}

/** A grouped step can itself contain thousands of calls: bound the actual rendered call rows. */
function WindowedStepBody({ step, cwd, tasks, onOpenTask }: { step: Step; cwd: string; tasks: Task[]; onOpenTask?: (t: string) => void }) {
  const { pins, ref } = useRowPins();
  const [anchor, setAnchor] = React.useState<string | null>(null);
  const keys = React.useMemo(() => step.calls.map((c) => c.id), [step.calls]);
  const now = React.useContext(FindNowContext);
  useRevealed(
    (id) => keys.includes(id),
    () => now && setAnchor(revealRow(keys, now.id)),
  );
  const asking = React.useContext(Asking);
  const researched = React.useContext(Researched);
  const reading = React.useContext(Reading);
  const kept = React.useMemo(
    () => new Set([...pins, ...(reading ? [reading] : []), ...step.calls.filter((c) => c.status === "pending" || asking.has(c.tool_id) || researched.has(c.id)).map((c) => c.id)]),
    [pins, step.calls, asking, researched, reading],
  );
  const window = rowWindow(keys, CALL_ROWS, anchor, kept);
  const manyEdits = React.useMemo(() => step.calls.reduce((n, c) => n + (c.diffs?.length ?? 0), 0) > 3, [step.calls]);
  const lastResearch = React.useMemo(() => {
    const last = new Map<string, string>();
    for (const c of step.calls) {
      const r = c.status === "error" ? null : researchCall(c);
      if (r?.id) last.set(r.id, c.id);
    }
    return new Set(last.values());
  }, [step.calls]);
  const body = (calls: ToolEvent[]) => (
    <>
      {step.group === "explore" && <ExploreBody calls={calls} cwd={cwd} />}
      {step.group === "edit" && <EditBody calls={calls} cwd={cwd} many={manyEdits} />}
      {step.group === "shell" && <ShellBody calls={calls} single={step.calls.length === 1} />}
      {step.group === "web" && <ExploreBody calls={calls} cwd={cwd} />}
      {step.group === "agent" && <AgentBody calls={calls} tasks={tasks} onOpenTask={onOpenTask} />}
      {step.group === "plan" && <PlanBody calls={calls} />}
      {step.group === "ask" && <AskBody calls={calls} />}
      {step.group === "tool" && <ToolBody calls={calls} lastResearch={lastResearch} />}
    </>
  );
  // PlanBody deliberately shows the last plan, not one row per call. Preserve that contract.
  const bounded = step.calls.length > CALL_ROWS && step.group !== "plan";
  return (
    <div ref={ref} className="hx-step-body" data-row-window={bounded || undefined}>
      {step.group !== "plan" ? (
        <div className={step.group === "explore" || step.group === "web" ? "hx-list" : "hx-stack"}>
          {window.parts.flatMap((part) =>
            part.type === "gap"
              ? [<RowGap key={`gap-${part.from}-${part.to}`} keys={keys} gap={part} size={CALL_ROWS} from={window.from} noun="call" onPage={setAnchor} />]
              : step.calls.slice(part.from, part.to).map((call) => (
                  <div key={`call:${call.id}`} data-window-row="call" data-ev={call.id}>
                    {body([call])}
                  </div>
                )),
          )}
        </div>
      ) : (
        body(step.calls)
      )}
    </div>
  );
}

const StepRow = React.memo(function StepRow({ step, cwd, tasks, onOpenTask }: { step: Step; cwd: string; tasks: Task[]; onOpenTask?: (t: string) => void }) {
  useLabels();
  const status = stepStatus(step.calls);
  const failures = step.calls.filter((c) => c.status === "error" || (c.tool === "shell" && c.exit_code !== undefined && c.exit_code !== 0)).length;
  const asking = React.useContext(Asking);
  const asked = step.calls.some((c) => asking.has(c.tool_id));
  const researched = React.useContext(Researched);
  const reading = React.useContext(Reading);
  // Open by default: what needs attention, and what is happening right now (once it has gone on a moment).
  const [open, setOpen] = React.useState<boolean | null>(null);
  // A match found in it opens it.
  useRevealed(
    (id) => step.calls.some((c) => c.id === id),
    () => setOpen(true),
  );
  const runningFrom = step.calls.reduce((t, c) => (c.status === "running" ? Math.max(t, c.started) : t), -Infinity);
  const runs = useHeld(status === "running", OPEN_AFTER_MS, Date.now() - runningFrom > RUNNING_BEFORE_MS);
  // Opened while it ran, it stays open once it ends: shutting it then flashes its body away (a call
  // of a second or so) and pulls everything after it up the page. Folding it is the person's.
  const [opened] = React.useState(() => ({ yes: false }));
  if (runs) opened.yes = true;
  const isOpen =
    open ??
    (opened.yes ||
      (reading !== null && step.calls.some((c) => c.id === reading)) ||
      failures > 0 ||
      step.group === "agent" ||
      step.group === "ask" ||
      (step.group === "plan" && step.calls.some((c) => c.tool === "plan")) ||
      step.calls.some((c) => researched.has(c.id)));
  const stats = step.group === "edit" ? diffStats(step.calls.filter((c) => c.status !== "denied").flatMap((c) => c.diffs ?? [])) : null;
  const first = step.calls[0];
  const last = step.calls.at(-1);
  // Commands run on other machines: where, in the step's head, so it shows folded too.
  const remote = [...new Set(step.calls.filter(elsewhere).map((c) => c.runner ?? ""))];
  const remoteNames = remote.filter(Boolean).map((r) => labelOf(r));
  const subtitle =
    step.group === "shell" && step.calls.length === 1
      ? first?.title
      : step.group === "edit"
        ? [...new Set(step.calls.flatMap((c) => (c.diffs ?? []).map((d) => relPath(d.path, cwd))))].slice(0, 3).join(", ")
        : step.group === "explore"
          ? step.calls
              .slice(0, 3)
              .map((c) => (c.tool === "read" ? relPath(c.title, cwd).split("/").pop() : c.title))
              .join(", ")
          : step.group === "agent"
            ? (taskOfCall(first, tasks)?.description ?? first?.title)
            : step.calls.length === 1
              ? first?.title
              : undefined;

  return (
    <div className="hx-step" data-group={step.group} data-status={status} data-remote={remote.length > 0 || undefined} data-ev={step.calls.map((c) => c.id).join(" ")}>
      <button type="button" className="hx-step-head" aria-expanded={isOpen} onClick={() => setOpen(!isOpen)}>
        <span className="hx-step-icon">
          <ToolIcon kind={STEP_ICON[step.group]} size={13} />
        </span>
        <span className="hx-step-title">{stepSummary(step.group, step.calls)}</span>
        {subtitle && <span className="hx-step-sub">{subtitle}</span>}
        {remote.length > 0 && <Where runner={whereOfStep(step.calls, remote)} title={remoteNames.join(", ") || undefined} />}
        <span className="hx-step-end">
          {stats && (stats.add > 0 || stats.del > 0) && <DiffStat add={stats.add} del={stats.del} />}
          {status === "pending" && (asked ? <span className="hx-warn text-[11px]">waiting for you</span> : <span className="hx-dim text-[11px]">queued</span>)}
          {failures > 0 && <span className="hx-bad">{failures} failed</span>}
          {status === "running" && first ? <Elapsed from={first.started} /> : first && last?.ended ? <span className="hx-meta-num">{duration(last.ended - first.started)}</span> : null}
          <Beam status={beamFor(failures > 0 ? "error" : status)} />
          <ChevronRight size={13} className={cn("hx-chev", isOpen && "rotate-90")} />
        </span>
      </button>
      {isOpen && <WindowedStepBody step={step} cwd={cwd} tasks={tasks} onOpenTask={onOpenTask} />}
    </div>
  );
});

/* ------------------------------------------------------------------ items & turns */

function Thought({ item, live, since }: { item: ThoughtItem; live: boolean; since: number }) {
  const { event: e, more = [] } = item;
  const [open, setOpen] = React.useState(false);
  const [anchor, setAnchor] = React.useState<string | null>(null);
  const { pins, ref } = useRowPins();
  const now = React.useContext(FindNowContext);
  const reading = React.useContext(Reading);
  const all = [e, ...more].filter((x) => !x.redacted);
  const keys = all.map((x) => x.id);
  useRevealed(
    (id) => id === e.id || more.some((m) => m.id === id),
    () => {
      setOpen(true);
      if (now) setAnchor(revealRow(keys, now.id));
    },
  );
  // Nothing to show yet (or ever): no row, so none comes and goes; the live tail says it thinks.
  if (e.redacted || !thoughtShown(item)) return null;
  const window = rowWindow(keys, CALL_ROWS, anchor, reading ? new Set([...pins, reading]) : pins);
  return (
    <div ref={ref} className="hx-thought" data-ev={all.map((x) => x.id).join(" ")}>
      <ThinkingHead live={live} since={since} open={open} onToggle={() => setOpen(!open)} />
      {all.length > 1 && !open && <span className="hx-thought-n">{all.length} thoughts</span>}
      {open && (
        <ThinkingBody live={live}>
          {window.parts.flatMap((part) =>
            part.type === "gap"
              ? [<RowGap key={`gap-${part.from}-${part.to}`} keys={keys} gap={part} size={CALL_ROWS} from={window.from} noun="thought" onPage={setAnchor} />]
              : all.slice(part.from, part.to).map((x) => (
                  <div key={`thought:${x.id}`} data-window-row="thought" data-ev={x.id}>
                    <Prose text={x.text} className="hx-thought-text" ev={x.id} streaming={x.streaming} />
                  </div>
                )),
          )}
        </ThinkingBody>
      )}
    </div>
  );
}

function Notice({ e, repeats }: { e: Extract<HEvent, { kind: "notice" }>; repeats?: number }) {
  const signIn = React.useContext(SignIn);
  // A runner's words name machines by their ids ("Moved here from …"): said by the names people see.
  const labels = useLabels();
  const I = e.level === "error" ? CircleAlert : e.level === "warn" ? TriangleAlert : Info;
  const branchedId = e.id.startsWith("branched:") ? e.id.slice("branched:".length) : null;
  return (
    <>
      <div className="hx-notice" data-level={e.level} data-ev={e.id}>
        <I size={12} /> <span>{withLabels(e.text, labels)}</span>
        {branchedId && (
          <Link to={`/agents/${encodeURIComponent(branchedId)}`} className="hx-notice-link">
            Open it
          </Link>
        )}
        {repeats && repeats > 1 && (
          <span className="hx-notice-n" title={`Said ${repeats} times in a row`}>
            ×{repeats}
          </span>
        )}
      </div>
      {signIn?.notice === e.id && (
        <div className="ac-under">
          <React.Suspense fallback={null}>
            <AccountCard compact intent="login" target={signIn.target} kind={signIn.kind} />
          </React.Suspense>
        </div>
      )}
    </>
  );
}

const DELIVERY: Record<Delivery, string> = {
  sent: "sent",
  // The harness has it and takes it at its next step (a steer folded into the turn): delivered,
  // not queued. Queued is only what kiln still holds (Ada, 2026-11-12).
  queued: "sent",
  started: "being worked on",
  completed: "done",
  cancelled: "dropped",
};

/** When something was said, "14:05": one formatter for every message (making one for each, as each renders, is slow). */
const SAID_AT = new Intl.DateTimeFormat([], { hour: "2-digit", minute: "2-digit" });

/** The thread shown is a subagent's: who started it, and how it ended (subagent-tree.ts `ThreadFrom`). None: an agent's main thread. */
export const ThreadFromContext = React.createContext<ThreadFrom | null>(null);

/* ------------------------------------------------------------------ messages: menus, replies, gestures */

/** What "Reply to" hands the composer: the event it answers, who wrote it, its words. */
export interface ReplyTarget {
  id: string;
  who: string;
  text: string;
}

const HOLD_MS = 480;
const HOLD_PX = 9;

/**
 * Hold a message ~half a second to copy it as Markdown (the source its `text` already is, code
 * fenced): a faint ring while it counts, a toast once it has. Letting go or moving far cancels.
 */
function useHoldCopy(md: () => string | undefined) {
  const p = React.useRef<{ x: number; y: number; t: number } | null>(null);
  const [held, setHeld] = React.useState(false);
  const end = () => {
    if (p.current) window.clearTimeout(p.current.t);
    p.current = null;
  };
  return {
    held,
    props: {
      onPointerDown: (e: React.PointerEvent) => {
        if (e.pointerType === "mouse" && e.button !== 0) return;
        // A press in its menu (a portal, whose events still bubble here) isn't a press on it.
        if (!e.currentTarget.contains(e.target as Node)) return;
        if (e.target instanceof Element && e.target.closest("button, a, input, textarea, select, [contenteditable='true'], .hx-msg-menu")) return;
        const x = e.clientX;
        const y = e.clientY;
        p.current = {
          x,
          y,
          t: window.setTimeout(() => {
            p.current = null;
            const s = md();
            if (!s) return;
            void copyText(s).then((ok) => {
              if (!ok) return;
              setHeld(true);
              toast.success("Copied as Markdown");
              window.setTimeout(() => setHeld(false), 900);
            });
          }, HOLD_MS),
        };
      },
      onPointerMove: (e: React.PointerEvent) => {
        if (p.current && (Math.abs(e.clientX - p.current.x) > HOLD_PX || Math.abs(e.clientY - p.current.y) > HOLD_PX)) end();
      },
      onPointerUp: end,
      onPointerCancel: end,
    },
  };
}

/** The text a click copies: what's rendered (its element's own words, by event id), else its source. */
const renderedText = (id: string, fallback: string) => document.querySelector<HTMLElement>(`[data-ev~="${CSS.escape(id)}"] .hx-prose`)?.innerText ?? fallback;

/** A file a message mentions or attaches, where the server kept it (for good) or its machine has it. */
function downloadNamed(ctx: { session: string; cwd: string; files: { path: string; seq: number; sha?: string }[] }, name: string, seq: number | undefined) {
  const full = resolvePath(name, ctx.cwd) ?? name;
  const kept = keptFor(ctx.files, full, seq) ?? ctx.files.find((f) => f.path.endsWith(`/${name}`) && (seq === undefined || f.seq <= seq));
  window.open(fileUrl(ctx.session, kept?.path ?? name, kept), "_blank", "noopener");
}

/** The message a reply quotes: a clamped line or two of it; the whole of it a tap away. */
function Quote({ id, who }: { id: string; who?: string }) {
  const [full, setFull] = React.useState(false);
  const src = useSessionEvent(id);
  if (!src) return null;
  const text = (src.kind === "user" || src.kind === "assistant" || src.kind === "thinking" ? src.text : "").trim();
  if (!text) return null;
  const said = who ?? (src.kind === "user" ? (src.origin && src.origin !== "human" ? src.origin : "You") : "Agent");
  const long = text.length > 140 || text.split("\n").length > 3;
  const open = () => {
    if (long) setFull(true);
  };
  return (
    <>
      {/* A div, not a button: the quote's words render as markdown, and a button can't hold blocks. */}
      <div
        className="hx-quote"
        role={long ? "button" : undefined}
        tabIndex={long ? 0 : undefined}
        onClick={open}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            open();
          }
        }}
      >
        <span className="hx-quote-who">
          <CornerDownRight size={11} aria-hidden="true" />
          {said}
        </span>
        <div className={cn("hx-quote-text", long && "hx-quote-clamp")}>
          <Prose text={text} />
        </div>
        {long && <span className="hx-quote-more">the whole message ↗</span>}
      </div>
      {full && <QuoteDialog src={src} who={said} text={text} onClose={() => setFull(false)} />}
    </>
  );
}

/** The whole of a quoted message, on the conversation's surface: its markdown and the files it
 *  mentions drawn as the message drew them (`seq`), its attachments after. */
function QuoteDialog({ src, who, text, onClose }: { src: HEvent; who: string; text: string; onClose: () => void }) {
  const files = React.useContext(FilesContext);
  const atts = src.kind === "user" ? (src.attachments ?? []) : [];
  return (
    <DialogLike onClose={onClose}>
      <div className="hx-quote-full">
        <div className="hx-cover-head">
          <span className="hx-cover-who">
            <CornerDownRight size={12} aria-hidden="true" /> {who}
          </span>
          <button type="button" className="hx-icon hx-cover-x" aria-label="Close" onClick={onClose}>
            <X size={15} />
          </button>
        </div>
        <Prose text={text} seq={src.seq} />
        {atts.length > 0 && (
          <div className="hx-quote-files">
            {atts.map((name) => {
              const full = (files && resolvePath(name, files.cwd)) || name;
              const kept = files && (keptFor(files.files, full, src.seq) ?? files.files.find((f) => f.path === full || f.path.endsWith(`/${name}`)));
              const url = files ? fileUrl(files.session, full, kept || undefined) : undefined;
              return kindOf(full, kept?.meta?.mime) === "image" && url ? (
                <a key={name} href={url} target="_blank" rel="noopener noreferrer">
                  <img src={url} alt={name} className="hx-quote-img" />
                </a>
              ) : (
                <a key={name} className="hx-quote-file" href={url} target="_blank" rel="noopener noreferrer">
                  <Download size={11} aria-hidden="true" /> {name}
                </a>
              );
            })}
          </div>
        )}
      </div>
    </DialogLike>
  );
}

/** An in-surface card over the conversation (the same shape the full-size viewer uses): tap away,
 *  ✕, or Esc to close. */
function DialogLike({ onClose, children }: { onClose: () => void; children: React.ReactNode }) {
  return (
    <div className="hx-cover" role="dialog" aria-modal="true" onClick={onClose} onKeyDown={(e) => e.key === "Escape" && onClose()}>
      <div className="hx-cover-card" ref={(el) => el?.focus({ preventScroll: true })} tabIndex={-1} onClick={(e) => e.stopPropagation()}>
        {children}
      </div>
    </div>
  );
}

/** A message kept off the conversation until it goes: swipe it right to unsend it. */
function useUnsendSwipe(can: boolean, onUnsend: () => void) {
  const drag = React.useRef<{ x: number; y: number; dx: number } | null>(null);
  const [dx, setDx] = React.useState(0);
  const reset = () => {
    drag.current = null;
    setDx(0);
  };
  return {
    dx,
    props: {
      onPointerDown: (e: React.PointerEvent) => {
        if (!can || (e.pointerType === "mouse" && e.button !== 0)) return;
        // A press in its menu (a portal, whose events still bubble here): capturing it would take
        // the press from the menu, and none of its items would ever be chosen.
        if (!e.currentTarget.contains(e.target as Node)) return;
        if (e.target instanceof Element && e.target.closest("button, a, input, textarea, select")) return;
        drag.current = { x: e.clientX, y: e.clientY, dx: 0 };
        e.currentTarget.setPointerCapture?.(e.pointerId);
      },
      onPointerMove: (e: React.PointerEvent) => {
        const d = drag.current;
        if (!d) return;
        const x = e.clientX - d.x;
        const y = e.clientY - d.y;
        if (Math.abs(y) > Math.abs(x) && d.dx === 0) {
          drag.current = null;
          return;
        }
        d.dx = Math.max(0, x);
        setDx(d.dx);
      },
      onPointerUp: () => {
        const gone = (drag.current?.dx ?? 0) > 72;
        reset();
        if (gone) onUnsend();
      },
      onPointerCancel: reset,
    },
  };
}

/** Where a message can go from one of yours, on a harness that says it can (its turn-scope controls). */
function goBackRows(e: Extract<HEvent, { kind: "user" }>, meta: Meta | null | undefined, send: (c: Command) => void, kindName: string | undefined): MenuRow[] {
  const controls = meta?.controls ?? [];
  const named = (id: string) => controls.find((c) => c.id === id);
  const act = (id: string, icon: React.ReactNode, label: string, danger?: boolean): MenuRow => {
    const c = named(id);
    if (!c) return { icon, label, disabled: `not on ${kindName ?? "this harness"}` };
    return {
      icon,
      label: c.label,
      danger: danger || c.dangerous,
      confirm: c.dangerous ? { title: `${c.label}?`, body: c.description ?? "This can't be undone from kiln." } : undefined,
      onSelect: () => send({ type: "control", id: c.id, value: { event: e.id } }),
    };
  };
  const fork = named("fork");
  return [
    act("rewind_files", <Download size={13} />, "Restore files to here"),
    act("rewind", <Undo2 size={13} />, "Rewind conversation to here", true),
    act("branch", <GitBranch size={13} />, "Branch from here"),
    fork
      ? {
          icon: <GitFork size={13} />,
          label: fork.label || "Fork whole conversation",
          danger: fork.dangerous,
          confirm: fork.dangerous ? { title: `${fork.label}?`, body: fork.description ?? "" } : undefined,
          onSelect: () => send({ type: "control", id: "fork", value: { event: e.id } }),
        }
      : { icon: <GitFork size={13} />, label: "Fork whole conversation", disabled: `not on ${kindName ?? "this harness"}` },
  ];
}

/** One thing you said: its menu (reply, copy, edit/unsend while it waits, where to go from it), and swipe-right to unsend. */
const Prompt = React.memo(function Prompt({
  e,
  delivery,
  meta,
  queueItem,
  onCommand,
  onReply,
  spawn,
  kindName,
  by,
  via,
}: {
  e: Extract<HEvent, { kind: "user" }>;
  /** Its subagent's parent wrote it: its name, and the way back to its thread. */
  by?: { name: string; href: string };
  /** Yours, passed on to the subagent by this one. */
  via?: string;
  delivery?: Delivery;
  meta?: Meta | null;
  /** Its kiln-queue entry while it waits (unsend restores its attachments from it). */
  queueItem?: QueueItem;
  onCommand?: (c: Command) => void;
  onReply?: (t: ReplyTarget) => void;
  /** What a "new agent" starts with (its target, folder, harness). */
  spawn?: { target?: string; cwd?: string; kind?: string };
  kindName?: string;
}) {
  const system = Boolean(by) || (e.origin && e.origin !== "human");
  const who = by ? by.name : String(e.origin);
  const files = React.useContext(FilesContext);
  const [editing, setEditing] = React.useState(false);
  const [draft, setDraft] = React.useState(e.text);
  const [unsent, setUnsent] = React.useState(false);
  const queued = delivery === "queued" && Boolean(queueItem || e.client_id);
  const navigate = useNavigate();
  const why = delivery ? DELIVERY[delivery] : "sent";
  const unsend = () => {
    const { unsend: remove } = unsending(queueItem?.id ?? e.client_id);
    if (!onCommand || !remove) return;
    onCommand(remove);
    setUnsent(true);
  };
  // What it unsent still goes (unsend.ts): Undo shows it again, sending nothing.
  const undo = () => {
    unsending(queueItem?.id ?? e.client_id).undo.forEach((c) => onCommand?.(c));
    setUnsent(false);
  };
  const swipe = useUnsendSwipe(queued && !editing && !unsent, unsend);
  const hold = useHoldCopy(() => e.text);
  if (unsent) {
    return (
      <div className="hx-unsent" data-ev={e.id}>
        You unsent this message
        <button type="button" className="hx-link" onClick={undo}>
          Undo
        </button>
      </div>
    );
  }
  const filesGroup: MenuGroup = {
    label: "Files",
    rows: [
      {
        icon: <FileDown size={13} />,
        label: `Download attachment${(e.attachments?.length ?? 0) === 1 ? "" : "s"}`,
        disabled: e.attachments?.length ? (files ? undefined : "files unknown") : "none attached",
        onSelect: () => files && e.attachments?.forEach((a) => downloadNamed(files, a, e.seq)),
      },
    ],
  };
  const groups: MenuGroup[] = system
    ? // A message kiln put there isn't yours to edit or go back from: reply, copy, files.
      [
        {
          rows: [
            { icon: <Reply size={13} />, label: "Reply to", onSelect: () => onReply?.({ id: e.id, who, text: e.text }) },
            { icon: <Copy size={13} />, label: "Copy", onSelect: () => void copyText(e.text) },
          ],
        },
        filesGroup,
      ]
    : [
        {
          rows: [
            { icon: <Reply size={13} />, label: "Reply to", onSelect: () => onReply?.({ id: e.id, who: "You", text: e.text }) },
            { icon: <Copy size={13} />, label: "Copy", onSelect: () => void copyText(e.text) },
            {
              icon: <Pencil size={13} />,
              label: "Edit",
              disabled: queued ? undefined : why,
              onSelect: () => {
                setDraft(e.text);
                setEditing(true);
              },
            },
            { icon: <Undo2 size={13} />, label: "Unsend", disabled: queued ? undefined : why, onSelect: unsend },
          ],
        },
        ...(!onCommand ? [] : [{ label: "Go back", rows: goBackRows(e, meta, onCommand, kindName) }]),
        filesGroup,
        { rows: [{ icon: <SquarePlus size={13} />, label: "Start new agent on this", onSelect: () => startFrom(navigate, { ...spawn, prompt: e.text, from: "From your message" }) }] },
      ];
  return (
    // The swipe's pointer capture retargets moves to the wrap: the hold-to-copy shares these
    // handlers so moving to swipe still cancels it.
    <div
      className="hx-prompt-wrap"
      data-dragging={swipe.dx > 0 || undefined}
      onPointerDown={(e) => {
        swipe.props.onPointerDown(e);
        hold.props.onPointerDown(e);
      }}
      onPointerMove={(e) => {
        swipe.props.onPointerMove(e);
        hold.props.onPointerMove(e);
      }}
      onPointerUp={() => {
        swipe.props.onPointerUp();
        hold.props.onPointerUp();
      }}
      onPointerCancel={() => {
        swipe.props.onPointerCancel();
        hold.props.onPointerCancel();
      }}
    >
      {queued && (
        <div className="hx-unsend-strip" style={{ opacity: Math.min(1, swipe.dx / 72) }}>
          <Undo2 size={14} /> Unsend
        </div>
      )}
      <div className="hx-prompt" data-origin={e.origin ?? "human"} data-ev={e.id} data-held={hold.held || undefined} style={swipe.dx ? { transform: `translateX(${swipe.dx}px)` } : undefined}>
        <div className="hx-prompt-meta">
          {by ? (
            <span className="hx-eyebrow hx-by">
              <KindGlyph kind="agent" className="hx-by-mark" />
              {by.name}
            </span>
          ) : (
            <span className="hx-eyebrow">{system ? e.origin : "You"}</span>
          )}
          <span className="hx-dim">{SAID_AT.format(e.at)}</span>
          {by && (
            <Link to={by.href} className="hx-by-back" aria-label={by.name}>
              <ArrowUpLeft size={12} />
            </Link>
          )}
          {via && !system && <span className="hx-dim">· via {via}</span>}
          {delivery && (
            <span className="hx-dim">
              ·{" "}
              <span className="hx-delivery" data-delivery={delivery}>
                {DELIVERY[delivery]}
              </span>
            </span>
          )}
          {e.attachments?.length ? (
            <span className="hx-dim hx-trunc hx-prompt-files" title={e.attachments.join(", ")}>
              <span className="hx-prompt-files-sep">· </span>
              {e.attachments.join(", ")}
            </span>
          ) : e.images ? (
            <span className="hx-dim">
              · {e.images} image{e.images === 1 ? "" : "s"}
            </span>
          ) : null}
          <MsgMenu groups={groups} label={system ? "Actions on this message" : "Actions on your message"} className="hx-prompt-menu" />
        </div>
        {e.reply_to && <Quote id={e.reply_to} />}
        {editing ? (
          <textarea
            className="hx-prompt-edit"
            value={draft}
            autoFocus
            onChange={(ev) => setDraft(ev.target.value)}
            onBlur={() => {
              setEditing(false);
              if (draft.trim() && draft !== e.text && onCommand) onCommand({ type: "queue_edit", id: queueItem?.id ?? e.client_id ?? "", text: draft });
            }}
            onKeyDown={(ev) => {
              if (ev.key === "Escape") {
                setDraft(e.text);
                setEditing(false);
              }
            }}
          />
        ) : (
          <div className="hx-prompt-text">{e.text}</div>
        )}
      </div>
    </div>
  );
});

/**
 * Something you sent that the conversation doesn't show yet, where it will show: at once, as it
 * goes, and as sent once its machine says it has it, until the agent's session shows it (its own
 * prompt then takes its place). One refused for good says why, and goes again as a new message
 * (its id's answer stays the refusal) or is let go.
 */
const Sending = React.memo(function Sending({
  m,
  live,
  onResend,
  onDiscard,
}: {
  m: Outgoing;
  /** Connected: it can go again now. */
  live: boolean;
  onResend: (id: string) => void;
  onDiscard: (id: string) => void;
}) {
  const failed = m.state === "failed";
  const why = m.why ? `${m.why.charAt(0).toUpperCase()}${m.why.slice(1)}.` : "It didn't get there.";
  return (
    <section className="hx-turn hx-sending" data-state={m.state}>
      <div className="hx-prompt-wrap">
        <div className="hx-prompt" data-origin="human">
          <div className="hx-prompt-meta">
            <span className="hx-eyebrow">You</span>
            <span className="hx-dim">{SAID_AT.format(m.at)}</span>
            <span className="hx-dim">
              ·{" "}
              <span className="hx-delivery" data-delivery={m.state}>
                {failed ? "failed to send" : m.state === "sent" ? "sent" : m.state === "retained" ? "queued" : m.state === "waiting" ? "waiting" : "sending…"}
              </span>
            </span>
            {m.attachments.length > 0 && (
              <span className="hx-dim hx-trunc hx-prompt-files" title={m.attachments.join(", ")}>
                <span className="hx-prompt-files-sep">· </span>
                {m.attachments.join(", ")}
              </span>
            )}
          </div>
          {m.reply_to && <Quote id={m.reply_to} />}
          <div className="hx-prompt-text">{m.text}</div>
          {(m.state === "waiting" || m.state === "retained") && m.why && (
            <div className="hx-dim" role="status">
              {m.why}
            </div>
          )}
          {failed && (
            <div className="hx-send-failed" role="alert">
              <span>{why}</span>
              <span className="hx-prompt-acts">
                <Button size="xs" variant="secondary" disabled={!live} title={live ? undefined : "Not connected: it can go again once the page is"} onClick={() => onResend(m.id)}>
                  Retry
                </Button>
                <Button size="xs" variant="ghost" onClick={() => onDiscard(m.id)}>
                  Remove
                </Button>
              </span>
            </div>
          )}
        </div>
      </div>
    </section>
  );
});

/** What the agent said (a note along the way, or the answer): reply, copy, export, start an agent on it. */
function saidGroups(e: { id: string; text: string }, who: string, onReply?: (t: ReplyTarget) => void, onSpawn?: () => void): MenuGroup[] {
  return [
    {
      rows: [
        { icon: <Reply size={13} />, label: "Reply to", onSelect: () => onReply?.({ id: e.id, who, text: e.text }) },
        { icon: <Copy size={13} />, label: "Copy", onSelect: () => void copyText(renderedText(e.id, e.text)) },
        {
          icon: <Copy size={13} />,
          label: "Copy as Markdown",
          onSelect: () =>
            void copyText(e.text).then((ok) => {
              if (ok) toast.success("Copied as Markdown");
            }),
        },
      ],
    },
    {
      rows: [
        {
          icon: <FileDown size={13} />,
          label: "Export excerpt",
          hint: ".md",
          onSelect: () => {
            const a = document.createElement("a");
            a.href = URL.createObjectURL(new Blob([e.text], { type: "text/markdown" }));
            a.download = `excerpt-${e.id}.md`;
            a.click();
            URL.revokeObjectURL(a.href);
          },
        },
        { icon: <SquarePlus size={13} />, label: "Start new agent on this", onSelect: () => onSpawn?.() },
      ],
    },
  ];
}

/** A step that started a subagent: it shows the subagent's task as it goes. */
function AgentStep({ step, cwd, onOpenTask }: { step: Step; cwd: string; onOpenTask?: (t: string) => void }) {
  const tasks = React.useContext(Tasks);
  return <StepRow step={step} cwd={cwd} tasks={tasks} onOpenTask={onOpenTask} />;
}

/** Something the agent said along the way (a note): hold it to copy it as Markdown; its ⋯ is always there. */
function Said({ item, who, onReply, spawn }: { item: Extract<Item, { type: "note" }>; who?: string; onReply?: (t: ReplyTarget) => void; spawn?: { target?: string; cwd?: string; kind?: string } }) {
  const navigate = useNavigate();
  const hold = useHoldCopy(() => item.event.text);
  const replyTo = (item.event as { reply_to?: string }).reply_to;
  return (
    <div className="hx-said" data-ev={item.event.id} data-held={hold.held || undefined} tabIndex={-1} {...hold.props}>
      {/* The menu floats right: it has to come first, the quote's and the text's lines wrap around it. */}
      {!item.event.streaming && item.event.text && (
        <MsgMenu
          groups={saidGroups(item.event, who ?? "Agent", onReply, () => startFrom(navigate, { ...spawn, prompt: item.event.text, from: `From ${who ?? "the agent"}'s message` }))}
          label="Actions on this message"
          className="hx-said-menu"
        />
      )}
      {replyTo && <Quote id={replyTo} />}
      <Prose text={item.event.text} className={cn("hx-note", item.event.streaming && "hx-streaming")} seq={item.event.seq} streaming={item.event.streaming} />
    </div>
  );
}

/** One thing in a turn: it renders again only when it changes (or starts or stops being the live one), not as the rest of the turn streams. */
const ItemView = React.memo(function ItemView({
  item,
  cwd,
  onOpenTask,
  active,
  since,
  who,
  onReply,
  spawn,
}: {
  item: Item;
  cwd: string;
  onOpenTask?: (t: string) => void;
  active: boolean;
  since: number;
  who?: string;
  onReply?: (t: ReplyTarget) => void;
  spawn?: { target?: string; cwd?: string; kind?: string };
}) {
  switch (item.type) {
    case "step":
      return item.group === "agent" ? <AgentStep step={item} cwd={cwd} onOpenTask={onOpenTask} /> : <StepRow step={item} cwd={cwd} tasks={NO_TASKS} onOpenTask={onOpenTask} />;
    case "note":
      return <Said item={item} who={who} onReply={onReply} spawn={spawn} />;
    case "thought":
      return <Thought item={item} live={active && Boolean(latestThought(item).streaming)} since={since} />;
    case "notice":
      return <Notice e={item.event} repeats={item.repeats} />;
    case "compaction":
      return <CompactionMark e={item.event} />;
    case "page":
      // The page, or where it'll be while it's being kept; a call that failed says why, as a step.
      return pageOf(item.event) || item.event.status === "running" || item.event.status === "pending" ? (
        <PageView call={item.event} />
      ) : (
        <StepRow step={{ type: "step", key: item.key, group: "tool", calls: [item.event] }} cwd={cwd} tasks={NO_TASKS} onOpenTask={onOpenTask} />
      );
    case "live":
      return liveOf(item.event) || item.event.status === "running" || item.event.status === "pending" ? (
        <LiveView call={item.event} />
      ) : (
        <StepRow step={{ type: "step", key: item.key, group: "tool", calls: [item.event] }} cwd={cwd} tasks={NO_TASKS} onOpenTask={onOpenTask} />
      );
  }
});

/** Whether the end of a live turn shows it at work: a reply or a thought streaming, a call running. */
function moving(items: Item[], turnStarted?: number): boolean {
  const last = items.findLast((item) => item.type !== "notice" && item.type !== "compaction");
  if (!last) return false;
  if (last.type === "note") return Boolean(last.event.streaming);
  if (last.type === "thought") return thoughtIsLive(last, true, turnStarted) && thoughtShown(last);
  if (last.type === "step") return last.calls.some((c) => c.status === "running" || c.status === "pending");
  if (last.type === "page" || last.type === "live") return last.event.status === "running" || last.event.status === "pending";
  return false;
}

/** How long the end of a turn holds still before it shows the turn at work: not in the moment between one quick call and the next. */
const TAIL_AFTER_MS = 600;

/** The end of a turn under way while nothing at its end moves: what it's doing (a model thinking
 *  after a call shows nothing for minutes) and the elapsed time across the whole turn, so it
 *  never looks stopped while it's at work. */
function LiveTail({ doing, since }: { doing?: string; since?: number }) {
  return (
    <div className="hx-live-tail" role="status">
      <span className="sg-thinking-line">
        <Optic state="thinking" />
        <ThinkingLabel doing={doing} since={since} />
      </span>
    </div>
  );
}

/** How long it has gone on, ticking (kept out of what's announced). */
function Since({ since }: { since: number }) {
  const now = useNow();
  return (
    <span className="sg-num" aria-hidden="true">
      {formatThought(Math.max(0, (now - since) / 1000))}
    </span>
  );
}

/** A compaction under way, where the turn's live line is: what it does, the context it compacts
 *  and for how long; the optic draws in, and the particle ribbon turns about the line until it's
 *  done, when the bar its marker keeps takes its place, in the same room. */
function CompactingRow({ c }: { c: Compacting }) {
  return (
    <div className="hx-compaction" data-state="live" role="status">
      <span className="sg-thinking-line hx-compaction-line">
        <span className="sg-think-glyph" aria-hidden="true">
          <Optic state="compacting" />
        </span>
        <PrismLabel live sweep>
          Compacting the conversation
        </PrismLabel>
        <span className="hx-compaction-facts">
          {c.tokens ? `${tokens(c.tokens)} tokens · ` : ""}
          <Since since={c.since} />
        </span>
      </span>
      <Condense live />
    </div>
  );
}

/** A compaction's marker: the row the live one settles into, in the words its harness's adapter
 *  wrote, its bar held still as the boundary it is (above it, the agent works from a summary);
 *  one that didn't compact in the warning's tone. */
function CompactionMark({ e }: { e: Extract<HEvent, { kind: "notice" }> }) {
  const warn = e.level !== "info";
  return (
    <div
      className="hx-compaction"
      data-state="done"
      data-tone={warn ? "warn" : undefined}
      data-ev={e.id}
      title={warn ? undefined : "The conversation was summarized to free context: from here on the agent works from that summary"}
    >
      <span className="sg-thinking-line hx-compaction-line">
        <span className="sg-think-glyph" aria-hidden="true">
          <Optic state="done" />
        </span>
        <PrismLabel>{e.text}</PrismLabel>
      </span>
      <Condense warn={warn} />
    </div>
  );
}

/** The turn's answer: hold it to copy it as Markdown; its ⋯ is always there. */
function OutcomeBody({
  outcome,
  who,
  onReply,
  spawn,
}: {
  outcome: { id: string; seq: number; text: string; reply_to?: string };
  who?: string;
  onReply?: (t: ReplyTarget) => void;
  spawn?: { target?: string; cwd?: string; kind?: string };
}) {
  const navigate = useNavigate();
  const hold = useHoldCopy(() => outcome.text);
  return (
    <div className="hx-outcome-body" data-ev={outcome.id} data-held={hold.held || undefined} {...hold.props}>
      {/* The menu floats right: it has to come first, the quote's and the text's lines wrap around it. */}
      {outcome.text && (
        <MsgMenu
          groups={saidGroups(outcome, who ?? "Agent", onReply, () => startFrom(navigate, { ...spawn, prompt: outcome.text, from: `From ${who ?? "the agent"}'s answer` }))}
          label="Actions on the answer"
          className="hx-outcome-menu"
        />
      )}
      {outcome.reply_to && <Quote id={outcome.reply_to} />}
      <Prose text={outcome.text} seq={outcome.seq} />
    </div>
  );
}

const TurnView = React.memo(function TurnView({
  turn,
  cwd,
  delivery,
  live,
  doing,
  compacting,
  turnStarted,
  onOpenTask,
  meta,
  onCommand,
  agentLabel,
  reading,
  readingRow = false,
  queueItem,
  onReply,
  spawn,
  kindName,
  from,
  first,
}: {
  /** Who answers (the harness's name), over the agent's side of the turn. */
  agentLabel?: string;
  /** A subagent's thread: who started it (its messages are labelled theirs, yours "via" it where it passes them on). */
  from?: ThreadFrom | null;
  /** The thread's first turn (nothing before it dropped): a session's brief. */
  first?: boolean;
  turn: Turn;
  cwd: string;
  delivery?: Delivery;
  live: boolean;
  /** What the agent says it's doing, while the turn is live. */
  doing?: string;
  /** A compaction of this thread's conversation under way (the last turn's, at its end). */
  compacting?: Compacting;
  turnStarted?: number;
  onOpenTask?: (t: string) => void;
  meta?: Meta | null;
  onCommand?: (c: Command) => void;
  /** The part being read stays in the window while the turn grows. */
  reading: string | null;
  readingRow?: boolean;
  queueItem?: QueueItem;
  onReply?: (t: ReplyTarget) => void;
  spawn?: { target?: string; cwd?: string; kind?: string };
  kindName?: string;
}) {
  const edits = React.useMemo(() => (turn.outcome ? changesetOf(turn.items.flatMap((i) => (i.type === "step" ? i.calls : []))) : []), [turn]);
  const add = edits.reduce((n, f) => n + f.add, 0);
  const del = edits.reduce((n, f) => n + f.del, 0);
  // A long turn remains a bounded page of rows, including when an earlier match is revealed.
  // Its selected/focused/expanded rows are kept; the page never replaces their live DOM.
  const findNow = React.useContext(FindNowContext);
  const { pins, ref: rowsRef } = useRowPins();
  const [anchor, setAnchor] = React.useState<string | null>(null);
  const keys = React.useMemo(() => turn.items.map((it) => it.key), [turn.items]);
  useRevealed(
    (id) => turn.items.some((it) => itemHolds(it, id)),
    () => {
      const item = turn.items.find((it) => findNow && itemHolds(it, findNow.id));
      if (item) setAnchor(revealRow(keys, item.key));
    },
  );
  const asking = React.useContext(Asking);
  const kept = React.useMemo(
    () =>
      new Set(
        turn.items
          .filter(
            (it) =>
              (reading !== null && itemHolds(it, reading)) ||
              (it.type === "step"
                ? it.calls.some((c) => pins.has(c.id) || c.status === "pending" || asking.has(c.tool_id))
                : pins.has(it.event.id) || (it.event.kind === "tool" && it.event.status === "pending")),
          )
          .map((it) => it.key),
      ),
    [turn.items, pins, asking, reading],
  );
  const window = rowWindow(keys, STEPS_WINDOW, anchor, kept);
  const currentItem = turn.items.findLast((item) => item.type !== "notice" && item.type !== "compaction");
  const since = thinkingStarted(turn, turnStarted);
  // At work with nothing moving at its end: said once the end has held still a moment (from the
  // start, before anything has moved, at once).
  const moves = live && moving(turn.items, turnStarted);
  const movedLately = useRecent(moves, TAIL_AFTER_MS);
  if (turn.divider) {
    return (
      <section className="hx-turn hx-turn-switch">
        <Notice e={turn.divider} />
      </section>
    );
  }
  // Who answered this turn: the harness it ran in (an earlier one, after a switch), else the agent's.
  const label = turn.by ?? agentLabel;
  return (
    <section className="hx-turn">
      {turn.prompt && (
        <Prompt
          e={turn.prompt}
          delivery={delivery}
          meta={meta}
          queueItem={queueItem}
          onCommand={onCommand}
          onReply={onReply}
          spawn={spawn}
          kindName={kindName}
          by={from && parentWrote(from, turn.prompt, first ?? false) ? from : undefined}
          via={from?.via ? from.name : undefined}
        />
      )}
      <Reading.Provider value={readingRow ? reading : null}>
        <div ref={rowsRef} className="hx-work">
          {label && (turn.items.length > 0 || turn.outcome || live) && <div className="hx-agent-label">{label}</div>}
          {window.parts.flatMap((part) =>
            part.type === "gap"
              ? [<RowGap key={`gap-${part.from}-${part.to}`} keys={keys} gap={part} size={STEPS_WINDOW} from={window.from} noun="step" onPage={setAnchor} />]
              : turn.items
                  .slice(part.from, part.to)
                  .map((it) => (
                    <ItemView
                      key={`item:${it.key}`}
                      since={since}
                      item={it}
                      cwd={cwd}
                      onOpenTask={onOpenTask}
                      active={live && it === currentItem && (it.type !== "thought" || thoughtIsLive(it, true, turnStarted))}
                      who={label ?? agentLabel}
                      onReply={onReply}
                      spawn={spawn}
                    />
                  )),
          )}
          {compacting ? <CompactingRow c={compacting} /> : live && !turn.outcome && !movedLately && <LiveTail doing={doing} since={since} />}
        </div>
      </Reading.Provider>
      {turn.outcome && (
        <div className="hx-outcome" data-ev={turn.outcome.id}>
          <OutcomeBody outcome={turn.outcome} who={label ?? agentLabel} onReply={onReply} spawn={spawn} />
          <div className="hx-outcome-foot">
            {edits.length > 0 && (
              <span>
                {edits.length} file{edits.length === 1 ? "" : "s"} changed <DiffStat add={add} del={del} />
              </span>
            )}
            {turn.ended && <span className="hx-meta-num">{duration(turn.ended - turn.started)}</span>}
          </div>
        </div>
      )}
    </section>
  );
});

/* ------------------------------------------------------------------ where you are in it */

/** The parts a place in the conversation is kept by: what you asked, each thing it did or said, its answer. */
const PARTS = ".hx-turn > [data-ev], .hx-work > [data-ev], [data-window-row][data-ev]";
/** This close to the end counts as at the end: it follows what comes. */
const END_PX = 40;
/** A part you tapped (or keyed) that changes size this soon after (a step opening) stays where it was. */
const TOUCH_MS = 1000;

const partId = (el: Element) => (el.getAttribute("data-ev") ?? "").split(" ")[0] ?? "";

function partOf(root: HTMLElement, id: string, row?: true): HTMLElement | null {
  const ev = `[data-ev~="${CSS.escape(id)}"]`;
  return row ? root.querySelector<HTMLElement>(`[data-window-row]${ev}`) : root.querySelector<HTMLElement>(`.hx-turn > ${ev}, .hx-work > ${ev}`);
}

/** The first part in view, and how far below the view's top it starts (negative: above it). */
function firstInView(root: HTMLElement): RowPosition | null {
  const top = root.getBoundingClientRect().top;
  // A grouped step's actual call rows replace its enclosing rectangle in the ordered list:
  // nested overlapping rectangles would invalidate the binary search and save its first call
  // as the anchor even while a later call is being read. Skip querySelector on leaf rows.
  const nodes = root.querySelectorAll<HTMLElement>(PARTS);
  const all: HTMLElement[] = [];
  for (let i = 0; i < nodes.length; i++) {
    const el = nodes[i]!;
    if (el.hasAttribute("data-window-row") || !el.querySelector("[data-window-row]")) all.push(el);
  }
  let lo = 0;
  let hi = all.length - 1;
  let found: HTMLElement | null = null;
  let foundIdx = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const el = all[mid];
    if (!el) break;
    if (el.getBoundingClientRect().bottom > top + 1) {
      found = el;
      foundIdx = mid;
      hi = mid - 1;
    } else lo = mid + 1;
  }
  const id = found ? partId(found) : "";
  const neighbors = [all[foundIdx + 1], all[foundIdx - 1]].flatMap((el) => (el && partId(el) ? [{ id: partId(el), ...(el.hasAttribute("data-window-row") ? { row: true as const } : {}) }] : []));
  return found && id ? { id, offset: found.getBoundingClientRect().top - top, ...(found.hasAttribute("data-window-row") ? { row: true as const } : {}), neighbors } : null;
}

/** Scrolls so that part `at.id` starts `at.offset` below the view's top; false when it isn't there. */
function goTo(root: HTMLElement, at: RowPosition): boolean {
  const target = survivingPosition(at, (id, row) => partOf(root, id, row) !== null);
  const el = target ? partOf(root, target.id, target.row) : null;
  if (!el) return false;
  const by = el.getBoundingClientRect().top - root.getBoundingClientRect().top - at.offset;
  if (Math.abs(by) >= 1) root.scrollTop += by;
  return true;
}

interface Keep {
  root: HTMLElement | null;
  /** At the end: it follows what comes. */
  end: boolean;
  /** The page holds the conversation's end (not a window further back): only then is its bottom the end. */
  tail: boolean;
  /** Otherwise: what's being read, and where. */
  at: RowPosition | null;
  /** The part last tapped or keyed in: its height and place then, and when. */
  touched: { el: HTMLElement; h: number; offset: number; t: number } | null;
  saving: number;
  pending: RowPosition | null;
}

/**
 * Keeps the conversation where you are, whatever comes in, loads or reflows: at its end it follows
 * what comes; scrolled up, what you're reading stays exactly where it is; a step you open opens
 * under your finger. Your place is kept under `key` for the next visit (and a reload).
 */
function useKeeper(key: string, store: SessionStore, pending: RowPosition | null) {
  const k = React.useRef<Keep>({ root: null, end: true, tail: true, at: null, touched: null, saving: 0, pending });
  /** Where the view is now. */
  const read = React.useCallback(() => {
    const s = k.current;
    if (!s.root) return;
    if (s.pending) return;
    s.end = s.tail && s.root.scrollHeight - s.root.scrollTop - s.root.clientHeight < END_PX;
    s.at = s.end ? null : firstInView(s.root);
  }, []);
  const restore = React.useCallback(() => {
    const s = k.current;
    const root = s.root;
    if (root && s.pending) {
      const position = survivingPosition(s.pending, (id, row) => partOf(root, id, row) !== null);
      if (position && goTo(root, position)) {
        s.at = position;
        s.end = false;
        s.pending = null;
      }
      return;
    }
    if (!root || !s.at) return;
    const next = survivingPosition(s.at, (id, row) => partOf(root, id, row) !== null);
    s.at = next ?? firstInView(root);
    if (next) goTo(root, next);
  }, []);
  const save = React.useCallback(() => {
    const s = k.current;
    window.clearTimeout(s.saving);
    s.saving = 0;
    if (s.pending) return;
    const place: Place = s.end || !s.at ? { end: true } : s.at;
    usePlaces.getState().setPlace(key, "id" in place ? { ...place, seq: store.event(place.id)?.seq ?? place.seq } : place);
  }, [key, store]);
  const ref = React.useCallback(
    (root: HTMLDivElement | null) => {
      if (!root) return;
      const s = k.current;
      s.root = root;
      // Where you were; the end the first time.
      const was = usePlaces.getState().places[key];
      if (s.pending) {
        root.scrollTop = 0;
        s.end = false;
        s.at = null;
      } else if (was && "id" in was && goTo(root, was)) {
        s.end = false;
        s.at = survivingPosition(was, (id, row) => partOf(root, id, row) !== null);
      } else {
        root.scrollTop = root.scrollHeight;
        s.end = true;
        s.at = null;
      }
      // Whether what's in the page fills the pane: a window's first part that doesn't isn't shown ahead of the rest of
      // its window (`[data-filling]`, harness.css). The flow is a pixel taller than the pane's box when its content is
      // shorter (harness.css), so it's the flow's own height against that box, its pixel and what rounding the pane's
      // height to whole points leaves (under half a point each way) aside.
      const style = getComputedStyle(root);
      const pad = Number.parseFloat(style.paddingTop) + Number.parseFloat(style.paddingBottom);
      const fills = () => {
        if (!root.hasAttribute("data-filling")) return;
        const flow = root.firstElementChild;
        root.toggleAttribute("data-tall", Boolean(flow) && (flow?.getBoundingClientRect().height ?? 0) - (root.clientHeight - pad) > 2);
      };
      fills();
      // Something changed size (it came in, loaded, opened, the view resized): before it's painted,
      // the end stays at the end, or what you were reading stays where it was.
      const hold = () => {
        fills();
        // A keyboard or a growing answer can resize the pane while a question is being answered.
        // Keep that field visible instead of pinning an unrelated row (or the transcript's end).
        const focused = document.activeElement;
        if (focused instanceof HTMLElement && root.contains(focused) && focused.matches("input, textarea, [contenteditable='true']")) {
          const field = focused.getBoundingClientRect();
          const pane = root.getBoundingClientRect();
          if (field.top < pane.top + 12) root.scrollTop += field.top - pane.top - 12;
          else if (field.bottom > pane.bottom - 12) root.scrollTop += field.bottom - pane.bottom + 12;
          s.touched = null;
          read();
          return;
        }
        const t = s.touched;
        if (t && performance.now() - t.t < TOUCH_MS && t.el.isConnected && t.el.offsetHeight !== t.h) {
          // What you just opened (or closed) opens in place; where that leaves you is where you are.
          goTo(root, { id: partId(t.el), offset: t.offset, ...(t.el.hasAttribute("data-window-row") ? { row: true } : {}) });
          s.touched = null;
          read();
        } else if (s.end) root.scrollTop = root.scrollHeight;
        else if (s.at) restore();
      };
      const watch = new ResizeObserver(hold);
      watch.observe(root);
      if (root.firstElementChild) watch.observe(root.firstElementChild);
      window.addEventListener("pagehide", save);
      return () => {
        watch.disconnect();
        window.removeEventListener("pagehide", save);
        save();
        s.root = null;
      };
    },
    [key, read, save, restore],
  );
  const onScroll = () => {
    read();
    const s = k.current;
    s.touched = null;
    window.clearTimeout(s.saving);
    s.saving = window.setTimeout(save, 250);
    return s.at;
  };
  /** At the end, following what comes. */
  const atEnd = React.useCallback(() => k.current.end, []);
  /** At the bottom of what's in the page, wherever that is in the conversation. */
  const atBottom = React.useCallback(() => {
    const r = k.current.root;
    return Boolean(r && r.scrollHeight - r.scrollTop - r.clientHeight < END_PX);
  }, []);
  /** Whether the page holds the conversation's end. */
  const setTail = React.useCallback((tail: boolean) => {
    k.current.tail = tail;
    if (!tail) k.current.end = false;
  }, []);
  /** To the end, following what comes. */
  const toEnd = React.useCallback(() => {
    const s = k.current;
    s.tail = true;
    s.end = true;
    s.at = null;
    s.pending = null;
    if (s.root) s.root.scrollTop = s.root.scrollHeight;
  }, []);
  const adopt = React.useCallback((position: RowPosition) => {
    k.current.pending = position;
    k.current.end = false;
  }, []);
  /** A tap or a key on a part: if it changes size because of it, it does so in place. */
  const onTouch = (e: React.SyntheticEvent) => {
    const root = k.current.root;
    const el = e.target instanceof Element ? e.target.closest<HTMLElement>(PARTS) : null;
    k.current.touched = el && root ? { el, h: el.offsetHeight, offset: el.getBoundingClientRect().top - root.getBoundingClientRect().top, t: performance.now() } : null;
  };
  return { ref, onScroll, onTouch, read, restore, atEnd, atBottom, setTail, toEnd, adopt };
}

/**
 * How much of a long conversation is in the page: its latest turns, this many at a time. What's
 * further back is added as you scroll up to it (or go to it: your place, a match you find), so a
 * conversation of thousands of events reads, streams and takes typing as one of a few dozen.
 */
const WINDOW = 30;
/** A turn with more steps than this (an agent working on its own for hours) shows its latest ones; the rest a tap away. */
const STEPS_WINDOW = 60;
/** The most turns in the page at once: a window grown past it lets go of its far end. */
const MOST = 3 * WINDOW;

/** Whether event `id` shows in item `it`. */
const itemHolds = (it: Item, id: string) => (it.type === "step" ? it.calls.some((c) => c.id === id) : it.event.id === id || (it.type === "thought" && (it.more ?? []).some((m) => m.id === id)));

/** The turn event `id` shows in (what was asked, a step, a word along the way, the answer): its index, or -1. */
function turnOf(turns: Turn[], id: string | undefined): number {
  if (!id) return -1;
  for (let i = turns.length - 1; i >= 0; i--) {
    const t = turns[i];
    if (t && (t.prompt?.id === id || t.outcome?.id === id || t.divider?.id === id || t.items.some((it) => itemHolds(it, id)))) return i;
  }
  return -1;
}

/** Where a conversation's place is kept: the agent's, or one of its subagents' threads. */
export const placeKey = (agent: string, parent?: string) => (parent ? `${agent}/${parent}` : agent);

const NO_APPROVALS: Approval[] = [];

/**
 * The timeline of the main thread, or of one subagent (`parent`: its spawning tool call), live from
 * the agent's session. Keeps your place: at the end it follows the newest work, scrolled up it
 * leaves you be, and coming back puts you where you were.
 */
export const Timeline = React.memo(function Timeline({
  store,
  agent,
  cwd,
  parent,
  onOpenTask,
  onCommand,
  footer,
  agentLabel,
  agentName,
  onDecide,
  target,
  kind,
  accountOpen,
  find,
  onReply,
  onReviewPlan,
}: {
  store: SessionStore;
  /** The agent's id: where your place in it is kept. */
  agent: string;
  /** A plan it proposes is reviewed in its Plan tab: this opens it there (none: the plan is read here, in full). */
  onReviewPlan?: () => void;
  /** Find in the conversation: the words, and the match being shown. */
  find?: { q: string; now: FindNow | null };
  agentLabel?: string;
  /** The agent's own name, for what it asks. */
  agentName?: string;
  /** Answers what waits on you (shown at the end of the conversation, where it was asked). */
  onDecide?: Decide;
  /** Where the agent runs and its harness: a notice that it isn't signed in gets its sign-in under it. */
  target?: string;
  kind?: string;
  /** The account is open already: the notice doesn't offer it twice. */
  accountOpen?: boolean;
  cwd: string;
  parent?: string;
  onOpenTask?: (t: string) => void;
  /** Turn actions (rewind, branch) go out through this. */
  onCommand?: (c: Command) => void;
  /** "Reply to" on any message hands the composer what it answers. */
  onReply?: (t: ReplyTarget) => void;
  footer?: React.ReactNode;
}) {
  const events = useSession(store, (s) => s.events);
  const history = useSession(store, (s) => s.history);
  const state = useSession(store, (s) => s.state);
  const meta = useSession(store, (s) => s.meta);
  const done = useAnswered();
  const threadFrom = React.useContext(ThreadFromContext);
  const spawn = React.useMemo(() => ({ target, cwd, kind }), [target, cwd, kind]);
  // The files its messages mention, as the server kept them: shown where they're mentioned.
  const keptFiles = useSession(store, (s) => s.files);
  const conversationFiles = React.useMemo(() => ({ session: agent, cwd, files: keptFiles }), [agent, cwd, keptFiles]);
  const task = parent ? state?.tasks.find((t) => t.tool_id === parent) : undefined;
  // A subagent's own work, from the server's store: the session's window holds its newest events, which a quiet
  // subagent's in a busy session are older than all of (docs/wire.md, "Windows").
  const threadRead = useSession(store, (s) => (parent ? s.threads[parent] : undefined));
  const readThread = React.useCallback(
    (el: HTMLDivElement | null) => {
      if (el && parent) void store.thread(parent);
    },
    [store, parent],
  );
  // A Codex child's own work is keyed by its thread: opened from any of its calls, or with its row
  // gone, it still shows (its row's id, else the thread the opened call names).
  const thread = React.useMemo(() => {
    if (!parent) return undefined;
    if (task) return task.id;
    const call = events.find((e) => e.id === parent);
    return call?.kind === "tool" ? call.task : undefined;
  }, [parent, task, events]);
  // What you sent to this thread (the main one, or this subagent) that it doesn't show yet: at its end.
  const outgoing = useSession(store, (s) => s.outgoing);
  const live = useSession(store, (s) => s.conn === "open");
  const mine = React.useMemo(() => outgoing.filter((m) => (thread ? m.task === thread : !m.task)), [outgoing, thread]);
  const resend = React.useCallback(
    (id: string) => {
      void store.resend(id).then((accepted) => {
        if (!accepted) toast.error("Message stayed here", "The original remains saved; check the connection and browser storage.");
      });
    },
    [store],
  );
  const going = parent ? Boolean(task && taskLive(task)) : state?.status === "running" || state?.status === "waiting" || state?.status === "starting";
  // Turns that didn't change stay the same objects, so only what changed renders again; and only
  // the turns from the first change on are worked out again (derive.ts), not the whole history.
  const [kept] = React.useState(() => new Map<string, Turn>());
  const [memo] = React.useState<{ last: TurnsMemo | null }>(() => ({ last: null }));
  const turns = React.useMemo(() => {
    const next = turnsFrom(memo.last, events, parent, going, thread);
    const shared = shareTurns(kept, next.turns);
    memo.last = { ...next, turns: shared };
    return shared;
  }, [kept, memo, events, parent, going, thread]);
  const [initialPlace] = React.useState(() => {
    const place = usePlaces.getState().places[placeKey(agent, parent)];
    if (!place || !("id" in place) || turnOf(turns, place.id) >= 0) return place;
    const covered = !history?.hasMore || (place.seq !== undefined && history.before !== null && history.before <= place.seq);
    return covered ? (survivingPosition(place, (id) => turnOf(turns, id) >= 0) ?? place) : place;
  });
  const [restoring, setRestoring] = React.useState<RowPosition | null>(() => (initialPlace && "id" in initialPlace && turnOf(turns, initialPlace.id) < 0 ? initialPlace : null));
  const keeper = useKeeper(placeKey(agent, parent), store, restoring);
  const { read, restore, atEnd, setTail, toEnd, adopt } = keeper;
  // Scrolling records the place for the next content update without rendering the conversation.
  const reading = React.useRef<string | null>(initialPlace && "id" in initialPlace ? initialPlace.id : null);
  const readingRow = React.useRef(Boolean(initialPlace && "id" in initialPlace && initialPlace.row));
  // The turns in the page (`WINDOW` at a time, `MOST` at most): from the one `anchor` names (null:
  // the latest), through the one `till` names (null: the end). Read back, the window stays put as
  // more comes; gone far back (your place from last time, a match you find), it's a window there,
  // and what's after it joins as you scroll down to it.
  const [anchor, setAnchor] = React.useState<string | null>(null);
  const [till, setTill] = React.useState<string | null>(null);
  const anchored = anchor ? turns.findIndex((t) => t.key === anchor) : -1;
  const tilled = till ? turns.findIndex((t) => t.key === till) : -1;
  const from = anchored >= 0 ? anchored : Math.max(0, turns.length - WINDOW);
  const to = Math.min(from + MOST, tilled >= 0 ? Math.max(from + 1, tilled + 1) : turns.length);
  /** A window around turn `i`, when it isn't in the page. */
  const around = (i: number) => {
    if (i < 0 || (i >= from && i < to)) return;
    setAnchor(turns[Math.max(0, i - 3)]?.key ?? null);
    setTill(i + WINDOW < turns.length ? (turns[i + WINDOW - 1]?.key ?? null) : null);
  };
  // Your place from last time, once its turns are in: the page opens on it.
  const [placed, setPlaced] = React.useState<string | null>(() => {
    const p = initialPlace;
    return p && "id" in p ? p.id : null;
  });
  if (placed && turns.length > 0) {
    const at = turnOf(turns, placed);
    if (at >= 0) {
      setPlaced(null);
      around(at);
    }
  }
  // A match you find, each time one is shown.
  const shownMatch = find?.now ? `${find.now.id}:${find.now.n}` : null;
  const [revealed, setRevealed] = React.useState<string | null>(null);
  if (shownMatch && shownMatch !== revealed) {
    setRevealed(shownMatch);
    if (restoring) {
      setRestoring(null);
      setPlaced(null);
      toEnd();
    }
    around(turnOf(turns, find?.now?.id));
  }
  // Only a page that holds the end follows what comes at its bottom.
  const tail = to >= turns.length;
  setTail(tail);
  const win = React.useRef({ turns, from, to });
  win.current = { turns, from, to };
  // Near the top of what's in the page: what came before joins (the keeper holds your place), and
  // a window grown past `MOST` lets go of its far end.
  const earlier = React.useCallback((el: HTMLDivElement | null) => {
    if (!el) return;
    const io = new IntersectionObserver(
      ([e]) => {
        if (!e?.isIntersecting) return;
        const w = win.current;
        const start = Math.max(0, w.from - WINDOW);
        setAnchor(w.turns[start]?.key ?? null);
        if (w.to - start > MOST) setTill(w.turns[start + MOST - 1]?.key ?? null);
      },
      { root: el.closest<HTMLElement>(".hx-timeline"), rootMargin: "1500px 0px 0px 0px" },
    );
    io.observe(el);
    return () => io.disconnect();
  }, []);
  // Near the top of what the session's store holds: the page before it comes (docs/wire.md, "Windows").
  const more = useSession(store, (s) => s.more);
  const older = React.useCallback(
    (el: HTMLDivElement | null) => {
      if (!el) return;
      const io = new IntersectionObserver(
        ([e]) => {
          if (e?.isIntersecting) void store.older();
        },
        { root: el.closest<HTMLElement>(".hx-timeline"), rootMargin: "1500px 0px 0px 0px" },
      );
      io.observe(el);
      return () => io.disconnect();
    },
    [store],
  );
  // Near the bottom of a window further back: what came after joins, and its near end lets go.
  const later = React.useCallback((el: HTMLDivElement | null) => {
    if (!el) return;
    const io = new IntersectionObserver(
      ([e]) => {
        if (!e?.isIntersecting) return;
        const w = win.current;
        const end = Math.min(w.turns.length, w.to + WINDOW);
        setTill(end >= w.turns.length ? null : (w.turns[end - 1]?.key ?? null));
        if (end - w.from > MOST) setAnchor(w.turns[end - MOST]?.key ?? null);
      },
      { root: el.closest<HTMLElement>(".hx-timeline"), rootMargin: "0px 0px 1500px 0px" },
    );
    io.observe(el);
    return () => io.disconnect();
  }, []);
  const onScroll = () => {
    const position = keeper.onScroll();
    reading.current = position?.id ?? null;
    readingRow.current = position?.row === true;
    // Back at the end: the page holds the latest turns again, and follows them. Read back, it stays put.
    if (atEnd()) {
      if (anchor !== null) setAnchor(null);
    } else if (anchor === null) setAnchor(win.current.turns[win.current.from]?.key ?? null);
  };
  /** To the latest, from a window further back. */
  // The same one each render: a restore under way (restore-place.tsx) goes to it when it can't finish.
  const latest = React.useCallback(() => {
    setRestoring(null);
    setPlaced(null);
    setAnchor(null);
    setTill(null);
    reading.current = null;
    readingRow.current = false;
    toEnd();
  }, [toEnd]);
  const restored = React.useCallback(
    (position: RowPosition) => {
      const current = turnsOf(store.get().events, parent, false, thread);
      const visible = survivingPosition(position, (id) => turnOf(current, id) >= 0);
      if (!visible) return false;
      adopt(visible);
      reading.current = visible.id;
      readingRow.current = visible.row === true;
      setPlaced(visible.id);
      setRestoring(null);
      return true;
    },
    [store, parent, thread, adopt],
  );
  // Find: every match marked in place (again as the conversation grows), and the one shown brought
  // into view when it's chosen (not again after: you may scroll away).
  const findQ = find?.q ?? "";
  const findNow = find?.now ?? null;
  const shown = React.useRef(0);
  const grows = findQ ? events : null;
  const holds = reading.current ? turns : null;
  const marks = React.useCallback(
    (flow: HTMLDivElement | null) => {
      const root = flow?.parentElement;
      if (!flow || !root) return;
      // Marked again as the conversation grows, while finding.
      void grows;
      // A bounded window can move without changing height (so no resize is reported).
      void holds;
      void from;
      void to;
      void restoring;
      restore();
      const at = findNow ? elementOf(flow, findNow.id) : null;
      const first = mark(flow, findQ, at);
      if (findNow && findNow.n !== shown.current) {
        shown.current = findNow.n;
        const target = first ?? at;
        if (target) {
          bringIntoView(target, root);
          read();
        }
      }
      return () => void mark(flow, "", null);
    },
    [findQ, findNow, grows, holds, from, to, read, restore, restoring],
  );
  const running = parent ? task?.status === "running" : state?.status === "running";
  // A compaction of this thread's conversation under way, while its harness can still be heard.
  const compacting = state?.compacting && (state.compacting.parent ?? undefined) === parent && state.status !== "exited" && state.status !== "disconnected" ? state.compacting : undefined;
  const tasks = state?.tasks ?? NO_TASKS;
  // What you answered here goes from sight at once (answered.ts).
  const approvals = stillAsked(state?.approvals ?? NO_APPROVALS, done);
  const askingKey = approvals.map((a) => a.tool_id ?? "").join(" ");
  const asking = React.useMemo(() => new Set(askingKey.split(" ").filter(Boolean)), [askingKey]);
  // The calls that last touched each piece of research: their steps open on it. A key, so the set only changes when they do.
  const researchedKey = React.useMemo(() => {
    const last = new Map<string, string>();
    for (const e of events) {
      const r = e.kind === "tool" && e.status !== "error" ? researchCall(e) : null;
      if (r?.id) last.set(r.id, e.id);
    }
    return [...last.values()].join(" ");
  }, [events]);
  const researched = React.useMemo(() => new Set(researchedKey.split(" ").filter(Boolean)), [researchedKey]);
  // What waits on you sits where it was asked: the latest thing the agent did, the conversation's
  // end. Scrolled away from it, a pill floating over the bottom edge says so (nothing moves).
  const pending = onDecide ? approvals : NO_APPROVALS;
  const hasAsks = pending.length > 0;
  const [endSeen, setEndSeen] = React.useState(true);
  const endRef = React.useCallback((el: HTMLDivElement | null) => {
    if (!el) return;
    const io = new IntersectionObserver(([e]) => setEndSeen(Boolean(e?.isIntersecting)), { root: el.closest<HTMLElement>(".hx-timeline"), rootMargin: `0px 0px ${END_PX}px 0px` });
    io.observe(el);
    return () => io.disconnect();
  }, []);
  const asksEl = React.useRef<HTMLDivElement | null>(null);
  const [asksSeen, setAsksSeen] = React.useState(true);
  const asksRef = React.useCallback((el: HTMLDivElement | null) => {
    asksEl.current = el;
    if (!el) return;
    const io = new IntersectionObserver(([e]) => setAsksSeen(Boolean(e?.isIntersecting)), { root: el.closest<HTMLElement>(".hx-timeline"), threshold: 0.05 });
    io.observe(el);
    return () => io.disconnect();
  }, []);
  const signedOut = React.useMemo(() => {
    if (parent || !kind || accountOpen) return null;
    for (let i = events.length - 1; i >= 0; i--) {
      const e = events[i];
      if (!e || e.parent) continue;
      // It has worked since: nothing to sign in.
      if (e.kind === "assistant" || e.kind === "tool" || e.kind === "thinking") return null;
      if (e.kind === "notice" && e.level !== "info" && saysSignedOut(kind, e.text)) return e.id;
    }
    return null;
  }, [events, parent, kind, accountOpen]);
  const signIn = React.useMemo(() => (signedOut && target && kind ? { notice: signedOut, target, kind } : null), [signedOut, target, kind]);
  return (
    <BodiesContext.Provider value={store}>
      <Contexts store={store} asking={asking} researched={researched} signIn={signIn} findNow={findNow} tasks={tasks} files={conversationFiles}>
        {/* Named for the router's scroll memory, so another page's never lands here or this one's there. */}
        <div
          ref={keeper.ref}
          className="hx-timeline"
          data-filling={history?.filling ? "" : undefined}
          data-scroll-restoration-id={`timeline:${placeKey(agent, parent)}`}
          onScroll={onScroll}
          onPointerDownCapture={keeper.onTouch}
          onKeyDownCapture={keeper.onTouch}
        >
          <div ref={marks} className={restoring ? "hx-flow hx-flow-loading" : "hx-flow"}>
            {restoring ? (
              <RestoringPlace store={store} position={restoring} resolved={restored} latest={latest} />
            ) : (
              <>
                {/* A window's first part that doesn't fill the pane waits for the rest behind the loader the conversation opened with (harness.css). */}
                {history?.filling && (
                  <div className="hx-part-loading ag-loading" role="status">
                    <LoadingMark />
                    <PrismLabel live>Loading conversation</PrismLabel>
                  </div>
                )}
                {/* Keyed by where the page starts: each time more joins, a new watch says at once whether more should. */}
                {from > 0 && <div key={`from-${from}`} ref={earlier} className="hx-earlier" aria-hidden="true" />}
                {from === 0 && !history && more && <div key={`older-${events[0]?.seq ?? 0}`} ref={older} className="hx-earlier" aria-hidden="true" />}
                {from === 0 && history?.hasMore && !history.filling && (
                  <button
                    type="button"
                    className="hx-earlier-steps"
                    disabled={history.loading}
                    onClick={() => {
                      read();
                      void store.loadOlder();
                    }}
                  >
                    {history.loading ? "Loading earlier messages…" : "Earlier messages"}
                  </button>
                )}
                {/* Mounted again once a snapshot replaces what's held (and the threads read with it): read again. */}
                {parent && <div key={`thread-${parent}-${threadRead ? "read" : "unread"}`} ref={readThread} hidden />}
                {from === 0 && threadRead?.more && (
                  <button
                    type="button"
                    className="hx-earlier-steps"
                    disabled={threadRead.loading}
                    onClick={() => {
                      read();
                      void store.thread(parent ?? "", true);
                    }}
                  >
                    {threadRead.loading ? "Loading earlier work…" : "Earlier work"}
                  </button>
                )}
                {from === 0 && threadRead?.error && (
                  <div role="alert" className="hx-bad text-[11px]">
                    Couldn't load this subagent's work. {threadRead.error}
                  </div>
                )}
                {from === 0 && history?.error && (
                  <div role="alert" className="hx-bad text-[11px]">
                    Couldn't load earlier messages. {history.error}
                  </div>
                )}
                {from === 0 && !history && !more && state && state.dropped > 0 && <div className="hx-dim px-1 pb-3 text-[11px]">{state.dropped} earlier events not shown</div>}
                {turns.length === 0 &&
                  (parent ? (
                    <div className="hx-sub-empty">
                      <p className="hx-sub-what">{task?.description || "Subagent"}</p>
                      {task?.prompt && <Prose text={task.prompt} className="hx-sub-prompt" />}
                      {task && (
                        <div className="hx-sub-meta">
                          <i className="dot" data-status={taskDot(task)} aria-hidden="true" />
                          <PrismLabel live={going}>{task.status}</PrismLabel>
                          <TaskElapsed task={task} />
                          {going && task.last_tool && <span className="hx-trunc">{task.last_tool}</span>}
                        </div>
                      )}
                      {task?.summary ? (
                        <Prose text={task.summary} className="hx-sub-result" />
                      ) : (
                        <p className="hx-dim text-[12px]">{threadRead === undefined || threadRead.loading ? "Loading its work…" : "No work has been reported in this thread yet."}</p>
                      )}
                    </div>
                  ) : (
                    mine.length === 0 && <div className="hx-empty">Nothing yet. Tell the agent what to do.</div>
                  ))}
                {turns
                  .slice(from, to)
                  .map((t, j) =>
                    t.relay ? null : (
                      <TurnView
                        key={t.key}
                        turn={t}
                        cwd={cwd}
                        delivery={t.prompt?.client_id ? state?.delivery[t.prompt.client_id] : undefined}
                        live={running && from + j === turns.length - 1}
                        doing={running && from + j === turns.length - 1 ? state?.doing : undefined}
                        compacting={from + j === turns.length - 1 ? compacting : undefined}
                        turnStarted={running && from + j === turns.length - 1 ? (parent ? task?.started : (state?.turn_started ?? undefined)) : undefined}
                        onOpenTask={onOpenTask}
                        meta={meta}
                        onCommand={onCommand}
                        agentLabel={agentLabel}
                        reading={reading.current}
                        readingRow={readingRow.current}
                        queueItem={t.prompt?.client_id ? state?.queue.find((q) => q.id === t.prompt?.client_id) : undefined}
                        onReply={onReply}
                        spawn={spawn}
                        kindName={agentLabel ?? kind}
                        from={threadFrom}
                        first={from + j === 0 && (history ? !history.hasMore : !state?.dropped && !more)}
                      />
                    ),
                  )}
                {/* A finished subagent's thread ends with how and when, and the way back to its parent's. */}
                {tail && threadFrom?.end && (
                  <div className="hx-thread-end" data-stand={threadFrom.end.stand}>
                    <span className="hx-thread-word">
                      <i aria-hidden="true" />
                      {threadFrom.end.word}
                    </span>
                    {threadFrom.end.at != null && <span className="hx-dim">{SAID_AT.format(threadFrom.end.at)}</span>}
                    <Link to={threadFrom.href} className="hx-thread-back">
                      <ArrowUpLeft size={13} />
                      {threadFrom.name}
                    </Link>
                    {threadFrom.keep && <KeepButton keep={threadFrom.keep} />}
                  </div>
                )}
                {/* A window further back: what came after joins as you scroll down to it. */}
                {!tail && <div key={`to-${to}`} ref={later} className="hx-earlier" aria-hidden="true" />}
                {tail && mine.map((m) => <Sending key={m.id} m={m} live={live} onResend={resend} onDiscard={store.discard} />)}
                {tail && hasAsks && onDecide && (
                  <div ref={asksRef} className="hx-asks">
                    <Loadable label="Loading what it asks" fallback={<Skeleton className="h-16" />}>
                      {pending.map((a) => (
                        <ApprovalCard key={a.id} a={a} cwd={cwd} onDecide={onDecide} agentName={agentName} kind={agentLabel} agentId={agent} onReviewPlan={parent ? undefined : onReviewPlan} />
                      ))}
                    </Loadable>
                  </div>
                )}
                {tail && footer}
                <div ref={endRef} aria-hidden="true" />
                <div className="hx-waiting-anchor">
                  {!tail || (!hasAsks && !endSeen) ? (
                    <button type="button" className="hx-waiting" onClick={latest}>
                      {hasAsks && <i aria-hidden="true" />}
                      {hasAsks ? (pending.length === 1 ? "Waiting on you" : `${pending.length} waiting on you`) : "Latest"}
                      <ArrowDown size={12} aria-hidden="true" />
                    </button>
                  ) : (
                    hasAsks &&
                    !asksSeen && (
                      <button type="button" className="hx-waiting" onClick={() => asksEl.current?.scrollIntoView({ block: "start", behavior: "smooth" })}>
                        <i aria-hidden="true" />
                        {pending.length === 1 ? "Waiting on you" : `${pending.length} waiting on you`}
                        <ArrowDown size={12} aria-hidden="true" />
                      </button>
                    )
                  )}
                </div>
              </>
            )}
          </div>
        </div>
      </Contexts>
    </BodiesContext.Provider>
  );
});
