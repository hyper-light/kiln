//! Pure YAML workflow synthesizer for [`DetectedPlan`] (AD-3, CI-W1-B).
//!
//! Produces valid, idiomatic `.kiln/ci.yaml` (and `.github/workflows/*.yml` when requested by
//! [`crate::scaffold`]) that round-trips cleanly through [`crate::wf::parse_workflow`] with zero
//! validation errors and zero distro-specific package-manager commands.

use super::ecosystems::sanitize_id;
use super::platform::TargetPlatform;
use super::{DetectedPlan, Subproject};

/// Target workflow dialect for [`scaffold_yaml_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaffoldDialect {
    Kiln,
    Gha,
}

/// Options controlling workflow YAML emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldOptions {
    pub name: String,
    pub branch: String,
    pub dialect: ScaffoldDialect,
    pub reusable: bool,
}

impl ScaffoldOptions {
    pub fn kiln_default(branch: &str) -> Self {
        Self {
            name: "ci".to_owned(),
            branch: if branch.is_empty() { "main".to_owned() } else { branch.to_owned() },
            dialect: ScaffoldDialect::Kiln,
            reusable: false,
        }
    }
}

/// Emits a valid, idiomatic `.kiln/ci.yaml` for `plan` (called by `scaffold.rs` and Wave 2's
/// `POST /api/ci/repos/:repo/init`).
pub fn scaffold_yaml(plan: &DetectedPlan) -> String {
    let opts = ScaffoldOptions::kiln_default(&plan.default_branch);
    scaffold_yaml_with(plan, &opts)
}

/// Emits workflow YAML for `plan` with explicit name, branch, dialect, and reusable flag.
pub fn scaffold_yaml_with(plan: &DetectedPlan, opts: &ScaffoldOptions) -> String {
    let branch = if opts.branch.is_empty() { "main" } else { opts.branch.as_str() };
    let wf_name = if opts.name.is_empty() { "ci" } else { opts.name.as_str() };
    let kiln = opts.dialect == ScaffoldDialect::Kiln;

    let mut out = String::new();
    out.push_str("# Synthesized by kiln-ci polyglot detector (AD-3)\n");
    out.push_str(&format!("name: {}\n", yaml_scalar(wf_name)));

    if opts.reusable {
        out.push_str("on:\n  workflow_call:\n    inputs:\n      target:\n        type: string\n        default: main\n");
    } else if kiln {
        out.push_str(&format!("on:\n  push:\n    branches: [{}]\n  pull_request: {{}}\n  manual: true\n", yaml_scalar(branch)));
    } else {
        out.push_str(&format!("on:\n  push:\n    branches: [{}]\n  pull_request:\n    branches: [{}]\n  workflow_dispatch:\n", yaml_scalar(branch), yaml_scalar(branch)));
    }

    out.push_str("jobs:\n");
    if plan.subprojects.is_empty() {
        let fallback_id = valid_job_id(wf_name);
        let runs_on = if kiln { "[baremetal]" } else { "ubuntu-latest" };
        let checkout = if kiln { "kiln/checkout@v1" } else { "actions/checkout@v4" };
        out.push_str(&format!(
            "  {fallback_id}:\n    runs-on: {runs_on}\n    steps:\n      - uses: {checkout}\n      - run: echo \"it runs\"\n"
        ));
        return out;
    }

    for sub in &plan.subprojects {
        emit_job(&mut out, sub, kiln);
    }
    out
}

fn emit_job(out: &mut String, sub: &Subproject, kiln: bool) {
    let job_id = valid_job_id(&sub.id);
    let darwin_only = !sub.targets.is_empty() && sub.targets.iter().all(|t| t.target.is_darwin());
    let linux_only = !sub.targets.is_empty() && sub.targets.iter().all(|t| t.target.is_linux());

    out.push_str(&format!("  {job_id}:\n"));
    out.push_str(&format!("    name: {}\n", yaml_scalar(&format!("{} ({})", sub.name, sub.tool.as_str()))));

    if kiln {
        out.push_str("    runs-on: [baremetal]\n");
        if darwin_only {
            out.push_str("    requires: [\"os == macos\", \"arch == aarch64\"]\n");
        } else if linux_only {
            out.push_str("    requires: [\"os == linux\"]\n");
        }
    } else if darwin_only {
        out.push_str("    runs-on: macos-14\n");
    } else {
        out.push_str("    runs-on: ubuntu-latest\n");
    }

    if !sub.root_dir.is_empty() {
        out.push_str(&format!("    defaults:\n      run:\n        working-directory: {}\n", yaml_scalar(&sub.root_dir)));
    }

    // Emit structured kiln/cache@v1 entries (never legacy v1 string-dir kiln/keep@v1).
    if kiln {
        let workspace_paths: Vec<&str> = sub
            .cow_volumes
            .iter()
            .map(|v| v.mount_path.as_str())
            .filter(|p| !p.starts_with('$') && !p.is_empty())
            .collect();
        if !workspace_paths.is_empty() {
            let prefix = format!("{}-{}-", sub.tool.as_str(), if sub.root_dir.is_empty() { "root".to_owned() } else { sanitize_id(&sub.root_dir) });
            out.push_str("    cache:\n");
            out.push_str(&format!("      - key: {}\n", yaml_scalar(&sub.cache_key)));
            out.push_str(&format!("        restore-keys: [{}]\n", yaml_scalar(&prefix)));
            let quoted_paths: Vec<String> = workspace_paths.iter().map(|p| yaml_scalar(p)).collect();
            out.push_str(&format!("        paths: [{}]\n", quoted_paths.join(", ")));
        }
    }

    out.push_str("    steps:\n");
    if kiln {
        out.push_str("      - uses: kiln/checkout@v1\n");
    } else {
        out.push_str("      - uses: actions/checkout@v4\n");
    }

    let preferred_spec = sub
        .targets
        .iter()
        .find(|t| t.target == TargetPlatform::LinuxAmd64)
        .or_else(|| sub.targets.iter().find(|t| t.target == TargetPlatform::LinuxArm64))
        .or_else(|| sub.targets.iter().find(|t| t.target == TargetPlatform::DarwinArm64))
        .or_else(|| sub.targets.first());

    if let Some(spec) = preferred_spec {
        for cmd in &spec.commands {
            out.push_str(&format!("      - name: {}\n", yaml_scalar(&cmd.name)));
            out.push_str(&format!("        run: {}\n", yaml_scalar(&cmd.run)));
        }
    }
}

fn valid_job_id(raw: &str) -> String {
    let s = sanitize_id(raw);
    if s.is_empty() {
        "ci".to_owned()
    } else if s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
        s
    } else {
        format!("job-{s}")
    }
}

/// Formats `s` as a YAML 1.2 scalar, double-quoting whenever any character or literal could be
/// misinterpreted by a YAML parser.
fn yaml_scalar(s: &str) -> String {
    if is_safe_plain_yaml(s) {
        s.to_owned()
    } else {
        serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
    }
}

fn is_safe_plain_yaml(s: &str) -> bool {
    if s.is_empty() || s.starts_with(' ') || s.ends_with(' ') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~") {
        return false;
    }
    if s.parse::<f64>().is_ok() {
        return false;
    }
    let first = s.chars().next();
    if first.is_some_and(|c| matches!(c, '-' | '?' | ':' | ',' | '[' | ']' | '{' | '}' | '#' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`')) {
        return false;
    }
    s.chars().all(|c| {
        c.is_ascii_graphic() || c == ' '
    }) && !s.contains(": ") && !s.contains(" #") && !s.contains(['{', '}', '[', ']', ',', '"', '\'', '\\', '\n', '\r', '\t'])
}
