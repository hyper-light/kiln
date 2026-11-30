/**
 * Per-project federated CI provider selection (docs/ci.md W23-R07, AD-4): KilnCI by default,
 * this repository's host CI (for App or PAT/OAuth-connected repositories), or several at once,
 * replicated across cluster peers per repository.
 */
import * as React from "react";
import { ci, type CiProviders } from "@/api/ci";
import { Button } from "@/components/ui/button";
import { useAction } from "@/lib/action";
import { Link } from "@/lib/router";
import { useRes, type Res } from "@/lib/data";
import { errorMessage } from "@/lib/hooks";

const providersRes = (repo: string): Res<CiProviders> => ({ key: `ci/providers/${repo}`, fetch: (s) => ci.providers(repo, s) });

const NAMES: Record<string, string> = { kiln: "KilnCI", "github-actions": "GitHub Actions", "gitlab-ci": "GitLab CI/CD", "bitbucket-pipelines": "Bitbucket Pipelines" };

const HOST: Record<string, string> = { "github-actions": "GitHub", "gitlab-ci": "GitLab", "bitbucket-pipelines": "Bitbucket" };

export function Providers({ repo }: { repo: string }) {
  const res = useRes(providersRes(repo));
  const [picked, setPicked] = React.useState<string[] | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const chosen = picked ?? res.data.providers;
  const [save, saving] = useAction(
    async () => {
      setError(null);
      await ci.setProviders(repo, chosen);
      res.reload();
      setPicked(null);
    },
    (e) => setError(errorMessage(e)),
  );
  return <ProvidersView repo={repo} data={res.data} picked={picked} saving={saving} error={error} onPick={setPicked} onSave={save} />;
}

/** Pure per-project CI provider selection view (provider-agnostic; works for App and PAT/OAuth repos). */
export function ProvidersView({
  repo,
  data: p,
  picked,
  saving,
  error,
  onPick,
  onSave,
}: {
  repo: string;
  data: CiProviders;
  picked: string[] | null;
  saving: boolean;
  error: string | null;
  onPick: (next: string[] | null) => void;
  onSave: () => void;
}) {
  const chosen = picked ?? p.providers;
  const hostProvider = p.available.find((a) => a in HOST);
  const toggle = (name: string) => onPick(chosen.includes(name) ? chosen.filter((x) => x !== name) : [...chosen, name]);
  return (
    <section className="repo-section" aria-label="CI providers for this project">
      <h4 className="field-label">CI providers for this project</h4>
      {p.available.length >= 2 ? (
        <>
          <p className="text-[12.5px] leading-relaxed text-[#8c8f98]">Applies only to {repo} and replicates across cluster peers. Select one or more providers to run this project&apos;s workflows.</p>
          <div className="flex flex-wrap gap-x-5 gap-y-2">
            {p.available.map((name) => (
              <label key={name} className="flex items-center gap-2 text-[13px] text-[#c5cdd8]">
                <input type="checkbox" checked={chosen.includes(name)} onChange={() => toggle(name)} disabled={saving} />
                {NAMES[name] ?? name}
              </label>
            ))}
          </div>
          {picked && (
            <div className="flex flex-wrap items-center gap-2">
              <Button size="xs" onClick={onSave} disabled={chosen.length === 0} pending={saving}>
                Save
              </Button>
              <Button size="xs" variant="ghost" onClick={() => onPick(null)}>
                Cancel
              </Button>
              {chosen.length === 0 && <span className="text-[12.5px] text-[#8c8f98]">At least one provider must stay selected.</span>}
            </div>
          )}
        </>
      ) : (
        <p className="text-[12.5px] leading-relaxed text-[#8c8f98]">
          Running on <span className="text-[#c5cdd8]">{p.providers.map((name) => NAMES[name] ?? name).join(", ") || "KilnCI"}</span> for this project, replicated across cluster peers. Connect host
          credentials (App, PAT, or OAuth) to enable additional providers for {repo}.
        </p>
      )}
      {error && <p className="text-[12.5px] text-[#d1aaad]">{error}</p>}
      {hostProvider && (
        <Link to={`/review/hosts/${encodeURIComponent(repo)}`} className="w-fit text-[13px] text-[#b5b8c0] underline-offset-2 hover:text-white hover:underline">
          Its pull requests on {HOST[hostProvider] ?? "its host"}
        </Link>
      )}
    </section>
  );
}
