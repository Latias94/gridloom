# Gridloom Agent Guide

## Verification Commands

Run all gates before committing. Use an isolated `--target-dir` when running parallel worktrees.

```sh
python scripts/check_boundaries.py
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p gridloom-core --all-targets --no-default-features -- -D warnings
cargo check -p gridloom-core --no-default-features --target wasm32-unknown-unknown
cargo nextest run --workspace --all-features
cargo nextest run -p gridloom-core --no-default-features
cargo test --workspace --doc --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
cargo check -p gridloom-bench --benches --all-features
```

## Non-Inferable Repository Invariants

- **`gridloom-core` dependency purity**: `crates/gridloom-core` stays `#![no_std]` (`extern crate alloc`), `#![forbid(unsafe_code)]`, with **zero third-party runtime dependencies** (`serde` stays optional in `gridloom`, never a required dep of `gridloom-core`). Enforced by `scripts/check_boundaries.py`.
- **Single-authority state ownership**: `GridEngine` / `GridState` is the sole writer of display order, selection, focus, and logical scroll. Host adapters normalize events, draw `GridViewSnapshot`, and execute `Effect`s without duplicating mutable table/selection/scroll state.
- **Anti-ABA write identity**: Every durable write target carries `(SourceId, RowId, FieldId, RecordVersion)`. Never key writes or OCC checks on `ViewRank`, `Slot`, or a whole-table revision. Switch-source invalidates history, selection, and in-flight requests.
- **DAG-safe tree identity**: Flat data uses `DataSource`; hierarchical or multi-occurrence trees supply an optional `TreeTopologySource` mapping `(OccurrenceId, RowId, parent_occurrence)`. Tree expansion overrides store explicit desired `bool` values (`base_overrides` + `filter_overrides`), never depth-dependent XOR toggles.
- **Zero-allocation hot path**: `project_into` and `hit_test` never access `DataSource` and allocate `0 B` once `FrameBuffers` satisfy `FrameRequirements`. On `CapacityError`, `project_into` never publishes a partial frame and `reduce` leaves state and `EffectQueue` unchanged (strong atomicity).
- **Watertight fixed-point geometry**: Global row counts and prefixes stay `u64` in `SubPx` (`1 logical px = 64 subpx`) with `checked_*` arithmetic; convert to local signed offsets only after subtracting viewport origin. Physical edges snap via `round((origin + edge) * scale)` and derive cell size by adjacent edge subtraction.
- **Single history ownership**: `HistoryOwner` defaults to `HistoryOwner::Host` so host applications (e.g. Fret/editors) never suffer dual Undo stacks. Opt into `HistoryOwner::Grid(HistoryBudget)` explicitly for standalone grids.
- **Property-test budget**: Keep local `proptest` defaults lightweight (`32–48` cases) and honor `PROPTEST_CASES` in CI/nightly. Never hardcode `std::thread::sleep` or ambient clocks.

## Architecture References

- Subsystem boundaries and data/control flow: [ARCHITECTURE.md](ARCHITECTURE.md)
- Architectural Decision Records:
  - [ADR-0001: Identity, DAG Topology, and Anti-ABA Writes](docs/adr/0001-identity-topology-and-anti-aba.md)
  - [ADR-0002: Short-Lease DataSource and Multi-Stage ExecutionPlan](docs/adr/0002-short-lease-datasource-and-execution-plan.md)
  - [ADR-0003: Fixed-Point Axes, Three-Pane Geometry, and Zero-Alloc Projection](docs/adr/0003-axis-geometry-and-zero-alloc-projection.md)
  - [ADR-0004: Atomic Reducer, Explicit Tree Overlays, and Single History Ownership](docs/adr/0004-atomic-reducer-and-single-history-ownership.md)
  - [ADR-0005: v0.3 Host Ergonomics and Transactions](docs/adr/0005-v03-host-ergonomics-and-transactions.md)
