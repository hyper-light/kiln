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

    // Intel macOS is explicitly rejected with UnsupportedTarget::IntelMacOs (including variant suffix).
    for rejected in ["darwin/amd64", "darwin/amd64/v2", "darwin/x86_64", "macos/amd64", "macos/x86_64", "osx/x64", "x86_64-apple-darwin", "x86_64h-apple-darwin"] {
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
                ("gradlew.bat", "@rem\n"),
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
                ("mvnw.cmd", "@rem\n"),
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

        // Verify Windows vs Unix wrapper commands for Gradle & Maven (pwsh requires `.\` prefix!).
        if tool == ToolKind::Gradle {
            let win_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::WindowsArm64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            let unix_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::LinuxArm64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            assert!(win_cmd.is_some_and(|c| c.starts_with(".\\gradlew.bat")), "expected .\\gradlew.bat on Windows: {win_cmd:?}");
            assert!(unix_cmd.is_some_and(|c| c.starts_with("./gradlew")), "expected ./gradlew on Unix: {unix_cmd:?}");
        }
        if tool == ToolKind::Maven {
            let win_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::WindowsAmd64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            let unix_cmd = sub.targets.iter().find(|t| t.target == TargetPlatform::LinuxAmd64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            assert!(win_cmd.is_some_and(|c| c.starts_with(".\\mvnw.cmd")), "expected .\\mvnw.cmd on Windows: {win_cmd:?}");
            assert!(unix_cmd.is_some_and(|c| c.starts_with("./mvnw")), "expected ./mvnw on Unix: {unix_cmd:?}");
        }
        if tool == ToolKind::Xcode {
            assert_eq!(sub.targets.iter().map(|t| t.target).collect::<Vec<_>>(), vec![TargetPlatform::DarwinArm64]);
            assert!(
                sub.targets
                    .first()
                    .and_then(|t| t.commands.first())
                    .is_some_and(|c| c.run.contains("-derivedDataPath DerivedData")),
                "xcodebuild must pass -derivedDataPath DerivedData"
            );
        }
        if tool == ToolKind::Meson {
            let unix_setup = sub.targets.iter().find(|t| t.target == TargetPlatform::LinuxAmd64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            let win_setup = sub.targets.iter().find(|t| t.target == TargetPlatform::WindowsAmd64).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
            assert!(unix_setup.is_some_and(|c| c.contains("--reconfigure")), "unix meson setup must support warm CoW --reconfigure: {unix_setup:?}");
            assert!(win_setup.is_some_and(|c| c.contains("--reconfigure") && c.contains("Test-Path")), "win meson setup must support pwsh warm CoW --reconfigure: {win_setup:?}");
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

/// Blocker #1: adversarial filenames with spaces, shell metacharacters, command substitution, and
/// `${{` in .NET, Xcode, and Dockerfiles must be safely quoted per shell (sh & pwsh) and never
/// inject commands or workflow expressions.
#[test]
fn ad3_adversarial_shell_quoting_and_no_injection() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        ("spaces/My App.sln", ""),
        ("inject/App;id;.csproj", "<Project/>"),
        ("expr/App${{secrets.TOKEN}}.csproj", "<Project/>"),
        ("ios/App$(id).xcodeproj/project.pbxproj", "//"),
        ("ops/Dockerfile.$(id)", "FROM scratch\n"),
        ("ops/Dockerfile.dockerignore", "target\n"),
    ]);
    let plan = detect(&snap, &DetectOptions::default())?;
    // P3 #6: Dockerfile.dockerignore must NOT be detected as a Dockerfile!
    assert!(!plan.subprojects.iter().any(|s| s.manifest.ends_with(".dockerignore")), "{:#?}", plan.subprojects);
    assert_eq!(plan.subprojects.len(), 5, "{:#?}", plan.subprojects);

    let find_sub = |manifest: &str| plan.subprojects.iter().find(|s| s.manifest == manifest);

    // Spaces quoted cleanly on both sh & pwsh.
    let spaces = find_sub("spaces/My App.sln");
    let unix_sln = spaces.and_then(|s| s.targets.iter().find(|t| t.target == TargetPlatform::LinuxAmd64)).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    let win_sln = spaces.and_then(|s| s.targets.iter().find(|t| t.target == TargetPlatform::WindowsAmd64)).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert_eq!(unix_sln, Some("dotnet restore 'My App.sln'"));
    assert_eq!(win_sln, Some("dotnet restore 'My App.sln'"));

    // Semicolon injection quoted cleanly.
    let semi = find_sub("inject/App;id;.csproj");
    let unix_semi = semi.and_then(|s| s.targets.iter().find(|t| t.target == TargetPlatform::LinuxAmd64)).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert_eq!(unix_semi, Some("dotnet restore 'App;id;.csproj'"));

    // `${{` inside filename broken safely across both sh & pwsh so zero `${{` appears in run commands!
    let expr_sub = find_sub("expr/App${{secrets.TOKEN}}.csproj");
    for spec in expr_sub.into_iter().flat_map(|s| s.targets.iter()) {
        for cmd in &spec.commands {
            assert!(!cmd.run.contains("${{"), "raw `${{{{` survived into run command ({}): {}", spec.target, cmd.run);
        }
    }

    // Xcode & Docker `$(id)` safely single-quoted.
    let xcode = find_sub("ios/App$(id).xcodeproj");
    let xcode_cmd = xcode.and_then(|s| s.targets.first()).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert!(xcode_cmd.is_some_and(|c| c.contains("'App$(id).xcodeproj'") && c.contains("'App$(id)'")), "{xcode_cmd:?}");

    let docker = find_sub("ops/Dockerfile.$(id)");
    let docker_cmd = docker.and_then(|s| s.targets.first()).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert_eq!(docker_cmd, Some("docker build -f 'Dockerfile.$(id)' ."));

    // Whole adversarial plan round-trips cleanly through BOTH Kiln and GHA workflow parsers!
    let kiln_yaml = scaffold_yaml(&plan);
    assert_zero_distro_pkg_managers(&plan, &kiln_yaml);
    assert_workflow_parses_clean(".kiln/ci.yaml", &kiln_yaml, ExprDialect::Kiln);

    let gha_yaml = scaffold_yaml_with(
        &plan,
        &ScaffoldOptions { name: "ci".to_owned(), branch: "main".to_owned(), dialect: ScaffoldDialect::Gha, reusable: false },
    );
    assert_workflow_parses_clean(".github/workflows/ci.yml", &gha_yaml, ExprDialect::Gha);
    Ok(())
}

/// Blocker #2: `hashFiles(...)` single-quote escaping prevents expression breakout; YAML 1.2
/// literals & colons are safely quoted; untrusted `${{` in package names / dirs never injects
/// expressions or breaks `wf::parse_workflow`.
#[test]
fn ad3_expression_escaping_and_yaml_scalar_hardening() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        ("o'reilly/Cargo.toml", "[package]\nname = \"oreilly\"\n"),
        ("o'reilly/Cargo.lock", "version = 4\n"),
        ("a') || secrets.TOKEN || hashFiles('/Cargo.toml", "[package]\nname = \"tricky\"\n"),
        ("a') || secrets.TOKEN || hashFiles('/Cargo.lock", "version = 4\n"),
        ("dir:/package.json", "{\"name\": \"web-${{bad\"}"),
        ("0x10/package.json", "{\"name\": \"0x10\"}"),
        ("apps/${{secrets.LEAK}}/package.json", "{\"name\": \"$${{{secrets.LEAK}}\"}"),
    ]);
    let plan = detect(&snap, &DetectOptions::default())?;

    // Verify `hashFiles` escaped single quotes as `''` and NEVER leaks a `secrets` expression reference!
    let tricky = plan.subprojects.iter().find(|s| s.root_dir.contains("secrets.TOKEN"));
    assert!(tricky.is_some(), "expected tricky Cargo subproject");
    if let Some(sub) = tricky {
        assert!(sub.cache_key.contains("hashFiles('a'') || secrets.TOKEN || hashFiles(''/Cargo.lock')"), "unescaped cache_key: {}", sub.cache_key);
        // Parse the actual expression inside `${{ ... }}` and verify ZERO `secrets` references exist!
        let spans = crate::expr::template_spans(&sub.cache_key, ExprDialect::Kiln).unwrap_or_default();
        assert_eq!(spans.len(), 1, "expected 1 template span in {}", sub.cache_key);
        for (a, b) in spans {
            let body = sub.cache_key.get(a..b).unwrap_or_default();
            let parsed = crate::expr::Expr::parse_with(
                body,
                &crate::expr::ParseOptions { dialect: ExprDialect::Kiln, contexts: Some(vec!["github".to_owned()]), status_functions: false, hash_files: true },
            );
            assert!(parsed.is_ok(), "failed to parse escaped hashFiles expr `{body}`: {parsed:?}");
            if let Ok(expr) = parsed {
                assert!(
                    !expr.references().iter().any(|r| r.root() == "secrets"),
                    "expression injection detected! references: {:?}",
                    expr.references()
                );
            }
        }
    }

    // Verify `yaml_scalar` quotes colons and YAML 1.2 core-schema literals.
    for tricky_scalar in ["feat:", "dir:", "0x10", "0o755", ".inf", "+.inf", "-.inf", ".nan", "...", "---"] {
        let rendered = yaml::yaml_scalar(tricky_scalar);
        assert!(rendered.starts_with('"') && rendered.ends_with('"'), "`{tricky_scalar}` must be quoted, got `{rendered}`");
    }

    // Verify scaffold with adversarial branch `feat:` parses cleanly in both dialects!
    let kiln_yaml = scaffold_yaml_with(
        &plan,
        &ScaffoldOptions { name: "ci".to_owned(), branch: "feat:".to_owned(), dialect: ScaffoldDialect::Kiln, reusable: false },
    );
    assert_workflow_parses_clean(".kiln/ci.yaml", &kiln_yaml, ExprDialect::Kiln);
    assert!(kiln_yaml.contains("branches: [\"feat:\"]"), "{kiln_yaml}");
    assert!(kiln_yaml.contains("working-directory: \"dir:\""), "{kiln_yaml}");
    assert!(kiln_yaml.contains("working-directory: \"0x10\""), "{kiln_yaml}");

    let gha_yaml = scaffold_yaml_with(
        &plan,
        &ScaffoldOptions { name: "ci".to_owned(), branch: "feat:".to_owned(), dialect: ScaffoldDialect::Gha, reusable: false },
    );
    assert_workflow_parses_clean(".github/workflows/ci.yml", &gha_yaml, ExprDialect::Gha);
    Ok(())
}

/// Blocker #4: Windows-only target routing (`windows/arm64`), per-OS wrapper fallback (`gradlew`
/// without `gradlew.bat` falls back to `gradle`), and skipping empty-target jobs in scaffolded YAML.
#[test]
fn ad3_windows_only_routing_and_empty_target_job_skipping() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        ("Cargo.toml", "[package]\nname = \"app\"\n"),
        ("Cargo.lock", "version = 4\n"),
        // Unix-only gradlew without gradlew.bat: Windows must fall back to `gradle`, NOT emit `.\gradlew.bat`!
        ("jvm/build.gradle", ""),
        ("jvm/gradlew", "#!/bin/sh\n"),
        // Linux-only Dockerfile & Darwin-only Xcode project: empty targets under `windows/arm64`!
        ("ops/Dockerfile", "FROM scratch\n"),
        ("ios/MyApp.xcodeproj/project.pbxproj", "//"),
    ]);

    let opts = DetectOptions::with_target_strings(&["windows/arm64"])?;
    let plan = detect(&snap, &opts)?;

    // Verify Gradle without gradlew.bat falls back to `gradle` on Windows.
    let jvm = plan.subprojects.iter().find(|s| s.tool == ToolKind::Gradle);
    let jvm_win_cmd = jvm.and_then(|s| s.targets.first()).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert_eq!(jvm_win_cmd, Some("gradle assemble"));

    // Verify Linux-only Docker and Darwin-only Xcode have 0 targets and are SKIPPED in scaffold YAML!
    let docker = plan.subprojects.iter().find(|s| s.tool == ToolKind::Docker);
    let xcode = plan.subprojects.iter().find(|s| s.tool == ToolKind::Xcode);
    assert!(docker.is_some_and(|s| s.targets.is_empty()));
    assert!(xcode.is_some_and(|s| s.targets.is_empty()));

    let kiln_yaml = scaffold_yaml(&plan);
    assert_workflow_parses_clean(".kiln/ci.yaml", &kiln_yaml, ExprDialect::Kiln);
    assert!(kiln_yaml.contains("requires: [\"os == windows\", \"arch == aarch64\"]"), "{kiln_yaml}");
    assert!(kiln_yaml.contains("shell: pwsh"), "{kiln_yaml}");
    assert!(!kiln_yaml.contains("ops-docker:"), "empty-target Docker job must be skipped:\n{kiln_yaml}");
    assert!(!kiln_yaml.contains("ios-xcodebuild:"), "empty-target Xcode job must be skipped:\n{kiln_yaml}");

    let gha_yaml = scaffold_yaml_with(
        &plan,
        &ScaffoldOptions { name: "ci".to_owned(), branch: "main".to_owned(), dialect: ScaffoldDialect::Gha, reusable: false },
    );
    assert_workflow_parses_clean(".github/workflows/ci.yml", &gha_yaml, ExprDialect::Gha);
    assert!(gha_yaml.contains("runs-on: windows-latest"), "{gha_yaml}");
    assert!(!gha_yaml.contains("ops-docker:"), "{gha_yaml}");
    Ok(())
}

/// Blocker #5: `.gitignore` `dir/**` + `!dir/keep/` + `!dir/keep/**` negation, $O(n \cdot m)$
/// pathological `**/**/...` speed, literal `{id}` braces in `.gitignore`, `./` anchoring,
/// trailing escaped/unescaped spaces, and Windows backslash normalization.
#[test]
fn ad3_gitignore_negation_dp_braces_anchoring_and_backslashes() -> Result<(), DetectError> {
    let snap = Snapshot::from_files([
        (
            ".gitignore",
            "packages/**\n!packages/keep/\n!packages/keep/**\n./build/\nsrc/routes/{id}/\nfoo\\\\ \nbar\\ \n**/**/**/**/**/**/**/**/**/**/**/**/**/never-match-tail\n",
        ),
        ("packages/keep/package.json", "{\"name\": \"keep\"}"),
        ("packages/drop/package.json", "{\"name\": \"drop\"}"),
        ("build/package.json", "{\"name\": \"root-build\"}"),
        ("sub/build/package.json", "{\"name\": \"nested-build\"}"),
        ("src/routes/{id}/package.json", "{\"name\": \"literal-brace\"}"),
        ("src/routes/id/package.json", "{\"name\": \"plain-id\"}"),
    ]);

    let gi = GitIgnoreSet::from_snapshot(&snap);
    // 1. Trailing `/**` + negation keeps `packages/keep/package.json` while ignoring `packages/drop/package.json`.
    assert!(!gi.is_ignored("packages/keep/package.json"), "packages/keep/package.json must be un-ignored!");
    assert!(gi.is_ignored("packages/drop/package.json"), "packages/drop/package.json must be ignored!");
    // 2. `./build/` stays anchored to repo root!
    assert!(gi.is_ignored("build/package.json"), "./build/ must ignore root build/");
    assert!(!gi.is_ignored("sub/build/package.json"), "./build/ must stay anchored and NOT ignore sub/build/");
    // 3. Literal `{id}` in .gitignore is NOT brace-expanded!
    assert!(gi.is_ignored("src/routes/{id}/package.json"), "literal brace dir must be ignored");
    assert!(!gi.is_ignored("src/routes/id/package.json"), "plain dir must not match literal brace rule");
    // 4. Consecutive trailing backslash parity (`foo\\ ` trims space; `bar\ ` keeps escaped space; `foo\\\ ` keeps escaped space).
    assert_eq!(ignore::trim_unescaped_trailing_spaces("foo\\\\ "), "foo\\\\");
    assert_eq!(ignore::trim_unescaped_trailing_spaces("foo\\\\\\ "), "foo\\\\\\ ");
    assert_eq!(ignore::trim_unescaped_trailing_spaces("bar\\ "), "bar\\ ");
    assert_eq!(ignore::trim_unescaped_trailing_spaces("baz   "), "baz");
    assert!(gi.is_ignored("bar "), "odd backslash escapes trailing space in gitignore(5)");
    assert!(!gi.is_ignored("bar"));
    // 5. Backslash and `./` normalization in is_ignored.
    assert!(gi.is_ignored("packages\\drop\\package.json"));
    assert!(gi.is_ignored("./packages/drop/package.json"));
    // 6. Pathological repeated `**` completes instantaneously via O(n*m) DP!
    assert!(!gi.is_ignored("a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z/file.rs"));

    // Verify end-to-end detect keeps `packages/keep` and `sub/build` and `src/routes/id`.
    let plan = detect(&snap, &DetectOptions::default())?;
    let dirs: BTreeSet<&str> = plan.subprojects.iter().map(|s| s.root_dir.as_str()).collect();
    assert_eq!(dirs, BTreeSet::from(["packages/keep", "src/routes/id", "sub/build"]));
    Ok(())
}

/// P3 #7, #9, #10: lockfile gating (`cargo build` without `Cargo.lock`, `npm install` without
/// `package-lock.json`), explicit toolchain manager precedence, and Windows drive-letter rejection.
#[test]
fn ad3_lockfile_gating_toolchain_precedence_and_drive_letter_rejection() -> Result<(), DetectError> {
    // P3 #7: no lockfiles -> `cargo build` (not `--locked`), `npm install` (not `npm ci`).
    let unlocked = Snapshot::from_files([
        ("Cargo.toml", "[package]\nname = \"lib\"\n"),
        ("ui/package.json", "{\"name\": \"ui\"}"),
    ]);
    let unlocked_plan = detect(&unlocked, &DetectOptions::default())?;
    let rust_cmd = unlocked_plan.subprojects.iter().find(|s| s.ecosystem == Ecosystem::Rust).and_then(|s| s.targets.first()).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    let npm_cmd = unlocked_plan.subprojects.iter().find(|s| s.ecosystem == Ecosystem::JavaScript).and_then(|s| s.targets.first()).and_then(|t| t.commands.first()).map(|c| c.run.as_str());
    assert_eq!(rust_cmd, Some("cargo build"));
    assert_eq!(npm_cmd, Some("npm install"));

    // P3 #9: same-dir toolchain precedence: dedicated `.nvmrc` (NodeVersion) beats `.mise.toml`,
    // `.tool-versions`, and `package.json` `engines.node` even when version sorts higher lexicographically!
    let tc_snap = Snapshot::from_files([
        ("package.json", "{\"name\": \"app\", \"engines\": {\"node\": \">=18\"}}"),
        (".tool-versions", "nodejs 18.0.0\n"),
        (".mise.toml", "[tools]\nnode = \"20.0.0\"\n"),
        (".nvmrc", "22.11.0\n"),
    ]);
    let tc_plan = detect(&tc_snap, &DetectOptions::default())?;
    let node_pin = tc_plan
        .subprojects
        .first()
        .and_then(|s| s.toolchains.iter().find(|p| p.tool == "node"));
    assert_eq!(node_pin.map(|p| (p.manager, p.version.as_str())), Some((VersionManager::NodeVersion, "22.11.0")));

    // Without .nvmrc, .mise.toml beats .tool-versions and engines.node.
    let tc_snap_mise = Snapshot::from_files([
        ("package.json", "{\"name\": \"app\", \"engines\": {\"node\": \">=18\"}}"),
        (".tool-versions", "nodejs 18.0.0\n"),
        (".mise.toml", "[tools]\nnode = \"20.0.0\"\n"),
    ]);
    let tc_plan_mise = detect(&tc_snap_mise, &DetectOptions::default())?;
    let node_pin_mise = tc_plan_mise
        .subprojects
        .first()
        .and_then(|s| s.toolchains.iter().find(|p| p.tool == "node"));
    assert_eq!(node_pin_mise.map(|p| (p.manager, p.version.as_str())), Some((VersionManager::Mise, "20.0.0")));

    // P3 #10: Windows drive letters rejected in join_rel.
    assert_eq!(snapshot::join_rel("sub", "C:\\Windows\\System32"), None);
    assert_eq!(snapshot::join_rel("", "d:/foo/bar"), None);
    assert_eq!(snapshot::join_rel("sub", "../ok"), Some("ok".to_owned()));
    Ok(())
}
