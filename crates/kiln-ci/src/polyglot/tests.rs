//! Comprehensive matrix tests for pure deterministic multi-root polyglot detection (AD-3, CI-W1-B).

use super::*;
use crate::expr::Dialect as ExprDialect;

fn assert_zero_distro_pkg_managers(plan: &DetectedPlan, yaml: &str) {
    for sub in &plan.subprojects {
        for spec in &sub.targets {
            for cmd in &spec.commands {
                let lower = cmd.run.to_ascii_lowercase();
                for forbidden in FORBIDDEN_DISTRO_PKG_MANAGERS {
                    assert!(
                        !lower.contains(forbidden),
                        "forbidden distro package manager `{forbidden}` found in {} ({}) command: {}",
                        sub.id,
                        spec.target,
                        cmd.run
                    );
                }
            }
        }
    }
    let yaml_lower = yaml.to_ascii_lowercase();
    for forbidden in FORBIDDEN_DISTRO_PKG_MANAGERS {
        assert!(!yaml_lower.contains(forbidden), "forbidden distro package manager `{forbidden}` found in scaffolded YAML:\n{yaml}");
    }
    assert!(!yaml.contains("kiln/keep@v1"), "legacy kiln/keep@v1 must never be emitted:\n{yaml}");
}

fn assert_workflow_parses_clean(path: &str, yaml: &str, dialect: ExprDialect) {
    let (wf, diags) = crate::wf::parse_workflow(path, yaml, dialect);
    let errors: Vec<String> = diags.iter().filter(|d| d.is_error()).map(|d| d.render(path)).collect();
    assert!(errors.is_empty(), "{path} parse errors: {errors:?}\n{yaml}");
    assert!(wf.is_some(), "{path} produced no workflow IR\n{yaml}");
}

#[test]
fn ad3_five_target_matrix_and_intel_macos_rejection() {
    // All 5 first-class targets parse across OCI slugs & Rust/LLVM triples.
    let cases: &[(&str, TargetPlatform)] = &[
        ("linux/amd64", TargetPlatform::LinuxAmd64),
        ("linux/x86_64", TargetPlatform::LinuxAmd64),
        ("x86_64-unknown-linux-gnu", TargetPlatform::LinuxAmd64),
        ("x86_64-unknown-linux-musl", TargetPlatform::LinuxAmd64),
        ("linux/arm64", TargetPlatform::LinuxArm64),
        ("linux/aarch64", TargetPlatform::LinuxArm64),
        ("linux/arm64/v8", TargetPlatform::LinuxArm64),
        ("aarch64-unknown-linux-gnu", TargetPlatform::LinuxArm64),
        ("darwin/arm64", TargetPlatform::DarwinArm64),
        ("macos/arm64", TargetPlatform::DarwinArm64),
        ("macos/aarch64", TargetPlatform::DarwinArm64),
        ("aarch64-apple-darwin", TargetPlatform::DarwinArm64),
        ("windows/amd64", TargetPlatform::WindowsAmd64),
        ("windows/x86_64", TargetPlatform::WindowsAmd64),
        ("x86_64-pc-windows-msvc", TargetPlatform::WindowsAmd64),
        ("windows/arm64", TargetPlatform::WindowsArm64),
        ("windows/aarch64", TargetPlatform::WindowsArm64),
        ("aarch64-pc-windows-msvc", TargetPlatform::WindowsArm64),
    ];
    for &(raw, expected) in cases {
        assert_eq!(TargetPlatform::parse(raw), Ok(expected), "failed to parse `{raw}`");
    }

    // Verify runtime & CoW backends across all 5 targets.
    assert_eq!(TargetPlatform::ALL.len(), 5);
    assert_eq!(TargetPlatform::LinuxAmd64.runtime_kind(), RuntimeKind::ShardsMicroVm);
    assert_eq!(TargetPlatform::LinuxArm64.runtime_kind(), RuntimeKind::ShardsMicroVm);
    assert_eq!(TargetPlatform::DarwinArm64.runtime_kind(), RuntimeKind::NativeHost);
    assert_eq!(TargetPlatform::WindowsAmd64.runtime_kind(), RuntimeKind::NativeHost);
    assert_eq!(TargetPlatform::WindowsArm64.runtime_kind(), RuntimeKind::NativeHost);
    assert_eq!(TargetPlatform::DarwinArm64.cow_backend(), "apfs-clonefile");
    assert_eq!(TargetPlatform::WindowsAmd64.cow_backend(), "refs-duplicate-extents");
    assert_eq!(TargetPlatform::WindowsArm64.cow_backend(), "refs-duplicate-extents");

    // Intel macOS is explicitly rejected with UnsupportedTarget::IntelMacOs.
    for rejected in ["darwin/amd64", "darwin/x86_64", "macos/amd64", "macos/x86_64", "osx/x64", "x86_64-apple-darwin", "x86_64h-apple-darwin"] {
        let err = TargetPlatform::parse(rejected);
        assert!(
            matches!(err, Err(UnsupportedTarget::IntelMacOs { .. })),
            "`{rejected}` must fail with UnsupportedTarget::IntelMacOs, got {err:?}"
        );
    }
    assert!(matches!(
        TargetPlatform::from_os_arch("darwin", "amd64"),
        Err(UnsupportedTarget::IntelMacOs { .. })
    ));
    assert!(matches!(
        DetectOptions::with_target_strings(&["linux/amd64", "darwin/amd64"]),
        Err(DetectError::UnsupportedTarget(UnsupportedTarget::IntelMacOs { .. }))
    ));
    assert!(matches!(
        TargetPlatform::parse("freebsd/amd64"),
        Err(UnsupportedTarget::Unknown { .. })
    ));
    assert!(matches!(DetectOptions::with_target_strings(&[]), Err(DetectError::EmptyTargets)));
}

#[test]
fn ad3_matrix_all_nine_ecosystems_and_roundtrip_yaml() -> Result<(), DetectError> {
    let fixtures: Vec<(&str, Vec<(&str, &str)>, Ecosystem, ToolKind, usize)> = vec![
        (
            "rust",
            vec![
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
                ("Cargo.lock", "version = 4\n"),
                ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.84.0\"\ncomponents = [\"clippy\"]\n"),
                ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            ],
            Ecosystem::Rust,
            ToolKind::Cargo,
            5,
        ),
        (
            "js-pnpm",
            vec![
                ("package.json", "{\"name\": \"web\", \"packageManager\": \"pnpm@9.12.0\", \"scripts\": {\"typecheck\": \"tsc\", \"build\": \"vite build\", \"test\": \"vitest run\"}}"),
                ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
                (".nvmrc", "v22.11.0\n"),
            ],
            Ecosystem::JavaScript,
            ToolKind::Pnpm,
            5,
        ),
        (
            "js-yarn-berry",
            vec![
                ("package.json", "{\"name\": \"app\", \"packageManager\": \"yarn@4.5.0\"}"),
                ("yarn.lock", "__metadata:\n  version: 8\n"),
                (".yarnrc.yml", "nodeLinker: node-modules\n"),
                (".node-version", "20.18.0\n"),
            ],
            Ecosystem::JavaScript,
            ToolKind::Yarn,
            5,
        ),
        (
            "js-bun",
            vec![("package.json", "{\"name\": \"edge\"}"), ("bun.lock", "{}")],
            Ecosystem::JavaScript,
            ToolKind::Bun,
            5,
        ),
        (
            "js-npm",
            vec![("package.json", "{\"name\": \"site\"}"), ("package-lock.json", "{\"lockfileVersion\": 3}")],
            Ecosystem::JavaScript,
            ToolKind::Npm,
            5,
        ),
        (
            "python-uv",
            vec![
                ("pyproject.toml", "[project]\nname = \"ml\"\n[tool.uv]\n"),
                ("uv.lock", "version = 1\n"),
                (".python-version", "3.12.7\n"),
            ],
            Ecosystem::Python,
            ToolKind::Uv,
            5,
        ),
        (
            "python-poetry",
            vec![("pyproject.toml", "[tool.poetry]\nname = \"svc\"\n"), ("poetry.lock", "")],
            Ecosystem::Python,
            ToolKind::Poetry,
            5,
        ),
        (
            "python-pdm",
            vec![("pyproject.toml", "[project]\nname = \"cli\"\n[tool.pdm]\n"), ("pdm.lock", "")],
            Ecosystem::Python,
            ToolKind::Pdm,
            5,
        ),
        (
            "python-pip",
            vec![("requirements.txt", "pytest==8.3.0\n")],
            Ecosystem::Python,
            ToolKind::Pip,
            5,
        ),
        (
            "go-workspace",
            vec![
                ("go.work", "go 1.23.2\nuse (\n\t./api\n\t./worker\n)\n"),
                ("go.work.sum", ""),
                ("api/go.mod", "module example.com/api\ngo 1.23.2\n"),
                ("worker/go.mod", "module example.com/worker\ngo 1.23.2\n"),
            ],
            Ecosystem::Go,
            ToolKind::Go,
            5,
        ),
        (
            "jvm-gradle",
            vec![
                ("settings.gradle.kts", "rootProject.name = \"svc\"\ninclude(\":core\")\n"),
                ("build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
                ("core/build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
                ("gradlew", "#!/bin/sh\n"),
                ("gradle.lockfile", ""),
            ],
            Ecosystem::Jvm,
            ToolKind::Gradle,
            5,
        ),
        (
            "jvm-maven",
            vec![
                ("pom.xml", "<project><modules><module>api</module></modules></project>"),
                ("api/pom.xml", "<project></project>"),
                ("mvnw", "#!/bin/sh\n"),
            ],
            Ecosystem::Jvm,
            ToolKind::Maven,
            5,
        ),
        (
            "native-cmake",
            vec![
                ("CMakeLists.txt", "cmake_minimum_required(VERSION 3.25)\nadd_subdirectory(lib)\n"),
                ("lib/CMakeLists.txt", "add_library(core src.cpp)\n"),
            ],
            Ecosystem::Native,
            ToolKind::CMake,
            5,
        ),
        (
            "native-meson",
            vec![("meson.build", "project('demo', 'c')\n"), ("sub/meson.build", "")],
            Ecosystem::Native,
            ToolKind::Meson,
            5,
        ),
        (
            "native-zig",
            vec![
                ("build.zig", "pub fn build() void {}\n"),
                ("build.zig.zon", ".{ .name = \"demo\", .minimum_zig_version = \"0.13.0\" }\n"),
            ],
            Ecosystem::Native,
            ToolKind::Zig,
            5,
        ),
        (
            "dotnet",
            vec![
                ("App.sln", ""),
                ("src/App.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>"),
                ("packages.lock.json", "{}"),
                ("global.json", "{\"sdk\": {\"version\": \"8.0.400\"}}"),
            ],
            Ecosystem::DotNet,
            ToolKind::DotNet,
            5,
        ),
        (
            "swift-pm",
            vec![("Package.swift", "// swift-tools-version: 6.0\n"), ("Package.resolved", "{}")],
            Ecosystem::Swift,
            ToolKind::SwiftPm,
            5,
        ),
        (
            "swift-xcode",
            vec![("MyApp.xcodeproj/project.pbxproj", "// !$*UTF8*$!\n")],
            Ecosystem::Swift,
            ToolKind::Xcode,
            1, // Apple Silicon darwin/arm64 ONLY (Intel macOS explicitly unsupported!)
        ),
        (
            "docker",
            vec![("Dockerfile", "FROM scratch\nCOPY bin /bin\n")],
            Ecosystem::Docker,
            ToolKind::Docker,
            2, // Linux amd64 + Linux arm64
        ),
    ];

    let mut seen_ecosystems = BTreeSet::new();
    for (label, files, eco, tool, expected_targets) in fixtures {
        let snap = Snapshot::from_files(files);
        let plan = detect(&snap, &DetectOptions::default())?;
        assert_eq!(plan.subprojects.len(), 1, "{label}: expected 1 rolled-up subproject, got {:#?}", plan.subprojects);
        let Some(sub) = plan.subprojects.first() else {
            return Ok(());
        };
        assert_eq!(sub.ecosystem, eco, "{label}: ecosystem mismatch");
        assert_eq!(sub.tool, tool, "{label}: tool mismatch");
        assert_eq!(sub.targets.len(), expected_targets, "{label}: target count mismatch");
        assert!(!sub.cow_volumes.is_empty(), "{label}: expected CoW volumes");
        assert!(!sub.toolchain_digest.is_empty(), "{label}: expected toolchain digest");
        assert!(!sub.reasons.is_empty(), "{label}: expected explainability reasons");
        seen_ecosystems.insert(eco);

        // Verify Windows vs Unix wrapper commands for Gradle & Maven.
        if tool == ToolKind::Gradle {
            let win_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::WindowsArm64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            let unix_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::LinuxArm64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            assert!(win_cmd.is_some_and(|c| c.starts_with("gradlew.bat")), "expected gradlew.bat on Windows: {win_cmd:?}");
            assert!(unix_cmd.is_some_and(|c| c.starts_with("./gradlew")), "expected ./gradlew on Unix: {unix_cmd:?}");
        }
        if tool == ToolKind::Xcode {
            assert_eq!(sub.targets.iter().map(|t| t.target).collect::<Vec<_>>(), vec![TargetPlatform::DarwinArm64]);
        }

        // Round-trip both Kiln and GHA scaffold YAML through kiln-ci's own workflow parser!
        let kiln_yaml = scaffold_yaml(&plan);
        assert_zero_distro_pkg_managers(&plan, &kiln_yaml);
        assert_workflow_parses_clean(".kiln/ci.yaml", &kiln_yaml, ExprDialect::Kiln);

        let gha_yaml = scaffold_yaml_with(
            &plan,
            &ScaffoldOptions { name: "ci".to_owned(), branch: "main".to_owned(), dialect: ScaffoldDialect::Gha, reusable: false },
        );
        assert_zero_distro_pkg_managers(&plan, &gha_yaml);
        assert_workflow_parses_clean(".github/workflows/ci.yml", &gha_yaml, ExprDialect::Gha);
    }

    assert_eq!(seen_ecosystems.len(), 9, "matrix must cover all 9 ecosystems");
    Ok(())
}

#[test]
fn ad3_multi_root_polyglot_monorepo_simultaneous_detection_and_isolation() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        // Version managers
        (
            ".mise.toml",
            "[tools]\nrust = \"1.84.0\"\nnode = \"22.11.0\"\npython = \"3.12\"\ncmake = \"3.30\"\n",
        ),
        ("flake.nix", "{ description = \"polyglot\"; }"),
        ("flake.lock", "{\"version\": 7}"),
        (".tool-versions", "golang 1.23.2\n"),
        // 1. Root Rust workspace
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
        ("Cargo.lock", "version = 4\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.84.0\"\n"),
        ("crates/core/Cargo.toml", "[package]\nname = \"core\"\n"),
        ("crates/core/src/lib.rs", "pub fn x() {}\n"),
        ("crates/api/Cargo.toml", "[package]\nname = \"api\"\n"),
        // 2. Nested UI pnpm project
        ("ui/package.json", "{\"name\": \"kiln-ui\", \"packageManager\": \"pnpm@9.12.0\", \"scripts\": {\"typecheck\": \"tsc\", \"lint\": \"eslint .\", \"build\": \"vite build\", \"test\": \"vitest run\"}}"),
        ("ui/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("ui/.nvmrc", "v22.11.0\n"),
        ("ui/src/App.tsx", "export const App = () => null;\n"),
        // 3. Nested Python uv project
        ("ml/pyproject.toml", "[project]\nname = \"ml-engine\"\n[tool.uv]\n"),
        ("ml/uv.lock", "version = 1\n"),
        ("ml/.python-version", "3.12.6\n"),
        ("ml/src/train.py", "def train(): pass\n"),
        // 4. Nested CMake C++ project
        ("native/CMakeLists.txt", "cmake_minimum_required(VERSION 3.25)\nproject(native_accel)\n"),
        ("native/src/accel.cpp", "int accel() { return 1; }\n"),
        // 5. Nested Go service
        ("services/auth/go.mod", "module example.com/auth\ngo 1.23.2\n"),
        ("services/auth/go.sum", ""),
        // 6. Dockerfile
        ("deploy/Dockerfile", "FROM scratch\nCOPY app /app\n"),
    ]);

    let plan = detect(&snap, &DetectOptions::default())?;

    // ALL 6 subprojects detected simultaneously — zero exclusive root short-circuiting!
    assert_eq!(plan.subprojects.len(), 6, "expected all 6 subprojects, got: {:#?}", plan.subprojects);
    let ids: BTreeSet<&str> = plan.subprojects.iter().map(|s| s.id.as_str()).collect();
    for expected in ["cargo", "ui-pnpm", "ml-uv", "native-cmake", "services-auth-go", "deploy-docker"] {
        assert!(ids.contains(expected), "missing expected subproject `{expected}` in {ids:?}");
    }

    // Verify toolchains discovered across .mise.toml, flake.nix, .tool-versions, rust-toolchain.toml, .nvmrc, .python-version.
    assert!(plan.toolchains.iter().any(|p| p.manager == VersionManager::Mise && p.tool == "rust" && p.version == "1.84.0"));
    assert!(plan.toolchains.iter().any(|p| p.manager == VersionManager::NixFlake && p.tool == "nix"));
    assert!(plan.toolchains.iter().any(|p| p.manager == VersionManager::ToolVersions && p.tool == "go" && p.version == "1.23.2"));
    assert!(plan.toolchains.iter().any(|p| p.manager == VersionManager::NodeVersion && p.scope_dir == "ui" && p.version == "22.11.0"));
    assert!(plan.toolchains.iter().any(|p| p.manager == VersionManager::PythonVersion && p.scope_dir == "ml" && p.version == "3.12.6"));

    // Verify strict subproject isolation in affected_subprojects:
    // Editing ui/pnpm-lock.yaml invalidates ONLY ui-pnpm (never Rust/Python/CMake/Go/Docker!).
    assert_eq!(
        plan.affected_subprojects(&["ui/pnpm-lock.yaml".to_owned()]),
        BTreeSet::from(["ui-pnpm".to_owned()])
    );
    assert_eq!(
        plan.affected_subprojects(&["ml/uv.lock".to_owned()]),
        BTreeSet::from(["ml-uv".to_owned()])
    );
    assert_eq!(
        plan.affected_subprojects(&["native/src/accel.cpp".to_owned()]),
        BTreeSet::from(["native-cmake".to_owned()])
    );
    assert_eq!(
        plan.affected_subprojects(&["crates/core/src/lib.rs".to_owned()]),
        BTreeSet::from(["cargo".to_owned()])
    );

    // Explain output for `kiln plan --explain`.
    let explained = plan.explain();
    for needle in ["Kiln Polyglot Plan (6 subproject(s))", "linux/amd64", "darwin/arm64", "windows/arm64", "ui-pnpm", "ml-uv", "native-cmake", "cow_volumes:"] {
        assert!(explained.contains(needle), "explain missing `{needle}`:\n{explained}");
    }

    // Round-trip scaffold_yaml to valid .kiln/ci.yaml with zero errors and zero distro pkg managers!
    let yaml = scaffold_yaml(&plan);
    assert_zero_distro_pkg_managers(&plan, &yaml);
    assert_workflow_parses_clean(".kiln/ci.yaml", &yaml, ExprDialect::Kiln);
    for expected in ["working-directory: ui", "working-directory: ml", "working-directory: native", "pnpm install --frozen-lockfile", "uv sync --frozen", "cmake --build build"] {
        assert!(yaml.contains(expected), "scaffold_yaml missing `{expected}`:\n{yaml}");
    }
    Ok(())
}

#[test]
fn ad3_gitignore_and_bounded_depth_pruning() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        (".gitignore", "ignored-app/\n*.tmp\n!kept-app/\n\\#literal/\n"),
        ("Cargo.toml", "[package]\nname = \"root\"\n"),
        // Ignored by root .gitignore:
        ("ignored-app/package.json", "{\"name\": \"ignored\"}"),
        ("#literal/package.json", "{\"name\": \"escaped\"}"),
        // Nested .gitignore ignoring sub/scratch:
        ("services/.gitignore", "scratch/\n"),
        ("services/scratch/go.mod", "module example.com/scratch\n"),
        ("services/real/go.mod", "module example.com/real\n"),
        // Default skip dir (node_modules):
        ("ui/package.json", "{\"name\": \"ui\"}"),
        ("ui/node_modules/dep/package.json", "{\"name\": \"dep\"}"),
        // Vendored dir (skipped by default):
        ("vendor/third/Cargo.toml", "[package]\nname = \"third\"\n"),
        // Deeper than max_depth = 2 (depth = 3):
        ("a/b/c/pyproject.toml", "[project]\nname = \"deep\"\n"),
    ]);

    let opts = DetectOptions { max_depth: 2, ..DetectOptions::default() };
    let plan = detect(&snap, &opts)?;

    let dirs: BTreeSet<&str> = plan.subprojects.iter().map(|s| s.root_dir.as_str()).collect();
    assert_eq!(dirs, BTreeSet::from(["", "services/real", "ui"]), "unexpected subprojects: {dirs:?}");

    assert!(plan.pruned.iter().any(|p| p.path == "ignored-app/package.json" && p.reason == PruneReason::GitIgnored));
    assert!(plan.pruned.iter().any(|p| p.path == "#literal/package.json" && p.reason == PruneReason::GitIgnored));
    assert!(plan.pruned.iter().any(|p| p.path == "services/scratch/go.mod" && p.reason == PruneReason::GitIgnored));
    assert!(plan.pruned.iter().any(|p| p.path == "ui/node_modules/dep/package.json" && matches!(p.reason, PruneReason::DefaultSkipDir { .. })));
    assert!(plan.pruned.iter().any(|p| p.path == "vendor/third/Cargo.toml" && p.reason == PruneReason::Vendored));
    assert!(plan.pruned.iter().any(|p| p.path == "a/b/c/pyproject.toml" && p.reason == PruneReason::MaxDepth { depth: 3, limit: 2 }));
    Ok(())
}

#[test]
fn ad3_empty_repo_scaffolds_valid_yaml() -> Result<(), DetectError> {
    let snap = Snapshot::from_paths(["README.md"]);
    let plan = detect(&snap, &DetectOptions::default())?;
    assert!(plan.subprojects.is_empty());
    let yaml = scaffold_yaml(&plan);
    assert_zero_distro_pkg_managers(&plan, &yaml);
    assert_workflow_parses_clean(".kiln/ci.yaml", &yaml, ExprDialect::Kiln);
    Ok(())
}
