#![no_std]
#![forbid(unsafe_code)]
//! Pure-Rust `#![no_std]` + `alloc` headless Data Grid & `TreeGrid` kernel.
//!
//! `gridloom-core` has **zero third-party runtime dependencies**, forbids `unsafe`
//! crate-wide, and exposes a strictly monomorphic (`Send + Sync`) architecture with no
//! business-row type parameters or retained host data borrows.
//!
//! Most application consumers should depend on the ergonomic [`gridloom`](https://docs.rs/gridloom)
//! facade crate, which re-exports everything in `gridloom-core` alongside in-memory data sources
//! and optional `serde` layout snapshots. Depend on `gridloom-core` directly when embedding inside
//! custom `#![no_std]`, WASM, or zero-dependency UI runtimes.
//!
//! # Architecture at a Glance
//!
//! - **Monomorphic core + short read leases** ([`source`]): Hosts implement [`DataSource`] (and
//!   optionally [`TreeTopologySource`]) and lend `&dyn DataSource` only during [`GridEngine::prepare`],
//!   hit resolution, and clipboard operations.
//! - **Fixed-point geometry & 0-allocation projection** ([`units`], [`axis`], [`mod@column`], [`geometry`]):
//!   Subpixel coordinates (`1 px = 64 SubPx`), watertight fractional-DPI snapping, 3-pane horizontal
//!   pinning (`Left` / `Center` / `Right`), multi-level header trees, and caller-owned [`FrameBuffers`]
//!   so [`GridEngine::project_into`] and [`GridEngine::hit_test`] perform **0 heap allocations** and
//!   never call back into [`DataSource`].
//! - **Unified Table + `TreeGrid` query pipeline** ([`plan`], [`tree`], [`pipeline`]): Total-order
//!   multi-key sorting, 3-valued [`FilterExpr`] evaluation, iterative stack-safe [`TreeIndex`]
//!   (supports 100k+ depth without recursion), multi-occurrence DAG identity (`RowId` vs
//!   `OccurrenceId`), and reversible ancestor-preserving filtered expansion state.
//! - **Atomic desktop interaction & anti-ABA OCC writes** ([`selection`], [`interaction`], [`edit`],
//!   [`clipboard`]): Bounded [`EffectQueue`] commits (strong atomicity on [`CapacityError`]),
//!   capture-first pointer gestures, token-verified hit hints, optimistic concurrency
//!   [`WriteTarget`]s, configurable [`HistoryOwner`], and streaming bounded TSV/CSV codecs.
//!
//! # Minimal `#![no_std]` Kernel Example
//!
//! ```rust
//! use gridloom_core::{
//!     CellValue, ColId, ColumnDef, ColumnFlags, Count, DataSource, EffectQueue, FieldId,
//!     FrameBuffers, GridEngine, PinZone, Read, RecordVersion, RowId, SUBPX_PER_PX, ScaleQ16,
//!     SourceCapabilities, SourceId, Viewport, WidthPolicy,
//! };
//!
//! struct StaticRows;
//!
//! impl DataSource for StaticRows {
//!     fn source_id(&self) -> SourceId { SourceId(1) }
//!     fn revision(&self) -> u64 { 1 }
//!     fn capabilities(&self) -> SourceCapabilities { SourceCapabilities::local_complete() }
//!     fn count(&self) -> Count { Count::Exact(2) }
//!     fn row_at(&self, ordinal: u64) -> Read<RowId> {
//!         (ordinal < 2).then_some(RowId(ordinal + 1)).map_or(Read::Missing, Read::Value)
//!     }
//!     fn record_version(&self, row: RowId) -> Read<RecordVersion> {
//!         (row.0 == 1 || row.0 == 2).then_some(RecordVersion(1)).map_or(Read::Missing, Read::Value)
//!     }
//!     fn cell(&self, row: RowId, _field: FieldId) -> Read<CellValue<'_>> {
//!         match row.0 {
//!             1 => Read::Value(CellValue::Text("alpha")),
//!             2 => Read::Value(CellValue::Text("beta")),
//!             _ => Read::Missing,
//!         }
//!     }
//! }
//!
//! let cols = vec![ColumnDef {
//!     id: ColId(1),
//!     field: FieldId(0),
//!     width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
//!     min_subpx: 40 * SUBPX_PER_PX,
//!     max_subpx: 400 * SUBPX_PER_PX,
//!     pin: PinZone::Center,
//!     visible: true,
//!     pin_priority: 0,
//!     flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
//!     format_id: 0,
//!     compare_id: 0,
//!     editor_id: None,
//! }];
//! let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
//! engine.set_viewport(Viewport {
//!     width_subpx: 400 * SUBPX_PER_PX,
//!     height_subpx: 200 * SUBPX_PER_PX,
//!     header_row_height_subpx: 28 * SUBPX_PER_PX,
//!     scale: ScaleQ16::ONE,
//!     ..Viewport::default()
//! }).unwrap();
//! let mut effects = EffectQueue::new(16);
//! engine.prepare(&StaticRows, &mut effects).unwrap();
//!
//! let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
//! let snap = engine.project_into(&mut buffers).unwrap();
//! assert_eq!(snap.rows.len(), 2);
//! ```

extern crate alloc;

pub mod analytics;
pub mod axis;
pub mod clipboard;
pub mod column;
mod dataset;
pub mod edit;
pub mod engine;
pub mod error;
pub mod geometry;
mod gesture;
pub mod group;
pub mod id;
pub mod interaction;
mod layout_state;
pub mod pipeline;
pub mod plan;
mod protocol;
pub mod selection;
pub mod source;
pub mod table_view;
pub mod tree;
pub mod units;

pub use analytics::{AggregateValue, Aggregation, ColumnFacets, FacetOrder, compute_column_facets};
pub use axis::{
    AnchorMode, BLOCK_LEN, HeightMutationStatus, MAX_CHUNKED_ROW_HEIGHT_SUBPX, MAX_RESIDENT_ROWS,
    MeasurementBatchResult, MeasurementRegistration, RowAxis, RowMeasurementStore,
    RowMeasurementUpdate, ScrollAnchorState, StaleHeightPolicy, reconcile_scroll_anchor,
};
pub use clipboard::{
    BoundedStringSink, ClipboardSink, ParseLimits, SyntheticRowPastePolicy, TsvDialect,
    encode_csv_row, encode_tsv_row, parse_csv, parse_csv_bounded, parse_tsv, parse_tsv_bounded,
};
pub use column::{
    ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, CompiledHeaders, HeaderKind, HeaderSpan,
    PinDemotionPolicy, SolvedColumn, SolvedColumns, WidthPolicy, cascade_resize_adjacent,
    compile_headers, compile_headers_for_schema, solve_column_widths,
    solve_column_widths_with_policy,
};
pub use edit::{
    CellPatch, CommittedPatch, DuplicateTargetPolicy, EditPhase, EditSession, HistoryBudget,
    HistoryConflict, HistoryDirection, HistoryOwner, HistoryRecordOutcome, InFlightWrite,
    InFlightWriteTable, SettlementOutcome, UndoEntry, UndoPatch, UndoStack, ValidatedPatchBatch,
    VersionScope, WriteOriginKind, WriteOutcome, WriteSettlement, dedup_batch_patches,
};
pub use engine::GridEngine;
pub use error::{CapacityError, CapacityKind, GridError, OverflowError, PlanError, TopologyError};
pub use geometry::{
    ColBand, DisplayRowsIter, FrameBuffers, FrameRequirements, GridViewSnapshot, HeaderFragment,
    HitTarget, LogicalHeaderCell, ProjectionInput, ResizeHandleRect, ResolvedHit, RowBand,
    RowIdentityMode, SelectionFragment, StickyGroupFragment, TreeDisclosureMetrics, VerticalLayout,
    Viewport, VisualColsIter, compute_frame_requirements, hit_test, project_into,
    project_into_with_view_and_selections, resolve_hit, resolve_hit_for_field,
    tree_disclosure_rect,
};
pub use group::{
    DEFAULT_GROUP_BUDGET, GroupCacheStats, GroupExpansionState, GroupInterner, GroupNode,
    GroupSortPolicy, GroupSpan, GroupSpanIndex, MAX_GROUP_DEPTH, StickyLayer, StickyPushOff,
    StickyStack, sticky_stack_at,
};
pub use id::{
    ColId, CustomFilterId, DisplayKey, EditSessionId, FieldId, FilterId, FrameToken, GroupId,
    HeaderId, MeasureTarget, MeasurementKey, OccurrenceId, PageRoute, PointerId, RecordVersion,
    RequestId, RowId, Slot, SourceId, SummaryId, TxId, ViewRank, VisualOrigin, WriteTarget,
};
pub use interaction::{
    CursorHint, DirtyFlags, Effect, EffectQueue, GestureFsm, HitHint, Input, InteractionState,
    KeyCode, Modifiers, PointerButton, ReduceContext, WheelUnit,
};
pub use layout_state::{ColumnLayoutItemPatch, ColumnLayoutPatch, HorizontalAnchorMode};
pub use pipeline::{
    DirectMatch, PinnedRowSpec, PreparedRowInfo, PreparedView, RemoteTreeBudgets,
    RemoteTreeSegment, ViewEpochs, prepare_view, prepare_view_with_budgets,
};
pub use plan::{
    ExecutionPlan, FilterExpr, FilterOp, FlatTailPolicy, GroupKeyMode, MissingOrder, NullOrder,
    PageKey, PageRequestTracker, ParentMatchPolicy, ProjectionMode, QuerySpec, SortKeySpec,
    SortSpec, StageExecutor, TextCollation, TriMatch, cmp_numeric, compare_read_cells, eval_filter,
};
pub use protocol::{
    ClickOutsideEditPolicy, DragScrollConfig, EditCommitAdvance, EffectOwner, GridAction, GridMove,
    InteractionConfig, TabNavigationPolicy, TreeNavContext, default_key_action,
};
pub use selection::{
    AllMatchingSelection, CellRange, CompactSelection, FocusTarget, MatchMembership,
    SelectionModel, SubtreeSelectionScope, TreeSelectionScope, VisualRangeSelection,
};
pub use source::{
    BatchSink, BatchSource, CanonicalFloatBits, CellValue, ColumnSlice, Count, DataCoverage,
    DataSource, GroupValue, NumericBound, OwnedValue, Read, SourceCapabilities, SubtreeCoverage,
    TreeNodeMeta, TreeTopologySource, TypedValueKey,
};
pub use table_view::TableView;
pub use tree::{
    ChildPresence, ExpandDepth, FilterExpandPolicy, Keep, TreeExpansionState, TreeIndex,
    VisibleTreeNode, flatten_tree,
};
pub use units::PhysicalRect as PhysRect;
pub use units::{
    BorderEdges, LayoutDirection, LocalRect, PhysicalRect, PinZone, ResizeEdge, SUBPX_PER_PX,
    ScaleQ16, SortDirection, SubPx, VerticalBand,
};

#[cfg(test)]
mod thread_safety_tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn core_state_types_are_send_and_sync() {
        assert_send_sync::<GridEngine>();
        assert_send_sync::<TableView>();
        assert_send_sync::<PreparedView>();
        assert_send_sync::<RowAxis>();
        assert_send_sync::<SolvedColumns>();
        assert_send_sync::<CompiledHeaders>();
        assert_send_sync::<TreeIndex>();
        assert_send_sync::<TreeExpansionState>();
        assert_send_sync::<InteractionState>();
        assert_send_sync::<FrameBuffers>();
        assert_send_sync::<EffectQueue>();
    }
}
