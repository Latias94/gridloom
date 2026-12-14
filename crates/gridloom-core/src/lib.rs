#![no_std]
#![forbid(unsafe_code)]
//! Pure-Rust `#![no_std]` + `alloc` headless Data Grid & `TreeGrid` kernel.
//!
//! `gridloom-core` has zero third-party runtime dependencies and is strictly
//! monomorphic (`Send + Sync`, no business row generics, no host borrows).

extern crate alloc;

pub mod axis;
pub mod clipboard;
pub mod column;
mod dataset;
pub mod edit;
pub mod engine;
pub mod error;
pub mod geometry;
mod gesture;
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

pub use axis::{
    AnchorMode, BLOCK_LEN, MAX_CHUNKED_ROW_HEIGHT_SUBPX, MAX_RESIDENT_ROWS, RowAxis,
    RowMeasurementStore, ScrollAnchorState, reconcile_scroll_anchor,
};
pub use clipboard::{
    BoundedStringSink, ClipboardSink, ParseLimits, TsvDialect, encode_csv_row, encode_tsv_row,
    parse_csv, parse_csv_bounded, parse_tsv, parse_tsv_bounded,
};
pub use column::{
    ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, CompiledHeaders, HeaderKind, HeaderSpan,
    SolvedColumn, SolvedColumns, WidthPolicy, cascade_resize_adjacent, compile_headers,
    compile_headers_for_schema, solve_column_widths,
};
pub use edit::{
    CellPatch, DuplicateTargetPolicy, EditPhase, EditSession, HistoryBudget, HistoryConflict,
    HistoryDirection, HistoryOwner, InFlightWrite, InFlightWriteTable, UndoEntry, UndoPatch,
    UndoStack, ValidatedPatchBatch, VersionScope, WriteOriginKind, WriteOutcome,
    dedup_batch_patches,
};
pub use engine::GridEngine;
pub use error::{CapacityError, CapacityKind, GridError, OverflowError, PlanError, TopologyError};
pub use geometry::{
    ColBand, FrameBuffers, FrameRequirements, GridViewSnapshot, HeaderFragment, HitTarget,
    ProjectionInput, ResizeHandleRect, ResolvedHit, RowBand, RowIdentityMode, SelectionFragment,
    StickyGroupFragment, Viewport, compute_frame_requirements, hit_test, project_into,
    project_into_with_view_and_selections, resolve_hit,
};
pub use id::{
    ColId, DisplayKey, EditSessionId, FieldId, FilterId, FrameToken, GroupId, HeaderId,
    MeasurementKey, OccurrenceId, PointerId, RecordVersion, RequestId, RouteId, RowId, Slot,
    SourceId, TxId, ViewRank, VisualOrigin, WriteTarget,
};
pub use interaction::{
    CursorHint, DirtyFlags, Effect, EffectQueue, GestureFsm, HitHint, Input, InteractionState,
    KeyCode, Modifiers, PointerButton, ReduceContext, WheelUnit,
};
pub use pipeline::{PreparedRowInfo, PreparedView, ViewEpochs, prepare_view};
pub use plan::{
    ExecutionPlan, FilterExpr, FilterOp, MissingOrder, NullOrder, PageKey, PageRequestTracker,
    ParentMatchPolicy, QuerySpec, SortKeySpec, SortSpec, StageExecutor, TextCollation, TriMatch,
    compare_read_cells, eval_filter,
};
pub use selection::{
    AllMatchingSelection, CellRange, CompactSelection, FocusTarget, SelectionModel,
    TreeSelectionScope, VisualRangeSelection,
};
pub use source::{
    BatchSink, BatchSource, CellValue, ColumnSlice, Count, DataCoverage, DataSource, OwnedValue,
    Read, SourceCapabilities, SubtreeCoverage, TreeNodeMeta, TreeTopologySource,
};
pub use table_view::TableView;
pub use tree::{ExpandDepth, Keep, TreeExpansionState, TreeIndex, VisibleTreeNode, flatten_tree};
pub use units::{
    BorderEdges, LocalRect, PhysicalRect, PinZone, SUBPX_PER_PX, ScaleQ16, SortDirection, SubPx,
    VerticalBand,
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
