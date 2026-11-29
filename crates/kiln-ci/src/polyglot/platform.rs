//! 5-target cross-OS execution matrix for polyglot CI detection (AD-3, CI-W1-B).
//!
//! Supported targets (all first-class, zero distro-specific package managers):
//! - `linux/amd64` (Shards microVM + Slates virtio-fs / reflink CoW)
//! - `linux/arm64` (Shards microVM + Slates virtio-fs / reflink CoW)
//! - `darwin/arm64` (native Apple Silicon host + APFS `clonefile` CoW)
//! - `windows/amd64` (native MSVC host + ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` CoW)
//! - `windows/arm64` (native MSVC host + ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` CoW)
//!
//! Intel macOS (`darwin/amd64`, `x86_64-apple-darwin`, `macos/x86_64`) is explicitly
//! unsupported and rejected with [`UnsupportedTarget::IntelMacOs`].

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::work::ops::Platform as OpsPlatform;

/// The 5 first-class OS/architecture targets supported by Kiln CI (AD-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetPlatform {
    LinuxAmd64,
    LinuxArm64,
    DarwinArm64,
    WindowsAmd64,
    WindowsArm64,
}

/// How Kiln executes a target platform's legs (AD-3 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind {
    /// Linux legs run inside carried Shards microVMs with Slates CoW over virtio-fs.
    ShardsMicroVm,
    /// Apple Silicon macOS and Windows legs run natively on the host with SHA-256-pinned
    /// CAS toolchains and platform-native CoW workspaces.
    NativeHost,
}

/// Why a requested target platform string was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UnsupportedTarget {
    #[error("Intel macOS (`{raw}`) is explicitly unsupported (AD-3); supported targets: linux/amd64, linux/arm64, darwin/arm64, windows/amd64, windows/arm64")]
    IntelMacOs { raw: String },
    #[error("unsupported target `{raw}`; supported targets: linux/amd64, linux/arm64, darwin/arm64, windows/amd64, windows/arm64")]
    Unknown { raw: String },
}

/// Logical phase of a synthesized build/test step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepKind {
    Setup,
    Install,
    Build,
    Lint,
    Test,
    Image,
}

/// One deterministic command emitted for a subproject on a target platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCommand {
    pub name: String,
    pub run: String,
    pub kind: StepKind,
}

/// Per-target execution specification for a detected subproject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSpec {
    pub target: TargetPlatform,
    pub runtime: RuntimeKind,
    pub shell: String,
    pub cow_backend: String,
    pub commands: Vec<StepCommand>,
}

/// Distro-specific host package manager tokens that synthesized polyglot plans MUST NEVER emit (AD-3).
pub const FORBIDDEN_DISTRO_PKG_MANAGERS: &[&str] = &[
    "apt-get",
    "apt ",
    "pacman ",
    "dnf ",
    "yum ",
    "apk ",
    "brew ",
    "choco ",
    "winget ",
    "zypper ",
    "emerge ",
    "xbps-install",
];

impl TargetPlatform {
    /// Every supported target platform in canonical order.
    pub const ALL: [TargetPlatform; 5] = [
        TargetPlatform::LinuxAmd64,
        TargetPlatform::LinuxArm64,
        TargetPlatform::DarwinArm64,
        TargetPlatform::WindowsAmd64,
        TargetPlatform::WindowsArm64,
    ];

    /// Parses an OCI platform (`linux/amd64`, `darwin/arm64`, `macos/aarch64`, `windows/x86_64`)
    /// or LLVM/Rust target triple (`x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`,
    /// `aarch64-pc-windows-msvc`). Explicitly rejects Intel macOS (`darwin/amd64`,
    /// `macos/x86_64`, `x86_64-apple-darwin`) with [`UnsupportedTarget::IntelMacOs`].
    pub fn parse(raw: &str) -> Result<Self, UnsupportedTarget> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.is_empty() {
            return Err(UnsupportedTarget::Unknown { raw: raw.to_owned() });
        }
        // OCI `os/arch` (optional `/variant`) form.
        if let Some((os, rest)) = lower.split_once('/') {
            let (arch, extra) = match rest.split_once('/') {
                Some((a, v)) => (a, Some(v)),
                None => (rest, None),
            };
            // Check OS/arch first so `darwin/amd64/v2` is rejected specifically as IntelMacOs.
            let parsed = Self::from_os_arch_raw(os, arch, raw)?;
            // Reject extra unexpected segments beyond optional v8/v1 normalization.
            if extra.is_some_and(|v| v.contains('/') || !matches!(v, "" | "v1" | "v8" | "v8.0" | "8")) {
                return Err(UnsupportedTarget::Unknown { raw: raw.to_owned() });
            }
            return Ok(parsed);
        }
        // Rust / LLVM triple form.
        match lower.as_str() {
            "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl" | "x86_64-linux-gnu" | "x86_64-linux-musl" => Ok(Self::LinuxAmd64),
            "aarch64-unknown-linux-gnu" | "aarch64-unknown-linux-musl" | "aarch64-linux-gnu" | "aarch64-linux-musl" => Ok(Self::LinuxArm64),
            "aarch64-apple-darwin" | "arm64-apple-darwin" => Ok(Self::DarwinArm64),
            "x86_64-apple-darwin" | "x86_64h-apple-darwin" | "amd64-apple-darwin" => Err(UnsupportedTarget::IntelMacOs { raw: raw.to_owned() }),
            "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" | "x86_64-pc-windows-gnullvm" => Ok(Self::WindowsAmd64),
            "aarch64-pc-windows-msvc" | "aarch64-pc-windows-gnullvm" => Ok(Self::WindowsArm64),
            _ => Err(UnsupportedTarget::Unknown { raw: raw.to_owned() }),
        }
    }

    /// Resolves a `(os, arch)` pair into a supported [`TargetPlatform`], rejecting Intel macOS
    /// with [`UnsupportedTarget::IntelMacOs`].
    pub fn from_os_arch(os: &str, arch: &str) -> Result<Self, UnsupportedTarget> {
        let raw = format!("{os}/{arch}");
        Self::from_os_arch_raw(&os.trim().to_ascii_lowercase(), &arch.trim().to_ascii_lowercase(), &raw)
    }

    fn from_os_arch_raw(os: &str, arch: &str, raw: &str) -> Result<Self, UnsupportedTarget> {
        let norm_os = match os {
            "linux" => "linux",
            "darwin" | "macos" | "osx" => "darwin",
            "windows" | "win32" | "win" => "windows",
            _ => return Err(UnsupportedTarget::Unknown { raw: raw.to_owned() }),
        };
        let norm_arch = match arch {
            "amd64" | "x86_64" | "x86-64" | "x64" => "amd64",
            "arm64" | "aarch64" => "arm64",
            _ => return Err(UnsupportedTarget::Unknown { raw: raw.to_owned() }),
        };
        match (norm_os, norm_arch) {
            ("linux", "amd64") => Ok(Self::LinuxAmd64),
            ("linux", "arm64") => Ok(Self::LinuxArm64),
            ("darwin", "arm64") => Ok(Self::DarwinArm64),
            ("darwin", "amd64") => Err(UnsupportedTarget::IntelMacOs { raw: raw.to_owned() }),
            ("windows", "amd64") => Ok(Self::WindowsAmd64),
            ("windows", "arm64") => Ok(Self::WindowsArm64),
            _ => Err(UnsupportedTarget::Unknown { raw: raw.to_owned() }),
        }
    }

    /// Canonical OCI `os/arch` slug (`linux/amd64`, `darwin/arm64`, etc.).
    pub fn oci_slug(self) -> &'static str {
        match self {
            Self::LinuxAmd64 => "linux/amd64",
            Self::LinuxArm64 => "linux/arm64",
            Self::DarwinArm64 => "darwin/arm64",
            Self::WindowsAmd64 => "windows/amd64",
            Self::WindowsArm64 => "windows/arm64",
        }
    }

    /// OCI OS identifier (`linux`, `darwin`, `windows`).
    pub fn os(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::LinuxArm64 => "linux",
            Self::DarwinArm64 => "darwin",
            Self::WindowsAmd64 | Self::WindowsArm64 => "windows",
        }
    }

    /// Kiln `requires:` OS identifier (`linux`, `macos`, `windows`).
    pub fn kiln_os(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::LinuxArm64 => "linux",
            Self::DarwinArm64 => "macos",
            Self::WindowsAmd64 | Self::WindowsArm64 => "windows",
        }
    }

    /// OCI architecture identifier (`amd64`, `arm64`).
    pub fn arch(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::WindowsAmd64 => "amd64",
            Self::LinuxArm64 | Self::DarwinArm64 | Self::WindowsArm64 => "arm64",
        }
    }

    /// Kiln `requires:` architecture identifier (`x86_64`, `aarch64`).
    pub fn kiln_arch(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::WindowsAmd64 => "x86_64",
            Self::LinuxArm64 | Self::DarwinArm64 | Self::WindowsArm64 => "aarch64",
        }
    }

    /// Canonical Rust/LLVM target triple.
    pub fn rust_triple(self) -> &'static str {
        match self {
            Self::LinuxAmd64 => "x86_64-unknown-linux-gnu",
            Self::LinuxArm64 => "aarch64-unknown-linux-gnu",
            Self::DarwinArm64 => "aarch64-apple-darwin",
            Self::WindowsAmd64 => "x86_64-pc-windows-msvc",
            Self::WindowsArm64 => "aarch64-pc-windows-msvc",
        }
    }

    /// Default command shell for this target.
    pub fn default_shell(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::LinuxArm64 | Self::DarwinArm64 => "sh",
            Self::WindowsAmd64 | Self::WindowsArm64 => "pwsh",
        }
    }

    /// Execution runtime class (AD-3 §3: carried Shards microVM on Linux, native host on
    /// Apple Silicon macOS & Windows).
    pub fn runtime_kind(self) -> RuntimeKind {
        match self {
            Self::LinuxAmd64 | Self::LinuxArm64 => RuntimeKind::ShardsMicroVm,
            Self::DarwinArm64 | Self::WindowsAmd64 | Self::WindowsArm64 => RuntimeKind::NativeHost,
        }
    }

    /// Platform-native CoW workspace backend identifier.
    pub fn cow_backend(self) -> &'static str {
        match self {
            Self::LinuxAmd64 | Self::LinuxArm64 => "slates-virtiofs+ficlone",
            Self::DarwinArm64 => "apfs-clonefile",
            Self::WindowsAmd64 | Self::WindowsArm64 => "refs-duplicate-extents",
        }
    }

    /// Converts cleanly to [`crate::work::ops::Platform`].
    pub fn to_ops_platform(self) -> OpsPlatform {
        OpsPlatform::new(self.os(), self.arch(), "")
    }

    pub fn is_linux(self) -> bool {
        matches!(self, Self::LinuxAmd64 | Self::LinuxArm64)
    }

    pub fn is_darwin(self) -> bool {
        matches!(self, Self::DarwinArm64)
    }

    pub fn is_windows(self) -> bool {
        matches!(self, Self::WindowsAmd64 | Self::WindowsArm64)
    }

    pub fn is_unix(self) -> bool {
        !self.is_windows()
    }
}

impl fmt::Display for TargetPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.oci_slug())
    }
}
