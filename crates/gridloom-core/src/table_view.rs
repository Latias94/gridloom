//! Ergonomic lightweight [`TableView`] and full single-authority [`GridEngine`] entry points.
//!
//! - [`TableView`] gives flat table consumers (sorting, filtering, multi-level headers,
//!   pinned columns, zero-alloc projection, hit testing) a minimal surface without
//!   tree or editing machinery.
//! - [`GridEngine`] unifies flat tables, DAG-safe `TreeGrid`, fixed/variable `RowAxis`,
//!   scroll anchoring, 3-pane projection, bounded atomic [`InteractionState`], and
//!   bounded clipboard export/paste under one single-authority state owner.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::axis::{
    AnchorMode, RowAxis, RowMeasurementStore, ScrollAnchorState, reconcile_scroll_anchor,
};
use crate::clipboard::{ClipboardSink, TsvDialect, encode_csv_row, encode_tsv_row};
use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, HeaderKind, SolvedColumns,
    compile_headers, solve_column_widths,
};
use crate::edit::{CellPatch, DuplicateTargetPolicy, HistoryOwner, dedup_batch_patches};
use crate::error::{CapacityError, GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit as raw_resolve_hit,
};
use crate::id::{
    ColId, DisplayKey, FilterId, FrameToken, MeasurementKey, OccurrenceId, SourceId, ViewRank,
    WriteTarget,
};
use crate::interaction::{
    DirtyFlags, Effect, EffectQueue, HitHint, Input, InteractionState, ReduceContext,
};
use crate::pipeline::{PreparedView, ViewEpochs, prepare_view};
use crate::plan::{
    FilterExpr, PageRequestTracker, ParentMatchPolicy, QuerySpec, SortKeySpec, SortSpec,
};
use crate::selection::{CellRange, FocusTarget};
use crate::source::{CellValue, DataSource, OwnedValue};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{PinZone, SUBPX_PER_PX, SortDirection, SubPx};

const DEFAULT_MIN_CENTER_SUBPX: u64 = 120 * SUBPX_PER_PX as u64;
const DEFAULT_HANDLE_HALF_WIDTH_SUBPX: u32 = 4 * SUBPX_PER_PX;
const DEFAULT_CLIPBOARD_MAX_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_PAGE_IN_FLIGHT: usize = 16;

fn toggle_sort_in_query(
    columns: &[ColumnDef],
    query: &mut QuerySpec,
    col_id: ColId,
    additive: bool,
) {
    let Some(col) = columns.iter().find(|c| c.id == col_id) else {
        return;
    };
    if !col.flags.contains(ColumnFlags::SORTABLE) {
        return;
    }
    let field = col.field;
    if let Some(pos) = query.sort.keys.iter().position(|k| k.field == field) {
        let current_dir = query.sort.keys[pos].direction;
        if additive {
            match current_dir {
                SortDirection::Ascending => {
                    query.sort.keys[pos].direction = SortDirection::Descending;
                }
                SortDirection::Descending => {
                    query.sort.keys.remove(pos);
                }
            }
        } else {
            let next = match current_dir {
                SortDirection::Ascending => Some(SortDirection::Descending),
                SortDirection::Descending => None,
            };
            query.sort.keys.clear();
            if let Some(direction) = next {
                query.sort.keys.push(SortKeySpec {
                    field,
                    direction,
                    ..SortKeySpec::default()
                });
            }
        }
    } else {
        if !additive {
            query.sort.keys.clear();
        }
        query.sort.keys.push(SortKeySpec {
            field,
            direction: SortDirection::Ascending,
            ..SortKeySpec::default()
        });
    }
}

fn compile_solved_headers(
    solved: &SolvedColumns,
    groups: &[ColumnGroup],
) -> Result<CompiledHeaders, GridError> {
    let leaves: Vec<(ColId, PinZone)> = solved
        .cols
        .iter()
        .map(|c| (c.col_id, c.effective_pin))
        .collect();
    Ok(compile_headers(&leaves, groups)?)
}

/// Lightweight headless flat-table view without tree expansion, editing, or undo machinery.
///
/// Ideal for simple data tables that need deterministic sorting, filtering, multi-level
/// headers, pinned columns, zero-allocation projection, and hit testing.
#[derive(Debug)]
pub struct TableView {
    columns: Vec<ColumnDef>,
    header_groups: Vec<ColumnGroup>,
    manual_widths: Vec<(ColId, u32)>,
    min_center_subpx: u64,
    solved_columns: SolvedColumns,
    compiled_headers: CompiledHeaders,
    query: QuerySpec,
    prepared: Option<PreparedView>,
    row_axis: RowAxis,
    row_height_subpx: u32,
    viewport: Viewport,
    resize_handle_half_width_subpx: u32,
    view_epoch: u64,
    layout_epoch: u64,
    frame_id: u64,
}

impl TableView {
    /// Creates a new lightweight [`TableView`] with uniform fixed row height (`row_height_subpx`).
    pub fn new(columns: Vec<ColumnDef>, row_height_subpx: u32) -> Result<Self, GridError> {
        let viewport = Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 600 * SUBPX_PER_PX,
            header_row_height_subpx: 28 * SUBPX_PER_PX,
            ..Viewport::default()
        };
        let row_axis = RowAxis::fixed(0, row_height_subpx)?;
        let solved_columns = solve_column_widths(
            &columns,
            u64::from(viewport.width_subpx),
            DEFAULT_MIN_CENTER_SUBPX,
            &[],
        )?;
        let compiled_headers = compile_solved_headers(&solved_columns, &[])?;
        Ok(Self {
            columns,
            header_groups: Vec::new(),
            manual_widths: Vec::new(),
            min_center_subpx: DEFAULT_MIN_CENTER_SUBPX,
            solved_columns,
            compiled_headers,
            query: QuerySpec::default(),
            prepared: None,
            row_axis,
            row_height_subpx,
            viewport,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            view_epoch: 0,
            layout_epoch: 1,
            frame_id: 0,
        })
    }

    /// Attaches multi-level header groups to this table view.
    pub fn with_header_groups(mut self, groups: Vec<ColumnGroup>) -> Result<Self, GridError> {
        self.compiled_headers = compile_solved_headers(&self.solved_columns, &groups)?;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        Ok(self)
    }

    /// Updates viewport dimensions, scale, or scroll offsets and re-solves column widths if needed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        self.viewport = viewport;
        if width_changed {
            self.recompute_columns()?;
        }
        Ok(())
    }

    fn recompute_columns(&mut self) -> Result<(), GridError> {
        let solved = solve_column_widths(
            &self.columns,
            u64::from(self.viewport.width_subpx),
            self.min_center_subpx,
            &self.manual_widths,
        )?;
        let compiled = compile_solved_headers(&solved, &self.header_groups)?;
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        Ok(())
    }

    /// Replaces the active sort specification.
    pub fn set_sort(&mut self, sort: SortSpec) {
        self.query.sort = sort;
    }

    /// Toggles sorting on `col_id` (`Asc -> Desc -> None`, or additive multi-column sort).
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        toggle_sort_in_query(&self.columns, &mut self.query, col_id, additive);
    }

    /// Replaces or clears the active filter expression.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        self.query.filter = filter;
    }

    /// Materializes the display view against a short-lived `&dyn DataSource` lease.
    pub fn prepare(&mut self, source: &dyn DataSource) -> Result<&PreparedView, GridError> {
        self.view_epoch = self.view_epoch.saturating_add(1);
        self.frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            view_epoch: self.view_epoch,
            layout_epoch: self.layout_epoch,
            frame_id: self.frame_id,
        };
        let prepared = prepare_view(source, &self.query, None, epochs)?;
        let axis = RowAxis::fixed(prepared.row_count(), self.row_height_subpx)?;
        self.row_axis = axis;
        self.prepared = Some(prepared);
        Ok(self.prepared.as_ref().expect("just stored"))
    }

    pub fn prepared(&self) -> Option<&PreparedView> {
        self.prepared.as_ref()
    }

    pub fn solved_columns(&self) -> &SolvedColumns {
        &self.solved_columns
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        &self.compiled_headers
    }

    pub fn row_axis(&self) -> &RowAxis {
        &self.row_axis
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    fn current_token(&self) -> FrameToken {
        self.prepared.as_ref().map_or(
            FrameToken {
                source: SourceId(0),
                data_rev: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                layout_epoch: self.layout_epoch,
                ..p.token()
            },
        )
    }

    fn projection_input(&self) -> ProjectionInput<'_> {
        ProjectionInput {
            token: self.current_token(),
            rows: &self.row_axis,
            columns: &self.solved_columns,
            headers: (self.compiled_headers.depth > 0).then_some(&self.compiled_headers),
            viewport: self.viewport,
            pinned_resident_ranks: &[],
            sticky_groups: &[],
            resize_handle_half_width_subpx: self.resize_handle_half_width_subpx,
        }
    }

    /// Computes exact zero-allocation buffer requirements for the current frame.
    pub fn frame_requirements(&self) -> Result<FrameRequirements, OverflowError> {
        let input = self.projection_input();
        compute_frame_requirements(&input, 0)
    }

    /// Projects the current frame into caller-owned reusable buffers with zero heap allocations.
    pub fn project_into<'b>(
        &self,
        buffers: &'b mut FrameBuffers,
    ) -> Result<GridViewSnapshot<'b>, GridError> {
        let input = self.projection_input();
        project_into_with_view_and_selections(&input, self.prepared.as_ref(), &[], None, buffers)
    }

    /// Hit-tests exact snapped device-pixel coordinates against a published snapshot.
    pub fn hit_test(&self, snapshot: &GridViewSnapshot<'_>, phys_x: i32, phys_y: i32) -> HitTarget {
        raw_hit_test(snapshot, phys_x, phys_y)
    }

    /// Resolves a hit target against a live `&dyn DataSource` lease with token validation.
    pub fn resolve_hit(
        &self,
        source: &dyn DataSource,
        hit: HitTarget,
    ) -> Result<Option<ResolvedHit>, PlanError> {
        raw_resolve_hit(source, hit, self.current_token())
    }
}

/// Full single-authority headless Data Grid and `TreeGrid` engine.
///
/// Owns column layout, sort/filter/tree query state, fixed or variable `RowAxis`,
/// scroll anchoring, bounded atomic [`InteractionState`], and remote [`PageRequestTracker`].
/// Never retains references to host data (`Send + Sync`, zero business generics).
#[derive(Debug)]
pub struct GridEngine {
    columns: Vec<ColumnDef>,
    header_groups: Vec<ColumnGroup>,
    manual_widths: BTreeMap<ColId, u32>,
    min_center_subpx: u64,
    solved_columns: SolvedColumns,
    compiled_headers: CompiledHeaders,
    query: QuerySpec,
    tree_expansion: TreeExpansionState,
    prepared: Option<PreparedView>,
    row_axis: RowAxis,
    measurements: RowMeasurementStore,
    default_row_height_subpx: u32,
    anchor_mode: AnchorMode,
    scroll_anchor: Option<ScrollAnchorState>,
    viewport: Viewport,
    resize_handle_half_width_subpx: u32,
    interaction: InteractionState,
    page_tracker: PageRequestTracker,
    active_source: Option<SourceId>,
    view_epoch: u64,
    layout_epoch: u64,
    col_order_epoch: u64,
    frame_id: u64,
}

impl GridEngine {
    /// Creates a new [`GridEngine`] with default [`HistoryOwner::Host`] (ADR-0004).
    pub fn new(columns: Vec<ColumnDef>, default_row_height_subpx: u32) -> Result<Self, GridError> {
        let viewport = Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 600 * SUBPX_PER_PX,
            header_row_height_subpx: 28 * SUBPX_PER_PX,
            ..Viewport::default()
        };
        let row_axis = RowAxis::fixed(0, default_row_height_subpx)?;
        let measurements = RowMeasurementStore::new(default_row_height_subpx)?;
        let solved_columns = solve_column_widths(
            &columns,
            u64::from(viewport.width_subpx),
            DEFAULT_MIN_CENTER_SUBPX,
            &[],
        )?;
        let compiled_headers = compile_solved_headers(&solved_columns, &[])?;
        Ok(Self {
            columns,
            header_groups: Vec::new(),
            manual_widths: BTreeMap::new(),
            min_center_subpx: DEFAULT_MIN_CENTER_SUBPX,
            solved_columns,
            compiled_headers,
            query: QuerySpec::default(),
            tree_expansion: TreeExpansionState::default(),
            prepared: None,
            row_axis,
            measurements,
            default_row_height_subpx,
            anchor_mode: AnchorMode::Anchor,
            scroll_anchor: None,
            viewport,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            interaction: InteractionState::new(HistoryOwner::Host, DEFAULT_CLIPBOARD_MAX_BYTES),
            page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
            active_source: None,
            view_epoch: 0,
            layout_epoch: 1,
            col_order_epoch: 1,
            frame_id: 0,
        })
    }

    /// Configures undo/redo history ownership (`Host`, `Grid(budget)`, or `Disabled`).
    #[must_use]
    pub fn with_history_owner(mut self, owner: HistoryOwner) -> Self {
        let max_bytes = self.interaction.clipboard_max_bytes;
        self.interaction = InteractionState::new(owner, max_bytes);
        self
    }

    /// Configures the clipboard byte ceiling for bounded `Ctrl+C` copy operations.
    #[must_use]
    pub fn with_clipboard_max_bytes(mut self, max_bytes: usize) -> Self {
        self.interaction.clipboard_max_bytes = max_bytes;
        self
    }

    /// Attaches multi-level column header groups.
    pub fn with_header_groups(mut self, groups: Vec<ColumnGroup>) -> Result<Self, GridError> {
        self.compiled_headers = compile_solved_headers(&self.solved_columns, &groups)?;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        Ok(self)
    }

    /// Sets the initial default tree expansion depth.
    #[must_use]
    pub fn with_tree_expand_depth(mut self, depth: ExpandDepth) -> Self {
        self.tree_expansion = TreeExpansionState::new(depth);
        self
    }

    /// Sets the minimum center pane width preserved before demoting pinned columns.
    pub fn with_min_center_subpx(mut self, min_center_subpx: u64) -> Result<Self, GridError> {
        self.min_center_subpx = min_center_subpx;
        self.recompute_columns(false)?;
        Ok(self)
    }

    /// Sets the column resize handle half-width in subpixels (`0` disables resize handles).
    #[must_use]
    pub fn with_resize_handle_half_width(mut self, half_width_subpx: u32) -> Self {
        self.resize_handle_half_width_subpx = half_width_subpx;
        self
    }

    pub fn columns(&self) -> &[ColumnDef] {
        &self.columns
    }

    pub fn solved_columns(&self) -> &SolvedColumns {
        &self.solved_columns
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        &self.compiled_headers
    }

    pub fn query(&self) -> &QuerySpec {
        &self.query
    }

    pub fn tree_expansion(&self) -> &TreeExpansionState {
        &self.tree_expansion
    }

    pub fn prepared(&self) -> Option<&PreparedView> {
        self.prepared.as_ref()
    }

    pub fn row_axis(&self) -> &RowAxis {
        &self.row_axis
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub fn interaction(&self) -> &InteractionState {
        &self.interaction
    }

    pub fn interaction_mut(&mut self) -> &mut InteractionState {
        &mut self.interaction
    }

    pub fn page_tracker(&self) -> &PageRequestTracker {
        &self.page_tracker
    }

    pub fn page_tracker_mut(&mut self) -> &mut PageRequestTracker {
        &mut self.page_tracker
    }

    pub fn anchor_mode(&self) -> AnchorMode {
        self.anchor_mode
    }

    pub fn set_anchor_mode(&mut self, mode: AnchorMode) {
        self.anchor_mode = mode;
    }

    pub fn epochs(&self) -> ViewEpochs {
        ViewEpochs {
            view_epoch: self.view_epoch,
            layout_epoch: self.layout_epoch,
            frame_id: self.frame_id,
        }
    }

    pub fn col_order_epoch(&self) -> u64 {
        self.col_order_epoch
    }

    /// Computes the viewport body height in subpixels.
    fn viewport_body_height_subpx(&self) -> u64 {
        let height = u64::from(self.viewport.height_subpx);
        let depth = u64::from(self.compiled_headers.depth);
        let header_end = (depth * u64::from(self.viewport.header_row_height_subpx)).min(height);
        let body_start =
            (header_end + u64::from(self.viewport.pinned_top_height_subpx)).min(height);
        let body_end = height
            .saturating_sub(u64::from(self.viewport.pinned_bottom_height_subpx))
            .max(body_start);
        body_end - body_start
    }

    /// Computes the viewport center pane horizontal width in subpixels.
    fn center_pane_bounds_subpx(&self) -> (i64, i64) {
        let width = u64::from(self.viewport.width_subpx);
        let left_clip = self.solved_columns.left_width.0.min(width);
        let right_clip = width
            .saturating_sub(self.solved_columns.right_width.0)
            .max(left_clip);
        (left_clip as i64, right_clip as i64)
    }

    /// Clamps viewport scroll offsets to current content extents.
    fn clamp_scroll(&mut self) {
        let (cx0, cx1) = self.center_pane_bounds_subpx();
        let center_window = (cx1 - cx0).max(0) as u64;
        let max_x = self
            .solved_columns
            .center_width
            .0
            .saturating_sub(center_window);
        self.viewport.scroll_x = SubPx(self.viewport.scroll_x.0.min(max_x));

        let body_h = self.viewport_body_height_subpx();
        let max_y = self.row_axis.total_extent().0.saturating_sub(body_h);
        self.viewport.scroll_y = SubPx(self.viewport.scroll_y.0.min(max_y));
    }

    /// Captures the current top visible row as a scroll anchor.
    fn capture_scroll_anchor(&mut self) {
        let Some(prepared) = &self.prepared else {
            self.scroll_anchor = None;
            return;
        };
        let Some((rank, intra)) = self.row_axis.locate(self.viewport.scroll_y) else {
            self.scroll_anchor = None;
            return;
        };
        self.scroll_anchor = prepared
            .display_key_at(ViewRank(rank))
            .map(|key| ScrollAnchorState {
                key,
                sticky_ref_subpx: 0,
                intra_offset_subpx: intra.0,
            });
    }

    /// Updates viewport parameters, re-solving column widths if the width changed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        let layout_changed = width_changed
            || viewport.height_subpx != self.viewport.height_subpx
            || viewport.scale != self.viewport.scale
            || viewport.header_row_height_subpx != self.viewport.header_row_height_subpx;
        self.viewport = viewport;
        if width_changed {
            self.recompute_columns(false)?;
        } else if layout_changed {
            self.layout_epoch = self.layout_epoch.saturating_add(1);
        }
        self.clamp_scroll();
        self.capture_scroll_anchor();
        Ok(())
    }

    /// Scrolls by signed subpixel deltas, clamping to content bounds and refreshing the anchor.
    pub fn scroll_by(&mut self, horizontal_subpx: i64, vertical_subpx: i64) {
        let next_x =
            (i128::from(self.viewport.scroll_x.0) + i128::from(horizontal_subpx)).max(0) as u64;
        let next_y =
            (i128::from(self.viewport.scroll_y.0) + i128::from(vertical_subpx)).max(0) as u64;
        self.viewport.scroll_x = SubPx(next_x);
        self.viewport.scroll_y = SubPx(next_y);
        self.clamp_scroll();
        self.capture_scroll_anchor();
    }

    /// Jumps directly to an explicit scroll position under the given [`AnchorMode`].
    pub fn scroll_to(&mut self, scroll_x: SubPx, scroll_y: SubPx, mode: AnchorMode) {
        self.anchor_mode = mode;
        self.viewport.scroll_x = scroll_x;
        self.viewport.scroll_y = scroll_y;
        self.clamp_scroll();
        self.capture_scroll_anchor();
    }

    fn recompute_columns(&mut self, order_changed: bool) -> Result<(), GridError> {
        let overrides: Vec<(ColId, u32)> =
            self.manual_widths.iter().map(|(&id, &w)| (id, w)).collect();
        let solved = solve_column_widths(
            &self.columns,
            u64::from(self.viewport.width_subpx),
            self.min_center_subpx,
            &overrides,
        )?;
        let compiled = compile_solved_headers(&solved, &self.header_groups)?;
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        if order_changed {
            self.col_order_epoch = self.col_order_epoch.saturating_add(1);
            self.interaction
                .selection
                .on_view_or_columns_changed(self.view_epoch, self.col_order_epoch);
        }
        self.clamp_scroll();
        Ok(())
    }

    /// Sets a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        self.manual_widths.insert(col_id, width_subpx);
        self.recompute_columns(false)
    }

    /// Clears any manual width override for a column and restores its `WidthPolicy`.
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        self.manual_widths.remove(&col_id);
        self.recompute_columns(false)
    }

    /// Shows or hides a column and invalidates column-order-scoped visual ranges.
    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        let Some(col) = self.columns.iter_mut().find(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if col.visible == visible {
            return Ok(());
        }
        col.visible = visible;
        self.recompute_columns(true)
    }

    /// Changes a column's desired [`PinZone`] and invalidates column-order-scoped visual ranges.
    pub fn set_column_pin(&mut self, col_id: ColId, pin: PinZone) -> Result<(), GridError> {
        let Some(col) = self.columns.iter_mut().find(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if col.pin == pin {
            return Ok(());
        }
        col.pin = pin;
        self.recompute_columns(true)
    }

    /// Moves a column to `new_index` in the schema order and invalidates visual ranges.
    pub fn reorder_column(&mut self, col_id: ColId, new_index: usize) -> Result<(), GridError> {
        let Some(old_index) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if new_index >= self.columns.len() {
            return Err(GridError::InvalidInput);
        }
        if old_index == new_index {
            return Ok(());
        }
        let col = self.columns.remove(old_index);
        self.columns.insert(new_index, col);
        self.recompute_columns(true)
    }

    /// Replaces the active [`SortSpec`]. Call [`Self::prepare`] to materialize.
    pub fn set_sort(&mut self, sort: SortSpec) {
        self.query.sort = sort;
    }

    /// Toggles sorting on `col_id`. Call [`Self::prepare`] to materialize.
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        toggle_sort_in_query(&self.columns, &mut self.query, col_id, additive);
    }

    /// Replaces or clears the active filter expression and syncs reversible tree filter scope.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        let filter_id = filter.as_ref().map(|(id, _)| *id);
        self.query.filter = filter;
        self.tree_expansion.sync_filter(filter_id);
    }

    /// Sets how matching parent nodes behave during tree filtering.
    pub fn set_parent_match_policy(&mut self, policy: ParentMatchPolicy) {
        self.query.parent_match_policy = policy;
    }

    /// Toggles explicit expansion state for one occurrence in the active scope.
    pub fn toggle_expand(&mut self, occ: OccurrenceId) {
        let currently_expanded = self
            .prepared
            .as_ref()
            .and_then(|p| p.tree_nodes().iter().find(|n| n.occurrence == occ))
            .map_or_else(|| self.tree_expansion.base_expanded(occ, 0), |n| n.expanded);
        self.tree_expansion.set_expanded(occ, !currently_expanded);
    }

    /// Sets explicit expansion state for one occurrence in the active scope.
    pub fn set_expanded(&mut self, occ: OccurrenceId, expanded: bool) {
        self.tree_expansion.set_expanded(occ, expanded);
    }

    /// Expands all nodes in the active scope without clobbering base intent while filtering.
    pub fn expand_all(&mut self) {
        self.tree_expansion.expand_all();
    }

    /// Collapses all nodes in the active scope (closing visible ancestors when filtering).
    pub fn collapse_all(&mut self) {
        let ancestors: Vec<OccurrenceId> = self
            .prepared
            .as_ref()
            .map(|p| {
                p.tree_nodes()
                    .iter()
                    .filter(|n| n.has_children)
                    .map(|n| n.occurrence)
                    .collect()
            })
            .unwrap_or_default();
        self.tree_expansion.collapse_all(&ancestors);
    }

    /// Sets an explicit user height override for an occurrence and reconciles the row axis + scroll anchor.
    pub fn set_row_height_override(
        &mut self,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        self.measurements.set_override(occurrence, height_subpx)?;
        self.apply_single_occurrence_height(occurrence, height_subpx)
    }

    /// Clears an explicit user height override for an occurrence.
    pub fn clear_row_height_override(&mut self, occurrence: OccurrenceId) -> Result<(), GridError> {
        self.measurements.clear_override(occurrence);
        let fallback = self.measurements.latest_height_for(occurrence);
        self.apply_single_occurrence_height(occurrence, fallback)
    }

    /// Registers the active layout key for an occurrence prior to host row measurement.
    pub fn register_measurement_key(&mut self, key: MeasurementKey) -> bool {
        self.measurements.set_current_key(key)
    }

    /// Ingests a host row measurement, rejecting stale revision keys and reconciling scroll anchoring.
    pub fn record_row_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<bool, GridError> {
        if !self
            .measurements
            .insert_measurement(key, height_subpx, reported)
        {
            return Ok(false);
        }
        let effective = self.measurements.height_for(key);
        self.apply_single_occurrence_height(key.occurrence, effective)?;
        Ok(true)
    }

    fn apply_single_occurrence_height(
        &mut self,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        let Some(rank) = self
            .prepared
            .as_ref()
            .and_then(|p| p.locate_display_key(DisplayKey::Data(occurrence)))
        else {
            return Ok(());
        };
        let anchor_pair = self.resolve_anchor_rank();
        self.row_axis.set_height(rank.0, height_subpx)?;
        let body_h = self.viewport_body_height_subpx();
        self.viewport.scroll_y = reconcile_scroll_anchor(
            &self.row_axis,
            body_h,
            self.viewport.scroll_y,
            self.anchor_mode,
            anchor_pair,
            0,
        );
        self.capture_scroll_anchor();
        Ok(())
    }

    fn resolve_anchor_rank(&self) -> Option<(u64, ScrollAnchorState)> {
        let anchor = self.scroll_anchor?;
        let prepared = self.prepared.as_ref()?;
        let rank = prepared.locate_display_key(anchor.key)?;
        Some((rank.0, anchor))
    }

    /// Synchronizes source identity (resetting dataset-scoped state on `SourceId` change),
    /// materializes the [`PreparedView`], updates [`RowAxis`], and reconciles scroll anchoring.
    pub fn prepare(
        &mut self,
        source: &dyn DataSource,
        effects: &mut EffectQueue,
    ) -> Result<&PreparedView, GridError> {
        let incoming_source = source.source_id();
        let source_changed = self
            .active_source
            .is_some_and(|prev| prev != incoming_source);
        if source_changed {
            self.interaction.on_source_changed(effects)?;
            self.measurements.clear();
            self.scroll_anchor = None;
            self.viewport.scroll_x = SubPx::ZERO;
            self.viewport.scroll_y = SubPx::ZERO;
            self.page_tracker.invalidate_snapshot(u64::MAX);
        } else {
            self.capture_scroll_anchor();
        }
        self.active_source = Some(incoming_source);
        self.view_epoch = self.view_epoch.saturating_add(1);
        self.frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            view_epoch: self.view_epoch,
            layout_epoch: self.layout_epoch,
            frame_id: self.frame_id,
        };
        let prepared = prepare_view(source, &self.query, Some(&self.tree_expansion), epochs)?;
        let next_axis = if self.measurements.is_empty() {
            RowAxis::fixed(prepared.row_count(), self.default_row_height_subpx)?
        } else {
            let count =
                usize::try_from(prepared.row_count()).map_err(|_| OverflowError::RowCountLimit)?;
            let mut heights = Vec::with_capacity(count);
            for r in 0..prepared.row_count() {
                let h = match prepared.row_info(ViewRank(r), Some(source)) {
                    Some(info) => match info.key {
                        DisplayKey::Data(occ) => self.measurements.latest_height_for(occ),
                        DisplayKey::Group(_) | DisplayKey::Gap { .. } => {
                            self.default_row_height_subpx
                        }
                    },
                    None => self.default_row_height_subpx,
                };
                heights.push(h);
            }
            RowAxis::chunked_from_heights(&heights)?
        };
        self.row_axis = next_axis;
        self.prepared = Some(prepared);
        let anchor_pair = self.resolve_anchor_rank();
        let body_h = self.viewport_body_height_subpx();
        self.viewport.scroll_y = reconcile_scroll_anchor(
            &self.row_axis,
            body_h,
            self.viewport.scroll_y,
            self.anchor_mode,
            anchor_pair,
            0,
        );
        self.clamp_scroll();
        self.capture_scroll_anchor();
        self.interaction
            .selection
            .on_view_or_columns_changed(self.view_epoch, self.col_order_epoch);
        Ok(self.prepared.as_ref().expect("just stored"))
    }

    fn current_token(&self) -> FrameToken {
        self.prepared.as_ref().map_or(
            FrameToken {
                source: self.active_source.unwrap_or(SourceId(0)),
                data_rev: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                layout_epoch: self.layout_epoch,
                ..p.token()
            },
        )
    }

    /// Collects up to 2 pinned resident ranks (focused row + active edit row) on the stack
    /// with zero heap allocation.
    fn collect_pinned_residents(&self) -> ([ViewRank; 2], usize) {
        let mut buf = [ViewRank(0); 2];
        let mut len = 0;
        let Some(prepared) = &self.prepared else {
            return (buf, 0);
        };
        let focus_key = match self.interaction.selection.focus {
            FocusTarget::Row(key) | FocusTarget::Cell { key, .. } => Some(key),
            FocusTarget::TreeChevron(occ) => Some(DisplayKey::Data(occ)),
            FocusTarget::None | FocusTarget::Header(_) => None,
        };
        if let Some(key) = focus_key
            && let Some(rank) = prepared.locate_display_key(key)
        {
            buf[len] = rank;
            len += 1;
        }
        if let Some(edit) = &self.interaction.edit
            && let Some(rank) =
                prepared.locate_display_key(DisplayKey::Data(edit.origin.occurrence))
            && (len == 0 || buf[0] != rank)
        {
            buf[len] = rank;
            len += 1;
        }
        (buf, len)
    }

    fn active_selection_ranges(&self) -> (&[CellRange], Option<CellRange>) {
        let ranges = &self.interaction.selection.ranges;
        if ranges.view_epoch == self.view_epoch && ranges.col_order_epoch == self.col_order_epoch {
            (&ranges.stack, ranges.current)
        } else {
            (&[], None)
        }
    }

    /// Computes exact zero-allocation buffer requirements for the current frame.
    pub fn frame_requirements(&self) -> Result<FrameRequirements, OverflowError> {
        let (pinned_buf, pinned_len) = self.collect_pinned_residents();
        let (sel_stack, sel_current) = self.active_selection_ranges();
        let selection_count = sel_stack
            .len()
            .saturating_add(usize::from(sel_current.is_some()));
        let input = ProjectionInput {
            token: self.current_token(),
            rows: &self.row_axis,
            columns: &self.solved_columns,
            headers: (self.compiled_headers.depth > 0).then_some(&self.compiled_headers),
            viewport: self.viewport,
            pinned_resident_ranks: &pinned_buf[..pinned_len],
            sticky_groups: &[],
            resize_handle_half_width_subpx: self.resize_handle_half_width_subpx,
        };
        compute_frame_requirements(&input, selection_count)
    }

    /// Projects the current frame into caller-owned reusable buffers with **zero heap allocations**.
    ///
    /// On [`CapacityError`], all caller buffers remain untouched.
    pub fn project_into<'b>(
        &self,
        buffers: &'b mut FrameBuffers,
    ) -> Result<GridViewSnapshot<'b>, GridError> {
        let (pinned_buf, pinned_len) = self.collect_pinned_residents();
        let (sel_stack, sel_current) = self.active_selection_ranges();
        let input = ProjectionInput {
            token: self.current_token(),
            rows: &self.row_axis,
            columns: &self.solved_columns,
            headers: (self.compiled_headers.depth > 0).then_some(&self.compiled_headers),
            viewport: self.viewport,
            pinned_resident_ranks: &pinned_buf[..pinned_len],
            sticky_groups: &[],
            resize_handle_half_width_subpx: self.resize_handle_half_width_subpx,
        };
        project_into_with_view_and_selections(
            &input,
            self.prepared.as_ref(),
            sel_stack,
            sel_current,
            buffers,
        )
    }

    /// Hit-tests exact snapped physical device-pixel coordinates against a snapshot.
    pub fn hit_test(&self, snapshot: &GridViewSnapshot<'_>, phys_x: i32, phys_y: i32) -> HitTarget {
        raw_hit_test(snapshot, phys_x, phys_y)
    }

    /// Resolves a hit target against a live `&dyn DataSource` lease.
    pub fn resolve_hit(
        &self,
        source: &dyn DataSource,
        hit: HitTarget,
    ) -> Result<Option<ResolvedHit>, PlanError> {
        raw_resolve_hit(source, hit, self.current_token())
    }

    /// Translates a device-pixel coordinate into a reducer [`HitHint`] under a short read lease.
    pub fn hit_hint_for(
        &self,
        source: &dyn DataSource,
        snapshot: &GridViewSnapshot<'_>,
        phys_x: i32,
        phys_y: i32,
    ) -> Result<HitHint, PlanError> {
        let target = raw_hit_test(snapshot, phys_x, phys_y);
        match target {
            HitTarget::Empty | HitTarget::StickyGroup { .. } => Ok(HitHint::Empty),
            HitTarget::ResizeHandle { col_id, pin, .. } => {
                let current_width_subpx = self
                    .solved_columns
                    .col_index_by_id(col_id)
                    .map_or(0, |idx| self.solved_columns.cols[idx].width_subpx);
                Ok(HitHint::ResizeHandle {
                    col_id,
                    pin,
                    current_width_subpx,
                })
            }
            HitTarget::Header { kind, pin, .. } => match kind {
                HeaderKind::Leaf(col_id) | HeaderKind::Placeholder(col_id) => {
                    let display_col = self
                        .solved_columns
                        .col_index_by_id(col_id)
                        .map_or(0, |idx| self.solved_columns.cols[idx].display_index);
                    Ok(HitHint::Header {
                        col_id,
                        pin,
                        display_col,
                    })
                }
                HeaderKind::Group(_) => Ok(HitHint::Empty),
            },
            HitTarget::BodyCell {
                rank,
                key,
                display_col,
                col_id,
                ..
            } => {
                let Some(resolved) = raw_resolve_hit(source, target, self.current_token())? else {
                    return Ok(HitHint::Empty);
                };
                let Some(col_def) = self.columns.iter().find(|c| c.id == col_id) else {
                    return Ok(HitHint::Empty);
                };
                let resolved_key = key.unwrap_or(DisplayKey::Data(OccurrenceId::from_flat_row(
                    resolved.row_id,
                )));
                Ok(HitHint::BodyCell {
                    rank,
                    key: resolved_key,
                    row: resolved.row_id,
                    version: resolved.version,
                    display_col,
                    col_id,
                    field: col_def.field,
                    editable: col_def.flags.contains(ColumnFlags::EDITABLE),
                })
            }
        }
    }

    /// Reduces one normalized input atomically into bounded `effects`.
    ///
    /// On [`CapacityError`], neither engine interaction state nor `effects` is mutated.
    pub fn reduce(
        &mut self,
        input: Input<'_>,
        hit: HitHint,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        let (center_x0_subpx, center_x1_subpx) = self.center_pane_bounds_subpx();
        let ctx = ReduceContext {
            token: self.current_token(),
            col_order_epoch: self.col_order_epoch,
            row_count: self.row_axis.len(),
            col_count: self.solved_columns.cols.len() as u32,
            center_x0_subpx,
            center_x1_subpx,
            hit,
        };
        self.interaction.reduce(input, &ctx, effects)
    }

    /// Applies grid-owned layout/navigation/query effects emitted by [`Self::reduce`].
    ///
    /// Returns `Ok(true)` if the effect was handled internally by the engine, or `Ok(false)`
    /// for host-owned effects (`CapturePointer`, `ApplyWrite`, `BeginEditOverlay`, `HostUndoRequest`, etc.).
    pub fn apply_grid_effect(&mut self, effect: Effect) -> Result<bool, GridError> {
        match effect {
            Effect::ScrollBy { dx_subpx, dy_subpx } => {
                self.scroll_by(dx_subpx, dy_subpx);
                Ok(true)
            }
            Effect::ToggleSort { col, additive } => {
                self.toggle_sort(col, additive);
                Ok(true)
            }
            Effect::ToggleExpand { occurrence } => {
                self.toggle_expand(occurrence);
                Ok(true)
            }
            Effect::ColumnResizePreview { col, width_subpx }
            | Effect::ColumnResizeCommit { col, width_subpx } => {
                self.set_column_width(col, width_subpx)?;
                Ok(true)
            }
            Effect::ColumnResizeCancel {
                col,
                original_width_subpx,
            } => {
                self.set_column_width(col, original_width_subpx)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Exports a visual [`CellRange`] as TSV into a bounded [`ClipboardSink`] under a short read lease.
    pub fn export_range_tsv(
        &self,
        source: &dyn DataSource,
        range: CellRange,
        dialect: TsvDialect,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
        self.export_range(source, range, sink, |cells, sink, is_last| {
            encode_tsv_row(cells, dialect, sink)?;
            if !is_last {
                sink.write_str("\n").map_err(GridError::Capacity)?;
            }
            Ok(())
        })
    }

    /// Exports a visual [`CellRange`] as RFC-4180 CSV into a bounded [`ClipboardSink`].
    pub fn export_range_csv(
        &self,
        source: &dyn DataSource,
        range: CellRange,
        crlf: bool,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
        self.export_range(source, range, sink, |cells, sink, _| {
            encode_csv_row(cells, crlf, sink)
        })
    }

    fn export_range<F>(
        &self,
        source: &dyn DataSource,
        range: CellRange,
        sink: &mut dyn ClipboardSink,
        mut write_row: F,
    ) -> Result<(), GridError>
    where
        F: FnMut(&[CellValue<'_>], &mut dyn ClipboardSink, bool) -> Result<(), GridError>,
    {
        let Some(prepared) = &self.prepared else {
            return Ok(());
        };
        if range.is_empty() {
            return Ok(());
        }
        let col_end = (range.col_end as usize).min(self.solved_columns.cols.len());
        let col_start = (range.col_start as usize).min(col_end);
        let row_end = range.row_end.min(prepared.row_count());
        let row_start = range.row_start.min(row_end);
        if col_start >= col_end || row_start >= row_end {
            return Ok(());
        }
        let mut scratch: Vec<CellValue<'_>> = Vec::with_capacity(col_end - col_start);
        for rank in row_start..row_end {
            scratch.clear();
            let row_id = prepared
                .row_info(ViewRank(rank), Some(source))
                .and_then(|info| info.row);
            for col in &self.solved_columns.cols[col_start..col_end] {
                let cell = row_id
                    .and_then(|r| source.cell(r, col.field).value())
                    .unwrap_or(CellValue::Null);
                scratch.push(cell);
            }
            write_row(&scratch, sink, rank + 1 == row_end)?;
        }
        Ok(())
    }

    /// Plans deduplicated, anti-ABA OCC [`CellPatch`]es for pasting parsed clipboard cells
    /// starting at `(anchor_rank, anchor_display_col)`.
    ///
    /// Non-editable columns and non-data rows are skipped. Duplicate canonical targets
    /// (such as pasting across multiple DAG occurrences of the same entity) are handled
    /// according to `policy`.
    pub fn plan_paste_patches(
        &self,
        source: &dyn DataSource,
        anchor_rank: ViewRank,
        anchor_display_col: u32,
        grid_cells: &[Vec<Box<str>>],
        policy: DuplicateTargetPolicy,
    ) -> Result<Vec<CellPatch>, GridError> {
        let Some(prepared) = &self.prepared else {
            return Ok(Vec::new());
        };
        if source.source_id() != prepared.token().source {
            return Err(PlanError::SourceMismatch {
                expected: prepared.token().source,
                actual: source.source_id(),
            }
            .into());
        }
        let mut patches = Vec::new();
        for (dr, row_vals) in grid_cells.iter().enumerate() {
            let Some(rank) = anchor_rank.0.checked_add(dr as u64) else {
                break;
            };
            if rank >= prepared.row_count() {
                break;
            }
            let Some(info) = prepared.row_info(ViewRank(rank), Some(source)) else {
                continue;
            };
            if !info.key.is_writable() {
                continue;
            }
            let Some(row_id) = info.row else {
                continue;
            };
            let Some(version) = source.record_version(row_id).value() else {
                continue;
            };
            for (dc, text) in row_vals.iter().enumerate() {
                let Some(col_idx) = (anchor_display_col as usize).checked_add(dc) else {
                    break;
                };
                let Some(solved_col) = self.solved_columns.cols.get(col_idx) else {
                    break;
                };
                let editable = self
                    .columns
                    .iter()
                    .find(|c| c.id == solved_col.col_id)
                    .is_some_and(|c| c.flags.contains(ColumnFlags::EDITABLE));
                if !editable {
                    continue;
                }
                let before = source
                    .cell(row_id, solved_col.field)
                    .value()
                    .map_or(OwnedValue::Null, CellValue::to_owned_value);
                patches.push(CellPatch {
                    target: WriteTarget {
                        source: source.source_id(),
                        row: row_id,
                        field: solved_col.field,
                        expected_version: version,
                    },
                    before,
                    after: OwnedValue::Text(text.clone()),
                });
            }
        }
        dedup_batch_patches(patches, policy)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::clipboard::{BoundedStringSink, parse_tsv};
    use crate::column::WidthPolicy;
    use crate::id::{FieldId, RecordVersion, RowId};
    use crate::source::{Count, Read, SourceCapabilities};

    struct StaticSource {
        id: SourceId,
        rows: [(RowId, i64, &'static str); 3],
    }

    impl DataSource for StaticSource {
        fn source_id(&self) -> SourceId {
            self.id
        }

        fn revision(&self) -> u64 {
            1
        }

        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::local_complete()
        }

        fn count(&self) -> Count {
            Count::Exact(self.rows.len() as u64)
        }

        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            self.rows
                .get(ordinal as usize)
                .map_or(Read::Missing, |r| Read::Value(r.0))
        }

        fn record_version(&self, row: RowId) -> Read<RecordVersion> {
            if self.rows.iter().any(|r| r.0 == row) {
                Read::Value(RecordVersion(7))
            } else {
                Read::Missing
            }
        }

        fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
            let Some(entry) = self.rows.iter().find(|r| r.0 == row) else {
                return Read::Missing;
            };
            match field.0 {
                0 => Read::Value(CellValue::Int(entry.1)),
                1 => Read::Value(CellValue::Text(entry.2)),
                _ => Read::Missing,
            }
        }
    }

    fn sample_cols() -> Vec<ColumnDef> {
        vec![
            ColumnDef {
                id: ColId(1),
                field: FieldId(0),
                width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 400 * SUBPX_PER_PX,
                pin: PinZone::Left,
                visible: true,
                pin_priority: 10,
                flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: None,
            },
            ColumnDef {
                id: ColId(2),
                field: FieldId(1),
                width: WidthPolicy::Flex { weight: 1 },
                min_subpx: 80 * SUBPX_PER_PX,
                max_subpx: 800 * SUBPX_PER_PX,
                pin: PinZone::Center,
                visible: true,
                pin_priority: 0,
                flags: ColumnFlags::SORTABLE | ColumnFlags::EDITABLE | ColumnFlags::RESIZABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: Some(1),
            },
        ]
    }

    #[test]
    fn table_view_sorts_projects_and_resolves_hits() {
        let src = StaticSource {
            id: SourceId(1),
            rows: [
                (RowId(10), 30, "gamma"),
                (RowId(20), 10, "alpha"),
                (RowId(30), 20, "beta"),
            ],
        };
        let mut tv = TableView::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
        tv.toggle_sort(ColId(1), false);
        let prepared = tv.prepare(&src).unwrap();
        assert_eq!(prepared.row_id_at(ViewRank(0)), Some(RowId(20)));
        assert_eq!(prepared.row_id_at(ViewRank(2)), Some(RowId(10)));

        let req = tv.frame_requirements().unwrap();
        let mut buffers = FrameBuffers::with_requirements(req);
        let snap = tv.project_into(&mut buffers).unwrap();
        assert_eq!(snap.rows.len(), 3);
        let hit = tv.hit_test(&snap, 120, 32);
        let resolved = tv.resolve_hit(&src, hit).unwrap().unwrap();
        assert_eq!(resolved.row_id, RowId(20));
        assert_eq!(resolved.version, RecordVersion(7));
    }

    #[test]
    fn grid_engine_defaults_to_host_history_and_round_trips_clipboard() {
        let src = StaticSource {
            id: SourceId(1),
            rows: [
                (RowId(10), 1, "one"),
                (RowId(20), 2, "two"),
                (RowId(30), 3, "three"),
            ],
        };
        let mut engine = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
        assert_eq!(engine.interaction().history_owner, HistoryOwner::Host);
        let mut effects = EffectQueue::new(16);
        engine.prepare(&src, &mut effects).unwrap();

        let mut sink = BoundedStringSink::new(1024);
        engine
            .export_range_tsv(
                &src,
                CellRange::from_corners(0, 0, 1, 1),
                TsvDialect::Quoted,
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.as_str(), "1\tone\n2\ttwo");

        let parsed = parse_tsv("99\tupdated", TsvDialect::Quoted, 16).unwrap();
        let patches = engine
            .plan_paste_patches(
                &src,
                ViewRank(0),
                0,
                &parsed,
                DuplicateTargetPolicy::RejectConflict,
            )
            .unwrap();
        // Column 0 is read-only; only column 1 (EDITABLE) gets a patch!
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].target.row, RowId(10));
        assert_eq!(patches[0].target.field, FieldId(1));
        assert_eq!(patches[0].before, OwnedValue::Text(Box::from("one")));
        assert_eq!(patches[0].after, OwnedValue::Text(Box::from("updated")));
    }

    #[test]
    fn grid_engine_source_switch_clears_selection_and_emits_effects() {
        let src_a = StaticSource {
            id: SourceId(1),
            rows: [(RowId(1), 1, "a"), (RowId(2), 2, "b"), (RowId(3), 3, "c")],
        };
        let src_b = StaticSource {
            id: SourceId(2),
            rows: [(RowId(1), 9, "x"), (RowId(2), 8, "y"), (RowId(3), 7, "z")],
        };
        let mut engine = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
        let mut effects = EffectQueue::new(16);
        engine.prepare(&src_a, &mut effects).unwrap();
        engine
            .interaction_mut()
            .selection
            .selected_rows
            .insert(RowId(1));
        effects.clear();
        engine.prepare(&src_b, &mut effects).unwrap();
        assert!(engine.interaction().selection.selected_rows.is_empty());
        assert!(effects.as_slice().contains(&Effect::NeedsRedraw));
    }
}
