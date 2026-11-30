//! docs/ci.md W02-AC08 and W02-R11: the loader reads real commits (a repository made here with
//! `git`): which files run under each `ci.github_workflows` setting and why, overlays, workflows
//! with errors, and that a file is parsed once per content. W29-R27: a code workflow is made once
//! per commit, from its program.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kiln::ci::load::{Commit, Loaded, Source, load_from};
use kiln_ci::expr::Dialect;
use kiln_ci::wf::GithubWorkflows;
use parking_lot::Mutex;

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=kiln", "-c", "user.email=kiln@example.invalid", "-c", "commit.gpgsign=false"]).args(args).output()?;
    anyhow::ensure!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A repository on disk and an in-memory cache, counting the blobs read and the trees a program
/// was given.
struct Plain {
    dir: PathBuf,
    cache: Mutex<HashMap<(String, String), Loaded>>,
    reads: AtomicUsize,
    programs: AtomicUsize,
}

/// A commit's tree in the plain repository, for a program.
struct Files {
    dir: PathBuf,
    sha: String,
    paths: Vec<String>,
}

impl kiln::ci::code::Tree for Files {
    fn read(&self, path: &str) -> Option<String> {
        self.paths.contains(&path.to_owned()).then(|| git(&self.dir, &["cat-file", "blob", &format!("{}:{path}", self.sha)]).ok()).flatten()
    }

    fn list(&self, dir: &str) -> Vec<String> {
        kiln::ci::code::entries(&self.paths, dir)
    }
}

impl Source for Plain {
    async fn tree(&self, sha: &str) -> anyhow::Result<String> {
        git(&self.dir, &["ls-tree", "-r", sha, "--", ".github/workflows", ".kiln"])
    }

    async fn blob(&self, oid: &str) -> anyhow::Result<String> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        git(&self.dir, &["cat-file", "blob", oid])
    }

    async fn cached(&self, path: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
        Ok(self.cache.lock().get(&(path.to_owned(), key.to_owned())).cloned())
    }

    async fn remember(&self, key: &str, l: &Loaded) -> anyhow::Result<()> {
        self.cache.lock().insert((l.path.clone(), key.to_owned()), l.clone());
        Ok(())
    }

    async fn files(&self, sha: &str) -> anyhow::Result<Arc<dyn kiln::ci::code::Tree>> {
        self.programs.fetch_add(1, Ordering::Relaxed);
        let mut paths: Vec<String> = git(&self.dir, &["ls-tree", "-r", "--name-only", sha])?.lines().map(str::to_owned).collect();
        paths.sort();
        Ok(Arc::new(Files { dir: self.dir.clone(), sha: sha.to_owned(), paths }))
    }
}

/// A repository holding `files`, committed; its commit.
fn repo(files: &[(&str, &str)]) -> anyhow::Result<(tempfile::TempDir, Arc<Plain>, String)> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().to_path_buf();
    git(&dir, &["init", "-q", "-b", "main"])?;
    for (path, text) in files {
        let p = dir.join(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, text)?;
    }
    git(&dir, &["add", "-A"])?;
    git(&dir, &["commit", "-q", "-m", "workflows"])?;
    let sha = git(&dir, &["rev-parse", "HEAD"])?.trim().to_owned();
    Ok((tmp, Arc::new(Plain { dir, cache: Mutex::default(), reads: AtomicUsize::new(0), programs: AtomicUsize::new(0) }), sha))
}

fn load(src: &Arc<Plain>, sha: &str, setting: GithubWorkflows) -> anyhow::Result<Commit> {
    let (src, sha) = (Arc::clone(src), sha.to_owned());
    kiln::rt::block_on(async move { load_from(&*src, &sha, setting, &serde_json::json!({ "ref": "refs/heads/main" })).await })
}

/// (path, runs) of each workflow, in path order.
fn runs(c: &Commit) -> Vec<(&str, bool)> {
    let mut v: Vec<(&str, bool)> = c.workflows.iter().map(|l| (l.path.as_str(), l.runs)).collect();
    v.sort();
    v
}

const GHA: &str = "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - id: unit\n        run: make test\n";
const KILN: &str = "name: ci\non: { push: {} }\njobs:\n  rust:\n    runs-on: [k8s]\n    steps:\n      - run: cargo test\n";

#[test]
fn w02_ac08_precedence() -> anyhow::Result<()> {
    let (_tmp, src, sha) = repo(&[(".github/workflows/ci.yml", GHA), (".kiln/ci.yaml", KILN)])?;
    // AD-1 / Bugbash #6: `Auto` is an alias for `On`, running `.github/workflows/*.yml` alongside `.kiln/`.
    let auto = load(&src, &sha, GithubWorkflows::Auto)?;
    assert_eq!(runs(&auto), vec![(".github/workflows/ci.yml", true), (".kiln/ci.yaml", true)]);
    assert!(auto.github_run);
    assert_eq!(auto.github_note, "GitHub workflows run alongside .kiln/ workflows");
    let on = load(&src, &sha, GithubWorkflows::On)?;
    assert_eq!(runs(&on), vec![(".github/workflows/ci.yml", true), (".kiln/ci.yaml", true)]);
    let off = load(&src, &sha, GithubWorkflows::Off)?;
    assert_eq!(runs(&off), vec![(".github/workflows/ci.yml", false), (".kiln/ci.yaml", true)]);
    assert_eq!(off.github_note, "GitHub workflows are turned off for this repository");
    // Each file was read once; the later loads came from the cache.
    assert_eq!(src.reads.load(Ordering::Relaxed), 2);
    // Without a kiln workflow, auto runs GitHub's.
    let (_tmp, src, sha) = repo(&[(".github/workflows/ci.yml", GHA), (".kiln/review.yaml", "required: 1\n")])?;
    let only = load(&src, &sha, GithubWorkflows::Auto)?;
    assert_eq!(runs(&only), vec![(".github/workflows/ci.yml", true)]);
    assert!(only.github_run);
    Ok(())
}

#[test]
fn w02_r01_what_is_a_workflow() -> anyhow::Result<()> {
    let (_tmp, src, sha) = repo(&[
        (".github/workflows/ci.yml", GHA),
        (".github/workflows/nested/no.yml", GHA),
        (".github/workflows/notes.md", "not a workflow"),
        (".kiln/ci.yaml", KILN),
        (".kiln/review.yaml", "required: 1\n"),
        (".kiln/actions/greet/action.yml", "name: greet\nruns: { using: composite, steps: [] }\n"),
        ("ci.yml", GHA),
    ])?;
    let c = load(&src, &sha, GithubWorkflows::On)?;
    assert_eq!(runs(&c), vec![(".github/workflows/ci.yml", true), (".kiln/ci.yaml", true)]);
    let gha = c.workflows.iter().find(|l| l.path.starts_with(".github")).map(|l| l.dialect);
    assert_eq!(gha, Some(Dialect::Gha));
    Ok(())
}

#[test]
fn w02_r07_overlays_apply_and_key_the_cache() -> anyhow::Result<()> {
    let overlay = "jobs:\n  test:\n    runs-on: [k8s]\n    retry: { max: 2 }\n    steps:\n      missing: { retry: 1 }\n";
    let (_tmp, src, sha) = repo(&[(".github/workflows/ci.yml", GHA), (".kiln/overlays/ci.yaml", overlay)])?;
    let c = load(&src, &sha, GithubWorkflows::Auto)?;
    let l = c.workflows.first().ok_or_else(|| anyhow::anyhow!("no workflow"))?;
    let job = l.workflow.as_ref().and_then(|w| w.jobs.first()).ok_or_else(|| anyhow::anyhow!("no job"))?;
    assert!(job.kiln.retry.is_some(), "the overlay's retry is in the model");
    let labels = match &job.runs_on {
        Some(kiln_ci::wf::ir::RunsOn::Labels(l)) => l.iter().map(|t| t.src.clone()).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    assert_eq!(labels, vec!["k8s"], "the overlay maps runs-on");
    assert!(l.diagnostics.iter().any(|d| d.code == "KCI4010"), "a step the workflow doesn't have warns: {:?}", l.diagnostics);
    assert!(!l.has_errors());
    Ok(())
}

#[test]
fn w02_r11_a_broken_workflow_is_returned_with_its_diagnostics() -> anyhow::Result<()> {
    let (_tmp, src, sha) = repo(&[(".kiln/ci.yaml", "name: ci\non: push\njobs:\n  a:\n    steps:\n      - run: x\n        uses: y@v1\n")])?;
    let c = load(&src, &sha, GithubWorkflows::Auto)?;
    let l = c.workflows.first().ok_or_else(|| anyhow::anyhow!("no workflow"))?;
    assert!(l.has_errors());
    let d = l.diagnostics.iter().find(|d| d.code == "KCI1012").ok_or_else(|| anyhow::anyhow!("no KCI1012 in {:?}", l.diagnostics))?;
    assert_eq!(d.range.start.line, 6, "diagnostics keep their lines");
    Ok(())
}

/// W29-R27: a code workflow is the workflow its program makes, reading the commit's tree, made
/// once per commit (a second load reads what the first kept); under AD-1 / Bugbash #6,
/// `.github/workflows/*.yml` continue running alongside `.kiln/*.ts` unless turned `Off`.
#[test]
fn w29_r27_a_code_workflow_is_made_once_per_commit() -> anyhow::Result<()> {
    let ts = "import { workflow, job, step, tree } from \"@kiln/sdk\";\nconst jobs: Record<string, unknown> = {};\nfor (const line of (tree.read(\"targets.txt\") ?? \"\").split(\"\\n\").filter((l) => l !== \"\")) jobs[line] = job({ \"runs-on\": \"local\", steps: [step({ run: `make ${line}` })] });\nexport default workflow({ name: \"code\", on: \"push\", jobs });\n";
    let (_tmp, src, sha) = repo(&[(".kiln/ci.ts", ts), ("targets.txt", "linux\nmacos\n"), (".github/workflows/ci.yml", GHA)])?;
    let first = load(&src, &sha, GithubWorkflows::Auto)?;
    let code = first.workflows.iter().find(|l| l.path == ".kiln/ci.ts").ok_or_else(|| anyhow::anyhow!("no code workflow: {first:?}"))?;
    let jobs: Vec<&str> = code.workflow.as_ref().map(|w| w.jobs.iter().map(|j| j.id.as_str()).collect()).unwrap_or_default();
    assert_eq!(jobs, vec!["linux", "macos"], "{:?}", code.diagnostics);
    assert!(code.program.is_some() && code.runs && code.dialect == Dialect::Kiln);
    assert_eq!(runs(&first), vec![(".github/workflows/ci.yml", true), (".kiln/ci.ts", true)]);
    let off = load(&src, &sha, GithubWorkflows::Off)?;
    assert_eq!(runs(&off), vec![(".github/workflows/ci.yml", false), (".kiln/ci.ts", true)]);
    let again = load(&src, &sha, GithubWorkflows::Auto)?;
    assert_eq!(src.programs.load(Ordering::Relaxed), 1, "the second load reads what the first kept");
    assert_eq!(again.workflows.iter().find(|l| l.path == ".kiln/ci.ts").and_then(|l| l.workflow.as_ref()).map(|w| w.jobs.len()), Some(2));
    Ok(())
}
