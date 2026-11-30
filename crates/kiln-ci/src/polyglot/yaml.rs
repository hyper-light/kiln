//! Pure YAML workflow synthesizer for [`DetectedPlan`] (AD-3, CI-W1-B).
//!
//! Produces valid, idiomatic `.kiln/ci.yaml` (and `.github/workflows/*.yml` when requested by
//! [`crate::scaffold`]) that round-trips cleanly through [`crate::wf::parse_workflow`] with zero
//! validation errors, zero injected template expressions, and zero distro-specific
//! package-manager commands.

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
    out.push_str(&format!("name: {}\n", yaml_scalar(&neutralize_template_display(wf_name))));

    if opts.reusable {
        out.push_str("on:\n  workflow_call:\n    inputs:\n      target:\n        type: string\n        default: main\n");
    } else if kiln {
        out.push_str(&format!("on:\n  push:\n    branches: [{}]\n  pull_request: {{}}\n  manual: true\n", yaml_scalar(branch)));
    } else {
        out.push_str(&format!(
            "on:\n  push:\n    branches: [{}]\n  pull_request:\n    branches: [{}]\n  workflow_dispatch:\n",
            yaml_scalar(branch),
            yaml_scalar(branch)
        ));
    }

    out.push_str("jobs:\n");
    let runnable: Vec<&Subproject> = plan.subprojects.iter().filter(|s| !s.targets.is_empty()).collect();
    if runnable.is_empty() {
        let fallback_id = valid_job_id(wf_name);
        let runs_on = if kiln { "[baremetal]" } else { "ubuntu-latest" };
        let checkout = if kiln { "kiln/checkout@v1" } else { "actions/checkout@v4" };
        out.push_str(&format!(
            "  {fallback_id}:\n    runs-on: {runs_on}\n    steps:\n      - uses: {checkout}\n      - run: echo \"it runs\"\n"
        ));
        return out;
    }

    for sub in runnable {
        emit_job(&mut out, sub, kiln);
    }
    out
}

fn emit_job(out: &mut String, sub: &Subproject, kiln: bool) {
    let job_id = valid_job_id(&sub.id);
    let darwin_only = sub.targets.iter().all(|t| t.target.is_darwin());
    let linux_only = sub.targets.iter().all(|t| t.target.is_linux());
    let windows_only = sub.targets.iter().all(|t| t.target.is_windows());
    let single_arch = sub
        .targets
        .first()
        .map(|f| f.target.kiln_arch())
        .filter(|&a| sub.targets.iter().all(|t| t.target.kiln_arch() == a));

    let display_name = neutralize_template_display(&format!("{} ({})", sub.name, sub.tool.as_str()));
    out.push_str(&format!("  {job_id}:\n"));
    out.push_str(&format!("    name: {}\n", yaml_scalar(&display_name)));

    if kiln {
        out.push_str("    runs-on: [baremetal]\n");
        let mut reqs: Vec<String> = Vec::new();
        if darwin_only {
            reqs.push("os == macos".to_owned());
            reqs.push("arch == aarch64".to_owned());
        } else if windows_only {
            reqs.push("os == windows".to_owned());
            if let Some(arch) = single_arch {
                reqs.push(format!("arch == {arch}"));
            }
        } else if linux_only {
            reqs.push("os == linux".to_owned());
            if let Some(arch) = single_arch {
                reqs.push(format!("arch == {arch}"));
            }
        } else if let Some(arch) = single_arch {
            reqs.push(format!("arch == {arch}"));
        }
        if !reqs.is_empty() {
            let formatted: Vec<String> = reqs.iter().map(|r| serde_json::to_string(r).unwrap_or_else(|_| "\"\"".to_owned())).collect();
            out.push_str(&format!("    requires: [{}]\n", formatted.join(", ")));
        }
    } else if darwin_only {
        out.push_str("    runs-on: macos-14\n");
    } else if windows_only {
        out.push_str("    runs-on: windows-latest\n");
    } else {
        out.push_str("    runs-on: ubuntu-latest\n");
    }

    if windows_only || !sub.root_dir.is_empty() {
        out.push_str("    defaults:\n      run:\n");
        if windows_only {
            out.push_str("        shell: pwsh\n");
        }
        if !sub.root_dir.is_empty() {
            let safe_wd = escape_template_literal(&sub.root_dir);
            out.push_str(&format!("        working-directory: {}\n", yaml_scalar(&safe_wd)));
        }
    }

    // Emit structured kiln/cache@v1 entries (never legacy v1 string-dir kiln/keep@v1).
    if kiln {
        let workspace_paths: Vec<String> = sub
            .cow_volumes
            .iter()
            .map(|v| v.mount_path.as_str())
            .filter(|p| !p.starts_with('$') && !p.is_empty())
            .map(escape_template_literal)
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
        .or_else(|| sub.targets.iter().find(|t| t.target == TargetPlatform::WindowsAmd64))
        .or_else(|| sub.targets.first());

    if let Some(spec) = preferred_spec {
        for cmd in &spec.commands {
            let safe_step_name = neutralize_template_display(&cmd.name);
            out.push_str(&format!("      - name: {}\n", yaml_scalar(&safe_step_name)));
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

/// Neutralizes any `${{` sequence in untrusted display text (such as `package.json` `"name"` or
/// `.csproj` stems) iteratively so neither `${{` nor nested `$${{{` can ever survive into
/// template-evaluated display fields (`jobs.<id>.name`, `steps[*].name`).
fn neutralize_template_display(s: &str) -> String {
    let mut out = s.to_owned();
    while out.contains("${{") {
        out = out.replace("${{", "$ {");
    }
    out
}

/// Escapes any literal `${{` in a filesystem path evaluated as a workflow template
/// (`working-directory`, `cache.paths`) using a constant string literal expression
/// (`${{ '${{' }}`), preserving the exact literal path with zero variable/secret references.
pub(crate) fn escape_template_literal(s: &str) -> String {
    if !s.contains("${{") {
        return s.to_owned();
    }
    s.replace("${{", "${{ '${{' }}")
}

/// Formats `s` as a YAML 1.2 scalar, double-quoting whenever any character or YAML 1.2 core-schema
/// literal could be misinterpreted by a YAML parser.
pub(crate) fn yaml_scalar(s: &str) -> String {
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
    if matches!(
        lower.as_str(),
        "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "~" | ".inf" | "+.inf" | "-.inf" | ".nan" | "..." | "---"
    ) {
        return false;
    }
    // YAML 1.2 core-schema integers/floats (including 0x*, 0o*, 0b*).
    if lower.starts_with("0x") || lower.starts_with("0o") || lower.starts_with("0b") || s.parse::<f64>().is_ok() {
        return false;
    }
    let first = s.chars().next();
    if first.is_some_and(|c| {
        matches!(
            c,
            '-' | '?' | ':' | ',' | '[' | ']' | '{' | '}' | '#' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`' | '.' | '+'
        )
    }) {
        return false;
    }
    // Reject any `:` (trailing `:`, `: `, sexagesimal), `#`, quotes, brackets, braces, or control chars.
    s.chars().all(|c| c.is_ascii_graphic() || c == ' ')
        && !s.contains([':', '#', '{', '}', '[', ']', ',', '"', '\'', '\\', '\n', '\r', '\t'])
}
