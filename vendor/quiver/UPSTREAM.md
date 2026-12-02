# Quiver, vendored

The topic store kiln's bus is (`docs/bus.md`), at Quiver's commit `966ea139a18d590afd64cc3e30ba3807302d42b1`, MIT
(`LICENSE`): upstream's tree less its own copies of Focal's bus and hyper-raft (`vendor/focal-bus`,
`vendor/hyper-raft`), which are kiln's (`vendor/MANIFEST.toml`), and its benchmarks' records. Its record of what it
vendors (`vendor/MANIFEST.toml`, `vendor/patches`) stays, so kiln's pins are checked against Quiver's as kiln's copy
holds them (`scripts/vendor.py`'s `holds_its_pins`).

## Changes from upstream

Each change is recorded in `vendor/patches/quiver/`, applied in this order on upstream's tree (docs/vendoring.md).

| File | Change | Why | Recorded as |
|---|---|---|---|
| `vendor/MANIFEST.toml`, `vendor/patches/hyper-raft/` | Quiver's hyper-raft pin moved to kiln's `2fd413d0` (carrying Q34/Q35 and all upstreamed kiln hyper-raft changes), its upstream `0003`/`0004` patches dropped, and `0001-ramstore-for-tests-alone-the-write-ahead-log-mandatory.patch` matched to kiln's byte for byte | kiln holds one copy of hyper-raft, which Quiver builds on, with one record of its changes (`scripts/vendor.py check`) | `0002-quiver-s-hyper-raft-pin-moves-with-kiln-s.patch` |
| `vendor/patches/focal-bus/0006-the-memory-budget-s-atomic-updates-by-try-update-fetch.patch` | Quiver's record of kiln's sixth focal-bus change, byte for byte | kiln's one focal-bus carries its change 0006, the memory budget's atomic updates by `try_update`, `fetch_update`'s name since Rust 1.99 (kiln's `vendor/focal-bus/UPSTREAM.md`), and a product that vendors the bus records kiln's changes to it (`scripts/vendor.py check`) | `0003-quiver-records-kiln-s-focal-bus-change-for-the-memory-budget.patch` |

The change is offered to Quiver as it stands: it is its record of a change it builds with already, through kiln's
copy of hyper-raft.
