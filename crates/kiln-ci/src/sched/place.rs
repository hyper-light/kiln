//! Placement by headroom (docs/ci.md W05-R03, docs/runners.md §5), shaped as kiln-seams'
//! `Placement` (docs/seams.md): what work needs and the nodes in, a node or a refusal saying why
//! out. The engine and the v1 dispatcher place through it ([`place`], [`fits`], [`before`]), and
//! reach ranks by the same [`Headroom::fullness`], so Hex's placement (CP-T7.1) can take the
//! rule's place without any of them changing.

use std::cmp::Ordering;

use super::state::{Headroom, Resources, TargetUse};

/// A node as placement weighs it (kiln-seams' `NodeUse`, its use live): its name, and its
/// headroom by its latest sample, what was placed there since counted in use (`None`: no fresh
/// sample, and it's placed as before samples).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Node<'a> {
    pub name: &'a str,
    pub headroom: Option<Headroom>,
}

/// No node takes the work (kiln-seams' `Refusal::Unplaceable`): why, in words, and the nodes it
/// would leave past the target, by name.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{why}")]
pub struct Unplaceable {
    pub why: String,
    pub past: Vec<String>,
}

/// Whether work needing `needs` leaves a node within `target` of its CPUs and of its memory
/// ([`TargetUse`]: a share, or derived for the node). One without a sample is placed as before
/// samples were: within it.
pub fn fits(needs: &Resources, headroom: Option<&Headroom>, target: impl Into<TargetUse>) -> bool {
    let target = target.into();
    headroom.is_none_or(|h| h.within(needs, target))
}

/// Which of two nodes work needing `needs` goes to first: the one it leaves the more headroom
/// ([`Headroom::fullness`]); nodes without a fresh sample after those, in the caller's order.
pub fn before(needs: &Resources, a: Option<&Headroom>, b: Option<&Headroom>) -> Ordering {
    let full = |h: Option<&Headroom>| h.map_or(f64::INFINITY, |h| h.fullness(needs));
    full(a).total_cmp(&full(b))
}

/// Where work needing `needs` goes, of `nodes` (W05): of those it leaves within `target`
/// ([`fits`]), the one it leaves the most headroom ([`before`]), a tie going to the one given
/// first. None within the target: why, what each would have in use with it. In floats, as
/// [`Headroom`] is (docs/ci.md W05-R29 names it).
#[allow(clippy::float_arithmetic)]
pub fn place<'a>(needs: &Resources, nodes: &[Node<'a>], target: impl Into<TargetUse>) -> Result<&'a str, Unplaceable> {
    let target = target.into();
    if let Some(n) = nodes.iter().filter(|n| fits(needs, n.headroom.as_ref(), target)).min_by(|a, b| before(needs, a.headroom.as_ref(), b.headroom.as_ref())) {
        return Ok(n.name);
    }
    if nodes.is_empty() {
        return Err(Unplaceable { why: "there are no nodes".into(), past: Vec::new() });
    }
    // Every node has a fresh sample here (one without fits): what each would pass the target by.
    let mut each: Vec<(&str, String)> = nodes
        .iter()
        .filter_map(|n| {
            let h = n.headroom?;
            let (cpu, mem) = h.use_with(needs);
            let (to_cpu, to_mem) = target.of(&h);
            let (what, share, to) = if mem - to_mem > cpu - to_cpu { ("memory", mem, to_mem) } else { ("CPUs", cpu, to_cpu) };
            let of = if matches!(target, TargetUse::Derived) { format!(" of {:.0}%", to * 100.0) } else { String::new() };
            Some((n.name, format!("{}'s {what} would be at {:.0}%{of}", n.name, share * 100.0)))
        })
        .collect();
    each.sort();
    let within = match target {
        TargetUse::Set(t) => format!("{:.0}%", t * 100.0),
        TargetUse::Derived => "its target use".to_owned(),
    };
    let why = format!("no node stays within {within} with it: {}", each.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join(", "));
    Err(Unplaceable { why, past: each.into_iter().map(|(n, _)| n.to_owned()).collect() })
}

/// Same-OS + same-architecture filtered placement wrapper over [`place`]: keeps only nodes whose
/// `(os, arch)` matches `(required_os, required_arch)` before scoring headroom, guaranteeing
/// redirection never crosses platform boundaries.
pub fn place_same_platform<'a>(
    needs: &Resources,
    required_os: &str,
    required_arch: &str,
    nodes: &[(Node<'a>, &str, &str)],
    target: impl Into<TargetUse>,
) -> Result<&'a str, Unplaceable> {
    let matching: Vec<Node<'a>> = nodes
        .iter()
        .filter(|(_, os, arch)| crate::place::redirect::same_platform(required_os, required_arch, os, arch))
        .map(|(n, _, _)| *n)
        .collect();
    if matching.is_empty() {
        return Err(Unplaceable {
            why: format!("no {required_os}/{required_arch} nodes available"),
            past: Vec::new(),
        });
    }
    place(needs, &matching, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sched::state::{Cpus, Sample};

    const GIB: u64 = 1 << 30;

    fn node(name: &str, busy: f64, used_gib: u64, io: f64) -> Node<'_> {
        Node { name, headroom: Some(Headroom::of(&Sample { cpus: 32, busy, load1: 0.0, mem_total: 64 * GIB, mem_used: used_gib * GIB, io_full: Some(io), mem_full: None })) }
    }

    /// W05 step 5: placement's shape, kiln-seams' `Placement`'s: needs and nodes in, a node or why
    /// not out. The node left the most headroom within the target; I/O pressure counting against
    /// one; nodes without a sample after those, in the order given; none within, why, naming what
    /// each would pass it by.
    #[test]
    fn needs_and_nodes_in_a_node_or_why_not_out() {
        let four = Resources { cpu: Cpus::whole(4), mem: 2 * GIB, ..Resources::default() };
        let (a, b, c) = (node("a", 0.8, 16, 0.0), node("b", 0.3, 16, 0.0), node("c", 0.3, 16, 30.0));
        // a would pass the target; c's disk counts against it, whichever comes first.
        assert_eq!(place(&four, &[a, b, c], 0.85), Ok("b"));
        assert_eq!(place(&four, &[c, b], 0.85), Ok("b"));
        // Even, the first given; one without a sample only once no sampled one fits.
        assert_eq!(place(&four, &[node("d", 0.3, 16, 0.0), b], 0.85), Ok("d"));
        let unknown = Node { name: "e", headroom: None };
        assert_eq!(place(&four, &[unknown, a, b], 0.85), Ok("b"));
        assert_eq!(place(&four, &[unknown, a], 0.85), Ok("e"));
        // None within the target: why, a short of CPUs, b of memory.
        let big = Resources { cpu: Cpus::whole(5), mem: 42 * GIB, ..Resources::default() };
        assert_eq!(
            place(&big, &[b, a], 0.85),
            Err(Unplaceable { why: "no node stays within 85% with it: a's CPUs would be at 96%, b's memory would be at 91%".into(), past: vec!["a".into(), "b".into()] })
        );
        assert_eq!(place(&four, &[], 0.85), Err(Unplaceable { why: "there are no nodes".into(), past: Vec::new() }));
        assert!(fits(&four, None, 0.85) && !fits(&four, a.headroom.as_ref(), 0.85));
        assert_eq!(before(&four, b.headroom.as_ref(), None), Ordering::Less);
    }

    #[test]
    fn place_same_platform_never_crosses_os_or_arch() {
        let four = Resources { cpu: Cpus::whole(4), mem: 2 * GIB, ..Resources::default() };
        let nodes = [
            (node("mac-free", 0.05, 4, 0.0), "darwin", "aarch64"),
            (node("linux-arm-free", 0.05, 4, 0.0), "linux", "arm64"),
            (node("linux-x64-ok", 0.40, 16, 0.0), "linux", "x86_64"),
        ];
        assert_eq!(place_same_platform(&four, "linux", "amd64", &nodes, 0.85), Ok("linux-x64-ok"));
        assert!(place_same_platform(&four, "windows", "amd64", &nodes, 0.85).is_err());
    }
}
