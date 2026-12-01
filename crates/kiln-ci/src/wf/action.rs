//! Action metadata (`action.yml`, docs/ci.md W02-R10), GitHub's keys plus kiln actions' `secrets`,
//! `requires` and `permissions`. Unknown keys are warnings, as GitHub tolerates them; so is a
//! secret the action reads without declaring it (`KCI4041`), which inside it is nothing.

use std::collections::BTreeSet;

use super::diag::{Diag, Severity};
use super::front::Fe;
use super::ir::{Action, ActionInput, ActionOutput, ActionRuns, Step, Tpl};
use super::keys;
use super::yaml::{Node, Scalar};
use crate::expr::Dialect;

pub(crate) fn parse(root: &Node, diags: &mut Vec<Diag>) -> Action {
    let mut local = Vec::new();
    let a = {
        let mut fe = Fe { dialect: Dialect::Kiln, overlay: false, diags: &mut local };
        read(&mut fe, root)
    };
    for mut d in local {
        if d.code == "KCI1010" || d.code == "KCI5002" {
            d.severity = Severity::Warning;
        }
        diags.push(d);
    }
    undeclared(&a, diags);
    a
}

/// `KCI4041`, a warning: a secret the action reads without declaring it. Inside an action only
/// what it declares is there (W09-R07), so the read gets nothing.
fn undeclared(a: &Action, diags: &mut Vec<Diag>) {
    let declared: BTreeSet<String> = a.secrets.iter().map(|d| d.name.to_ascii_uppercase()).chain(["GITHUB_TOKEN".to_owned()]).collect();
    let mut found: Vec<(String, &Tpl)> = Vec::new();
    a.runs.env.iter().for_each(|(k, t)| found.push((format!("runs.env.{k}"), t)));
    a.runs.args.iter().for_each(|t| found.push(("runs.args".into(), t)));
    for (i, s) in a.runs.steps.iter().enumerate() {
        step_templates(s, &format!("runs.steps[{i}]"), &mut found);
    }
    for (path, t) in found {
        let mut used = crate::secrets::Used::default();
        used.add(&t.src);
        for n in used.names.iter().filter(|n| !declared.contains(n.as_str())) {
            diags.push(Diag::warning("KCI4041", format!("this action reads the secret `{n}` without declaring it: add it under `secrets:`, or it gets nothing"), t.range).at(path.as_str()));
        }
    }
}

/// Every template of a step (its parallel ones too), each with where it is.
fn step_templates<'a>(s: &'a Step, at: &str, out: &mut Vec<(String, &'a Tpl)>) {
    for t in s.run.iter().chain(&s.cond).chain(&s.name).chain(&s.working_directory).chain(&s.shell) {
        out.push((at.to_owned(), t));
    }
    s.env.iter().for_each(|(k, t)| out.push((format!("{at}.env.{k}"), t)));
    for (k, v) in &s.with {
        v.templates(&format!("{at}.with.{k}"), out);
    }
    for (i, p) in s.parallel.iter().enumerate() {
        step_templates(p, &format!("{at}.parallel[{i}]"), out);
    }
}

/// `true`, `false`, or the strings GitHub also accepts for them.
fn lenient_bool(n: &Node) -> bool {
    match n.as_scalar() {
        Some(Scalar::Bool(b)) => *b,
        Some(Scalar::Str(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn read(fe: &mut Fe<'_>, root: &Node) -> Action {
    let mut a = Action::default();
    let mut has_runs = false;
    for (k, v, _) in fe.entries(root, keys::ACTION, "") {
        match k.as_str() {
            "name" => a.name = v.text(),
            "description" => a.description = v.text(),
            "author" => a.author = v.text(),
            "branding" => a.branding = Some(fe.yval(v)),
            "inputs" => {
                if let Some(map) = v.as_map() {
                    for (ik, iv) in map {
                        let name = ik.text().unwrap_or_default();
                        let mut i = ActionInput { name: name.clone(), ..ActionInput::default() };
                        if !iv.is_null() {
                            for (key, x, _) in fe.entries(iv, keys::ACTION_INPUT, &format!("inputs.{name}")) {
                                match key.as_str() {
                                    "description" => i.description = x.text(),
                                    "required" => i.required = lenient_bool(x),
                                    "default" => i.default = fe.tpl(x, &format!("inputs.{name}.default")),
                                    "deprecationMessage" => i.deprecation_message = x.text(),
                                    _ => {}
                                }
                            }
                        }
                        a.inputs.push(i);
                    }
                }
            }
            "outputs" => {
                if let Some(map) = v.as_map() {
                    for (ok, ov) in map {
                        let name = ok.text().unwrap_or_default();
                        let mut o = ActionOutput { name: name.clone(), ..ActionOutput::default() };
                        if !ov.is_null() {
                            for (key, x, _) in fe.entries(ov, keys::ACTION_OUTPUT, &format!("outputs.{name}")) {
                                match key.as_str() {
                                    "description" => o.description = x.text(),
                                    "value" => o.value = fe.tpl(x, &format!("outputs.{name}.value")),
                                    _ => {}
                                }
                            }
                        }
                        a.outputs.push(o);
                    }
                }
            }
            "runs" => {
                has_runs = true;
                a.runs = runs(fe, v);
            }
            "secrets" => {
                if let Some(map) = v.as_map() {
                    for (sk, sv) in map {
                        a.secrets.push(super::ir::SecretDecl { name: sk.text().unwrap_or_default(), description: sv.get("description").and_then(Node::text), required: sv.get("required").is_some_and(lenient_bool) });
                    }
                }
            }
            "requires" => a.requires = fe.str_list(v, "requires"),
            "permissions" => a.permissions = Some(super::ir::Permissions::Scopes(v.as_map().map(|m| m.iter().map(|(k, x)| (k.text().unwrap_or_default(), x.text().unwrap_or_default())).collect()).unwrap_or_default())),
            _ => {}
        }
    }
    if !has_runs {
        fe.diags.push(Diag::error("KCI1014", "an action needs `runs`", root.range).at("runs"));
    }
    a
}

/// A microVM action's `runs.resources` (W29-R29): `cpus`, a whole number of vCPUs from 1 to 32,
/// and `memory`, a size (`2g`, `512Mi`) of at least 128 MiB.
fn vm_resources(fe: &mut Fe<'_>, n: &Node, at: &str) -> (Option<u32>, Option<u64>) {
    let Some(map) = n.as_map() else {
        fe.diags.push(Diag::error("KCI1011", format!("`{at}` must be a mapping of `cpus` and `memory`"), n.range).at(at));
        return (None, None);
    };
    let (mut cpus, mut memory) = (None, None);
    for (k, v) in map {
        let key = k.text().unwrap_or_default();
        let here = format!("{at}.{key}");
        match key.as_str() {
            "cpus" => match v.text().and_then(|t| t.parse::<u32>().ok()).filter(|c| (1..=32).contains(c)) {
                Some(c) => cpus = Some(c),
                None => fe.diags.push(Diag::error("KCI1011", format!("`{here}` is a whole number of vCPUs, from 1 to 32"), v.range).at(&here)),
            },
            "memory" => match v.text().as_deref().and_then(crate::sched::needs::size).filter(|b| *b >= 128 << 20) {
                Some(b) => memory = Some(b),
                None => fe.diags.push(Diag::error("KCI1011", format!("`{here}` is a size of at least 128 MiB, as `2g` or `512Mi`"), v.range).at(&here)),
            },
            _ => fe.diags.push(Diag::error("KCI1010", format!("unknown key `{key}`: `{at}` takes `cpus` and `memory`"), k.range).at(&here)),
        }
    }
    (cpus, memory)
}

/// Validates `runs.agentfile` (W29-R30) as a safe relative file path inside the action directory:
/// rejects empty paths, NUL or control characters, leading `/` or `\`, drive prefixes / `:`,
/// trailing directory separators, empty segments, and `..` traversal components.
pub fn validate_agentfile_path(raw: &str) -> Result<&str, &'static str> {
    if raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err("must not contain NUL or control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("must be a non-empty relative path inside the action directory");
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("must be a relative path inside the action directory (cannot start with `/` or `\\`)");
    }
    if trimmed.contains(':') {
        return Err("must not contain `:` or drive prefixes");
    }
    if trimmed.ends_with('/') || trimmed.ends_with('\\') {
        return Err("must name a file inside the action directory, not a directory");
    }
    let mut normal_segments = 0usize;
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() {
            return Err("must not contain empty path segments");
        }
        if seg == ".." {
            return Err("must not contain `..` path traversal components");
        }
        if seg != "." {
            normal_segments += 1;
        }
    }
    if normal_segments == 0 {
        return Err("must name a file inside the action directory");
    }
    if std::path::Path::new(trimmed).components().any(|c| {
        matches!(
            c,
            std::path::Component::Prefix(_) | std::path::Component::RootDir | std::path::Component::ParentDir
        )
    }) {
        return Err("must be a relative path inside the action directory without `..` components");
    }
    Ok(trimmed)
}

fn runs(fe: &mut Fe<'_>, n: &Node) -> ActionRuns {
    let mut r = ActionRuns::default();
    let mut steps_node = None;
    let mut agentfile_seen = false;
    for (k, v, _) in fe.entries(n, keys::ACTION_RUNS, "runs") {
        let at = format!("runs.{k}");
        match k.as_str() {
            "using" => r.using = v.text().unwrap_or_default(),
            "main" => r.main = v.text(),
            "pre" => r.pre = v.text(),
            "post" => r.post = v.text(),
            "pre-if" => r.pre_if = fe.tpl(v, &at),
            "post-if" => r.post_if = fe.tpl(v, &at),
            "image" => r.image = v.text(),
            "entrypoint" => r.entrypoint = v.text(),
            "pre-entrypoint" => r.pre_entrypoint = v.text(),
            "post-entrypoint" => r.post_entrypoint = v.text(),
            "args" => r.args = v.as_seq().map(|s| s.iter().filter_map(|x| fe.tpl(x, &at)).collect()).unwrap_or_default(),
            "env" => r.env = fe.str_map(v, &at),
            "steps" => steps_node = Some(v),
            "agentfile" => {
                agentfile_seen = true;
                match v.text() {
                    Some(raw) => match validate_agentfile_path(&raw) {
                        Ok(rel) => r.agentfile = Some(rel.to_owned()),
                        Err(why) => fe.diags.push(Diag::error("KCI1011", format!("`runs.agentfile` {why}"), v.range).at(&at)),
                    },
                    None => fe.diags.push(Diag::error("KCI1011", "`runs.agentfile` must be a relative path string inside the action directory", v.range).at(&at)),
                }
            }
            "resources" => (r.cpus, r.memory) = vm_resources(fe, v, &at),
            "egress" => r.egress = fe.str_list(v, &at),
            _ => {}
        }
    }
    // `resources` and `egress` are a microVM's (W29-R29, R30): no other kind of action has them.
    if !matches!(r.using.as_str(), "firecracker" | "shards") {
        for (key, set) in [("resources", r.cpus.is_some() || r.memory.is_some()), ("egress", !r.egress.is_empty())] {
            if set {
                fe.diags.push(Diag::error("KCI1010", format!("`runs.{key}` is for kiln's microVM actions (`firecracker`, `shards`), not a `{}` one", r.using), n.range).at(format!("runs.{key}")));
            }
        }
    }
    if r.using != "shards" && agentfile_seen {
        fe.diags.push(Diag::error("KCI1010", format!("`runs.agentfile` is for kiln's `shards` actions, not a `{}` one", r.using), n.range).at("runs.agentfile"));
    }
    match r.using.as_str() {
        "node12" | "node16" | "node20" | "node24" => {
            if r.main.is_none() {
                fe.diags.push(Diag::error("KCI1014", format!("a `{}` action needs `runs.main`", r.using), n.range).at("runs.main"));
            }
        }
        "docker" => {
            if r.image.is_none() {
                fe.diags.push(Diag::error("KCI1014", "a docker action needs `runs.image`", n.range).at("runs.image"));
            }
        }
        "composite" => match steps_node {
            Some(s) => {
                // Composite steps are GitHub's step syntax; a `run` step must say its `shell`.
                let mut gfe = Fe { dialect: Dialect::Gha, overlay: false, diags: &mut *fe.diags };
                r.steps = gfe.steps(s, "runs.steps");
                for (i, st) in r.steps.iter().enumerate() {
                    if st.run.is_some() && st.shell.is_none() {
                        fe.diags.push(Diag::error("KCI1020", "a composite action's `run` step needs `shell`", st.range).at(format!("runs.steps[{i}]")));
                    }
                    // GitHub: a composite action can run in the background, its steps can't.
                    if st.background.is_some() || !st.parallel.is_empty() {
                        fe.diags.push(Diag::error("KCI1020", "a composite action's steps can't use `background` or `parallel`: the action itself can run in the background", st.range).at(format!("runs.steps[{i}]")));
                    }
                }
            }
            None => fe.diags.push(Diag::error("KCI1014", "a composite action needs `runs.steps`", n.range).at("runs.steps")),
        },
        // kiln's microVM actions (W29-R29, R30): a Docker action's contract, booted as a microVM per call.
        "firecracker" | "shards" => {
            let has_image = r.image.as_deref().is_some_and(|i| !i.trim().is_empty());
            if !has_image && !(r.using == "shards" && (r.agentfile.is_some() || agentfile_seen)) {
                fe.diags.push(Diag::error("KCI1014", format!("a {} action needs `runs.image`{}", r.using, if r.using == "shards" { " or `runs.agentfile`" } else { "" }), n.range).at("runs.image"));
            }
        }
        "" => fe.diags.push(Diag::error("KCI1014", "an action needs `runs.using`", n.range).at("runs.using")),
        other => fe.diags.push(Diag::error("KCI1015", format!("`runs.using` is node20, node24, composite, docker, or kiln's firecracker or shards, not `{other}`"), n.range).at("runs.using")),
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W29-R30 / RT-Fix-3: `runs.agentfile` is stored on `ActionRuns.agentfile`, round-trips
    /// cleanly through serde, and rejects unsafe or escaping relative paths with `KCI1011`.
    #[test]
    fn w29_r30_runs_agentfile_parses_and_rejects_traversal() {
        let (action, diags) = crate::wf::parse_action("name: s\nruns:\n  using: shards\n  agentfile: sub/custom.Agentfile\n");
        let errors: Vec<String> = diags.iter().filter(|d| d.is_error()).map(|d| d.message.clone()).collect();
        assert!(errors.is_empty(), "{errors:?}");
        let runs = action.map(|a| a.runs).unwrap_or_default();
        assert_eq!(runs.using, "shards");
        assert_eq!(runs.agentfile.as_deref(), Some("sub/custom.Agentfile"));

        // Serde preserves `agentfile` when present and omits it when absent.
        let json = serde_json::to_value(&runs).unwrap_or_default();
        assert_eq!(json.get("agentfile").and_then(serde_json::Value::as_str), Some("sub/custom.Agentfile"));
        let back: ActionRuns = serde_json::from_value(json).unwrap_or_default();
        assert_eq!(back.agentfile.as_deref(), Some("sub/custom.Agentfile"));
        let empty_json = serde_json::to_value(ActionRuns::default()).unwrap_or_default();
        assert!(empty_json.get("agentfile").is_none());

        // `./Agentfile` is a valid relative path inside the action directory.
        let (dot_rel, dot_diags) = crate::wf::parse_action("name: s\nruns:\n  using: shards\n  agentfile: ./Agentfile\n");
        assert!(dot_diags.iter().all(|d| !d.is_error()), "{dot_diags:?}");
        assert_eq!(dot_rel.and_then(|a| a.runs.agentfile).as_deref(), Some("./Agentfile"));

        // Unsafe / escaping paths must fail validation with an explicit `KCI1011` diagnostic and
        // never populate `ActionRuns.agentfile`.
        for bad in [
            "",
            "   ",
            "../Agentfile",
            "sub/../../Agentfile",
            "..\\Agentfile",
            "/etc/passwd",
            "\\Windows\\System32\\Agentfile",
            "C:Agentfile",
            "C:/Agentfile",
            "Agentfile:stream",
            "sub/",
            ".",
            "./.",
            "sub//Agentfile",
            "Agentfile\0.txt",
        ] {
            let quoted = serde_json::to_string(bad).unwrap_or_default();
            let yaml = format!("name: s\nruns:\n  using: shards\n  agentfile: {quoted}\n");
            let (parsed, diags) = crate::wf::parse_action(&yaml);
            assert!(
                parsed.and_then(|a| a.runs.agentfile).is_none(),
                "unsafe agentfile `{bad:?}` must not be stored in ActionRuns.agentfile"
            );
            assert!(
                diags.iter().any(|d| d.is_error() && d.code == "KCI1011" && d.path == "runs.agentfile"),
                "expected KCI1011 diagnostic for `{bad:?}`, got {diags:?}"
            );
        }
    }
}
