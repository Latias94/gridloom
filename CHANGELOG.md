# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0]

- Exact mixed numeric comparison, Unicode lowercase text matching, and revisioned host comparators and predicates.
- Adaptive sparse variable-height axes and bounded measurement registration; sticky group headers preserve scroll anchors as rows are measured or folded.
- Bounded multi-level grouping, direct-match group and footer aggregates, and self-excluding column facets (`FacetOrder::ByValue` / `FacetOrder::FirstSeen`, plus stateless `compute_column_facets`). Analytics reject incomplete coverage or unresolved filter membership.
- Configurable pin demotion (`PinDemotionPolicy::PreserveCenter` / `Never`), filtered tree disclosure (`FilterExpandPolicy::AutoExpandAncestors` / `PreserveExpansion`), and transactional runtime schema/height mutators (`set_columns`, `set_header_groups`, `set_default_row_height`, `set_default_row_height_with_source`).
- Segmented remote trees with branch-local gaps and unknown tails. Paging generations fence stale replies and gaps independently of row-identity select-all and its exclusions.
- RTL center-pane layout, pinned top and bottom data or summary rows, full-width group headers, and mouse and keyboard folding.
- Field-scoped hit and paste versions, structure-validated frame leases, and explicit paste behavior for synthetic rows. Expanded dual-host, geometry-oracle, and zero-allocation regression coverage.

## [0.1.0] - 2026-12-15

Initial public release of **Gridloom** (`gridloom-core` and `gridloom`), a pure-Rust `#![no_std] + alloc`, `#![forbid(unsafe_code)]` headless Data Grid and `TreeGrid` engine.

### Added

- **Monomorphic zero-dependency kernel (`gridloom-core`):**
  - Strictly `#![no_std] + alloc`, `#![forbid(unsafe_code)]`, `Send + Sync`, MSRV `1.88`, Edition `2024`, and `wasm32-unknown-unknown` compatible.
  - Short read-lease traits (`DataSource`, `TreeTopologySource`, `BatchSource`) with capability negotiation (`SourceCapabilities`, `ExecutionPlan`, `PageRequestTracker`).
  - Sealed single-authority `GridEngine` and lightweight read-only `TableView`.
- **Fixed-point geometry, axes, and zero-allocation projection:**
  - `SubPx` (`1 px = 64 SubPx`) and `ScaleQ16` fractional-DPI snapping with watertight 3-pane horizontal pinning (`Left` / `Center` / `Right`), priority-ordered pin demotion, and multi-level column header compilation.
  - Fixed-height and chunked Fenwick variable-height `RowAxis` with transactional `RowMeasurementStore` (precedence `source override > generic override > source measurement > default`) and scroll-anchor reconciliation (`AnchorMode`).
  - Caller-owned `FrameBuffers` pre-flighted via `FrameRequirements`, guaranteeing 0-byte steady-state allocations across `project_into` and `hit_test`.
- **Unified query pipeline and DAG-safe `TreeGrid`:**
  - Multi-key total-order sorting (`SortSpec`, `SortKeySpec`, Schwartzian primary-key prefetch) and iterative stack-safe 3-valued `FilterExpr` evaluation.
  - Iterative `TreeIndex` (tested to 100,000+ depth) separating entity `RowId` from path `OccurrenceId`, explicit boolean expansion overrides (immune to node remounts), and reversible ancestor-preserving filter expansion scopes (`ParentMatchPolicy`).
- **Desktop interaction, transactional editing, OCC history, and clipboard:**
  - Capture-first pointer `GestureFsm`, `CompactSelection` + 2D `VisualRangeSelection`, token-verified `HitHint`s, and `begin/extend_selection_range_with_token`.
  - Strong-atomic `InteractionState` / `GridEngine::reduce` into caller-bounded `EffectQueue` with live resize previews isolated from committed layout and per-column + source-switch anti-ABA gesture fences.
  - Optimistic concurrency `WriteTarget`, `ValidatedPatchBatch`, `VerifiedSettlement`, `UndoStack`, and configurable `HistoryOwner` (`Host` default, `Grid`, `Disabled`) enforcing authoritative `DataSource::version_scope()`.
  - Streaming bounded RFC-4180 CSV and plain/quoted TSV codecs (`ClipboardSink`, `BoundedStringSink`, `export_range_tsv`, `export_range_csv`, `plan_paste_patches`).
- **Ergonomic facade (`gridloom`):**
  - Re-exports `gridloom-core` plus `prelude`, `SliceSource` (with optional `O(log N)` indexed keys), `OwnedTableSource` (anti-ABA row IDs and atomic/partial OCC patches), and `OwnedTreeSource` (referentially integral multi-occurrence DAGs).
  - Optional `serde` feature providing versioned `LayoutSnapshot` v2 (`capture_layout` / `apply_layout`) preserving responsive `Flex` / `Auto` policies and full sort specs.
  - Runnable examples (`flat_table`, `tree_grid`, `edit_undo_clipboard`, `layout_snapshot`) and comprehensive rustdoc.
- **Verification & benchmarking workspace (`gridloom-testkit`, `gridloom-bench`):**
  - Linear and pixel-by-pixel DPI reference oracles, 10,000-frame 0-allocation `GlobalAlloc` gate, deterministic dual-host trace replay harness, `proptest` invariant suites, and Criterion microbenchmarks.

[Unreleased]: https://github.com/Latias94/gridloom/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/Latias94/gridloom/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Latias94/gridloom/releases/tag/v0.1.0
