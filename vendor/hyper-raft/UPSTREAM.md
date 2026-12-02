# hyper-raft's shared crates, vendored

The crates Focal's bus, Quiver and Mantle are built on (`vendor/focal-bus`, `vendor/quiver`,
`vendor/mantle`), at one revision of hyper-raft for all of them.

- **Upstream:** https://github.com/hyper-light/hyper-raft, commit
  `2fd413d088ad5d2cf80d289e932c024563a6fadd` (2026-12-01), MIT (`LICENSE`): hyper-raft's branch
  `feat/kiln-upstream-and-hardening` off `main` (`469b6b20`), carrying Q35 (`e0613f52`), `kiln-rt`'s
  UDP local-address support (`IP_PKTINFO`/`IPV6_RECVPKTINFO`), all nine previously vendored kiln
  patches (`0003`–`0011`), Amphora §7.6 lazy/quiet-reopen snapshot serving, and the hardening
  additions across `hyper-swim`, `hyper-liveness`, `hyper-log`, `hyper-raft`, `hyper-durable`,
  `hyper-timing`, and `hyper-transport`. Before it, `e0613f524b0df198cc61dc1e82b33c22d604cf7b`
  (2026-11-13), hyper-raft's branch
  `p/q35-handshake-progress-v1`, not its `main` (`045cf3ff`, which it is one commit past; the branch
  becomes `main` once its consumers' suites pass), the revision Hex and Shards' control link
  (`crates/remote`) take: its hyper-quic gives a connection its negotiated idle timeout (patch Q34,
  `main`'s) and says how far a handshake has advanced (patch Q35, the branch's own), taken with Hex's
  `e19198bd` and Shards' `fa953e3c` (kiln `7096a82cf`; kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step
  17). Before it, `045cf3ff` (2026-11-13), hyper-raft's `main` with Q34, taken with Hex's `c7603b0b`
  (kiln `64f4fb537`); before that, `fb74b59` (2026-11-07), which holds what
  Mantle's `main` at `87ab09e1` snapshots its hyper-* crates at (`5e40eb9`: `0a182ae` and the driver
  fix, a driver reading what its sockets took before it judges its timers, upstream's
  docs/transport.md §4ap), taken with Quiver's `966ea139` for kiln's refresh of Mantle, so kiln holds
  one copy (CP-M1); before that, `main` at `f45fc56` and `8203466` (2026-11-07, a
  member's catch-up read off the log's device and kept a run ahead, for kiln's API runtime program),
  and `0856e05` (2026-11-02), the merge of hyper-raft's `main` (`22d5037`, kiln's CP-T2.2 line) and
  Mantle's `progress-notes-reachable` (`0a182ae`, what Mantle's `main` at `17eb8032` snapshots), made
  for kiln's CP-T10.2; before that, `25cf889` (2026-10-22), `main` since its `main` and `fate-commit`
  lines met (the merge `7d5e536`), which Focal's `bus-replicated` at `f8052a5` took.
- **What is here:** upstream's root manifest and sixteen crates, whole, at upstream's paths:
  `hyper-block`, `hyper-datagram`, `hyper-durable`, `hyper-liveness`, `hyper-log`, `hyper-measure`,
  `hyper-quic`, `hyper-raft`, `hyper-rt`, `hyper-rt-transport`, `hyper-seal`, `hyper-sim`,
  `hyper-swim` (Mantle's, since 0856e05), `hyper-timing`, `hyper-tls`, `hyper-transport`.
- **How it's built:** Quiver's root `Cargo.toml` points the names Focal's bus takes them by at these
  folders (`[patch.crates-io]`); kiln, vendoring Quiver and Mantle, holds the same revision with the
  same changes, its own crates built on it too, but for hyper-rt: kiln builds every crate here on its
  own copy of it, `crates/kiln-rt` (the second change below), and `crates/hyper-rt` stays upstream's.

## Changes from upstream

Each change is recorded in `vendor/patches/hyper-raft/`, applied in this order on upstream's tree.

| File | Change | Why | Recorded as |
|---|---|---|---|
| `crates/hyper-durable/src/lib.rs`, `crates/hyper-durable/Cargo.toml` | `RamStore` compiled only for the crate's own tests or under the `test-store` feature, which a dev-dependency asks for (the crate's own tests ask through one on itself) | the write-ahead log is mandatory in Quiver and kiln: `GroupStore` on a real device, `RamStore` test-only, and a build that names it outside a test fails (kiln's CP-T2.1, T-T2.1.2; Quiver's `crates/quiver/tests/ram_store.rs`) | `0001-ramstore-for-tests-alone-the-write-ahead-log-mandatory.patch` |
| `crates/hyper-block/Cargo.toml`, `crates/hyper-rt-transport/Cargo.toml` | hyper-rt taken by path from kiln's own runtime (`../../../../crates/kiln-rt`), not from `../hyper-rt` | kiln's runtime is its own copy of hyper-rt (kiln's `crates/kiln-rt/ORIGIN.md`), which kiln's `[patch.crates-io]` gives every crate that names hyper-rt: these two take it by path, which a patch can't reach, and two path packages named `hyper-rt` 0.1.0 can't share a lock file. `crates/hyper-rt` here stays upstream's, and no crate kiln builds takes it (hyper-tls takes it only for its own tests, which kiln doesn't build) | `0002-hyper-rt-from-kiln-s-own-runtime-crates-kiln-rt.patch` |

The first change is Quiver's and kiln's policy, not hyper-raft's, so it isn't offered upstream: hyper-durable
calls `RamStore` slates' case (each write complete as it's submitted), and gating it in hyper-raft
would reach slates. Focal's agent agrees (2026-10-22), and notes that Focal names `RamStore` only in a
test module (`focal-consensus`'s `shell_tests.rs`): sharing this copy, it would ask for `test-store`
as a dev-dependency, as kiln's sync tests do.

The second change is kiln's layout alone, so it isn't offered upstream either: upstream's crates take
their sibling, as they should. A fix kiln makes in its copy of hyper-rt goes upstream as kiln-rt's
rules say (kiln's `crates/kiln-rt/ORIGIN.md`).

Nine earlier kiln patches (`0003`–`0011`: `Driver::poll_received`, `ConnectionCommon::set_max_fragment_size`,
Hex's `Endpoint::negotiated`, datagram local-address answering, `Exposure::node_time`,
`resign_without_quorum`, `hold_campaigns`, `Liveness::observed_run`, and serving requested snapshots
on durable compaction) are upstream in `2fd413d0`, so this re-vendor dropped all nine. Hex's other two
changes to hyper-transport (taking hyper-quic without qlog traces and growing spare buffers on demand)
remain left out of kiln's copy (`vendor/hex/UPSTREAM.md`).

An earlier change, IOCP's widened AFD poll issued only once the old one's cancel completes (Jupiter,
2026-10-24), was a fix of hyper-raft's own: hyper-raft carries it since `53a28a0` (with its test,
`392407f`), so the re-vendor at `0856e05` dropped it.

## Taking a newer upstream

`python3 scripts/vendor.py hyper-raft <commit>` takes these crates at that commit and re-applies the
changes above by three-way merge; take it at the revision Quiver and Mantle take, which move with it.
