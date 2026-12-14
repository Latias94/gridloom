# Gridloom

**Pure-Rust (`#![no_std] + alloc`, `#![forbid(unsafe_code)]`) headless Data Grid & TreeGrid engine.**

Gridloom unifies **Table** data semantics (column trees, multi-level headers, total-order sorting, filtering, DAG-safe TreeGrid, multi-stage `ExecutionPlan` for local and remote sources) and **Grid** spatial/desktop interaction (fixed-point `SubPx` axes, 3-pane pinned geometry, watertight fractional-DPI snapping, 0-allocation `project_into` & `hit_test`, `CompactSelection` + 2D range selection, gestures, transactional editing, and single-authority `HistoryOwner`).

## Crates

- `gridloom-core`: Zero-dependency `#![no_std] + alloc` kernel (`#![forbid(unsafe_code)]`, `Send + Sync`, MSRV 1.88).
- `gridloom`: Ergonomic facade re-exporting `gridloom-core` with `std` convenience sources (`SliceSource`, `OwnedTableSource`, `OwnedTreeSource`) and optional `serde` support.
- `gridloom-testkit`: Linear reference oracles, pixel-by-pixel DPI oracle, counting allocator (0-alloc verification), deterministic dual-host trace replay harness, and `proptest` suites.
- `gridloom-bench`: Criterion benchmarks for 1M × 200 grids, hit-testing, sorting, and TreeGrid filtering.

## Design Pillars

- **Monomorphic core + short read leases**: Zero `T` generics or `'world` lifetimes leak into `GridEngine` / `GridState`.
- **Anti-ABA durable write targets**: Writes and OCC checks bind `(SourceId, RowId, FieldId, RecordVersion)`, never `ViewRank` or whole-table revision.
- **First-class DAG-safe TreeGrid**: Separate `RowId` (write entity) and `OccurrenceId` (tree path appearance), explicit boolean expansion overrides, and reversible ancestor-preserving filter views.
- **Zero-allocation steady-state frames**: `FrameRequirements` pre-flights capacities; `project_into` and `hit_test` never call `DataSource` and allocate `0 B`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
