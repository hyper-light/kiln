/** The forms of a repository kiln builds, in place under what they act on: adding one, starting a run, initializing CI, deleting it. */
import * as React from "react";
import { Link, useNavigate } from "@/lib/router";
import { Play } from "lucide-react";
import { ci, resolveDispatchRef, type CiInitResult, type CiWorkflowFile } from "@/api/ci";
import { api } from "@/api/client";
import type { NewRepo, Repo } from "@/api/types";
import { Button } from "@/components/ui/button";
import { Confirm, CopyButton, ErrorState, SelectField, TextField } from "@/components/ui/misc";
import { useAction } from "@/lib/action";
import { errorMessage } from "@/lib/hooks";
import { invalidate, useResourceData } from "@/lib/resource";
import { folderName, type Entry } from "./model";

export type Notice = { tone: "ok" | "fail"; text: string } | null;

const REMOTE_SCHEMES = new Set(["https", "http", "ssh", "git"]);

/** Whether `origin` names a remote git host (`https://`, `http://`, `ssh://`, `git://`, or SCP `[user@]host:path`), mirroring `places.rs::key_of`. */
export function hasRemoteOrigin(origin: string | null | undefined): boolean {
  const url = origin?.trim() ?? "";
  if (!url) return false;
  const schemeIdx = url.indexOf("://");
  let host: string;
  let path: string;
  if (schemeIdx >= 0) {
    const scheme = url.slice(0, schemeIdx).toLowerCase();
    if (!REMOTE_SCHEMES.has(scheme)) return false;
    const rest = url.slice(schemeIdx + 3);
    const slashIdx = rest.indexOf("/");
    if (slashIdx < 0) return false;
    const authority = rest.slice(0, slashIdx);
    path = rest.slice(slashIdx + 1);
    const atIdx = authority.lastIndexOf("@");
    const hostPort = atIdx >= 0 ? authority.slice(atIdx + 1) : authority;
    if (hostPort.startsWith("[")) {
      const closeIdx = hostPort.indexOf("]");
      if (closeIdx <= 1) return false;
      host = hostPort.slice(1, closeIdx);
    } else {
      host = hostPort.split(":")[0] ?? "";
    }
  } else {
    const colonIdx = url.indexOf(":");
    if (colonIdx < 0) return false;
    const authority = url.slice(0, colonIdx);
    path = url.slice(colonIdx + 1);
    if (authority.includes("/") || authority.includes("\\")) return false;
    const atIdx = authority.lastIndexOf("@");
    if (atIdx === 0) return false;
    host = atIdx >= 0 ? authority.slice(atIdx + 1) : authority;
    if (host.length < 2) return false;
  }
  const cleanPath = path
    .replace(/^\/+|\/+$/g, "")
    .replace(/\.git$/, "")
    .replace(/\/+$/, "");
  return Boolean(host.trim() && cleanPath);
}

/** Action mode & label for 1-click CI registration of a discovered or registered repo (P2 #4: local-only repos preview in dry mode). */
export function registerInitAction(entry: Pick<Entry, "origin"> & Partial<Pick<Entry, "built">>): { label: string; dry: boolean } {
  const hasWritableRemote = entry.built?.mode === "native" || hasRemoteOrigin(entry.origin?.trim() || entry.built?.clone_url);
  return hasWritableRemote ? { label: "Register & Initialize CI", dry: false } : { label: "Register & Preview CI", dry: true };
}

const validPair = (s: string): boolean => {
  if (!/^[\w.-]+\/[\w.-]+$/.test(s)) return false;
  const [owner, repo] = s.split("/");
  return Boolean(owner && repo && owner !== "." && owner !== ".." && repo !== "." && repo !== "..");
};

/** Derive a valid `POST /api/repos` payload for 1-click registration of a discovered local repository (Bugbash #4). */
export function inferredRepoSpec(entry: Entry): NewRepo {
  let name = entry.name.trim();
  if (!validPair(name) && entry.origin) {
    const clean = entry.origin
      .trim()
      .replace(/\/+$/, "")
      .replace(/\.git$/, "")
      .replace(/\/+$/, "");
    const m = /(?:[:/])([\w.-]+\/[\w.-]+)$/.exec(clean);
    if (m?.[1] && validPair(m[1])) name = m[1];
  }
  if (!validPair(name)) {
    const rawSlug = folderName(entry.name)
      .replace(/[^\w.-]+/g, "-")
      .replace(/^-+|-+$/g, "");
    const slug = rawSlug && rawSlug !== "." && rawSlug !== ".." ? rawSlug : "repo";
    name = `local/${slug}`;
  }
  const branch = entry.places.find((p) => p.git?.branch?.trim())?.git?.branch?.trim() || "main";
  const cloneUrl = entry.origin?.trim() || entry.places.find((p) => p.path.trim())?.path.trim() || undefined;
  return { name, clone_url: cloneUrl, branches: [branch] };
}

/** Adding a repository kiln builds: its name on GitHub, the branches to watch, how often to poll. */
export function AddRepoForm({ onAdded, onCancel }: { onAdded: (r: Repo) => void; onCancel: () => void }) {
  const [name, setName] = React.useState("");
  const [cloneUrl, setCloneUrl] = React.useState("");
  const [branches, setBranches] = React.useState("main");
  const [poll, setPoll] = React.useState("60");
  const [err, setErr] = React.useState<string | null>(null);
  const valid = /^[\w.-]+\/[\w.-]+$/.test(name.trim());

  const [add, adding] = useAction(
    async () => {
      setErr(null);
      const repo = await api.addRepo({
        name: name.trim(),
        clone_url: cloneUrl.trim() || undefined,
        branches: branches
          .split(",")
          .map((b) => b.trim())
          .filter(Boolean),
        poll_seconds: Number(poll) > 0 ? Number(poll) : undefined,
      });
      onAdded(repo);
    },
    (e) => setErr(errorMessage(e)),
  );
  const submit = (e: React.FormEvent) => {
    e.preventDefault();
    if (valid) add();
  };

  return (
    <form onSubmit={submit} aria-label="Add a repository" className="mb-8 max-w-[640px] space-y-4 rounded-md border border-white/10 bg-[#0b0c0e] p-4">
      <p className="text-[12.5px] leading-relaxed text-[#aab3c1]">kiln polls GitHub for new commits on the listed branches, and for pull requests.</p>
      <TextField label="Repository" placeholder="hyper-light/hyper-raft" value={name} onChange={(e) => setName(e.target.value)} autoFocus hint="owner/name on GitHub" />
      <TextField
        label="Clone URL (optional)"
        placeholder={name ? `https://github.com/${name.trim()}.git` : "https://github.com/owner/name.git"}
        value={cloneUrl}
        onChange={(e) => setCloneUrl(e.target.value)}
      />
      <div className="grid grid-cols-[1fr_120px] gap-3">
        <TextField label="Branches" placeholder="main, release/*" value={branches} onChange={(e) => setBranches(e.target.value)} hint="Comma-separated; globs allowed" />
        <TextField label="Poll (s)" type="number" min={10} value={poll} onChange={(e) => setPoll(e.target.value)} />
      </div>
      {err && <ErrorState error={err} compact />}
      <div className="flex gap-2">
        <Button type="submit" size="sm" disabled={!valid} pending={adding}>
          {adding ? "Adding…" : "Add repository"}
        </Button>
        <Button type="button" size="sm" variant="ghost" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

/** Starting a run by hand, under the repository's row: pick a workflow to dispatch or run every matching workflow (Bugbash #4). */
export function RunForm({ repo, onCancel, onNotice, onInit }: { repo: Repo; onCancel: () => void; onNotice: (n: Notice) => void; onInit?: () => void }) {
  const navigate = useNavigate();
  const concrete = repo.branches.filter((b) => !b.includes("*"));
  const [branch, setBranch] = React.useState(concrete[0] ?? "");
  const [custom, setCustom] = React.useState("");
  const [committedCustom, setCommittedCustom] = React.useState("");
  const [workflow, setWorkflow] = React.useState("");
  const [err, setErr] = React.useState<string | null>(null);
  const activeBranch = (branch === "__custom" ? custom : branch).trim();
  const committedBranch = (branch === "__custom" ? committedCustom : branch).trim();

  // It waits for its run, to open it (W21-R15): one refused says why here, with what was picked still in place.
  const [start, starting] = useAction(
    async () => {
      setErr(null);
      const wf = workflow.trim();
      if (wf) {
        const dispatchRef = resolveDispatchRef(activeBranch, repo.branches);
        const res = await ci.dispatch(repo.name, { workflow: wf, ref: dispatchRef });
        const runId = res?.run_id ?? res?.run ?? res?.id;
        invalidate("ship/");
        invalidate("runs/");
        if (runId) {
          await navigate(`/runs/${encodeURIComponent(runId)}`);
        } else {
          onNotice({ tone: "ok", text: `Dispatched ${wf} on ${repo.name}${dispatchRef ? ` (${dispatchRef})` : ""}.` });
          onCancel();
        }
        return;
      }
      const runs = await api.triggerRepo(repo.id, { branch: activeBranch || undefined });
      const first = runs[0];
      if (!first) {
        onNotice({ tone: "ok", text: `Nothing to run: no workflow of ${repo.name} matched that branch. Initialize CI to scaffold .kiln/ci.yaml.` });
        onCancel();
      } else {
        await navigate(`/runs/${encodeURIComponent(first.id)}`);
      }
    },
    (e) => setErr(errorMessage(e)),
  );
  const submit = (e: React.FormEvent) => {
    e.preventDefault();
    if (branch === "__custom") setCommittedCustom(custom.trim());
    start();
  };

  return (
    <form onSubmit={submit} aria-label={`Run a workflow of ${repo.name}`} className="max-w-[640px] space-y-3 py-2">
      <p className="text-[12.5px] text-[#aab3c1]">Dispatch a specific workflow or run every matching workflow at the branch head.</p>
      <div className="grid gap-3 sm:grid-cols-2">
        <SelectField
          label="Branch"
          value={branch}
          onChange={setBranch}
          options={[...(concrete.length ? [] : [{ value: "", label: "Default branch" }]), ...concrete.map((b) => ({ value: b, label: b })), { value: "__custom", label: "Other branch…" }]}
        />
        <RepoWorkflowPicker repo={repo.name} gitRef={committedBranch} value={workflow} onChange={setWorkflow} onInit={onInit} />
      </div>
      {branch === "__custom" && (
        <TextField label="Branch name" value={custom} onChange={(e) => setCustom(e.target.value)} onBlur={() => setCommittedCustom(custom.trim())} placeholder="feature/xyz" autoFocus />
      )}
      {err && <ErrorState error={err} compact />}
      <div className="flex flex-wrap gap-2">
        <Button type="submit" size="sm" disabled={branch === "__custom" && !custom.trim()} pending={starting}>
          <Play /> {starting ? "Starting…" : "Run workflow"}
        </Button>
        {onInit && (
          <Button type="button" size="sm" variant="secondary" onClick={onInit}>
            Initialize CI
          </Button>
        )}
        <Button type="button" size="sm" variant="ghost" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

function RepoWorkflowPicker({ repo, gitRef, value, onChange, onInit }: { repo: string; gitRef: string; value: string; onChange: (v: string) => void; onInit?: () => void }) {
  const data = useResourceData({
    key: `ci-workflows/${repo}/${gitRef}`,
    fetch: (s) => ci.workflows(repo, gitRef, s).catch(() => ({ ref: gitRef, sha: "", workflows: [] })),
  });
  const [prev, setPrev] = React.useState<{ repo: string; list: CiWorkflowFile[] }>({ repo, list: [] });
  if (data && (prev.repo !== repo || prev.list !== data.workflows)) setPrev({ repo, list: data.workflows });
  const list = data ? data.workflows : prev.repo === repo ? prev.list : [];
  if (list.length === 0) {
    return (
      <div className="flex flex-col justify-end gap-1.5">
        <TextField
          label="Workflow (optional)"
          placeholder=".kiln/ci.yaml"
          value={value}
          onChange={(e) => onChange(e.target.value)}
          hint={onInit ? "No workflows found yet — initialize CI below." : undefined}
        />
      </div>
    );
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

/** Initializing CI in place under the repository's row via `POST /api/ci/repos/:repo/init` (Bugbash #4). */
export function InitCiForm({
  repo,
  initialPreview,
  localOnly,
  onCancel,
  onNotice,
  onRun,
}: {
  repo: Repo;
  initialPreview?: CiInitResult | null;
  localOnly?: boolean;
  onCancel: () => void;
  onNotice: (n: Notice) => void;
  onRun?: () => void;
}) {
  const concrete = repo.branches.filter((b) => !b.includes("*"));
  const [branch, setBranch] = React.useState(initialPreview?.branch ?? concrete[0] ?? "");
  const [result, setResult] = React.useState<{ dry: boolean; data: CiInitResult } | null>(() => (initialPreview ? { dry: true, data: initialPreview } : null));
  const [err, setErr] = React.useState<string | null>(null);

  const [runInit, initializing] = useAction(
    async (dry: boolean) => {
      setErr(null);
      const data = await ci.initRepo(repo.name, { branch: branch.trim() || undefined, dry });
      setResult({ dry, data });
      if (!dry) {
        invalidate(`ci-workflows/${repo.name}`);
        invalidate("ship/pipelines");
        onNotice({ tone: "ok", text: `Initialized CI for ${repo.name}: created ${data.path}${data.branch ? ` on ${data.branch}` : ""}.` });
      }
    },
    (e) => setErr(errorMessage(e)),
  );

  return (
    <div aria-label={`Initialize CI for ${repo.name}`} className="max-w-[680px] space-y-3 py-2">
      <p className="text-[12.5px] text-[#aab3c1]">
        {localOnly
          ? "Local-only repository (no writable forge remote on this server): preview and copy the generated .kiln/ci.yaml to commit in your local checkout."
          : "Detect project ecosystems and scaffold a ready-to-run workflow file in this repository."}
      </p>
      <TextField label="Branch (optional)" value={branch} onChange={(e) => setBranch(e.target.value)} placeholder="default branch" hint="Leave empty to use the repository's default branch" />
      {err && <ErrorState error={err} compact />}
      {result && (
        <div className="space-y-2 rounded-md border border-white/10 bg-[#0b0c0e] p-3 font-mono text-[11.5px]">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-[#b8d9d2]">
              {result.dry ? "Preview" : "Created"} <span className="text-white">{result.data.path}</span>
              {result.data.branch ? ` on ${result.data.branch}` : ""}
              {result.data.sha ? ` (${result.data.sha.slice(0, 7)})` : ""}
            </p>
            <CopyButton text={result.data.content} label="Copy YAML" />
          </div>
          {result.data.roots.length > 0 && (
            <p className="text-[#93a1b4]">
              Detected: {result.data.roots.map((r) => `${r.ecosystem}${r.package_manager ? ` (${r.package_manager})` : ""}${r.root && r.root !== "." ? ` @ ${r.root}` : ""}`).join(" · ")}
            </p>
          )}
          <pre className="max-h-56 overflow-auto rounded border border-[#22262d] bg-[#08090a] p-2.5 text-[11px] whitespace-pre-wrap text-[#c5cdd8]">{result.data.content}</pre>
          {!result.dry && (
            <div className="flex flex-wrap items-center gap-3 pt-1">
              <Link
                to={`/workflows?repo=${encodeURIComponent(repo.name)}&path=${encodeURIComponent(result.data.path)}${result.data.branch ? `&ref=${encodeURIComponent(result.data.branch)}` : ""}`}
                className="text-link"
              >
                Open in Workflows
              </Link>
              {onRun && (
                <Button size="xs" variant="primary" onClick={onRun}>
                  <Play /> Run workflow
                </Button>
              )}
            </div>
          )}
        </div>
      )}
      <div className="flex flex-wrap gap-2">
        {!localOnly && (
          <Button size="sm" variant="primary" pending={initializing} onClick={() => runInit(false)}>
            Initialize CI
          </Button>
        )}
        <Button size="sm" variant={localOnly ? "primary" : "secondary"} pending={initializing} onClick={() => runInit(true)}>
          Preview YAML
        </Button>
        <Button size="sm" variant="ghost" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

/** Deleting a repository, confirmed under its row. */
export function DeleteRepo({ repo, onCancel, onDeleted }: { repo: Repo; onCancel: () => void; onDeleted: () => void }) {
  const [err, setErr] = React.useState<string | null>(null);
  const [remove, removing] = useAction(
    async () => {
      setErr(null);
      await api.deleteRepo(repo.id);
      onDeleted();
    },
    (e) => setErr(errorMessage(e)),
  );
  return (
    <div className="py-2">
      <Confirm
        label={`Delete ${repo.name}`}
        tone="danger"
        actions={
          <>
            <Button size="sm" variant="danger" pending={removing} onClick={remove}>
              Delete {repo.name}
            </Button>
            <Button size="sm" variant="ghost" onClick={onCancel}>
              Cancel
            </Button>
          </>
        }
      >
        <p>kiln stops polling {repo.name}. Its runs and logs are removed with it; its synced copies, if any, keep syncing.</p>
        {err && <ErrorState error={err} compact />}
      </Confirm>
    </div>
  );
}
