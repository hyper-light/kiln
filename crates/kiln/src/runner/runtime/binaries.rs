//! A step's `tests:` (docs/ci.md W24-R10): the test binaries one build makes, each run when its
//! binary or what it read changed and replayed from its recorded pass when neither did. The build
//! is cargo's (`cargo test --no-run --message-format=json`); a binary's digest is its executable's
//! and what it read its package's files. The server's work ledger decides which run
//! (`/_kiln/work/v1/tests/select`) and keeps each run (`tests/record`): passes are replayed later,
//! failures never.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use kiln_ci::runner::commands::Processor;
use kiln_ci::work::key::{PathSet, Platform, Read};
use kiln_ci::work::tests::{self as test_results, Binary, Built, Context, Spec};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{End, InContainer, Leg, Reading, State};

/// Upper bound on captured stdout+stderr bytes per test binary or cargo build invocation (64 MiB).
const MAX_CAPTURED_OUTPUT: usize = 64 << 20;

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

/// Normalizes a filesystem path into forward-slash form with Windows verbatim prefixes
/// (`\\?\` / `\\?\UNC\`) stripped and trailing slashes trimmed (P2 #7).
fn normalize_path_str(path: &Path) -> String {
    let slash = path.to_string_lossy().replace('\\', "/");
    let stripped = if let Some(unc) = slash.strip_prefix("//?/UNC/").or_else(|| slash.strip_prefix("//?/unc/")) {
        format!("//{unc}")
    } else if let Some(rest) = slash.strip_prefix("//?/") {
        rest.to_owned()
    } else {
        slash
    };
    if stripped == "/" {
        stripped
    } else {
        stripped.trim_end_matches('/').to_owned()
    }
}

/// Strips `root` from `path` on a path-segment boundary (optionally ASCII case-insensitively for
/// Windows drive letters and case-insensitive paths; P2 #7).
fn strip_normalized_prefix(path: &str, root: &str, case_insensitive: bool) -> Option<String> {
    if root.is_empty() || path.len() < root.len() {
        return None;
    }
    let prefix = path.get(..root.len())?;
    let rest = path.get(root.len()..)?;
    let matches = if case_insensitive { prefix.eq_ignore_ascii_case(root) } else { prefix == root };
    if !matches {
        return None;
    }
    if rest.is_empty() {
        Some(String::new())
    } else {
        rest.strip_prefix('/').map(str::to_owned)
    }
}

/// `dir` from the workspace `wd`, canonicalized and normalized across symlinks and Windows `\\?\`
/// verbatim prefixes / case differences, as files are keyed (P2 #7).
fn root_rel(wd: &Path, dir: &str) -> String {
    if dir.is_empty() {
        return String::new();
    }
    let dir_path = Path::new(dir);
    let case_insensitive = cfg!(windows);
    if let (Ok(wd_c), Ok(dir_c)) = (wd.canonicalize(), dir_path.canonicalize()) {
        let wd_norm = normalize_path_str(&wd_c);
        let dir_norm = normalize_path_str(&dir_c);
        if let Some(rel) = strip_normalized_prefix(&dir_norm, &wd_norm, case_insensitive) {
            return rel;
        }
    }
    let wd_norm = normalize_path_str(wd);
    let dir_norm = normalize_path_str(dir_path);
    strip_normalized_prefix(&dir_norm, &wd_norm, case_insensitive).unwrap_or_default()
}

/// Every file under `dir` (including `.gitignore`d fixtures, excluding build output `target` and
/// `.git`), by normalized `/` path from `root`, with its SHA-256 digest.
fn files_of(root: &Path, dir: &Path, out: &mut PathSet) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let root_canon = root.canonicalize().ok();
    let root_norm_canon = root_canon.as_deref().map(normalize_path_str);
    let root_norm_raw = normalize_path_str(root);
    files_of_inner(root_norm_canon.as_deref(), &root_norm_raw, dir, out)
}

fn files_of_inner(root_norm_canon: Option<&str>, root_norm_raw: &str, dir: &Path, out: &mut PathSet) -> anyhow::Result<()> {
    let rel_of = |p: &Path| -> String {
        let case_insensitive = cfg!(windows);
        if let (Some(rc), Ok(pc)) = (root_norm_canon, p.canonicalize())
            && let Some(r) = strip_normalized_prefix(&normalize_path_str(&pc), rc, case_insensitive)
            && !r.is_empty()
        {
            return r;
        }
        let pn = normalize_path_str(p);
        strip_normalized_prefix(&pn, root_norm_raw, case_insensitive)
            .filter(|r| !r.is_empty())
            .unwrap_or(pn)
    };
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let (p, kind) = (e.path(), e.file_type()?);
        let name = e.file_name();
        if kind.is_dir() {
            if name != "target" && name != ".git" && name != "node_modules" {
                files_of_inner(root_norm_canon, root_norm_raw, &p, out)?;
            }
        } else if kind.is_file() {
            out.insert(rel_of(&p), Read::File(sha256_file(&p)?));
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
            out.insert(rel_of(&p), Read::File(crate::util::sha256_hex(format!("link:{target}").as_bytes())));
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

/// Result of running one direct process group (`cargo test --no-run` or one test binary) via
/// [`crate::proc::spawn_group_at`] (P2 #7).
struct BinaryRunOut {
    end: End,
    output: String,
    ms: u64,
}

fn append_capped(dst: &mut Vec<u8>, chunk: &[u8]) {
    let remain = MAX_CAPTURED_OUTPUT.saturating_sub(dst.len());
    if remain == 0 {
        return;
    }
    let take = chunk.len().min(remain);
    if let Some(slice) = chunk.get(..take) {
        dst.extend_from_slice(slice);
    }
}

/// Extracts complete lines from `buf`, dropping JSON compiler-message lines (`{"reason":...`) so
/// `cargo test --no-run --message-format=json-render-diagnostics` diagnostics stream cleanly to
/// step logs while full JSON output is retained for `test_results::built`.
fn take_filtered_log_lines(buf: &mut Vec<u8>, flush_tail: bool) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let pos = buf.iter().position(|b| *b == b'\n');
        let Some(end) = pos.or_else(|| (flush_tail && !buf.is_empty()).then_some(buf.len())) else {
            break;
        };
        let line: Vec<u8> = if pos.is_some() { buf.drain(..=end).collect() } else { std::mem::take(buf) };
        let text = String::from_utf8_lossy(&line);
        if !text.trim_start().starts_with("{\"reason\":") {
            out.extend_from_slice(&line);
        }
    }
    out
}

/// Standalone cross-OS process-group runner backed by [`crate::proc::spawn_group_at`] measuring
/// elapsed wall-clock milliseconds in Rust and capturing stdout+stderr cleanly (P2 #7).
#[cfg(test)]
async fn spawn_binary_captured(cmd: Command, timeout: Duration, cancel: &crate::rt::Shutdown) -> anyhow::Result<BinaryRunOut> {
    let started = Instant::now();
    let home = crate::rt::shard_index();
    let mut running = crate::rt::blocking(move || crate::proc::spawn_group_at(cmd, home)).await??;
    let deadline = started + timeout;
    let mut output_done = false;
    let mut end: Option<End> = None;
    let mut captured = Vec::new();
    loop {
        if output_done && end.is_some() {
            break;
        }
        if end.is_some() {
            match crate::rt::timeout(Duration::from_secs(2), running.output.recv()).await {
                Ok(Ok(c)) => append_capped(&mut captured, &c),
                Ok(Err(_)) | Err(_) => output_done = true,
            }
            continue;
        }
        enum Ev {
            Chunk(Option<Vec<u8>>),
            Exit(Option<i32>),
            Cancel,
            Timeout,
        }
        let ev = futures::select_biased! {
            c = super::recv_if(&running.output, !output_done).fuse() => Ev::Chunk(c),
            code = (&mut running.exit).fuse() => Ev::Exit(code.ok().flatten()),
            () = cancel.cancelled().fuse() => Ev::Cancel,
            () = crate::rt::sleep_until(deadline).fuse() => Ev::Timeout,
        };
        match ev {
            Ev::Chunk(Some(c)) => append_capped(&mut captured, &c),
            Ev::Chunk(None) => output_done = true,
            Ev::Exit(code) => end = Some(End::Exit(code)),
            Ev::Cancel => {
                crate::proc::terminate_group(&mut running, Duration::from_secs(5)).await;
                end = Some(End::Cancelled);
                output_done = true;
            }
            Ev::Timeout => {
                crate::proc::terminate_group(&mut running, Duration::from_secs(5)).await;
                end = Some(End::TimedOut);
                output_done = true;
            }
        }
    }
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(BinaryRunOut {
        end: end.unwrap_or(End::Exit(None)),
        output: String::from_utf8_lossy(&captured).into_owned(),
        ms,
    })
}

impl Leg {
    /// Builds a host or job-container `Command` with full leg environment merged (matching
    /// `Leg::exec`) for cross-OS direct `spawn_group_at` execution (P2 #7).
    #[allow(clippy::too_many_arguments)]
    fn build_binary_command(
        &self,
        st: &State,
        idx: u32,
        prog: &str,
        args: &[String],
        cwd: &Path,
        base_env: &BTreeMap<String, String>,
        extra_env: &[(&str, String)],
    ) -> (Command, Option<InContainer>) {
        let mut env = base_env.clone();
        for (k, v) in self.env_vars(st) {
            env.entry(k).or_insert(v);
        }
        super::gh_env(&mut env, &self.a.runtime.github_token, &self.a.runtime.facade_url);
        env.insert("KILN_LEG".into(), self.a.job_id.clone());
        let path = super::leg_path(st, env.get("PATH").map(String::as_str));
        env.insert("PATH".into(), path);
        for (k, v) in extra_env {
            env.insert((*k).to_owned(), v.clone());
        }

        if let Some((cli, j)) = st.containers.as_ref().and_then(|c| c.job.as_ref().map(|j| (c.cli.clone(), j.clone()))) {
            let mut inner = j.map.translate_env(&env);
            let mut cpath = st.path.apply(&j.path, ':');
            if let Some(d) = &st.kiln_bin {
                cpath = format!("{cpath}:{}", j.map.translate(&d.to_string_lossy()));
            }
            inner.insert("PATH".into(), cpath);
            inner.insert("HOME".into(), j.home.clone());
            for k in ["USER", "LOGNAME"] {
                if let Some(l) = &j.login {
                    inner.entry(k.to_owned()).or_insert_with(|| l.clone());
                }
            }
            let translated_args: Vec<String> = args.iter().map(|a| j.map.translate(a)).collect();
            let in_container = if j.has_sh {
                let marker = format!("{}-{idx}", self.a.job_id);
                inner.insert("KILN_STEP".into(), marker.clone());
                Some(InContainer { cli: cli.clone(), id: j.id.clone(), user: j.user.clone(), marker: format!("KILN_STEP={marker}") })
            } else {
                None
            };
            let cmd = cli.exec_command(&j.id, j.user.as_deref(), &j.map.translate(&cwd.to_string_lossy()), &inner, &j.map.translate(prog), &translated_args);
            (cmd, in_container)
        } else {
            let mut cmd = Command::new(prog);
            if let Some(login) = crate::reach::serve::login_said() {
                super::apply_host_login_env(&mut cmd, &login, &env);
            }
            cmd.args(args).current_dir(cwd).envs(&env);
            (cmd, None)
        }
    }

    /// Executes one direct process group via [`crate::proc::spawn_group_at`], measuring duration
    /// in Rust, capturing bounded stdout+stderr, and streaming output live to step logs while
    /// handling cancel/kill/stop/deadline cleanly across Windows, macOS, and Linux (P2 #7).
    async fn exec_binary_direct(
        &self,
        st: &mut State,
        idx: u32,
        mut cmd: Command,
        in_container: Option<InContainer>,
        deadline: Instant,
        filter_json_log: bool,
    ) -> anyhow::Result<BinaryRunOut> {
        let started = Instant::now();
        crate::runner::freeze::enter(&self.a.job_id, &mut cmd);
        let home = crate::rt::shard_index();
        let mut running = crate::rt::blocking(move || crate::proc::spawn_group_at(cmd, home)).await??;
        st.groups.push(running.pgid);
        if let Some(f) = crate::runner::freeze::of(&self.a.job_id) {
            f.step(&running);
        }
        let _pinned = crate::runner::cpus::Step::new(&self.a.job_id, running.pgid);

        let mut r = Reading {
            proc: Processor::new(st.allow_unsecure),
            line: Vec::new(),
            set_output: BTreeMap::new(),
            matchers: st.matchers.step(),
            failed: false,
            enospc: false,
        };
        let mut captured = Vec::new();
        let mut log_filter_buf = Vec::new();
        let mut output_done = false;
        let mut end: Option<End> = None;

        let cleanup = st.cleanup;
        let stop = st.stop.clone();
        let stopped = async {
            match &stop {
                Some(s) => s.cancelled().await,
                None => futures::future::pending().await,
            }
        }
        .fuse();
        futures::pin_mut!(stopped);

        let cancel_wait = async {
            if cleanup {
                futures::future::pending::<()>().await;
            }
            self.cancel.cancelled().await;
        }
        .fuse();
        futures::pin_mut!(cancel_wait);

        loop {
            if output_done && end.is_some() {
                break;
            }
            if end.is_some() {
                match crate::rt::timeout(Duration::from_secs(2), running.output.recv()).await {
                    Ok(Ok(c)) => {
                        append_capped(&mut captured, &c);
                        if filter_json_log {
                            log_filter_buf.extend_from_slice(&c);
                            let to_log = take_filtered_log_lines(&mut log_filter_buf, false);
                            if !to_log.is_empty() {
                                self.feed(st, idx, &mut r, &to_log).await;
                            }
                        } else {
                            self.feed(st, idx, &mut r, &c).await;
                        }
                    }
                    Ok(Err(_)) | Err(_) => output_done = true,
                }
                continue;
            }
            enum Ev {
                Chunk(Option<Vec<u8>>),
                Exit(Option<i32>),
                Kill,
                Cancel,
                Stop,
                Timeout,
            }
            let ev = futures::select_biased! {
                c = super::recv_if(&running.output, !output_done).fuse() => Ev::Chunk(c),
                code = (&mut running.exit).fuse() => Ev::Exit(code.ok().flatten()),
                () = self.kill.cancelled().fuse() => Ev::Kill,
                () = cancel_wait => Ev::Cancel,
                () = stopped => Ev::Stop,
                () = crate::rt::sleep_until(deadline).fuse() => Ev::Timeout,
            };
            match ev {
                Ev::Chunk(Some(c)) => {
                    append_capped(&mut captured, &c);
                    if filter_json_log {
                        log_filter_buf.extend_from_slice(&c);
                        let to_log = take_filtered_log_lines(&mut log_filter_buf, false);
                        if !to_log.is_empty() {
                            self.feed(st, idx, &mut r, &to_log).await;
                        }
                    } else {
                        self.feed(st, idx, &mut r, &c).await;
                    }
                }
                Ev::Chunk(None) => output_done = true,
                Ev::Exit(code) => end = Some(End::Exit(code)),
                Ev::Kill => {
                    if let Some(c) = &in_container {
                        super::signal_in(c, &mut running, &[]).await;
                    } else {
                        running.kill_group();
                    }
                    end = Some(End::Cancelled);
                }
                Ev::Cancel => {
                    if let Some(c) = &in_container {
                        super::signal_in(c, &mut running, &[("INT", super::SIGINT_GRACE), ("TERM", super::SIGTERM_GRACE)]).await;
                    } else {
                        crate::proc::terminate_group(&mut running, super::SIGINT_GRACE + super::SIGTERM_GRACE).await;
                    }
                    end = Some(End::Cancelled);
                }
                Ev::Stop => {
                    if let Some(c) = &in_container {
                        super::signal_in(c, &mut running, &[("TERM", super::BACKGROUND_GRACE)]).await;
                    } else {
                        crate::proc::terminate_group(&mut running, super::BACKGROUND_GRACE).await;
                    }
                    end = Some(End::Cancelled);
                }
                Ev::Timeout => {
                    if let Some(c) = &in_container {
                        super::signal_in(c, &mut running, &[("INT", super::SIGINT_GRACE), ("TERM", super::SIGTERM_GRACE)]).await;
                    } else {
                        crate::proc::terminate_group(&mut running, super::SIGINT_GRACE + super::SIGTERM_GRACE).await;
                    }
                    end = Some(End::TimedOut);
                }
            }
        }
        if filter_json_log && !log_filter_buf.is_empty() {
            let tail = take_filtered_log_lines(&mut log_filter_buf, true);
            if !tail.is_empty() {
                self.feed(st, idx, &mut r, &tail).await;
            }
        }
        self.partial(st, idx, &mut r).await;
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(BinaryRunOut {
            end: end.unwrap_or(End::Exit(None)),
            output: String::from_utf8_lossy(&captured).into_owned(),
            ms,
        })
    }

    /// Runs a `tests:` step (W24-R10): the build, then the binaries the ledger says to run via
    /// direct cross-OS `spawn_group_at` execution (no POSIX shell dependency; P2 #7), each run
    /// recorded; the others replayed, saying from which run and why.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn tests_step(&self, st: &mut State, idx: u32, spec: &Spec, wd: &Path, env: BTreeMap<String, String>, deadline: Instant, _shell: Option<&str>) -> anyhow::Result<super::Ran> {
        let mut cargo_args = vec!["test".to_owned(), "--no-run".to_owned(), "--message-format=json-render-diagnostics".to_owned()];
        cargo_args.extend(spec.cargo.iter().cloned());
        let (build_cmd, build_in_container) = self.build_binary_command(st, idx, "cargo", &cargo_args, wd, &env, &[]);
        let built = self.exec_binary_direct(st, idx, build_cmd, build_in_container, deadline, true).await?;
        if !matches!(built.end, End::Exit(Some(0))) {
            return Ok(super::Ran { end: built.end, outputs: BTreeMap::new(), state: Vec::new() });
        }
        let found = test_results::built(&built.output);
        // Each binary's digest, plus package files and workspace-level fixtures (including `.gitignore`d ones).
        let (root, list) = (wd.to_path_buf(), found.clone());
        let (binaries, files, shared_fixtures) = crate::rt::blocking(move || -> anyhow::Result<(Vec<Binary>, PathSet, BTreeSet<String>)> {
            let mut binaries = Vec::new();
            let mut pkg_dirs = Vec::new();
            for b in &list {
                binaries.push(Binary { package: b.package.clone(), name: b.name.clone(), args: Vec::new(), digest: Some(sha256_file(Path::new(&b.executable))?) });
                if !b.dir.is_empty() {
                    pkg_dirs.push(PathBuf::from(&b.dir));
                }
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
        // Run each selected test binary directly via `spawn_group_at` in its package folder,
        // measuring exact elapsed milliseconds in Rust and streaming stdout+stderr cleanly cross-OS (P2 #7).
        let mut ran_outputs: Vec<(usize, &Built, BinaryRunOut)> = Vec::with_capacity(to_run.len());
        let mut overall_end = End::Exit(Some(0));
        for (i, b, why) in &to_run {
            self.note(idx, &format!("tests: running {}/{}: {why}", b.package, b.name)).await;
            let pkg_dir = if b.dir.is_empty() { wd.to_path_buf() } else { PathBuf::from(&b.dir) };
            let extra_env = [("CARGO_MANIFEST_DIR", pkg_dir.to_string_lossy().into_owned())];
            let (cmd, in_container) = self.build_binary_command(st, idx, &b.executable, &[], &pkg_dir, &env, &extra_env);
            let out = self.exec_binary_direct(st, idx, cmd, in_container, deadline, false).await?;
            let aborted = !matches!(out.end, End::Exit(_));
            if aborted {
                overall_end = out.end;
                ran_outputs.push((*i, *b, out));
                break;
            }
            ran_outputs.push((*i, *b, out));
        }

        let mut all_passed = true;
        let can_record = ledger_allowed && st.masks_added.len() == masks_before;
        for (i, b, out) in &ran_outputs {
            let End::Exit(exit) = out.end else {
                all_passed = false;
                continue;
            };
            let r = test_results::Ran { exit, cases: test_results::libtest(&out.output), ms: out.ms };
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
        let end = match overall_end {
            End::Exit(_) if all_passed => End::Exit(Some(0)),
            End::Exit(_) => End::Exit(Some(1)),
            other => other,
        };
        Ok(super::Ran { end, outputs: BTreeMap::new(), state: Vec::new() })
    }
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

    /// P2 #7: `root_rel` and path normalization canonicalize symlinked workspaces and strip
    /// Windows `\\?\` / `\\?\UNC\` verbatim prefixes + case differences on segment boundaries.
    #[test]
    fn ad2_binaries_root_rel_canonicalizes_and_normalizes_windows_verbatim_and_case() -> anyhow::Result<()> {
        // Pure normalization + prefix stripping (tested cross-OS for Windows verbatim & case rules).
        assert_eq!(normalize_path_str(Path::new(r"\\?\C:\Work\Repo\crates\Foo\")), "C:/Work/Repo/crates/Foo");
        assert_eq!(normalize_path_str(Path::new(r"\\?\UNC\srv\share\ws\pkg")), "//srv/share/ws/pkg");
        assert_eq!(
            strip_normalized_prefix("C:/Work/Repo/crates/Foo", "c:/work/repo", true),
            Some("crates/Foo".into()),
            "case-insensitive Windows prefix match must preserve relative path casing"
        );
        assert_eq!(strip_normalized_prefix("C:/Work/Repo2/crates/Foo", "C:/Work/Repo", true), None, "must check path boundary");
        assert_eq!(strip_normalized_prefix("C:/Work/Repo", "c:/work/repo", true), Some(String::new()));

        // Real filesystem canonicalization (symlink alias -> canonical target).
        let dir = tempfile::tempdir()?;
        let real_ws = dir.path().join("real_ws");
        std::fs::create_dir_all(real_ws.join("crates/pkg"))?;
        #[cfg(unix)]
        {
            let link_ws = dir.path().join("link_ws");
            std::os::unix::fs::symlink(&real_ws, &link_ws)?;
            assert_eq!(root_rel(&link_ws, &real_ws.join("crates/pkg").to_string_lossy()), "crates/pkg");
            assert_eq!(root_rel(&real_ws, &link_ws.join("crates/pkg").to_string_lossy()), "crates/pkg");
        }
        assert_eq!(root_rel(&real_ws, &real_ws.join("crates/pkg").to_string_lossy()), "crates/pkg");
        assert_eq!(root_rel(&real_ws, ""), "");
        Ok(())
    }

    /// P2 #7: Direct `spawn_group_at` execution measures duration in Rust, captures stdout+stderr,
    /// returns exact exit codes, and filters cargo JSON lines without POSIX shell wrappers.
    #[test]
    fn ad2_binaries_direct_spawn_group_captures_output_timing_and_exit_cross_os() -> anyhow::Result<()> {
        let mut buf = b"{\"reason\":\"compiler-artifact\"}\nwarning: unused var\n{\"reason\":\"build-finished\"}\n".to_vec();
        let filtered = take_filtered_log_lines(&mut buf, true);
        assert_eq!(String::from_utf8_lossy(&filtered), "warning: unused var\n");

        crate::rt::block_on(async {
            let cancel = crate::rt::Shutdown::new();
            let mut ok_cmd = if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.args(["/C", "echo test a ... ok& echo stderr_line 1>&2"]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", "printf 'test a ... ok\\n'; printf 'stderr_line\\n' >&2"]);
                c
            };
            ok_cmd.env("KILN_TEST_BIN_MARKER", "1");
            let res_ok = spawn_binary_captured(ok_cmd, Duration::from_secs(15), &cancel).await?;
            assert!(matches!(res_ok.end, End::Exit(Some(0))), "expected exit 0, got {:?}", res_ok.end);
            assert!(res_ok.output.contains("test a ... ok"), "captured stdout: {}", res_ok.output);
            assert!(res_ok.output.contains("stderr_line"), "captured stderr: {}", res_ok.output);
            assert_eq!(test_results::libtest(&res_ok.output).get("a"), Some(&test_results::Case::Passed));

            let fail_cmd = if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.args(["/C", "exit /B 7"]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", "exit 7"]);
                c
            };
            let res_fail = spawn_binary_captured(fail_cmd, Duration::from_secs(15), &cancel).await?;
            assert!(matches!(res_fail.end, End::Exit(Some(7))), "expected exit 7, got {:?}", res_fail.end);
            Ok(())
        })
    }
}
