/**
 * The workflow editor (docs/ci.md W21-R01, W21-R06): a repository's workflow in the code editor,
 * checked as you type, or in its flow view (its jobs by stage, edited in place), with the plan it
 * would make for an event beside it (W04-R29). The YAML is the source. An edit is saved as its repository takes it (`ci.workflows.edit`): a diff on the
 * trunk of a repository kiln hosts, a pull or merge request on GitHub, GitLab or Bitbucket, or a
 * commit to a branch; for any repository the patch, Copy and Download take it away. Below, the
 * workflow's own secrets and variables (W09-R11).
 */
import * as React from "react";
import { Download } from "lucide-react";
import { api } from "@/api/client";
import { ci, resolveDispatchRef, type CiCatalogEntry, type CiInitResult, type CiMatrix, type CiOutline, type CiPreview, type CiSave } from "@/api/ci";
import { Button } from "@/components/ui/button";
import { Hold } from "@/components/ui/hold";
import { Segmented } from "@/components/ui/tabs";
import { Loadable } from "@/components/ui/loading";
import { CopyButton, Crumbs, EmptyState, Panel, SelectField, TextField } from "@/components/ui/misc";
import { toast } from "@/components/ui/toast";
import { labelOf, useLabels } from "@/lib/data";
import { Link, useSearchParams } from "@/lib/router";
import { unifiedPatch } from "@/lib/patch";
import { describe, keysAt, siblingValue, yamlSpot, type Schema } from "@/lib/yaml-spot";
import { placed } from "@/lib/diagnostics";
import { sendingProps, useAction, useHold } from "@/lib/action";
import { errorMessage } from "@/lib/hooks";
import { invalidate, useSuspenseResource } from "@/lib/resource";
import type { CompletionContext, CompletionResult, Diagnostic } from "@/components/code/editor";
import { ScopeSecrets } from "@/views/settings-ci";
import { FlowView } from "@/views/ci/flow-view";
import { ActionView, TryPane } from "@/views/ci/action-view";

const CodeEditor = React.lazy(() => import("@/components/code/editor"));

const EVENTS = ["push", "pull_request", "workflow_dispatch", "schedule"];

/** GitHub's hosted labels, offered after `runs-on:` beside the runners' own. */
const HOSTED = ["ubuntu-latest", "ubuntu-24.04", "ubuntu-22.04", "ubuntu-24.04-arm", "macos-latest", "macos-15", "windows-latest", "windows-2025", "self-hosted"];

/** Format detected project roots returned by `POST /api/ci/repos/:repo/init` into a short readable summary. */
export function initRootsSummary(res: CiInitResult): string {
  if (!res.roots.length) return `Created ${res.path}`;
  const roots = res.roots.map((r) => `${r.ecosystem}${r.package_manager ? ` (${r.package_manager})` : ""}${r.root && r.root !== "." ? ` at ${r.root}` : ""}`).join(", ");
  return `Created ${res.path} for ${roots}`;
}

export default function Workflows() {
  const [search, setSearch] = useSearchParams();
  const repo = search.get("repo") ?? "";
  const path = search.get("path") ?? "";
  const ref = search.get("ref") ?? "";
  const set = (next: Record<string, string>) => setSearch(Object.fromEntries(Object.entries({ repo, path, ref, ...next }).filter(([, v]) => v !== "")), { replace: true });
  const [initResult, setInitResult] = React.useState<{ repo: string; res: CiInitResult } | null>(null);
  const [initErr, setInitErr] = React.useState<{ repo: string; msg: string } | null>(null);
  const [initCi, initializing] = useAction(
    async () => {
      if (!repo) return;
      setInitErr(null);
      const res = await ci.initRepo(repo, { branch: ref.trim() || undefined });
      setInitResult({ repo, res });
      toast({ title: initRootsSummary(res), tone: "info" });
      invalidate(`ci-workflows/${repo}`);
      invalidate("ship/pipelines");
      set({ path: res.path, ...(res.branch ? { ref: res.branch } : {}) });
    },
    (e) => setInitErr({ repo, msg: errorMessage(e) }),
  );
  return (
    <div className="container-console page">
      <title>{path ? `${path.split("/").pop()} · Workflows · kiln` : "Workflows · kiln"}</title>
      <Crumbs index={2} items={[{ label: "Runs", to: "/runs" }, { label: "Workflows" }]} />
      <h1 className="mt-5 text-[clamp(26px,3vw,40px)] leading-[1.1] font-[450] tracking-[-0.04em]">Workflows</h1>
      <p className="mt-3 max-w-2xl text-[14px] leading-[1.7] text-[#b0b4be]">Initialize CI, run workflows by hand, or edit a workflow and see what it would run and where.</p>
      <Loadable label="the repositories" fallback={<Hold height={64} className="mt-6" />}>
        <Picker repo={repo} path={path} gitRef={ref} onChange={set} onInit={repo ? initCi : undefined} initializing={initializing} />
      </Loadable>
      {initErr && initErr.repo === repo && (
        <p role="alert" className="mt-3 font-mono text-[12px] text-[#d1aaad]">
          Initialize CI failed: {initErr.msg}
        </p>
      )}
      {initResult && initResult.repo === repo && (
        <p role="status" className="mt-3 font-mono text-[12px] text-[#b8d9d2]">
          {initRootsSummary(initResult.res)}
          {initResult.res.branch ? ` on ${initResult.res.branch}` : ""}
          {initResult.res.sha ? ` (${initResult.res.sha.slice(0, 7)})` : ""}.
        </p>
      )}
      {repo && path ? (
        <>
          <Loadable label="the workflow" fallback={<Hold height={420} className="mt-6" />}>
            <WorkflowFile key={`${repo}\u0000${path}\u0000${ref}`} repo={repo} path={path} gitRef={ref} />
          </Loadable>
          {/* A workflow's own secrets and variables; an action has none of its own. */}
          {!/(^|\/)action\.ya?ml$/.test(path) && (
            <Loadable label="its secrets and variables" fallback={<Hold height={160} className="mt-8" />}>
              <section className="mt-8 max-w-3xl" aria-label="This workflow's secrets and variables">
                <ScopeSecrets key={`${repo}\u0000${path}`} scope={`workflow:${repo}:${path}`} of="This workflow's" />
              </section>
            </Loadable>
          )}
        </>
      ) : (
        <div className="mt-8">
          <EmptyState
            title={repo ? "Choose or initialize a workflow." : "Choose a workflow."}
            action={
              repo ? (
                <Button size="sm" variant="primary" pending={initializing} onClick={initCi}>
                  Initialize CI
                </Button>
              ) : undefined
            }
          >
            {repo ? `Pick one of ${repo}'s workflows above, or initialize CI to detect project roots and scaffold .kiln/ci.yaml.` : "Pick a repository and one of its workflows to edit or run it."}
          </EmptyState>
        </div>
      )}
    </div>
  );
}

function Picker({
  repo,
  path,
  gitRef,
  onChange,
  onInit,
  initializing,
}: {
  repo: string;
  path: string;
  gitRef: string;
  onChange: (next: Record<string, string>) => void;
  onInit?: () => void;
  initializing: boolean;
}) {
  const repos = useSuspenseResource("repos", (s) => api.repos(s), { pollMs: 30_000 }).data;
  const [branch, setBranch] = React.useState(gitRef);
  const [prevRef, setPrevRef] = React.useState(gitRef);
  if (gitRef !== prevRef) {
    setPrevRef(gitRef);
    setBranch(gitRef);
  }
  return (
    <div className="mt-6 flex flex-wrap items-end gap-3">
      <SelectField
        label="Repository"
        value={repo}
        onChange={(v) => onChange({ repo: v, path: "" })}
        options={[{ value: "", label: "Choose a repository" }, ...repos.map((r) => ({ value: r.name, label: r.name }))]}
        className="w-64"
      />
      <form
        onSubmit={(e) => {
          e.preventDefault();
          onChange({ ref: branch.trim() });
        }}
      >
        <TextField
          label="Branch, tag or commit"
          value={branch}
          onChange={(e) => setBranch(e.target.value)}
          onBlur={() => branch.trim() !== gitRef && onChange({ ref: branch.trim() })}
          placeholder="default branch"
          className="w-52"
        />
      </form>
      {repo && (
        <Loadable label="the workflows" fallback={<Hold height={40} className="w-72" />}>
          <WorkflowSelect repo={repo} gitRef={gitRef} path={path} onChange={(p) => onChange({ path: p })} />
        </Loadable>
      )}
      {onInit && (
        <Button size="sm" variant="secondary" pending={initializing} onClick={onInit}>
          Initialize CI
        </Button>
      )}
    </div>
  );
}

function WorkflowSelect({ repo, gitRef, path, onChange }: { repo: string; gitRef: string; path: string; onChange: (p: string) => void }) {
  const at = useSuspenseResource(`ci-workflows/${repo}/${gitRef}`, (s) => ci.workflows(repo, gitRef, s)).data;
  const [list, actions] = [at.workflows, at.actions ?? []];
  return (
    <SelectField
      label="Workflow"
      value={path}
      onChange={onChange}
      options={[
        { value: "", label: list.length || actions.length ? "Choose a workflow" : "No workflows here" },
        ...list.map((w) => ({ value: w.path, label: `${w.path}${w.errors ? ` · ${w.errors} error${w.errors === 1 ? "" : "s"}` : ""}` })),
        // Its own actions too, in the same editor (W21-R07).
        ...actions.map((a) => ({ value: a, label: `${a} · action` })),
      ]}
      className="w-80"
    />
  );
}

/** The job a position is in: the last `  <id>:` under `jobs:` before it. */
function jobAt(text: string): string | null {
  const lines = text.split("\n");
  let inJobs = false;
  let job: string | null = null;
  for (const l of lines) {
    if (/^jobs:\s*(#.*)?$/.test(l)) {
      inJobs = true;
      continue;
    }
    if (/^\S/.test(l)) inJobs = false;
    const m = inJobs ? /^ {2}([A-Za-z_][\w-]*):\s*(#.*)?$/.exec(l) : null;
    if (m?.[1]) job = m[1];
  }
  return job;
}

function WorkflowFile({ repo, path, gitRef }: { repo: string; path: string; gitRef: string }) {
  const file = useSuspenseResource(`ci-workflow/${repo}/${path}/${gitRef}`, (s) => ci.workflow(repo, path, gitRef, s)).data;
  // Saving (W21-R06): what the repository takes, from where it is kept; the patch for any.
  const saves = file.saves ?? ["patch"];
  const change = file.host === "gitlab" ? { one: "a merge request", title: "Merge request" } : { one: "a pull request", title: "Pull request" };
  const [text, setText] = React.useState(file.source);
  const [saved, setSaved] = React.useState<{ tone?: "error"; text: string; diff?: string; url?: string } | null>(null);
  // The branch a commit goes to, while it's being named.
  const [branch, setBranch] = React.useState<string | null>(null);
  // Two views of the text (a workflow's flow, an action's inputs and outputs); the code editor
  // opens again on what the other made of it.
  const isAction = file.kind === "action";
  const [view, setView] = React.useState<"yaml" | "flow">("yaml");
  const [opened, setOpened] = React.useState(0);
  const fromView = (t: string) => {
    setText(t);
    setOpened((n) => n + 1);
    void lint(t);
  };
  const [counts, setCounts] = React.useState<{ errors: number; warnings: number } | null>(null);
  const [event, setEvent] = React.useState(EVENTS[0] ?? "push");
  const [preview, setPreview] = React.useState<CiPreview | null>(null);
  const [previewError, setPreviewError] = React.useState<string | null>(null);
  // An event chosen, until the plan asked for since is back: its select says so (W21-R15).
  const [asking, setAsking] = React.useState(false);
  const known = React.useRef<{
    outline: CiOutline | null;
    names?: { secrets: string[]; variables: string[] };
    catalog?: { label: string; detail: string }[];
    actions?: CiCatalogEntry[];
    labels?: { label: string; detail: string }[];
    schema?: Schema;
    schemaAsked?: boolean;
    timer?: number;
    asked?: number;
  }>({
    outline: file.outline,
  });
  // The file's schema (W02-R09): the keys a mapping may have, and what each is (W21-R01).
  const kind = path.startsWith(".github/workflows/") ? "gha" : /(^|\/)action\.ya?ml$/.test(path) ? "action" : "kiln";
  const schema = (): Schema | undefined => {
    if (!known.current.schemaAsked) {
      known.current.schemaAsked = true;
      ci.schema(kind).then(
        (s) => (known.current.schema = s),
        () => (known.current.schemaAsked = false),
      );
    }
    return known.current.schema;
  };
  const hover = (content: string, pos: number) => {
    const s = schema();
    const spot = s ? yamlSpot(content, pos) : null;
    if (!s || !spot?.key) return null;
    const text = describe(s, [...spot.path, spot.key.name]);
    return text ? { from: spot.key.from, to: spot.key.to, text } : null;
  };

  const ask = (content: string, ev: string) => {
    window.clearTimeout(known.current.timer);
    known.current.timer = window.setTimeout(async () => {
      const n = (known.current.asked ?? 0) + 1;
      known.current.asked = n;
      try {
        const p = await ci.preview({ repo, ref: gitRef, sha: file.sha, path, content, event: ev });
        if (known.current.asked === n) {
          setPreview(p);
          setPreviewError(null);
        }
      } catch (e) {
        if (known.current.asked === n) setPreviewError(e instanceof Error ? e.message : String(e));
      } finally {
        if (known.current.asked === n) setAsking(false);
      }
    }, 400);
  };

  const lint = async (content: string): Promise<Diagnostic[]> => {
    schema();
    const r = await ci.validate(path, content, repo);
    known.current.outline = r.outline ?? known.current.outline;
    const errors = r.diagnostics.filter((d) => d.severity === "error").length;
    setCounts({ errors, warnings: r.diagnostics.length - errors });
    if (errors === 0 && !isAction) ask(content, event);
    return placed(content, r.diagnostics);
  };

  const complete = async (ctx: CompletionContext): Promise<CompletionResult | null> => {
    const outline = known.current.outline;
    const before = ctx.state.doc.sliceString(0, ctx.pos);
    const job = outline?.jobs.find((j) => j.id === jobAt(before));
    // `needs.<job>.outputs.<name>`, then `needs.<job>.` and `steps.<id>.`, then the namespaces.
    const out = ctx.matchBefore(/\bneeds\.([\w-]+)\.outputs\.[\w-]*$/);
    if (out) {
      const id = /needs\.([\w-]+)\./.exec(out.text)?.[1];
      const names = outline?.jobs.find((j) => j.id === id)?.outputs ?? [];
      return { from: out.to - (/[\w-]*$/.exec(out.text)?.[0].length ?? 0), options: names.map((label) => ({ label, detail: "output" })) };
    }
    const member = ctx.matchBefore(/\b(needs|steps)\.[\w-]+\.[\w-]*$/);
    if (member) {
      const fields = member.text.startsWith("needs") ? ["outputs", "result"] : ["outputs", "outcome", "conclusion"];
      return { from: member.to - (/[\w-]*$/.exec(member.text)?.[0].length ?? 0), options: fields.map((label) => ({ label })) };
    }
    const ns = ctx.matchBefore(/\b(needs|steps|matrix|inputs|env|secrets|vars|jobs)\.[\w-]*$/);
    if (ns) {
      const space = ns.text.slice(0, ns.text.indexOf("."));
      if ((space === "secrets" || space === "vars") && !known.current.names) known.current.names = await ci.names(repo, path).catch(() => ({ secrets: [], variables: [] }));
      const names: Record<string, string[]> = {
        needs: job?.needs.length ? job.needs : (outline?.jobs.map((j) => j.id).filter((id) => id !== job?.id) ?? []),
        steps: job?.step_ids ?? [],
        matrix: job?.matrix_axes ?? [],
        inputs: outline?.inputs ?? [],
        env: outline?.env ?? [],
        secrets: ["GITHUB_TOKEN", ...(known.current.names?.secrets ?? [])],
        vars: known.current.names?.variables ?? [],
        jobs: outline?.jobs.map((j) => j.id) ?? [],
      };
      return { from: ns.from + space.length + 1, options: (names[space] ?? []).map((label) => ({ label, detail: space })) };
    }
    // The catalog (W07-R12): what `uses:` offers, and the inputs `with:` offers.
    const actions = async () => (known.current.actions ??= (await ci.catalog("").catch(() => ({ actions: [] }))).actions);
    const uses = ctx.matchBefore(/\buses:\s*[\w./@-]*$/);
    if (uses) {
      if (!known.current.catalog) {
        // A mirrored action's latest versions; kiln's own, as they're used.
        known.current.catalog = (await actions()).flatMap((a) =>
          a.versions?.length
            ? a.versions.slice(0, 3).map((v) => ({ label: `${a.uses}@${v.ref}`, detail: a.action?.description?.split("\n")[0] ?? v.sha.slice(0, 12) }))
            : [{ label: a.uses, detail: (a.description ?? a.action?.description ?? "").split("\n")[0] ?? "" }],
        );
      }
      return { from: uses.from + (/^uses:\s*/.exec(uses.text)?.[0].length ?? 0), options: known.current.catalog };
    }
    const runsOn = ctx.matchBefore(/\bruns-on:\s*[\w.-]*$/);
    if (runsOn) {
      // This server's runners', pools' and rules' labels, then GitHub's hosted ones.
      if (!known.current.labels) {
        const here = (await ci.labels(repo).catch(() => ({ labels: [] }))).labels;
        known.current.labels = [
          ...here.map((l) => ({ label: l.label, detail: l.from.join(", ") })),
          ...HOSTED.filter((h) => !here.some((l) => l.label.toLowerCase() === h)).map((label) => ({ label, detail: "GitHub" })),
        ];
      }
      return { from: runsOn.from + (/^runs-on:\s*/.exec(runsOn.text)?.[0].length ?? 0), options: known.current.labels };
    }
    // A key being typed at a line's start (or asked for there): the keys its mapping may have.
    const typing = ctx.matchBefore(/^\s*(?:-\s+)*[\w.-]*$/);
    const word = /[\w.-]*$/.exec(typing?.text ?? "")?.[0] ?? "";
    if (typing && (word || ctx.explicit)) {
      const doc = ctx.state.doc.toString();
      // A step's `with:`: the inputs of the action it uses, from the catalog.
      if (yamlSpot(doc, ctx.pos)?.path.at(-1) === "with") {
        const bare = (u: string) => u.split("@")[0]?.toLowerCase() ?? "";
        const used = bare(siblingValue(doc, ctx.pos, "uses") ?? "");
        const entry = used ? (await actions()).find((a) => bare(a.uses) === used) : undefined;
        // A mirrored action's from its action.yml; a built-in's as its own action.yml would say them.
        const inputs = entry?.action?.inputs ?? Object.entries(entry?.inputs ?? {}).map(([name, i]) => ({ name, description: i.description, required: i.required, default: i.default }));
        if (inputs.length) {
          return {
            from: ctx.pos - word.length,
            options: inputs.map((i) => ({
              label: i.name,
              detail: i.required ? "required" : i.default !== null ? `default ${i.default}` : "input",
              info: i.description ?? undefined,
              apply: `${i.name}: `,
            })),
          };
        }
      }
      const s = schema() ?? (known.current.schema = await ci.schema(kind).catch(() => undefined));
      const spot = s ? yamlSpot(doc, ctx.pos) : null;
      if (s && spot) return { from: ctx.pos - word.length, options: keysAt(s, spot.path).map((k) => ({ label: k.key, info: k.description, apply: `${k.key}: ` })) };
    }
    return null;
  };

  const changed = text !== file.source;
  const blocked = (counts?.errors ?? 0) > 0;
  // One save of the file at a time (W21-R15): the way pressed says it's on its way and the others
  // are held until it's back; a commit's answer closes the branch form only while it still names
  // the branch committed to.
  const hold = useHold((e) => setSaved({ tone: "error", text: errorMessage(e) }));
  const save = (to: CiSave, onto?: string) =>
    hold.change(to, async () => {
      setSaved(null);
      const r = await ci.saveWorkflow(repo, path, { content: text, to, branch: onto });
      const d = r.diffs?.[0];
      if (d) setSaved({ text: `${d.name} opened: it lands through review.`, diff: d.name });
      else if (r.change) setSaved({ text: ` #${r.change.number} opened on ${r.branch ?? "a new branch"}.`, url: r.change.url });
      else if (r.branch) {
        setSaved({ text: `Committed to ${r.branch} (${(r.sha ?? "").slice(0, 7)}).` });
        setBranch((b) => (b !== null && b.trim() === onto ? null : b));
      } else setSaved({ text: "Saved." });
    });
  const { doing: going, held } = hold;
  const patch = () => {
    const url = URL.createObjectURL(new Blob([unifiedPatch(path, file.source, text)], { type: "text/x-diff" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = `${path.split("/").pop() ?? "workflow"}.patch`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const download = () => {
    const url = URL.createObjectURL(new Blob([text], { type: "text/yaml" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = path.split("/").pop() ?? "workflow.yml";
    a.click();
    URL.revokeObjectURL(url);
  };

  // Direct manual workflow dispatch from `/workflows` (Bugbash #4), with inline inputs when declared.
  const inputNames = file.outline?.inputs ?? [];
  const defaultRef = file.ref === "HEAD" ? "" : file.ref;
  const [runOpen, setRunOpen] = React.useState(false);
  const [runRef, setRunRef] = React.useState((gitRef === "HEAD" ? "" : gitRef) || defaultRef || "");
  const [runInputs, setRunInputs] = React.useState<Record<string, string>>({});
  const [runNote, setRunNote] = React.useState<{ tone?: "error"; text: string; runId?: string } | null>(null);
  const [dispatchWorkflow, dispatching] = useAction(
    async () => {
      setRunNote(null);
      const inputs = Object.fromEntries(Object.entries(runInputs).filter(([, v]) => v !== ""));
      const dispatchRef = resolveDispatchRef(runRef, undefined, defaultRef);
      const res = await ci.dispatch(repo, {
        workflow: path,
        ref: dispatchRef,
        ...(Object.keys(inputs).length ? { inputs } : {}),
      });
      const runId = res?.run_id ?? res?.run ?? res?.id ?? undefined;
      setRunOpen(false);
      setRunNote({ text: `Dispatched ${path}${dispatchRef ? ` on ${dispatchRef}` : ""}.`, runId });
      toast({ title: `Dispatched ${path}`, tone: "info" });
      invalidate("ship/");
      invalidate("runs/");
    },
    (e) => setRunNote({ tone: "error", text: errorMessage(e) }),
  );

  return (
    <div className="mt-6 grid gap-4 xl:grid-cols-[minmax(0,1.35fr)_minmax(0,1fr)]">
      <Panel
        eyebrow={`${file.ref || "default branch"} · ${file.sha.slice(0, 7)}`}
        title={path}
        actions={
          <>
            {!isAction && (
              <Button
                size="xs"
                variant="primary"
                pending={dispatching && !runOpen}
                aria-expanded={inputNames.length > 0 ? runOpen : undefined}
                onClick={() => (inputNames.length > 0 ? setRunOpen((o) => !o) : dispatchWorkflow())}
              >
                Run workflow
              </Button>
            )}
            <CopyButton text={text} label="Copy" />
            <Button size="xs" variant="ghost" onClick={download}>
              <Download /> Download
            </Button>
          </>
        }
        bodyClassName="px-0 pb-2"
        caption={
          counts && (counts.errors || counts.warnings ? `${counts.errors} error${counts.errors === 1 ? "" : "s"}, ${counts.warnings} warning${counts.warnings === 1 ? "" : "s"}` : "No problems.")
        }
      >
        {!isAction && runOpen && (
          <form
            aria-label={`Run ${path}`}
            className="mx-5 mt-1 mb-3 space-y-2.5 rounded-md border border-white/10 bg-[#0b0c0e] p-3"
            onSubmit={(e) => {
              e.preventDefault();
              dispatchWorkflow();
            }}
          >
            <div className="grid gap-2.5 sm:grid-cols-2">
              <TextField label="Branch, tag or commit" value={runRef} onChange={(e) => setRunRef(e.target.value)} placeholder={defaultRef || "default branch"} />
              {inputNames.map((name) => (
                <TextField key={name} label={name} value={runInputs[name] ?? ""} onChange={(e) => setRunInputs((m) => ({ ...m, [name]: e.target.value }))} />
              ))}
            </div>
            <div className="flex items-center gap-2">
              <Button size="xs" type="submit" variant="primary" pending={dispatching}>
                Start run
              </Button>
              <Button size="xs" type="button" variant="ghost" onClick={() => setRunOpen(false)}>
                Cancel
              </Button>
            </div>
          </form>
        )}
        {runNote && (
          <p role={runNote.tone === "error" ? "alert" : "status"} className={`mx-5 mt-1 mb-2 font-mono text-[11.5px] ${runNote.tone === "error" ? "text-[#d1aaad]" : "text-[#b8d9d2]"}`}>
            {runNote.text}{" "}
            {runNote.tone !== "error" &&
              (runNote.runId ? (
                <Link to={`/runs/${encodeURIComponent(runNote.runId)}`} className="text-link">
                  Open run
                </Link>
              ) : (
                <Link to="/ship" className="text-link">
                  View in Ship
                </Link>
              ))}
          </p>
        )}
        <Segmented
          label="View"
          value={view}
          onChange={setView}
          options={[
            { value: "yaml", label: "YAML" },
            { value: "flow", label: isAction ? "Inputs and outputs" : "Flow" },
          ]}
          className="mx-5 mt-1 mb-2"
        />
        <React.Suspense fallback={<Hold height={420} />}>
          {view === "yaml" ? (
            <CodeEditor key={opened} value={text} onChange={setText} lint={lint} complete={complete} hover={hover} label={`Editing ${path}`} />
          ) : isAction ? (
            <ActionView text={text} onChange={fromView} />
          ) : (
            <FlowView repo={repo} text={text} onChange={fromView} />
          )}
        </React.Suspense>
        {/* Under the edit, so a phone's header keeps to Copy and Download. */}
        {(changed || saved) && (
          <div className="flex flex-wrap items-center gap-x-3 gap-y-2 px-5 pt-3">
            <p className={`min-w-0 flex-1 basis-64 text-[12.5px] leading-[1.55] [overflow-wrap:anywhere] ${saved?.tone === "error" ? "text-[var(--color-fail)]" : "text-[#a1a4ad]"}`} role="status">
              {saved?.diff ? (
                <>
                  <Link to={`/review/${encodeURIComponent(saved.diff)}`} className="text-link">
                    {saved.diff}
                  </Link>{" "}
                  opened: it lands through review.
                </>
              ) : saved?.url ? (
                <>
                  <a href={saved.url} target="_blank" rel="noreferrer" className="text-link">
                    {change.title}
                  </a>
                  {saved.text}
                </>
              ) : (
                saved?.text
              )}
            </p>
            {changed && (
              <div className="flex flex-wrap gap-2">
                <Button size="xs" variant="ghost" onClick={patch}>
                  The patch
                </Button>
                {saves.includes("branch") && branch === null && (
                  <Button size="xs" variant="ghost" disabled={blocked} pending={going("branch")} onClick={() => setBranch("")}>
                    To a branch
                  </Button>
                )}
                {saves.includes("change") && (
                  <Button size="xs" variant="secondary" disabled={blocked || held("change")} pending={going("change")} onClick={() => save("change")}>
                    Open {change.one}
                  </Button>
                )}
                {saves.includes("diff") && (
                  <Button size="xs" variant="secondary" disabled={blocked || held("diff")} pending={going("diff")} onClick={() => save("diff")}>
                    Open a diff
                  </Button>
                )}
              </div>
            )}
            {changed && branch !== null && (
              <form
                className="flex w-full flex-wrap items-end gap-2"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (branch.trim()) save("branch", branch.trim());
                }}
              >
                <TextField id="wf-save-branch" label="Branch" className="min-w-0 flex-1" value={branch} onChange={(e) => setBranch(e.target.value)} placeholder="ci/faster-tests" autoFocus />
                <Button size="xs" type="submit" variant="secondary" disabled={blocked || !branch.trim() || held("branch")} pending={going("branch")}>
                  Commit
                </Button>
                <Button size="xs" type="button" variant="ghost" onClick={() => setBranch(null)}>
                  Cancel
                </Button>
              </form>
            )}
          </div>
        )}
      </Panel>
      {isAction ? (
        <TryPane repo={repo} path={path} gitRef={gitRef} text={text} blocked={(counts?.errors ?? 0) > 0} />
      ) : (
        <PreviewPane
          preview={preview}
          error={previewError}
          event={event}
          asking={asking}
          onEvent={(ev) => {
            setEvent(ev);
            setAsking(true);
            ask(text, ev);
          }}
        />
      )}
    </div>
  );
}

/** A job's matrix as written (W21-R06): its axes as a table, then `include`, `exclude` and `where` as rows. */
function MatrixView({ m }: { m: CiMatrix }) {
  const value = (v: unknown) => (typeof v === "string" ? v : JSON.stringify(v));
  const each = (v: unknown): unknown[] => (Array.isArray(v) ? v : v == null ? [] : [v]);
  const pairs = (o: unknown) =>
    o && typeof o === "object" && !Array.isArray(o)
      ? Object.entries(o)
          .map(([k, v]) => `${k}: ${value(v)}`)
          .join(", ")
      : value(o);
  const row = (key: string, label: string, text: string) => (
    <tr key={key}>
      <th scope="row" className="w-0 pr-3 text-left align-top font-normal whitespace-nowrap text-[#93a1b4]">
        {label}
      </th>
      <td className="[overflow-wrap:anywhere] text-[#d4dde8]">{text}</td>
    </tr>
  );
  if (m.expr) return <p className="mb-2 font-mono text-[11.5px] leading-[1.6] [overflow-wrap:anywhere] text-[#a6b2c6]">matrix: {m.expr}</p>;
  return (
    <table className="mb-2 w-full font-mono text-[11.5px] leading-[1.6]" aria-label="Its matrix">
      <tbody>
        {m.axes?.map((a) => row(`a-${a.name}`, a.name, Array.isArray(a.values) ? a.values.map(value).join(" · ") : a.values))}
        {m.platforms != null && row("platforms", "platforms", Array.isArray(m.platforms) ? m.platforms.map(value).join(" · ") : value(m.platforms))}
        {each(m.include).map((r, i) => row(`i${i}`, "include", pairs(r)))}
        {each(m.exclude).map((r, i) => row(`e${i}`, "exclude", pairs(r)))}
        {m.where && row("where", "where", m.where)}
      </tbody>
    </table>
  );
}

function PreviewPane({ preview, error, event, asking, onEvent }: { preview: CiPreview | null; error: string | null; event: string; asking: boolean; onEvent: (e: string) => void }) {
  useLabels();
  const plan = preview?.plan;
  const byJob = new Map<string, NonNullable<typeof plan>["legs"]>();
  for (const l of plan?.legs ?? []) byJob.set(l.job, [...(byJob.get(l.job) ?? []), l]);
  const title = !preview ? "Waiting for a clean check…" : !preview.runs ? "It wouldn't run" : `${plan?.legs.length ?? 0} leg${plan?.legs.length === 1 ? "" : "s"} would run`;
  return (
    <Panel
      eyebrow="Plan preview"
      title={title}
      actions={
        <div {...sendingProps(asking)}>
          <SelectField label="Event" hideLabel value={event} onChange={onEvent} options={EVENTS.map((e) => ({ value: e, label: e.replace(/_/g, " ") }))} className="w-44" />
        </div>
      }
    >
      {error && <p className="font-mono text-[11.5px] text-[#d1aaad]">{error}</p>}
      {preview && !preview.runs && (preview.why || preview.policy?.length) ? (
        <ul className="mb-3 flex flex-col gap-1.5">
          {preview.why && <li className="text-[13px] text-[#d4dde8]">{preview.why}</li>}
          {preview.policy?.map((p) => (
            <li key={p} className="font-mono text-[11.5px] text-[#d1aaad]">
              {p}
            </li>
          ))}
        </ul>
      ) : null}
      {plan?.error && <p className="font-mono text-[11.5px] text-[#d1aaad]">{plan.error}</p>}
      {plan && (
        <div className="flex flex-col gap-4">
          {[...byJob].map(([job, legs]) => (
            <section key={job} aria-label={`Job ${job}`}>
              {(legs.length > 1 || legs[0]?.key !== job) && (
                <div className="label mb-1.5">
                  {job}
                  {legs.length > 1 ? ` · ${legs.length} legs` : ""}
                  {plan.removed[job]?.length ? ` · ${plan.removed[job]?.length} removed` : ""}
                </div>
              )}
              {preview?.matrices?.[job] && <MatrixView m={preview.matrices[job]} />}
              <ul className="flex flex-col gap-1">
                {legs.map((l) => {
                  const fits = l.routing?.runners.filter((r) => r.eligible) ?? [];
                  const where = fits.length
                    ? `runs on ${fits.map((r) => labelOf(r.name)).join(", ")}`
                    : l.routing
                      ? `no runner can take it now${l.routing.labels.length ? ` (needs ${l.routing.labels.join(", ")})` : ""}`
                      : "";
                  return (
                    <li key={l.key} className="flex flex-col font-mono text-[11.5px] leading-[1.6]">
                      <span className="text-[#d4dde8]">{l.key}</span>
                      {where && <span className={fits.length ? "text-[#93a1b4]" : "text-[#d1aaad]"}>{where}</span>}
                    </li>
                  );
                })}
              </ul>
            </section>
          ))}
          {plan.decided.length > 0 && (
            <section aria-label="Decided now">
              <div className="label mb-1.5">Decided now</div>
              <ul className="flex flex-col gap-1">
                {plan.decided.map((d) => (
                  <li key={`${d.job}-${d.leg ?? ""}`} className="font-mono text-[11.5px] leading-[1.6] text-[#a6b2c6]">
                    {d.leg ?? d.job}: {d.reason}
                  </li>
                ))}
              </ul>
            </section>
          )}
          {Object.keys(plan.removed).length > 0 && (
            <section aria-label="Removed combinations">
              <div className="label mb-1.5">Removed combinations</div>
              <ul className="flex flex-col gap-1">
                {Object.entries(plan.removed).flatMap(([job, list]) =>
                  list.map(([combo, why], i) => (
                    <li key={`${job}-${i}`} className="font-mono text-[11.5px] leading-[1.6] [overflow-wrap:anywhere] text-[#a6b2c6]">
                      {job} {JSON.stringify(combo)}: {why}
                    </li>
                  )),
                )}
              </ul>
            </section>
          )}
          {plan.later.length > 0 && <p className="font-mono text-[11.5px] leading-[1.6] text-[#93a1b4]">Decided when their needs finish: {plan.later.join(", ")}.</p>}
        </div>
      )}
    </Panel>
  );
}
