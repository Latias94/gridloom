# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-23

### Added
- Desktop interactions now include resize hover feedback, double-click auto-fit requests, drag thresholds, progressive two-axis edge scrolling beyond the viewport, selection-aware context menus, direction-aware tree arrows, and Shift+Wheel with row and body scaling.
- `Input::Action(GridAction)` supports custom keymaps and host commands. `default_key_action` exposes the desktop bindings. `CommitEdit` accepts any `GridMove` or no advance and moves only after a verified write. Explicit cancellation works during IME composition.
- `InteractionConfig` replaces the individual drag-scroll, outside-click, Tab boundary and edit-advance methods from earlier 0.3 previews. Use `interaction_config`, `set_interaction_config` or `with_interaction_config` on `GridEngine` and `InteractionState`. Escape unwinds one interaction layer at a time.
- **Measurement & height lifecycle APIs**: `clear_row_measurements(_with_source)`, `retain_row_measurements(_with_source)`, `invalidate_row_measurements_except_width_sig(_with_source)`, `reconcile_measurement_identities` (three-state safe on windowed sources), `clear/retain_row_height_overrides(_with_source)`, `record_row_measurements(_with_source)` batched height updates, `StaleHeightPolicy::{KeepUntilMeasured, RevertToFallback}`, `height_driving_width_signature()`, `auto_invalidate_height_driving`, and an `O(1)` `RowAxis::fixed` fast path when clearing measurements with zero overrides.
- **`WidthPolicy::Auto` measured column widths**: `measured_column_width`, `set_measured_column_width`, `clear_measured_column_width`, and `clear_measured_column_widths` on both `GridEngine` and `TableView` (`preview > manual > measured > fallback`), kept cleanly separate from persisted `manual_widths`.
- **Zero-allocation snapshot helpers & external headers**: `GridViewSnapshot::display_rows()`, `columns_in_visual_order()`, `columns_in_pane()`, `column_by_visual_index()`, `center_clip_subpx()`, `unoccluded_body_clip_y()`, `pane_clips_subpx`, `content_point_subpx()`, `HeaderFragment` `col_start`/`col_end`, `SelectionFragment` `range_index`/`active`, `LogicalHeaderCell` + `project_logical_headers(_into)` (including `header_row_height_subpx == 0`), and `SolvedColumns` / `RowAxis` range overlap helpers.
- **Sticky-safe navigation & scroll anchoring**: `scroll_offset_for_rank`, `reveal_row_scroll_offset`, `reveal_column_scroll_offset`, `page_row`, `scroll_to_row(_with_source)`, lease-aware `capture_scroll_anchor_with_source` / `scroll_to_with_source` / `scroll_by_with_source` / `set_viewport_with_source`, `HorizontalAnchorMode::KeepLeadingCenterColumn`, and symmetric pinned-band getters (`pinned_row_specs`, `row_axis_for_band`, `row_height_at`).
- **Remote passthrough, paging & analytics**: `ProjectionMode::RemotePassthrough`, wired `SourceCapabilities::remote_grouping`, `FlatTailPolicy::Placeholder`, `DataSource::snapshot_revision()`, `PreparedView::snapshot_revision()`, `PreparedView::{locate_display_key_with_source, source_ordinal_at, data_row_count, nth_data_rank, next_page_hint}`, `GridEngine::{make_page_key, accept_page_reply, set_page_request_budget}`, `PageRequestTracker::{pending, iter_pending, cancel, retain, capacity, remaining}`, `GroupKeyMode::TypedExact`, `Aggregation::SumExact` (`group/footer_aggregates_exact`), read-only `column_facets_for_query`, and `set_filter_expr`.
- **Transactional editing, Host Undo & scoped effects**: `GridError::ActiveEditConflict`, `Input::SetDraftValue`, `EditSessionId`-scoped `TextInput`/`ImeComposition`, `plan_paste_patches_with`, `WriteSettlement` + `Effect::WriteSettled` + `take/drain_write_settlements` + `dropped_write_settlements`, `HistoryRecordOutcome::SkippedOverBudget` + `Effect::HistoryBarrier`, `EffectOwner` (`Effect::owner` / `is_engine_effect`), `EffectQueue::{capacity, len, is_empty, drain}`, `GridEngine::{active_edit, in_flight_write}`, `KeyCode::Paste`/`Cut` effects, DAG occurrence/subtree selection (`select_tree_subtree`, `retire_selection_identities`, `clear_selection_preserving_focus`), `TreeDisclosureMetrics` + `tree_disclosure_rect` + `hit_hint_for_tree`, `resolve_pending_focus`, `navigation_target`, `DragScrollConfig` 2D auto-scroll with sub-millisecond remainder accumulation, and dynamic variable-height `PageUp`/`PageDown`.
- **Transactional column layouts, `TableView` parity & facade v6**: `ColumnLayoutPatch` + `apply_column_layout(_with_default_height)` + `try_set_direction`, unified `ViewportLayoutKernel` powering full `TableView` parity & scroll clamping, unified bounded `SourceStagingTable` (`clear_staged_source`, `clear_all_staged_sources`, `staged_source_count`, `set_max_staged_sources`), persistent nested/filtered group path intents, `SliceSource::try_with_row_id_indexed` + `DuplicateRowIdError`, `LayoutSnapshot` v6 (`PresentationSnapshot`, `TreeLayoutSnapshot`, `capture/apply_table_layout`), source-scoped `ViewStateSnapshot` v1 (`capture/apply_view_state`), `docs/HOST_INTEGRATION_GUIDE.md`, and `docs/adr/0005-v03-host-ergonomics-and-transactions.md`.

### Breaking Changes
- `ReduceContext` gained `drag_edge`, `edit_origin`, `tree_nav`, and `wheel_line_subpx`. `GestureFsm::BoxSelecting` tracks its press position, press cell, and drag state. Exhaustive effect handlers must route `AutoFitColumn`, `RequestContextMenu`, and `FocusBoundaryExited` to the host.
- `Input::TextInput` and `Input::ImeComposition` now carry `session_id: EditSessionId`.
- `Effect::ToggleSort`, `Effect::ToggleExpand`, `Effect::SetExpanded`, `Effect::SetGroupExpanded`, and `Effect::EnsureCellVisible` carry source/epoch stamps. `SetExpanded` now requires `view_epoch` to reject deferred disclosure changes across filter scopes.
- `GridEngine::clear_override` / `clear_overrides` renamed to `clear_group_expansion_override` / `clear_group_expansion_overrides`.
- `LAYOUT_SNAPSHOT_VERSION` bumped from `5` to `6`.
- `HeaderFragment`, `SelectionFragment`, and `GridViewSnapshot` gained new public fields (`col_start`/`col_end`, `range_index`/`active`, `pane_clips_subpx`).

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

[Unreleased]: https://github.com/Latias94/gridloom/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/Latias94/gridloom/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Latias94/gridloom/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Latias94/gridloom/releases/tag/v0.1.0
