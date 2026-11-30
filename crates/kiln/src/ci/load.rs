//! Reading a commit's workflows (docs/ci.md W02-R01, W02-R02, W02-R11): which files are
//! workflows, overlays and actions; whether `.github/workflows` run; each workflow parsed once per
//! content and kept in `ci_workflows`. A file with errors is still returned, with its
//! diagnostics, so the run it would have started shows them (`startup_failure`) instead of
//! nothing happening.
//!
//! A code workflow (`.kiln/<name>.ts` or `.js`, W29-R27) is the workflow its program makes. What
//! it makes depends on the commit's tree and the event, so it's kept per commit, made for a push of
//! the commit to the repository's trunk ([`push_of`]): what pages and schedules read. Each run makes
//! it again for its own event ([`for_event`]).

use std::collections::{BTreeMap, HashMap, VecDeque};

use kiln_ci::expr::Dialect;
use kiln_ci::polyglot::{
    self, CowPromoteMode, CowVolumeSpec, DEFAULT_MAX_DEPTH, DEFAULT_SKIP_DIRS, DetectOptions, DetectedPlan,
    GitIgnoreSet, Snapshot, TargetPlatform, VENDOR_DIRS,
};
use kiln_ci::wf::diag::StoredDiag;
use kiln_ci::wf::{self, FileKind, GithubWorkflows, Workflow};
use kiln_ci::work::cow::{CowError, CowPromotionPolicy, MaterializationMode};
use kiln_ci::work::ops::{Command as OpsCommand, CowBinding, Exec as OpsExec, Mount as OpsMount, MountKind, Network as OpsNetwork, Security as OpsSecurity};
use rusqlite::{OptionalExtension, params};

use crate::gitops::{self, LS_REMOTE_TIMEOUT};
use crate::hub::Hub;
use crate::store::Repo;

/// Synthetic workflow path used when zero-config polyglot fallback synthesizes a workflow for a
/// commit containing neither `.kiln/` workflows nor `.github/workflows/*.yml` (AD-3).
pub const AUTO_POLYGLOT_PATH: &str = ".kiln/auto.yaml";

/// Generous upper bound on visited tree entries during polyglot snapshot collection (prevents
/// runaway memory on pathological trees without imposing an arbitrary tiny cap).
pub(crate) const MAX_SNAPSHOT_ENTRIES: usize = 100_000;

/// Zero-config polyglot auto-plan metadata synthesized when a commit declares no explicit
/// `.kiln/` or `.github/workflows/` files (AD-3).
#[derive(Debug, Clone)]
pub struct AutoPlan {
    pub plan: DetectedPlan,
    /// Validated `work::ops::CowBinding`s mapped from every detected subproject's [`CowVolumeSpec`]s.
    pub cow_bindings: Vec<(String, TargetPlatform, CowBinding)>,
}

/// One workflow of a commit.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub path: String,
    pub dialect: Dialect,
    /// Whether it runs: a GitHub workflow may not (W02-R02, [`Commit::github_note`]).
    pub runs: bool,
    /// `None` when the file couldn't be read as a workflow at all.
    pub workflow: Option<Workflow>,
    pub diagnostics: Vec<StoredDiag>,
    /// A code workflow's program, until it's made for the event a run is for ([`for_event`]).
    pub program: Option<String>,
}

impl Loaded {
    pub fn has_errors(&self) -> bool {
        self.workflow.is_none() || self.diagnostics.iter().any(|d| d.severity == wf::Severity::Error)
    }
}

/// A commit's workflows, and why GitHub's run or not.
#[derive(Debug, Clone, Default)]
pub struct Commit {
    pub workflows: Vec<Loaded>,
    pub github_run: bool,
    pub github_note: String,
    /// Its actions' files (`.github/actions/**/action.yml`, `.kiln/actions/…`), for their editor.
    pub actions: Vec<String>,
    /// Populated when zero-config polyglot detection synthesized the commit's workflow (AD-3).
    pub auto_plan: Option<AutoPlan>,
}

/// Is `r` a ref this module passes to git: a branch, tag, `pull/<n>/head`, `HEAD` or SHA, never
/// an option or a revision expression.
pub fn ref_ok(r: &str) -> bool {
    !r.is_empty() && r.len() <= 255 && !r.starts_with(['-', '/']) && !r.contains("..") && r.chars().all(|c| c.is_ascii_alphanumeric() || "._/+-".contains(c))
}

/// The commit `r` names ([`ref_ok`]; `HEAD` is the default branch), fetching once when the
/// mirror doesn't know it. `None` when the repository has no such ref.
pub async fn resolve(hub: &Hub, repo: &Repo, r: &str) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(ref_ok(r), "`{r}` is not a branch, tag or commit");
    let path = gitops::mirror_path(hub, &repo.name);
    let p = path.to_string_lossy().to_string();
    for fetch in [false, true] {
        if fetch {
            gitops::sync_mirror(hub, repo).await?;
        }
        if !path.join("HEAD").exists() {
            continue;
        }
        if let Ok(out) = gitops::run_git(hub, &["-C", &p, "rev-parse", "--verify", "--quiet", &format!("{r}^{{commit}}")], LS_REMOTE_TIMEOUT).await {
            let sha = String::from_utf8_lossy(&out).trim().to_owned();
            if sha.len() == 40 {
                return Ok(Some(sha));
            }
        }
    }
    Ok(None)
}

/// A file's text at a commit the mirror has.
pub async fn blob(hub: &Hub, repo: &Repo, sha: &str, path: &str) -> anyhow::Result<String> {
    let mirror = gitops::ensure_commit(hub, repo, sha).await?;
    let m = mirror.to_string_lossy().to_string();
    Ok(String::from_utf8_lossy(&gitops::run_git(hub, &["-C", &m, "show", &format!("{sha}:{path}")], LS_REMOTE_TIMEOUT).await?).into_owned())
}

/// Where [`load_from`] reads a commit and keeps what it parsed: the server's mirror and store
/// ([`load`]), or a plain repository and memory (tests).
pub trait Source: Sync {
    /// What `git ls-tree -r <sha> -- .github/workflows .kiln` prints.
    fn tree(&self, sha: &str) -> impl Future<Output = anyhow::Result<String>> + Send;
    fn blob(&self, oid: &str) -> impl Future<Output = anyhow::Result<String>> + Send;
    /// What [`Source::remember`] kept for this path and content.
    fn cached(&self, path: &str, key: &str) -> impl Future<Output = anyhow::Result<Option<Loaded>>> + Send;
    fn remember(&self, key: &str, l: &Loaded) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// The commit's whole tree, for a code workflow's program to read (W29-R27).
    fn files(&self, sha: &str) -> impl Future<Output = anyhow::Result<std::sync::Arc<dyn super::code::Tree>>> + Send;
}

/// Every workflow file at `sha`, with its overlay applied and the W02-R02 precedence decided.
/// GitHub workflows that don't run are read too (`runs: false`), so pages can show them.
pub async fn load(hub: &Hub, repo: &Repo, sha: &str) -> anyhow::Result<Commit> {
    let mirror = gitops::ensure_commit(hub, repo, sha).await?;
    let src = Mirror { hub, repo, dir: mirror.to_string_lossy().into_owned() };
    // The repository's own setting, else the server's (W02-R02).
    let setting = super::repo_config::load(hub, repo).await.github_workflows.unwrap_or(hub.cfg.ci.github_workflows);
    load_from(&src, sha, setting, &push_of(repo, sha)).await
}

/// What a code workflow is made for where there's no event of its own (W29-R27): a push of the
/// commit to the repository's trunk, as plan-preview's default is a push.
pub fn push_of(repo: &Repo, sha: &str) -> serde_json::Value {
    let branch = repo.default_branch.clone().or_else(|| repo.branches.first().cloned()).unwrap_or_else(|| "main".into());
    serde_json::json!({ "ref": format!("refs/heads/{branch}"), "before": "0".repeat(40), "after": sha, "repository": { "full_name": repo.name }, "head_commit": { "id": sha } })
}

/// A code workflow `l` made for `event` (W29-R27), its program done with; `None` for a YAML
/// workflow, which is the same for every event.
pub async fn for_event(hub: &Hub, repo: &Repo, event: &kiln_ci::trigger::Event, l: &Loaded) -> anyhow::Result<Option<Loaded>> {
    let Some(text) = l.program.clone() else { return Ok(None) };
    let tree = super::code::tree_at(hub, repo, &event.sha).await?;
    let (p, e) = (l.path.clone(), event.payload.clone());
    let (workflow, diags) = crate::rt::blocking(move || super::code::workflow(&p, &text, &e, tree)).await?;
    Ok(Some(Loaded { workflow, diagnostics: stored(&diags), program: None, ..l.clone() }))
}

/// [`load`], reading through `src`; a code workflow is made for `push` (W29-R27).
pub async fn load_from(src: &impl Source, sha: &str, setting: GithubWorkflows, push: &serde_json::Value) -> anyhow::Result<Commit> {
    // "<mode> blob <oid>\t<path>"
    let mut files: Vec<(String, String, FileKind)> = Vec::new();
    for line in src.tree(sha).await?.lines() {
        let Some((meta, path)) = line.split_once('\t') else { continue };
        let Some(oid) = meta.split_whitespace().nth(2) else { continue };
        if let Some(kind) = wf::file_kind(path) {
            files.push((path.to_owned(), oid.to_owned(), kind));
        }
    }
    let has_kiln = files.iter().any(|(_, _, k)| k.is_kiln_workflow());
    let (run_github, note) = wf::github_workflows_run(setting, has_kiln);
    let overlays: HashMap<String, (String, String)> =
        files.iter().filter_map(|(p, oid, k)| if let FileKind::Overlay { stem } = k { Some((stem.clone(), (p.clone(), oid.clone()))) } else { None }).collect();
    let mut out = Commit { workflows: Vec::new(), github_run: run_github, github_note: note.to_owned(), actions: Vec::new(), auto_plan: None };
    let mut tree = None;
    for (path, oid, kind) in &files {
        if *kind == FileKind::CodeWorkflow {
            // Kept by its blob and its commit: what it makes reads the commit's tree.
            let text = src.blob(oid).await?;
            let key = format!("code:{oid}@{sha}");
            if let Some(hit) = src.cached(path, &key).await? {
                out.workflows.push(Loaded { program: Some(text), ..hit });
                continue;
            }
            let t = match &tree {
                Some(t) => std::sync::Arc::clone(t),
                None => tree.insert(src.files(sha).await?).clone(),
            };
            let (p, program, e) = (path.clone(), text.clone(), push.clone());
            let (workflow, diags) = crate::rt::blocking(move || super::code::workflow(&p, &program, &e, t)).await?;
            let loaded = Loaded { path: path.clone(), dialect: Dialect::Kiln, runs: true, workflow, diagnostics: stored(&diags), program: Some(text) };
            src.remember(&key, &loaded).await?;
            out.workflows.push(loaded);
            continue;
        }
        let (dialect, runs) = match kind {
            FileKind::KilnWorkflow => (Dialect::Kiln, true),
            FileKind::GhaWorkflow => (Dialect::Gha, run_github),
            FileKind::Action => {
                out.actions.push(path.clone());
                continue;
            }
            _ => continue,
        };
        let stem = path.rsplit('/').next().and_then(|n| n.strip_suffix(".yml").or_else(|| n.strip_suffix(".yaml"))).unwrap_or_default().to_owned();
        let overlay = if dialect == Dialect::Gha { overlays.get(&stem).cloned() } else { None };
        let content_key = match &overlay {
            Some((_, ooid)) => format!("{oid}+{ooid}"),
            None => oid.clone(),
        };
        if let Some(hit) = src.cached(path, &content_key).await? {
            out.workflows.push(Loaded { runs, ..hit });
            continue;
        }
        let text = src.blob(oid).await?;
        let p = path.clone();
        let (mut workflow, diags) = crate::rt::blocking(move || wf::parse_workflow(&p, &text, dialect)).await?;
        let mut all = diags;
        if let (Some(w), Some((opath, ooid))) = (workflow.as_mut(), &overlay) {
            let (ov, mut odiags) = wf::parse_overlay(&src.blob(ooid).await?);
            for d in &mut odiags {
                d.path = format!("{opath}: {}", d.path);
            }
            all.extend(odiags);
            if let Some(ov) = ov {
                all.extend(wf::apply_overlay(w, &ov));
            }
        }
        let loaded = Loaded { path: path.clone(), dialect, runs, workflow, diagnostics: stored(&all), program: None };
        src.remember(&content_key, &loaded).await?;
        out.workflows.push(loaded);
    }
    // AD-3 zero-config polyglot fallback: when a commit has NEITHER `.kiln/` workflows NOR
    // `.github/workflows/*.yml`, synthesize a multi-root polyglot workflow automatically from the
    // commit's `.gitignore`-filtered tree snapshot (mapping `CowVolumeSpec` onto `work::ops`).
    if out.workflows.is_empty() {
        let branch = branch_from_push(push);
        let auto_key = format!("polyglot:v1:{branch}:{sha}");
        let repo_name = repo_from_push(push);
        let t = match &tree {
            Some(t) => std::sync::Arc::clone(t),
            None => src.files(sha).await?,
        };
        let b = branch.clone();
        let r = repo_name.clone();
        let detected = crate::rt::blocking(move || detect_from_tree(t.as_ref(), &b, &r, DEFAULT_MAX_DEPTH)).await?;
        if let Some(auto_plan) = detected {
            let loaded = if let Some(hit) = src.cached(AUTO_POLYGLOT_PATH, &auto_key).await? {
                Loaded { runs: true, ..hit }
            } else {
                let yaml = polyglot::scaffold_yaml(&auto_plan.plan);
                let (workflow, diags) = crate::rt::blocking(move || wf::parse_workflow(AUTO_POLYGLOT_PATH, &yaml, Dialect::Kiln)).await?;
                let made = Loaded {
                    path: AUTO_POLYGLOT_PATH.to_owned(),
                    dialect: Dialect::Kiln,
                    runs: true,
                    workflow,
                    diagnostics: stored(&diags),
                    program: None,
                };
                src.remember(&auto_key, &made).await?;
                made
            };
            out.auto_plan = Some(auto_plan);
            out.workflows.push(loaded);
        }
    }
    Ok(out)
}

/// Maps a polyglot detector's [`CowPromoteMode`] to [`kiln_ci::work::cow::CowPromotionPolicy`].
pub fn cow_promotion_policy(mode: CowPromoteMode) -> CowPromotionPolicy {
    match mode {
        CowPromoteMode::AppendUnion => CowPromotionPolicy::AppendUnion,
        CowPromoteMode::CasLww => CowPromotionPolicy::CasLww,
    }
}

/// Maps a detector-local [`CowVolumeSpec`] onto a [`kiln_ci::work::ops::Mount`] carrying
/// [`MountKind::CowCache`].
pub fn cow_volume_to_mount(spec: &CowVolumeSpec) -> OpsMount {
    OpsMount {
        target: spec.mount_path.clone(),
        kind: MountKind::CowCache {
            id: spec.cache_id.clone(),
            toolchain_digest: spec.toolchain_digest.clone(),
            policy: cow_promotion_policy(spec.promote),
            prefetch: MaterializationMode::HybridPrefetch,
            readonly: false,
        },
    }
}

/// Maps every subproject's [`CowVolumeSpec`]s in `plan` onto validated [`CowBinding`]s through
/// [`kiln_ci::work::ops::Exec::cow_bindings`] across each subproject's target platforms (AD-3).
pub fn map_plan_cow_bindings(plan: &DetectedPlan, repo: &str) -> Result<Vec<(String, TargetPlatform, CowBinding)>, CowError> {
    let repo_id = if repo.trim().is_empty() { "repo" } else { repo.trim() };
    let mut out = Vec::new();
    for sub in &plan.subprojects {
        if sub.cow_volumes.is_empty() {
            continue;
        }
        // Group mounts by each volume's declared lane so per-volume lanes are preserved faithfully.
        let mut by_lane: BTreeMap<&str, Vec<OpsMount>> = BTreeMap::new();
        for vol in &sub.cow_volumes {
            let lane = if vol.lane.trim().is_empty() { sub.id.as_str() } else { vol.lane.trim() };
            by_lane.entry(lane).or_default().push(cow_volume_to_mount(vol));
        }
        for target_spec in &sub.targets {
            for (lane, mounts) in &by_lane {
                let exec = OpsExec {
                    command: OpsCommand::Argv(vec![sub.tool.as_str().to_owned()]),
                    env: BTreeMap::new(),
                    cwd: if sub.root_dir.is_empty() { ".".to_owned() } else { sub.root_dir.clone() },
                    user: String::new(),
                    mounts: mounts.clone(),
                    network: OpsNetwork::Default,
                    security: OpsSecurity::Sandbox,
                    platform: target_spec.target.to_ops_platform(),
                    proxy: BTreeMap::new(),
                };
                let bindings = exec.cow_bindings(repo_id, lane, &sub.toolchain_digest)?;
                for binding in bindings {
                    out.push((sub.id.clone(), target_spec.target, binding));
                }
            }
        }
    }
    Ok(out)
}

/// Whether `path` is a manifest, lockfile, toolchain pin, or `.gitignore` whose text contents
/// `kiln_ci::polyglot` inspects during detection.
pub(crate) fn is_polyglot_content_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    matches!(
        base,
        ".gitignore"
            | "Cargo.toml"
            | "package.json"
            | "pnpm-workspace.yaml"
            | "pyproject.toml"
            | "setup.py"
            | "setup.cfg"
            | "requirements.txt"
            | "go.work"
            | "go.mod"
            | "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "CMakeLists.txt"
            | "meson.build"
            | "build.zig"
            | "build.zig.zon"
            | "Package.swift"
            | "Dockerfile"
            | ".mise.toml"
            | "mise.toml"
            | "flake.nix"
            | "flake.lock"
            | ".tool-versions"
            | "rust-toolchain.toml"
            | "rust-toolchain"
            | ".nvmrc"
            | ".node-version"
            | ".python-version"
            | ".swift-version"
            | ".java-version"
            | ".sdkmanrc"
            | "global.json"
    ) || base.ends_with(".csproj")
        || base.ends_with(".fsproj")
        || base.ends_with(".vbproj")
        || base.ends_with(".sln")
}

/// Builds a bounded-depth, `.gitignore`-aware [`Snapshot`] by walking `tree` without reading
/// arbitrary source/binary blobs, skipping standard build/VCS/vendor directories.
pub fn snapshot_from_tree(tree: &dyn super::code::Tree, max_depth: usize) -> Snapshot {
    let mut paths: Vec<String> = Vec::new();
    let mut contents: BTreeMap<String, String> = BTreeMap::new();
    let mut gitignores: BTreeMap<String, String> = BTreeMap::new();
    let mut ignore = GitIgnoreSet::default();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    queue.push_back((String::new(), 0));
    let mut seen_entries = 0usize;

    while let Some((dir, depth)) = queue.pop_front() {
        let entries = tree.list(&dir);
        let mut subdirs = Vec::new();
        let mut ignore_dirty = false;
        for entry in entries {
            if seen_entries >= MAX_SNAPSHOT_ENTRIES {
                break;
            }
            seen_entries = seen_entries.saturating_add(1);
            if let Some(sub) = entry.strip_suffix('/') {
                let seg = sub.rsplit('/').next().unwrap_or(sub);
                if DEFAULT_SKIP_DIRS.contains(&seg) || VENDOR_DIRS.contains(&seg) {
                    continue;
                }
                if depth < max_depth {
                    subdirs.push(sub.to_owned());
                }
            } else {
                if is_polyglot_content_file(&entry)
                    && let Some(text) = tree.read(&entry)
                {
                    if entry.rsplit('/').next() == Some(".gitignore") {
                        gitignores.insert(entry.clone(), text.clone());
                        ignore_dirty = true;
                    }
                    contents.insert(entry.clone(), text);
                }
                paths.push(entry);
            }
        }
        if ignore_dirty {
            ignore = GitIgnoreSet::from_snapshot(&Snapshot::new(Vec::<String>::new(), gitignores.clone()));
        }
        for sub in subdirs {
            if !ignore.is_dir_ignored(&sub) {
                queue.push_back((sub, depth.saturating_add(1)));
            }
        }
        if seen_entries >= MAX_SNAPSHOT_ENTRIES {
            tracing::warn!(limit = MAX_SNAPSHOT_ENTRIES, "polyglot snapshot walk reached entry cap; deeper subprojects may be truncated");
            break;
        }
    }
    Snapshot::new(paths, contents)
}

/// Detects a polyglot [`AutoPlan`] (including mapped `work::ops::CowBinding`s) from a commit's
/// `tree`, returning `None` if no supported ecosystem manifests are present.
pub fn detect_from_tree(tree: &dyn super::code::Tree, default_branch: &str, repo_name: &str, max_depth: usize) -> Option<AutoPlan> {
    let snapshot = snapshot_from_tree(tree, max_depth);
    let options = DetectOptions {
        max_depth,
        default_branch: if default_branch.trim().is_empty() { "main".to_owned() } else { default_branch.trim().to_owned() },
        ..DetectOptions::default()
    };
    let plan = polyglot::detect(&snapshot, &options).ok()?;
    if plan.subprojects.is_empty() {
        return None;
    }
    let cow_bindings = match map_plan_cow_bindings(&plan, repo_name) {
        Ok(bindings) => bindings,
        Err(e) => {
            tracing::warn!(repo = repo_name, error = %e, "failed to map polyglot CoW volume bindings");
            Vec::new()
        }
    };
    Some(AutoPlan { plan, cow_bindings })
}

fn branch_from_push(push: &serde_json::Value) -> String {
    push.get("ref")
        .and_then(serde_json::Value::as_str)
        .and_then(|r| r.strip_prefix("refs/heads/"))
        .filter(|b| !b.is_empty())
        .unwrap_or("main")
        .to_owned()
}

fn repo_from_push(push: &serde_json::Value) -> String {
    push.pointer("/repository/full_name")
        .and_then(serde_json::Value::as_str)
        .filter(|r| !r.is_empty())
        .unwrap_or("repo")
        .to_owned()
}

/// The server's [`Source`]: the repository's mirror, and `ci_workflows`.
struct Mirror<'a> {
    hub: &'a Hub,
    repo: &'a Repo,
    dir: String,
}

impl Source for Mirror<'_> {
    async fn tree(&self, sha: &str) -> anyhow::Result<String> {
        let out = gitops::run_git(self.hub, &["-C", &self.dir, "ls-tree", "-r", sha, "--", ".github/workflows", ".github/actions", ".kiln"], LS_REMOTE_TIMEOUT).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn blob(&self, oid: &str) -> anyhow::Result<String> {
        Ok(String::from_utf8_lossy(&gitops::run_git(self.hub, &["-C", &self.dir, "cat-file", "blob", oid], LS_REMOTE_TIMEOUT).await?).into_owned())
    }

    async fn cached(&self, path: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
        cached(self.hub, &self.repo.id, path, key).await
    }

    async fn remember(&self, key: &str, l: &Loaded) -> anyhow::Result<()> {
        remember(self.hub, &self.repo.id, key, l).await
    }

    async fn files(&self, sha: &str) -> anyhow::Result<std::sync::Arc<dyn super::code::Tree>> {
        super::code::MirrorTree::of(self.hub, std::path::Path::new(&self.dir), sha).await
    }
}

/// Diagnostics as they are kept and served.
pub fn stored(d: &[wf::Diag]) -> Vec<StoredDiag> {
    serde_json::to_value(d).ok().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

async fn cached(hub: &Hub, repo: &str, path: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
    let (repo, path, key) = (repo.to_owned(), path.to_owned(), key.to_owned());
    hub.store
        .call(move |c| {
            let row: Option<(String, Option<String>, String)> = c
                .query_row("SELECT dialect, def, diagnostics FROM ci_workflows WHERE repo_id = ?1 AND path = ?2 AND content_key = ?3", params![repo, path, key], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            Ok(row.map(|(dialect, def, diags)| Loaded {
                path: path.clone(),
                dialect: if dialect == "gha" { Dialect::Gha } else { Dialect::Kiln },
                runs: true,
                workflow: def.and_then(|d| serde_json::from_str(&d).ok()),
                diagnostics: serde_json::from_str(&diags).unwrap_or_default(),
                program: None,
            }))
        })
        .await
}

async fn remember(hub: &Hub, repo: &str, key: &str, l: &Loaded) -> anyhow::Result<()> {
    let (repo, key) = (repo.to_owned(), key.to_owned());
    let path = l.path.clone();
    let dialect = if l.dialect == Dialect::Gha { "gha" } else { "kiln" };
    let name = l.workflow.as_ref().and_then(|w| w.name.clone()).unwrap_or_else(|| path.clone());
    let def = l.workflow.as_ref().and_then(|w| serde_json::to_string(w).ok());
    let diags = serde_json::to_string(&l.diagnostics).unwrap_or_else(|_| "[]".into());
    hub.store
        .call(move |c| {
            c.execute(
                "INSERT OR IGNORE INTO ci_workflows (id, repo_id, path, content_key, dialect, name, def, diagnostics, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![crate::util::new_id(), repo, path, key, dialect, name, def, diags, crate::util::now_unix()],
            )?;
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use kiln_ci::polyglot::{Ecosystem, FORBIDDEN_DISTRO_PKG_MANAGERS, ToolKind};

    use super::*;

    struct MemTree {
        paths: Vec<String>,
        files: BTreeMap<String, String>,
    }

    impl MemTree {
        fn of(entries: &[(&str, &str)]) -> Arc<dyn super::super::code::Tree> {
            let mut paths: Vec<String> = entries.iter().map(|(p, _)| (*p).to_owned()).collect();
            paths.sort();
            let files = entries.iter().map(|(p, c)| ((*p).to_owned(), (*c).to_owned())).collect();
            Arc::new(Self { paths, files })
        }
    }

    impl super::super::code::Tree for MemTree {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn list(&self, dir: &str) -> Vec<String> {
            super::super::code::entries(&self.paths, dir)
        }
    }

    struct MemSource {
        workflow_tree: String,
        blobs: BTreeMap<String, String>,
        tree: Arc<dyn super::super::code::Tree>,
        cache: parking_lot::Mutex<BTreeMap<(String, String), Loaded>>,
        remembers: AtomicUsize,
    }

    impl Source for MemSource {
        async fn tree(&self, _sha: &str) -> anyhow::Result<String> {
            Ok(self.workflow_tree.clone())
        }

        async fn blob(&self, oid: &str) -> anyhow::Result<String> {
            self.blobs.get(oid).cloned().ok_or_else(|| anyhow::anyhow!("missing blob {oid}"))
        }

        async fn cached(&self, path: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
            Ok(self.cache.lock().get(&(path.to_owned(), key.to_owned())).cloned())
        }

        async fn remember(&self, key: &str, l: &Loaded) -> anyhow::Result<()> {
            self.remembers.fetch_add(1, Ordering::Relaxed);
            self.cache.lock().insert((l.path.clone(), key.to_owned()), l.clone());
            Ok(())
        }

        async fn files(&self, _sha: &str) -> anyhow::Result<Arc<dyn super::super::code::Tree>> {
            Ok(Arc::clone(&self.tree))
        }
    }

    /// AD-3: a multi-root polyglot repo (Rust + pnpm + uv) with ZERO `.kiln/` or
    /// `.github/workflows/` automatically synthesizes a valid Kiln workflow with all 3 roots,
    /// `.gitignore` filtering, mapped `work::ops::CowBinding`s, and zero distro package managers.
    #[test]
    fn ad3_zero_config_polyglot_auto_plan_multi_root_rust_pnpm_uv() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let tree = MemTree::of(&[
                (".gitignore", "ignored_pkg/\n"),
                ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85.0\"\n"),
                ("Cargo.toml", "[package]\nname = \"api\"\nversion = \"0.1.0\"\n"),
                ("Cargo.lock", "version = 3\n"),
                ("src/main.rs", "fn main() {}\n"),
                ("ui/package.json", r#"{"name":"web-ui","packageManager":"pnpm@9.12.0","scripts":{"build":"vite build","test":"vitest run"}}"#),
                ("ui/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
                ("ui/src/app.tsx", "export const App = () => null;\n"),
                ("ml/pyproject.toml", "[project]\nname = \"trainer\"\nversion = \"0.1.0\"\n"),
                ("ml/uv.lock", "version = 1\n"),
                ("ml/train.py", "print('ok')\n"),
                ("ignored_pkg/Cargo.toml", "[package]\nname = \"ignored\"\nversion = \"0.1.0\"\n"),
            ]);
            let src = MemSource {
                workflow_tree: String::new(),
                blobs: BTreeMap::new(),
                tree,
                cache: parking_lot::Mutex::default(),
                remembers: AtomicUsize::new(0),
            };
            let push = serde_json::json!({ "ref": "refs/heads/main", "repository": { "full_name": "acme/mono" } });
            let commit = load_from(&src, "0123456789abcdef", GithubWorkflows::On, &push).await?;

            assert_eq!(commit.workflows.len(), 1, "expected 1 auto-synthesized workflow: {:?}", commit.workflows);
            let auto = commit.workflows.first().ok_or_else(|| anyhow::anyhow!("missing workflow"))?;
            assert_eq!(auto.path, AUTO_POLYGLOT_PATH);
            assert_eq!(auto.dialect, Dialect::Kiln);
            assert!(auto.runs);
            assert!(!auto.has_errors(), "synthesized workflow must parse cleanly: {:?}", auto.diagnostics);

            let wf = auto.workflow.as_ref().ok_or_else(|| anyhow::anyhow!("missing parsed workflow"))?;
            assert_eq!(wf.jobs.len(), 3, "expected 3 polyglot jobs (Rust + pnpm + uv), got {:?}", wf.jobs.iter().map(|j| &j.id).collect::<Vec<_>>());

            let plan_meta = commit.auto_plan.as_ref().ok_or_else(|| anyhow::anyhow!("missing AutoPlan metadata"))?;
            assert_eq!(plan_meta.plan.subprojects.len(), 3);
            assert!(plan_meta.plan.subprojects.iter().any(|s| s.ecosystem == Ecosystem::Rust && s.root_dir.is_empty()));
            assert!(plan_meta.plan.subprojects.iter().any(|s| s.tool == ToolKind::Pnpm && s.root_dir == "ui"));
            assert!(plan_meta.plan.subprojects.iter().any(|s| s.tool == ToolKind::Uv && s.root_dir == "ml"));
            assert!(
                !plan_meta.plan.subprojects.iter().any(|s| s.root_dir == "ignored_pkg"),
                ".gitignore must prune ignored_pkg"
            );

            // Verify CowVolumeSpec mapped cleanly onto validated work::ops::CowBinding across 5 targets.
            assert!(!plan_meta.cow_bindings.is_empty(), "expected mapped work::ops CowBindings");
            assert!(plan_meta.cow_bindings.iter().any(|(_, _, b)| b.policy == CowPromotionPolicy::CasLww));
            assert!(plan_meta.cow_bindings.iter().any(|(_, _, b)| b.policy == CowPromotionPolicy::AppendUnion));
            assert!(plan_meta.cow_bindings.iter().all(|(_, t, b)| b.key.os() == t.os() && b.key.arch() == t.arch()));

            // Verify zero distro-specific package managers in synthesized steps.
            for job in &wf.jobs {
                for step in &job.steps {
                    if let Some(run) = &step.run {
                        let lower = run.src.to_ascii_lowercase();
                        for bad in FORBIDDEN_DISTRO_PKG_MANAGERS {
                            assert!(!lower.contains(bad), "forbidden distro pkg manager `{bad}` in `{}`", run.src);
                        }
                    }
                }
            }

            // Second load on the same branch reuses cached synthesized workflow.
            let _again = load_from(&src, "0123456789abcdef", GithubWorkflows::On, &push).await?;
            assert_eq!(src.remembers.load(Ordering::Relaxed), 1, "synthesized workflow should be cached per branch+sha");

            // Loading the same commit SHA on another branch must NOT poison or reuse `main`'s cache key.
            let feat_push = serde_json::json!({ "ref": "refs/heads/feat/x", "repository": { "full_name": "acme/mono" } });
            let _feat = load_from(&src, "0123456789abcdef", GithubWorkflows::On, &feat_push).await?;
            assert_eq!(src.remembers.load(Ordering::Relaxed), 2, "different branch must use a distinct cache key");

            // Allowlist `.gitignore` (`*` + `!ui/` + `!ui/package.json`) must not prune `ui/`.
            let allow_tree = MemTree::of(&[
                (".gitignore", "*\n!ui/\n!ui/package.json\n!ui/pnpm-lock.yaml\n"),
                ("ui/package.json", r#"{"name":"web-ui","packageManager":"pnpm@9.12.0","scripts":{"build":"vite build"}}"#),
                ("ui/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
                ("hidden/Cargo.toml", "[package]\nname = \"hidden\"\nversion = \"0.1.0\"\n"),
            ]);
            let allow_src = MemSource {
                workflow_tree: String::new(),
                blobs: BTreeMap::new(),
                tree: allow_tree,
                cache: parking_lot::Mutex::default(),
                remembers: AtomicUsize::new(0),
            };
            let allow_commit = load_from(&allow_src, "fedcba9876543210", GithubWorkflows::On, &push).await?;
            let allow_plan = allow_commit.auto_plan.as_ref().ok_or_else(|| anyhow::anyhow!("allowlisted ui/ must be detected"))?;
            assert_eq!(allow_plan.plan.subprojects.len(), 1);
            assert!(allow_plan.plan.subprojects.iter().all(|s| s.root_dir == "ui"));
            Ok(())
        })
    }

    #[test]
    fn ad3_explicit_workflows_and_empty_commits_stay_intact() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let push = serde_json::json!({ "ref": "refs/heads/main", "repository": { "full_name": "acme/app" } });

            // Explicit .kiln/ci.yaml bypasses zero-config fallback completely.
            let explicit_src = MemSource {
                workflow_tree: "100644 blob oid1\t.kiln/ci.yaml\n".to_owned(),
                blobs: BTreeMap::from([("oid1".to_owned(), "name: explicit\non: { push: {} }\njobs:\n  ok:\n    runs-on: [baremetal]\n    steps:\n      - run: echo ok\n".to_owned())]),
                tree: MemTree::of(&[(".kiln/ci.yaml", ""), ("Cargo.toml", "[package]\nname = \"x\"\n")]),
                cache: parking_lot::Mutex::default(),
                remembers: AtomicUsize::new(0),
            };
            let explicit = load_from(&explicit_src, "aaa", GithubWorkflows::On, &push).await?;
            assert!(explicit.auto_plan.is_none());
            assert_eq!(explicit.workflows.len(), 1);
            assert_eq!(explicit.workflows.first().map(|w| w.path.as_str()), Some(".kiln/ci.yaml"));

            // Docs-only commit with no recognized ecosystem manifests synthesizes zero workflows.
            let docs_src = MemSource {
                workflow_tree: String::new(),
                blobs: BTreeMap::new(),
                tree: MemTree::of(&[("README.md", "# docs only\n")]),
                cache: parking_lot::Mutex::default(),
                remembers: AtomicUsize::new(0),
            };
            let docs = load_from(&docs_src, "bbb", GithubWorkflows::On, &push).await?;
            assert!(docs.workflows.is_empty());
            assert!(docs.auto_plan.is_none());
            Ok(())
        })
    }
}
