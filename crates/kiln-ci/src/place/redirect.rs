//! Same-OS + same-architecture peer redirection when local headroom is under pressure (W1-B).
//!
//! Pure integer scoring (`#![cfg_attr(not(test), deny(clippy::float_arithmetic))]`):
//! - Never redirects across OS or CPU architecture boundaries (Linux `amd64` stays on Linux `amd64`,
//!   macOS `arm64` stays on macOS `arm64`, Windows `amd64`/`arm64` stays on matching Windows arch).
//! - Redirects only when the local runner is actively under headroom pressure (`alarmed` or
//!   `pressure_pm > 1000`) AND a connected matching peer is strictly healthier and has enough room.
//! - Deterministic ordering: non-over-budget peers first, then lowest `pressure_pm`, highest free
//!   CPU, highest free memory, and lexicographical name tie-break.

/// A connected or candidate peer runner weighed for same-platform load shedding / redirection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCandidate<'a> {
    pub name: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    /// Available CPU headroom in milli-CPUs (1000 = 1 core).
    pub free_cpu_milli: u64,
    /// Available memory in bytes.
    pub free_mem_bytes: u64,
    /// Headroom pressure ratio in permille (`0` = idle/unknown, `1000` = at budget, `> 1000` = over budget).
    pub pressure_pm: u32,
    /// True while any local headroom target on the peer is actively alarmed.
    pub alarmed: bool,
    /// True while the peer is reachable and accepting work.
    pub connected: bool,
}

/// Selected same-platform peer to redirect work to, with a human-readable explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub peer: String,
    pub why: String,
}

/// Canonical OS token (`linux`, `macos`, `windows`, or trimmed lowercase fallback).
pub fn normalize_os(os: &str) -> &str {
    let os = os.trim();
    if os.eq_ignore_ascii_case("linux") {
        "linux"
    } else if os.eq_ignore_ascii_case("macos") || os.eq_ignore_ascii_case("darwin") {
        "macos"
    } else if os.eq_ignore_ascii_case("windows") || os.eq_ignore_ascii_case("win32") {
        "windows"
    } else {
        os
    }
}

/// Canonical architecture token (`amd64`, `arm64`, or trimmed lowercase fallback).
pub fn normalize_arch(arch: &str) -> &str {
    let arch = arch.trim();
    if arch.eq_ignore_ascii_case("amd64") || arch.eq_ignore_ascii_case("x86_64") || arch.eq_ignore_ascii_case("x64") {
        "amd64"
    } else if arch.eq_ignore_ascii_case("arm64") || arch.eq_ignore_ascii_case("aarch64") {
        "arm64"
    } else {
        arch
    }
}

/// Exact same-OS + same-architecture check (normalized across Go/Rust platform spellings).
pub fn same_platform(a_os: &str, a_arch: &str, b_os: &str, b_arch: &str) -> bool {
    let (ao, bo) = (normalize_os(a_os), normalize_os(b_os));
    let (aa, ba) = (normalize_arch(a_arch), normalize_arch(b_arch));
    !ao.is_empty() && !aa.is_empty() && ao.eq_ignore_ascii_case(bo) && aa.eq_ignore_ascii_case(ba)
}

/// Local runner's platform, pressure, and work requirements for [`select_same_platform_redirect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedirectRequest<'a> {
    pub local_name: &'a str,
    pub local_os: &'a str,
    pub local_arch: &'a str,
    /// Local headroom pressure in permille (`0` = calm, `1000` = at budget, `> 1000` = over budget).
    pub local_pressure_pm: u32,
    /// True while any active (non-passive) local headroom target is alarmed.
    pub local_alarmed: bool,
    /// Required CPU headroom in milli-CPUs.
    pub need_cpu_milli: u64,
    /// Required free memory in bytes.
    pub need_mem_bytes: u64,
}

/// Selects the healthiest connected same-OS + same-arch peer when the local runner is under
/// headroom pressure (`req.local_alarmed || req.local_pressure_pm > 1_000`), returning `None` if
/// local is calm or no strictly healthier matching peer fits `(req.need_cpu_milli, req.need_mem_bytes)`.
pub fn select_same_platform_redirect(req: &RedirectRequest<'_>, peers: &[PeerCandidate<'_>]) -> Option<Redirect> {
    if !req.local_alarmed && req.local_pressure_pm <= 1_000 {
        return None;
    }
    let best = peers
        .iter()
        .filter(|p| {
            p.connected
                && p.name != req.local_name
                && !p.alarmed
                && same_platform(req.local_os, req.local_arch, p.os, p.arch)
                && p.free_cpu_milli >= req.need_cpu_milli
                && p.free_mem_bytes >= req.need_mem_bytes
                && (req.local_alarmed || p.pressure_pm < req.local_pressure_pm)
        })
        .min_by_key(|p| {
            (
                p.pressure_pm > 1_000,
                p.pressure_pm,
                u64::MAX.saturating_sub(p.free_cpu_milli),
                u64::MAX.saturating_sub(p.free_mem_bytes),
                p.name,
            )
        })?;
    let why = if req.local_alarmed {
        format!(
            "local {}/{} runner {} is under headroom alarm; redirecting to calmer peer {} ({}/{} free CPU {}m, pressure {}‰)",
            req.local_os, req.local_arch, req.local_name, best.name, best.os, best.arch, best.free_cpu_milli, best.pressure_pm
        )
    } else {
        format!(
            "local {}/{} runner {} is at {}‰ headroom pressure; redirecting to peer {} ({}‰, {}m CPU free)",
            req.local_os, req.local_arch, req.local_name, req.local_pressure_pm, best.name, best.pressure_pm, best.free_cpu_milli
        )
    };
    Some(Redirect { peer: best.name.to_owned(), why })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer<'a>(name: &'a str, os: &'a str, arch: &'a str, cpu_m: u64, mem: u64, pressure_pm: u32) -> PeerCandidate<'a> {
        PeerCandidate { name, os, arch, free_cpu_milli: cpu_m, free_mem_bytes: mem, pressure_pm, alarmed: false, connected: true }
    }

    #[test]
    fn same_platform_normalizes_os_and_arch_and_never_crosses_boundaries() {
        assert!(same_platform("linux", "x86_64", "linux", "amd64"));
        assert!(same_platform("macos", "aarch64", "darwin", "arm64"));
        assert!(same_platform("windows", "x64", "windows", "amd64"));
        assert!(!same_platform("linux", "amd64", "macos", "amd64"));
        assert!(!same_platform("linux", "amd64", "linux", "arm64"));
        assert!(!same_platform("windows", "arm64", "macos", "arm64"));
        assert!(!same_platform("", "amd64", "", "amd64"));
    }

    #[test]
    fn redirect_prefers_healthiest_same_os_same_arch_peer_and_never_crosses_platform() {
        let gib = 1u64 << 30;
        let peers = [
            // Faster/freer, but wrong OS -> MUST be ignored.
            peer("mac-idle", "darwin", "aarch64", 16_000, 64 * gib, 0),
            // Same OS, wrong arch -> MUST be ignored.
            peer("linux-arm", "linux", "arm64", 16_000, 64 * gib, 0),
            // Same platform, disconnected -> MUST be ignored.
            PeerCandidate { connected: false, ..peer("linux-down", "linux", "amd64", 16_000, 64 * gib, 0) },
            // Same platform, alarmed -> MUST be ignored.
            PeerCandidate { alarmed: true, ..peer("linux-alarm", "linux", "amd64", 16_000, 64 * gib, 200) },
            // Same platform, healthy, moderate pressure.
            peer("linux-b", "linux", "x86_64", 12_000, 32 * gib, 400),
            // Same platform, healthy, lowest pressure -> WINNER.
            peer("linux-a", "linux", "amd64", 8_000, 32 * gib, 150),
        ];

        let req = |arch, pm, alarmed, cpu_m| RedirectRequest {
            local_name: "local",
            local_os: "linux",
            local_arch: arch,
            local_pressure_pm: pm,
            local_alarmed: alarmed,
            need_cpu_milli: cpu_m,
            need_mem_bytes: 2 * gib,
        };

        // Calm local runner -> no redirect.
        assert_eq!(select_same_platform_redirect(&req("amd64", 800, false, 2_000), &peers), None);

        // Pressured local runner -> redirects to `linux-a` (same OS+arch, lowest pressure).
        let pick = select_same_platform_redirect(&req("x86_64", 1_600, false, 2_000), &peers);
        assert_eq!(pick.as_ref().map(|r| r.peer.as_str()), Some("linux-a"));

        // If need exceeds `linux-a`'s free CPU (10 cores), redirects to `linux-b` (12 cores).
        let big = select_same_platform_redirect(&req("amd64", 1_600, true, 10_000), &peers);
        assert_eq!(big.as_ref().map(|r| r.peer.as_str()), Some("linux-b"));

        // If no same-platform peer fits (20 cores), returns None rather than crossing OS/arch.
        assert_eq!(select_same_platform_redirect(&req("amd64", 1_600, true, 20_000), &peers), None);
    }
}
