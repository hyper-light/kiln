//! A step's `tests:` (docs/ci.md W24-R10): the test binaries one build makes, each run when its
//! binary or what it read changed and replayed from its recorded pass when neither did. The build
//! is cargo's (`cargo test --no-run --message-format=json`); a binary's digest is its executable's
//! and what it read its package's files. The server's work ledger decides which run
//! (`/_kiln/work/v1/tests/select`) and keeps each run (`tests/record`): passes are replayed later,
//! failures never.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kiln_ci::work::key::{PathSet, Platform, Read};
use kiln_ci::work::tests::{self as test_results, Binary, Built, Context, Spec};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{End, Leg, Run, State};

/// A file's SHA-256, in hex.
fn sha256_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(buf.get(..n).unwrap_or_default());
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Every file under `dir` (including `.gitignore`d fixtures, excluding build output `target` and
/// `.git`), by normalized `/` path from `root`, with its SHA-256 digest.
fn files_of(root: &Path, dir: &Path, out: &mut PathSet) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let (p, kind) = (e.path(), e.file_type()?);
        let name = e.file_name();
        if kind.is_dir() {
            if name != "target" && name != ".git" && name != "node_modules" {
                files_of(root, &p, out)?;
            }
        } else if kind.is_file() {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            out.insert(rel, Read::File(sha256_file(&p)?));
        } else if kind.is_symlink() {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            let target = std::fs::read_link(&p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
            out.insert(rel, Read::File(crate::util::sha256_hex(format!("link:{target}").as_bytes())));
        }
    }
    Ok(())
}

/// Captures deterministic test-relevant environment variables for `Context.env` (AD-2): drops
/// per-run tokens/ephemeral runner paths (`key::per_run`, tokens, `RUNNER_*`, `GITHUB_*`, `PATH`)
/// while retaining `RUST_*`, `CARGO_*`, `PROPTEST_*`, and user/step env vars so changing test env
/// invalidates replayed test binaries cleanly.
pub(crate) fn capture_test_env(env: &BTreeMap<String, String>, wd: &Path) -> BTreeMap<String, String> {
    let ws = wd.to_string_lossy();
    let mut out = BTreeMap::new();
    for (k, v) in env {
        if kiln_ci::work::key::per_run(k)
            || k.starts_with("ACTIONS_")
            || k.starts_with("RUNNER_")
            || k.starts_with("GITHUB_")
            || k.starts_with("KILN_RUNTIME")
            || matches!(k.as_str(), "PATH" | "PWD" | "OLDPWD" | "SHLVL" | "_" | "TMPDIR" | "TEMP" | "TMP" | "HOME" | "USER" | "LOGNAME" | "SHELL")
        {
            continue;
        }
        let normalized = if !ws.is_empty() { v.replace(ws.as_ref(), "/ws") } else { v.clone() };
        out.insert(k.clone(), normalized);
    }
    out
}

/// Checks captured test environment against the leg's [`kiln_ci::runner::mask::Masker`] (matching
/// `memo_secret_in`, W24-R05 / AD-2 Blocker #12) and replaces Kiln's own ephemeral bearer tokens
/// (`own_tokens: &[(token, placeholder)]`) with stable placeholders (matching `memo_key`) BEFORE
/// returning so live bearer tokens and user secrets NEVER leak into `tests/{select,record}` payloads
/// or bust cache keys.
pub(crate) fn capture_test_env_checked(
    env: &BTreeMap<String, String>,
    wd: &Path,
    masker: &kiln_ci::runner::mask::Masker,
    own_tokens: &[(&str, &str)],
) -> Result<BTreeMap<String, String>, String> {
    let mut captured = capture_test_env(env, wd);
    for (k, v) in &mut captured {
        let redacted = own_tokens
            .iter()
            .filter(|(tok, _)| !tok.is_empty())
            .fold(v.clone(), |acc, (tok, placeholder)| acc.replace(tok, placeholder));
        if masker.mask(&redacted) != redacted {
            return Err(k.clone());
        }
        *v = redacted;
    }
    Ok(captured)
}

/// Workspace-level fixture files and folders that test binaries across packages may read.
const WORKSPACE_FIXTURE_FILES: &[&str] = &["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "rust-toolchain"];
const WORKSPACE_FIXTURE_DIRS: &[&str] = &["fixtures", "testdata", "tests"];

/// Captures package files + workspace-level fixtures (including `.gitignore`d fixtures) for test
/// selection and recording (AD-2).
pub(crate) fn capture_test_fixtures(root: &Path, package_dirs: &[PathBuf]) -> anyhow::Result<(PathSet, BTreeSet<String>)> {
    let mut files = PathSet::new();
    let mut shared_keys = BTreeSet::new();

    for name in WORKSPACE_FIXTURE_FILES {
        let p = root.join(name);
        if p.is_file() {
            let rel = (*name).to_owned();
            files.insert(rel.clone(), Read::File(sha256_file(&p)?));
            shared_keys.insert(rel);
        }
    }
    for dir_name in WORKSPACE_FIXTURE_DIRS {
        let dir = root.join(dir_name);
        if dir.is_dir() {
            let mut sub = PathSet::new();
            files_of(root, &dir, &mut sub)?;
            for (k, v) in sub {
                shared_keys.insert(k.clone());
                files.insert(k, v);
            }
        }
    }
    for pkg in package_dirs {
        files_of(root, pkg, &mut files)?;
    }
    Ok((files, shared_keys))
}

/// A shell word, quoted.
fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl Leg {
    /// Runs a `tests:` step (W24-R10): the build, then the binaries the ledger says to run, each
    /// run recorded; the others replayed, saying from which run and why.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn tests_step(&self, st: &mut State, idx: u32, spec: &Spec, wd: &Path, env: BTreeMap<String, String>, deadline: Instant, shell: Option<&str>) -> anyhow::Result<super::Ran> {
        let temp = env.get("RUNNER_TEMP").map_or_else(std::env::temp_dir, PathBuf::from).join(format!("kiln-tests-{}", crate::util::new_id()));
        std::fs::create_dir_all(&temp)?;
        let messages = temp.join("build.json");
        let args: Vec<String> = spec.cargo.iter().map(|a| quoted(a)).collect();
        let build = format!("cargo test --no-run --message-format=json-render-diagnostics {} > {}", args.join(" "), quoted(&messages.to_string_lossy()));
        let built = self.exec(st, idx, Run::Script { script: &build, shell }, wd, env.clone(), deadline).await?;
        if !matches!(built.end, End::Exit(Some(0))) {
            return Ok(built);
        }
        let found = test_results::built(&std::fs::read_to_string(&messages).unwrap_or_default());
        // Each binary's digest, plus package files and workspace-level fixtures (including `.gitignore`d ones).
        let (root, list) = (wd.to_path_buf(), found.clone());
        let (binaries, files, shared_fixtures) = crate::rt::blocking(move || -> anyhow::Result<(Vec<Binary>, PathSet, BTreeSet<String>)> {
            let mut binaries = Vec::new();
            let mut pkg_dirs = Vec::new();
            for b in &list {
                binaries.push(Binary { package: b.package.clone(), name: b.name.clone(), args: Vec::new(), digest: Some(sha256_file(Path::new(&b.executable))?) });
                pkg_dirs.push(PathBuf::from(&b.dir));
            }
            let (files, shared) = capture_test_fixtures(&root, &pkg_dirs)?;
            Ok((binaries, files, shared))
        })
        .await??;
        let rt = &self.a.runtime;
        let mut own_tokens: Vec<(&str, &str)> = vec![
            (rt.github_token.as_str(), "${github.token}"),
            (rt.runtime_token.as_str(), "${runtime.token}"),
        ];
        if let Some(id_tok) = rt.id_token_request_token.as_deref() {
            own_tokens.push((id_tok, "${id_token.request_token}"));
        }
        let masks_before = st.masks_added.len();
        let (context, ledger_allowed) = match capture_test_env_checked(&env, wd, &st.masker, &own_tokens) {
            Ok(safe_env) => (
                Some(Context {
                    env: safe_env,
                    platform: Platform { os: std::env::consts::OS.to_owned(), arch: std::env::consts::ARCH.to_owned(), ..Platform::default() },
                    trust: String::new(),
                }),
                true,
            ),
            Err(var) => {
                self.note(idx, &format!("tests: env `{var}` carries a secret; running all test binaries directly without ledger replay or recording (W24-R05)")).await;
                (None, false)
            }
        };
        let mut to_run: Vec<(usize, &Built, String)> = Vec::new();
        if let Some(context) = &context {
            let (status, v) = self.work_post("tests/select", &json!({ "binaries": binaries, "context": context, "files": files }), Duration::from_secs(60)).await?;
            anyhow::ensure!(status == 200, "the server couldn't say which test binaries run ({status}): {v}");
            let choices: Vec<Value> = v.get("binaries").and_then(Value::as_array).cloned().unwrap_or_default();
            let runs = |b: &Built| choices.iter().find(|c| c.get("package").and_then(Value::as_str) == Some(b.package.as_str()) && c.get("name").and_then(Value::as_str) == Some(b.name.as_str()));
            let text = |c: Option<&Value>, k: &str| c.and_then(|c| c.get(k)).and_then(Value::as_str).unwrap_or_default().to_owned();
            for (i, b) in found.iter().enumerate() {
                let c = runs(b);
                if c.and_then(|c| c.get("run")).and_then(Value::as_bool).unwrap_or(true) {
                    to_run.push((i, b, text(c, "why")));
                } else {
                    let from = c.and_then(|c| c.get("from"));
                    let number = from.and_then(|f| f.get("number")).and_then(Value::as_i64).map_or_else(|| text(from, "run"), |n| format!("#{n}"));
                    let passed = from.and_then(|f| f.pointer("/ran/cases")).and_then(Value::as_object).map_or(0, |m| m.values().filter(|x| x.as_str() == Some("passed")).count());
                    self.note(idx, &format!("tests: {}/{} replayed from run {number}, {passed} passed: {}", b.package, b.name, text(c, "why"))).await;
                }
            }
        } else {
            for (i, b) in found.iter().enumerate() {
                to_run.push((i, b, "step receives a secret (W24-R05)".into()));
            }
        }
        if to_run.is_empty() {
            self.note(idx, "tests: every test binary replayed; none ran").await;
            return Ok(super::Ran { end: End::Exit(Some(0)), outputs: BTreeMap::new(), state: Vec::new() });
        }
        // Each binary to run in its package's folder, as cargo runs it, its output kept to read.
        let mut script = String::new();
        for (i, b, why) in &to_run {
            script.push_str(&format!("echo {}\n", quoted(&format!("tests: running {}/{}: {why}", b.package, b.name))));
            let (out, rc, secs) = (temp.join(format!("out.{i}")), temp.join(format!("rc.{i}")), temp.join(format!("s.{i}")));
            // How long each took, in seconds, for the timing that balances shards (W16-R06).
            script.push_str(&format!(
                "t0=$(date +%s); {{ cd {} && CARGO_MANIFEST_DIR={} {}; echo $? > {}; }} 2>&1 | tee {}; echo $(( $(date +%s) - t0 )) > {}\n",
                quoted(&b.dir),
                quoted(&b.dir),
                quoted(&b.executable),
                quoted(&rc.to_string_lossy()),
                quoted(&out.to_string_lossy()),
                quoted(&secs.to_string_lossy())
            ));
        }
        let ran = self.exec(st, idx, Run::Script { script: &script, shell }, wd, env, deadline).await?;
        let mut all_passed = true;
        let can_record = ledger_allowed && st.masks_added.len() == masks_before;
        for (i, b, _) in &to_run {
            let out = std::fs::read_to_string(temp.join(format!("out.{i}"))).unwrap_or_default();
            let exit = std::fs::read_to_string(temp.join(format!("rc.{i}"))).ok().and_then(|s| s.trim().parse::<i32>().ok());
            let ms = std::fs::read_to_string(temp.join(format!("s.{i}"))).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0).saturating_mul(1000);
            let r = test_results::Ran { exit, cases: test_results::libtest(&out), ms };
            all_passed &= r.passed();
            if !can_record {
                continue;
            }
            let Some(context) = &context else { continue };
            let Some(binary) = binaries.get(*i).cloned() else { continue };
            let rel = root_rel(wd, &b.dir);
            let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
            let reads: PathSet = files
                .iter()
                .filter(|(p, _)| p.starts_with(&prefix) || shared_fixtures.contains(*p))
                .map(|(p, r)| (p.clone(), r.clone()))
                .collect();
            match self.work_post("tests/record", &json!({ "binary": binary, "context": context, "reads": reads, "ran": r }), Duration::from_secs(60)).await {
                Ok((201, _)) => {}
                Ok((s, v)) => self.note(idx, &format!("tests: {}/{} not recorded ({s}): {v}", b.package, b.name)).await,
                Err(e) => self.note(idx, &format!("tests: {}/{} not recorded: {e:#}", b.package, b.name)).await,
            }
        }
        let _ = std::fs::remove_dir_all(&temp);
        let end = match ran.end {
            End::Exit(_) if all_passed => End::Exit(Some(0)),
            End::Exit(Some(0)) => End::Exit(Some(1)),
            other => other,
        };
        Ok(super::Ran { end, ..ran })
    }
}

/// `dir` from the workspace `wd`, as files are keyed.
fn root_rel(wd: &Path, dir: &str) -> String {
    Path::new(dir).strip_prefix(wd).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AD-2: `binaries.rs` captures deterministic test env vars (filtering per-run tokens) and
    /// captures both package-level and workspace-level fixtures (including `.gitignore`d ones).
    #[test]
    fn ad2_binaries_captures_test_env_and_workspace_fixtures() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = dir.path();
        std::fs::create_dir_all(ws.join("crates/pkg/src"))?;
        std::fs::create_dir_all(ws.join("fixtures"))?;
        std::fs::write(ws.join("Cargo.lock"), "lock-v1")?;
        std::fs::write(ws.join("fixtures/data.json"), "{\"v\":1}")?;
        std::fs::write(ws.join("crates/pkg/src/lib.rs"), "pub fn x() {}")?;
        std::fs::write(ws.join("crates/pkg/.generated.fixture"), "gen-1")?;

        let mut env = BTreeMap::new();
        env.insert("RUST_TEST_THREADS".into(), "4".into());
        env.insert("CUSTOM_FEATURE".into(), format!("{}/fixtures", ws.display()));
        env.insert("ACTIONS_RUNTIME_TOKEN".into(), "secret-token".into());
        env.insert("GITHUB_RUN_ID".into(), "9999".into());
        env.insert("RUNNER_TEMP".into(), "/tmp/x".into());
        let captured_env = capture_test_env(&env, ws);
        assert_eq!(captured_env.get("RUST_TEST_THREADS").map(String::as_str), Some("4"));
        assert_eq!(captured_env.get("CUSTOM_FEATURE").map(String::as_str), Some("/ws/fixtures"));
        assert!(!captured_env.contains_key("ACTIONS_RUNTIME_TOKEN"));
        assert!(!captured_env.contains_key("RUNNER_TEMP"));

        let (files, shared) = capture_test_fixtures(ws, &[ws.join("crates/pkg")])?;
        assert!(shared.contains("Cargo.lock"));
        assert!(shared.contains("fixtures/data.json"));
        assert!(files.contains_key("crates/pkg/.generated.fixture"));
        assert!(files.contains_key("crates/pkg/src/lib.rs"));
        Ok(())
    }

    /// AD-2 Blocker #12 & Round-2 Blocker #3: Plaintext secrets registered with the leg's `Masker`
    /// MUST NEVER be sent to `tests/{select,record}` payloads (W24-R05), AND Kiln's own bearer tokens
    /// (`github_token`, `runtime_token`, `id_token_request_token`) MUST be redacted to stable
    /// placeholders inside returned `captured` env values (never emitted in plaintext).
    #[test]
    fn ad2_binaries_rejects_plaintext_secrets_in_test_env() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let gh_tok = "ghs_live_github_token_12345";
        let rt_tok = "kiln-rt-tok";
        let masker = kiln_ci::runner::mask::Masker::new(&["super-secret-prod-key", gh_tok, rt_tok]);
        let own_tokens = [(gh_tok, "${github.token}"), (rt_tok, "${runtime.token}")];

        let mut safe_env = BTreeMap::new();
        safe_env.insert("RUST_TEST_THREADS".into(), "4".into());
        safe_env.insert("ACTIONS_RUNTIME_TOKEN".into(), rt_tok.into());
        safe_env.insert("GH_TOKEN".into(), gh_tok.into());
        safe_env.insert("CUSTOM_AUTH".into(), format!("Bearer {rt_tok}"));
        let ok = capture_test_env_checked(&safe_env, dir.path(), &masker, &own_tokens).map_err(anyhow::Error::msg)?;
        assert_eq!(ok.get("RUST_TEST_THREADS").map(String::as_str), Some("4"));
        assert!(!ok.contains_key("ACTIONS_RUNTIME_TOKEN"));
        assert_eq!(ok.get("GH_TOKEN").map(String::as_str), Some("${github.token}"), "live github_token must be redacted to stable placeholder");
        assert_eq!(ok.get("CUSTOM_AUTH").map(String::as_str), Some("Bearer ${runtime.token}"), "live runtime_token must be redacted to stable placeholder");
        assert!(!ok.values().any(|v| v.contains(gh_tok) || v.contains(rt_tok)), "no live bearer token may appear in plaintext");

        let mut leaky_env = safe_env;
        leaky_env.insert("STRIPE_API_KEY".into(), "prefix-super-secret-prod-key-suffix".into());
        let err = capture_test_env_checked(&leaky_env, dir.path(), &masker, &own_tokens);
        assert_eq!(err, Err("STRIPE_API_KEY".into()), "secret-bearing env var must block ledger payload emission");
        Ok(())
    }
}
