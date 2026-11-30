//! Shared workflow resource helpers: glob matching, `resources:` parsing, and default toolchain
//! container images.
//!
//! `Resources` is re-exported directly from [`crate::proto::Resources`] (the single shared type
//! with the wire protocol and TypeScript bindings).

pub use crate::proto::Resources;

/// Glob match (`*`, `?`, `[…]`), falling back to exact equality when `pattern` is not a valid
/// glob.
pub fn glob_match(pattern: &str, value: &str) -> bool {
    glob::Pattern::new(pattern).map(|p| p.matches(value)).unwrap_or(pattern == value)
}

/// A kiln-dialect job's `resources:` mapping: its `cpu` and `memory` as written in YAML
/// (`2`, `"500m"`, `16Gi`). `None` when it is not a mapping (docs/ci.md W02-R06, W13-R07).
pub fn resources_of(r: &kiln_ci::wf::ir::YVal) -> Option<Resources> {
    let kiln_ci::wf::ir::YVal::Map(m) = r else { return None };
    let get = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| yaml_scalar(&yaml_value(v)));
    Some(Resources { cpu: get("cpu"), memory: get("memory") })
}

/// Default container images per toolchain preset (all public, free).
pub fn toolchain_image(toolchain: Option<&str>) -> &'static str {
    match toolchain {
        Some("rust") => "docker.io/library/rust:1-bookworm",
        Some("go") => "docker.io/library/golang:1-bookworm",
        Some("python") => "ghcr.io/astral-sh/uv:python3.14-bookworm",
        Some("node" | "typescript" | "ts") => "docker.io/library/node:24-bookworm",
        Some("bun") => "docker.io/oven/bun:1",
        Some("erlang") => "docker.io/library/erlang:28",
        _ => "docker.io/library/debian:bookworm",
    }
}

fn yaml_scalar(v: &serde_yaml::Value) -> String {
    match v {
        serde_yaml::Value::String(s) => s.clone(),
        serde_yaml::Value::Bool(b) => b.to_string(),
        serde_yaml::Value::Number(n) => n.to_string(),
        serde_yaml::Value::Null => String::new(),
        other => serde_yaml::to_string(other).unwrap_or_default().trim().to_owned(),
    }
}

fn yaml_value(v: &kiln_ci::wf::ir::YVal) -> serde_yaml::Value {
    use kiln_ci::wf::ir::YVal;
    match v {
        YVal::Null => serde_yaml::Value::Null,
        YVal::Bool(b) => serde_yaml::Value::Bool(*b),
        #[allow(clippy::cast_possible_truncation)]
        YVal::Num(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => serde_yaml::Value::Number((*n as i64).into()),
        YVal::Num(n) => serde_yaml::Value::Number((*n).into()),
        YVal::Str(t) => serde_yaml::Value::String(t.src.clone()),
        YVal::Seq(s) => serde_yaml::Value::Sequence(s.iter().map(yaml_value).collect()),
        YVal::Map(m) => serde_yaml::Value::Mapping(m.iter().map(|(k, v)| (serde_yaml::Value::String(k.clone()), yaml_value(v))).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_toolchain_and_resources_work() {
        assert!(glob_match("release/*", "release/1.0"));
        assert!(!glob_match("release/*", "main"));
        assert!(glob_match("[invalid", "[invalid"));
        assert_eq!(toolchain_image(Some("rust")), "docker.io/library/rust:1-bookworm");
        assert_eq!(toolchain_image(None), "docker.io/library/debian:bookworm");
        let y = kiln_ci::wf::ir::YVal::Map(vec![
            ("cpu".into(), kiln_ci::wf::ir::YVal::Num(4.0)),
            ("memory".into(), kiln_ci::wf::ir::YVal::Str(kiln_ci::wf::ir::Tpl::new("16Gi", Default::default()))),
        ]);
        assert_eq!(resources_of(&y), Some(Resources { cpu: Some("4".into()), memory: Some("16Gi".into()) }));
        assert_eq!(resources_of(&kiln_ci::wf::ir::YVal::Null), None);
    }
}
