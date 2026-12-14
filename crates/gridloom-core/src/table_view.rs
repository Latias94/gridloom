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
use core::sync::atomic::Ordering;

#[cfg(not(target_has_atomic = "64"))]
use core::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;

use crate::axis::{
    AnchorMode, MAX_RESIDENT_ROWS, RowAxis, RowMeasurementStore, ScrollAnchorState,
    reconcile_scroll_anchor,
};
use crate::clipboard::{ClipboardSink, TsvDialect, encode_csv_row, encode_tsv_row};
use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, HeaderKind, SolvedColumns,
    compile_headers_for_schema, solve_column_widths,
};
use crate::edit::{CellPatch, DuplicateTargetPolicy, HistoryOwner, dedup_batch_patches};
use crate::error::{CapacityError, GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    RowIdentityMode, Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit as raw_resolve_hit,
};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FilterId, FrameToken, MeasurementKey, OccurrenceId, RowId,
    SourceId, ViewRank, WriteTarget,
};
use crate::interaction::{
    DirtyFlags, Effect, EffectQueue, HitHint, Input, InteractionState, ReduceContext,
};
use crate::pipeline::{PreparedView, ViewEpochs, prepare_view};
use crate::plan::{
    FilterExpr, PageRequestTracker, ParentMatchPolicy, QuerySpec, SortKeySpec, SortSpec,
};
use crate::selection::{CellRange, FocusTarget};
use crate::source::{CellValue, DataSource, Read, SourceCapabilities};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{PinZone, SUBPX_PER_PX, SortDirection, SubPx};

const DEFAULT_MIN_CENTER_SUBPX: u64 = 120 * SUBPX_PER_PX as u64;
const DEFAULT_HANDLE_HALF_WIDTH_SUBPX: u32 = 4 * SUBPX_PER_PX;
const DEFAULT_CLIPBOARD_MAX_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_PAGE_IN_FLIGHT: usize = 16;

fn next_view_instance_id() -> u64 {
    #[cfg(target_has_atomic = "64")]
    {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
    #[cfg(not(target_has_atomic = "64"))]
    {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        u64::from(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedAnchor {
    FlatRow {
        row: RowId,
        intra_offset_subpx: u64,
    },
    TreeOccurrence {
        occurrence: OccurrenceId,
        intra_offset_subpx: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderRevState {
    Unbound,
    Opaque,
    Tracked(u64),
}

fn validate_hit_against_prepared(
    prepared: Option<&PreparedView>,
    hit: &HitTarget,
) -> Result<(), PlanError> {
    let HitTarget::BodyCell {
        identity_mode,
        rank,
        key,
        ..
    } = *hit
    else {
        return Ok(());
    };
    let Some(view) = prepared else {
        return Err(PlanError::StaleFrameToken);
    };
    let expected_mode = if view.is_identity_flat() {
        RowIdentityMode::IdentityFlat
    } else {
        RowIdentityMode::Materialized
    };
    if identity_mode != expected_mode {
        return Err(PlanError::StaleFrameToken);
    }
    if expected_mode == RowIdentityMode::Materialized
        && view.materialized_display_key_at(rank) != key
    {
        return Err(PlanError::StaleFrameToken);
    }
    Ok(())
}

fn toggle_sort_in_query(
    columns: &[ColumnDef],
    query: &mut QuerySpec,
    col_id: ColId,
    additive: bool,
) -> bool {
    let Some(col) = columns.iter().find(|c| c.id == col_id) else {
        return false;
    };
    if !col.flags.contains(ColumnFlags::SORTABLE) {
        return false;
    }
    let field = col.field;
    if let Some(pos) = query.sort.keys.iter().position(|k| k.field == field) {
        let existing = query.sort.keys[pos];
        if additive {
            match existing.direction {
                SortDirection::Ascending => {
                    query.sort.keys[pos].direction = SortDirection::Descending;
                }
                SortDirection::Descending => {
                    query.sort.keys.remove(pos);
                }
            }
        } else {
            let next = match existing.direction {
                SortDirection::Ascending => Some(SortKeySpec {
                    direction: SortDirection::Descending,
                    ..existing
                }),
                SortDirection::Descending => None,
            };
            query.sort.keys.clear();
            if let Some(spec) = next {
                query.sort.keys.push(spec);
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
    true
}

fn compile_solved_headers(
    schema_cols: &[ColumnDef],
    solved: &SolvedColumns,
    groups: &[ColumnGroup],
) -> Result<CompiledHeaders, GridError> {
    let all_ids: Vec<ColId> = schema_cols.iter().map(|c| c.id).collect();
    let leaves: Vec<(ColId, PinZone)> = solved
        .cols
        .iter()
        .map(|c| (c.col_id, c.effective_pin))
        .collect();
    Ok(compile_headers_for_schema(&all_ids, &leaves, groups)?)
}

fn display_order_ids(solved: &SolvedColumns) -> Vec<ColId> {
    solved.cols.iter().map(|c| c.col_id).collect()
}

fn display_order_differs_from_ids(old: &[ColId], new: &SolvedColumns) -> bool {
    old.len() != new.cols.len() || old.iter().zip(new.cols.iter()).any(|(&a, b)| a != b.col_id)
}

fn display_order_changed(old: &SolvedColumns, new: &SolvedColumns) -> bool {
    old.cols.len() != new.cols.len()
        || old
            .cols
            .iter()
            .zip(new.cols.iter())
            .any(|(a, b)| a.col_id != b.col_id)
}

/// Lightweight headless flat-table view without tree expansion, editing, or undo machinery.
#[derive(Debug)]
pub struct TableView {
    instance_id: u64,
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
        let compiled_headers = compile_solved_headers(&columns, &solved_columns, &[])?;
        Ok(Self {
            instance_id: next_view_instance_id(),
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
        self.compiled_headers =
            compile_solved_headers(&self.columns, &self.solved_columns, &groups)?;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(self)
    }

    /// Updates viewport dimensions, scale, or scroll offsets and re-solves column widths if needed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        if viewport == self.viewport {
            return Ok(());
        }
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        let layout_changed = width_changed
            || viewport.height_subpx != self.viewport.height_subpx
            || viewport.scale != self.viewport.scale
            || viewport.header_row_height_subpx != self.viewport.header_row_height_subpx
            || viewport.pinned_top_height_subpx != self.viewport.pinned_top_height_subpx
            || viewport.pinned_bottom_height_subpx != self.viewport.pinned_bottom_height_subpx;
        if width_changed {
            let solved = solve_column_widths(
                &self.columns,
                u64::from(viewport.width_subpx),
                self.min_center_subpx,
                &self.manual_widths,
            )?;
            let compiled = compile_solved_headers(&self.columns, &solved, &self.header_groups)?;
            self.solved_columns = solved;
            self.compiled_headers = compiled;
        }
        self.viewport = viewport;
        if layout_changed {
            self.layout_epoch = self.layout_epoch.saturating_add(1);
        }
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Replaces the active sort specification.
    pub fn set_sort(&mut self, sort: SortSpec) {
        self.query.sort = sort;
    }

    /// Toggles sorting on `col_id` (`Asc -> Desc -> None`, or additive multi-column sort).
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        let _ = toggle_sort_in_query(&self.columns, &mut self.query, col_id, additive);
    }

    /// Replaces or clears the active filter expression.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        self.query.filter = filter;
    }

    /// Materializes the display view transactionally against a short-lived `&dyn DataSource` lease.
    pub fn prepare(&mut self, source: &dyn DataSource) -> Result<&PreparedView, GridError> {
        let next_view_epoch = self.view_epoch.saturating_add(1);
        let next_frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            instance_id: self.instance_id,
            view_epoch: next_view_epoch,
            layout_epoch: self.layout_epoch,
            frame_id: next_frame_id,
        };
        let prepared = prepare_view(source, &self.query, None, epochs)?;
        let axis = RowAxis::fixed(prepared.row_count(), self.row_height_subpx)?;
        self.view_epoch = next_view_epoch;
        self.frame_id = next_frame_id;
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
                instance_id: self.instance_id,
                source: SourceId(0),
                data_rev: 0,
                topology_rev: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                instance_id: self.instance_id,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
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

    /// Resolves a hit target against a live `&dyn DataSource` lease with token and view-identity validation.
    pub fn resolve_hit(
        &self,
        source: &dyn DataSource,
        hit: HitTarget,
    ) -> Result<Option<ResolvedHit>, PlanError> {
        let current = self.current_token();
        if let HitTarget::BodyCell { token, .. } = hit
            && token != current
        {
            return Err(PlanError::StaleFrameToken);
        }
        validate_hit_against_prepared(self.prepared.as_ref(), &hit)?;
        raw_resolve_hit(source, hit, current)
    }
}

/// Full single-authority headless Data Grid and `TreeGrid` engine.
///
/// Owns column layout, sort/filter/tree query state, fixed or variable `RowAxis`,
/// scroll anchoring, bounded atomic [`InteractionState`], and remote [`PageRequestTracker`].
/// Never retains references to host data (`Send + Sync`, zero business generics).
#[derive(Debug)]
pub struct GridEngine {
    instance_id: u64,
    columns: Vec<ColumnDef>,
    header_groups: Vec<ColumnGroup>,
    manual_widths: BTreeMap<ColId, u32>,
    preview_width: Option<(ColId, u32)>,
    pre_preview_committed_order: Option<Vec<ColId>>,
    pre_preview_scroll_x: Option<SubPx>,
    min_center_subpx: u64,
    solved_columns: SolvedColumns,
    compiled_headers: CompiledHeaders,
    query: QuerySpec,
    configured_expand_depth: ExpandDepth,
    tree_expansion: TreeExpansionState,
    prepared: Option<PreparedView>,
    prepared_filter: Option<FilterId>,
    last_caps: Option<SourceCapabilities>,
    last_order_rev: OrderRevState,
    row_axis: RowAxis,
    measurements: RowMeasurementStore,
    default_row_height_subpx: u32,
    anchor_mode: AnchorMode,
    scroll_anchor: Option<ScrollAnchorState>,
    cached_anchor: Option<CachedAnchor>,
    cached_focus_rank: Option<(FocusTarget, ViewRank)>,
    cached_edit_rank: Option<(EditSessionId, ViewRank)>,
    viewport: Viewport,
    resize_handle_half_width_subpx: u32,
    interaction: InteractionState,
    page_tracker: PageRequestTracker,
    active_source: Option<SourceId>,
    view_dirty: bool,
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
        let compiled_headers = compile_solved_headers(&columns, &solved_columns, &[])?;
        Ok(Self {
            instance_id: next_view_instance_id(),
            columns,
            header_groups: Vec::new(),
            manual_widths: BTreeMap::new(),
            preview_width: None,
            pre_preview_committed_order: None,
            pre_preview_scroll_x: None,
            min_center_subpx: DEFAULT_MIN_CENTER_SUBPX,
            solved_columns,
            compiled_headers,
            query: QuerySpec::default(),
            configured_expand_depth: ExpandDepth::None,
            tree_expansion: TreeExpansionState::default(),
            prepared: None,
            prepared_filter: None,
            last_caps: None,
            last_order_rev: OrderRevState::Unbound,
            row_axis,
            measurements,
            default_row_height_subpx,
            anchor_mode: AnchorMode::Anchor,
            scroll_anchor: None,
            cached_anchor: None,
            cached_focus_rank: None,
            cached_edit_rank: None,
            viewport,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            interaction: InteractionState::new(HistoryOwner::Host, DEFAULT_CLIPBOARD_MAX_BYTES),
            page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
            active_source: None,
            view_dirty: true,
            view_epoch: 0,
            layout_epoch: 1,
            col_order_epoch: 1,
            frame_id: 0,
        })
    }

    /// Configures undo/redo history ownership (`Host`, `Grid(budget)`, or `Disabled`) during setup.
    ///
    /// Preserves monotonic transaction/session IDs. For runtime changes, use [`Self::set_history_owner`].
    #[must_use]
    pub fn with_history_owner(mut self, owner: HistoryOwner) -> Self {
        let _ = self.interaction.set_history_owner(owner);
        self
    }

    /// Changes undo/redo history ownership at runtime without resetting monotonic IDs.
    ///
    /// Returns [`GridError::InvalidInput`] if an edit session or in-flight write is active.
    pub fn set_history_owner(&mut self, owner: HistoryOwner) -> Result<(), GridError> {
        self.interaction.set_history_owner(owner)
    }

    /// Configures the clipboard byte ceiling for bounded `Ctrl+C` copy operations.
    #[must_use]
    pub fn with_clipboard_max_bytes(mut self, max_bytes: usize) -> Self {
        self.interaction.clipboard_max_bytes = max_bytes;
        self
    }

    /// Attaches multi-level column header groups.
    pub fn with_header_groups(mut self, groups: Vec<ColumnGroup>) -> Result<Self, GridError> {
        self.compiled_headers =
            compile_solved_headers(&self.columns, &self.solved_columns, &groups)?;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(self)
    }

    /// Sets the configured default tree expansion depth (also restored on source switches).
    #[must_use]
    pub fn with_tree_expand_depth(mut self, depth: ExpandDepth) -> Self {
        self.configured_expand_depth = depth;
        self.tree_expansion = TreeExpansionState::new(depth);
        self.view_dirty = true;
        self
    }

    /// Sets the minimum center pane width preserved before demoting pinned columns.
    pub fn with_min_center_subpx(mut self, min_center_subpx: u64) -> Result<Self, GridError> {
        let old_min = self.min_center_subpx;
        self.min_center_subpx = min_center_subpx;
        if let Err(err) = self.recompute_columns(true, false) {
            self.min_center_subpx = old_min;
            return Err(err);
        }
        Ok(self)
    }

    /// Sets the column resize handle half-width in subpixels (`0` disables resize handles).
    #[must_use]
    pub fn with_resize_handle_half_width(mut self, half_width_subpx: u32) -> Self {
        self.resize_handle_half_width_subpx = half_width_subpx;
        self.frame_id = self.frame_id.saturating_add(1);
        self
    }

    pub fn columns(&self) -> &[ColumnDef] {
        &self.columns
    }

    /// Returns the committed manual width override for `col_id`, if any (excluding live drag preview).
    pub fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.manual_widths.get(&col_id).copied()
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
            instance_id: self.instance_id,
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

    /// Purely computes the current top visible row scroll anchor without mutating `self` (P1-L, P1-P).
    fn compute_scroll_anchor(
        &self,
        source: Option<&dyn DataSource>,
    ) -> (Option<ScrollAnchorState>, Option<CachedAnchor>) {
        let Some(prepared) = &self.prepared else {
            return (None, None);
        };
        let Some((rank, intra)) = self.row_axis.locate(self.viewport.scroll_y) else {
            return (None, None);
        };
        if let Some(info) = prepared.row_info(ViewRank(rank), source) {
            let state = ScrollAnchorState {
                key: info.key,
                sticky_ref_subpx: 0,
                intra_offset_subpx: intra.0,
            };
            let cached = if prepared.is_tree() {
                info.key
                    .occurrence()
                    .map(|occurrence| CachedAnchor::TreeOccurrence {
                        occurrence,
                        intra_offset_subpx: intra.0,
                    })
            } else {
                info.row.map(|row| CachedAnchor::FlatRow {
                    row,
                    intra_offset_subpx: intra.0,
                })
            };
            (Some(state), cached)
        } else {
            let state = prepared
                .display_key_at(ViewRank(rank))
                .map(|key| ScrollAnchorState {
                    key,
                    sticky_ref_subpx: 0,
                    intra_offset_subpx: intra.0,
                });
            let cached = if prepared.is_tree() {
                state.and_then(|s| s.key.occurrence()).map(|occurrence| {
                    CachedAnchor::TreeOccurrence {
                        occurrence,
                        intra_offset_subpx: intra.0,
                    }
                })
            } else {
                prepared
                    .row_id_at(ViewRank(rank))
                    .map(|row| CachedAnchor::FlatRow {
                        row,
                        intra_offset_subpx: intra.0,
                    })
            };
            (state, cached)
        }
    }

    /// Captures the current top visible row as a scroll anchor (preserving real `RowId` or tree `OccurrenceId`).
    fn capture_scroll_anchor_with_source(&mut self, source: Option<&dyn DataSource>) {
        let (anchor, cached) = self.compute_scroll_anchor(source);
        self.scroll_anchor = anchor;
        self.cached_anchor = cached;
    }

    /// Updates viewport parameters, re-solving column widths if the width changed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        if viewport == self.viewport {
            return Ok(());
        }
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        let layout_changed = width_changed
            || viewport.height_subpx != self.viewport.height_subpx
            || viewport.scale != self.viewport.scale
            || viewport.header_row_height_subpx != self.viewport.header_row_height_subpx
            || viewport.pinned_top_height_subpx != self.viewport.pinned_top_height_subpx
            || viewport.pinned_bottom_height_subpx != self.viewport.pinned_bottom_height_subpx;
        let prev_vp = self.viewport;
        self.viewport = viewport;
        if width_changed {
            if let Err(err) = self.recompute_columns(true, false) {
                self.viewport = prev_vp;
                return Err(err);
            }
        } else {
            if layout_changed {
                self.layout_epoch = self.layout_epoch.saturating_add(1);
            }
            self.frame_id = self.frame_id.saturating_add(1);
        }
        self.clamp_scroll();
        self.capture_scroll_anchor_with_source(None);
        Ok(())
    }

    /// Scrolls by signed subpixel deltas with saturating arithmetic, clamping to content bounds.
    pub fn scroll_by(&mut self, horizontal_subpx: i64, vertical_subpx: i64) {
        let prev_x = self.viewport.scroll_x;
        let prev_y = self.viewport.scroll_y;
        self.viewport.scroll_x = SubPx(prev_x.0.saturating_add_signed(horizontal_subpx));
        self.viewport.scroll_y = SubPx(prev_y.0.saturating_add_signed(vertical_subpx));
        self.clamp_scroll();
        if self.viewport.scroll_x != prev_x || self.viewport.scroll_y != prev_y {
            self.frame_id = self.frame_id.saturating_add(1);
            self.capture_scroll_anchor_with_source(None);
        }
    }

    /// Jumps directly to an explicit scroll position under the given [`AnchorMode`].
    pub fn scroll_to(&mut self, scroll_x: SubPx, scroll_y: SubPx, mode: AnchorMode) {
        self.anchor_mode = mode;
        let prev_x = self.viewport.scroll_x;
        let prev_y = self.viewport.scroll_y;
        self.viewport.scroll_x = scroll_x;
        self.viewport.scroll_y = scroll_y;
        self.clamp_scroll();
        if self.viewport.scroll_x != prev_x || self.viewport.scroll_y != prev_y {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        self.capture_scroll_anchor_with_source(None);
    }

    fn effective_width_overrides(&self) -> Vec<(ColId, u32)> {
        let mut merged = self.manual_widths.clone();
        if let Some((col_id, width)) = self.preview_width {
            merged.insert(col_id, width);
        }
        merged.into_iter().collect()
    }

    fn solve_candidate_columns(
        &self,
        candidate_cols: &[ColumnDef],
        overrides: &[(ColId, u32)],
    ) -> Result<(SolvedColumns, CompiledHeaders), GridError> {
        let solved = solve_column_widths(
            candidate_cols,
            u64::from(self.viewport.width_subpx),
            self.min_center_subpx,
            overrides,
        )?;
        let compiled = compile_solved_headers(candidate_cols, &solved, &self.header_groups)?;
        Ok((solved, compiled))
    }

    fn commit_solved_columns(
        &mut self,
        solved: SolvedColumns,
        compiled: CompiledHeaders,
        bump_layout_epoch: bool,
        is_preview: bool,
    ) {
        let order_changed = if is_preview {
            false
        } else if let Some(baseline) = self.pre_preview_committed_order.take() {
            self.pre_preview_scroll_x = None;
            display_order_differs_from_ids(&baseline, &solved)
        } else {
            display_order_changed(&self.solved_columns, &solved)
        };
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        if bump_layout_epoch {
            self.layout_epoch = self.layout_epoch.saturating_add(1);
        }
        self.frame_id = self.frame_id.saturating_add(1);
        if order_changed {
            self.col_order_epoch = self.col_order_epoch.saturating_add(1);
            self.interaction
                .selection
                .on_view_or_columns_changed(self.view_epoch, self.col_order_epoch);
        }
        self.clamp_scroll();
    }

    fn recompute_columns(
        &mut self,
        bump_layout_epoch: bool,
        is_preview: bool,
    ) -> Result<(), GridError> {
        let overrides = self.effective_width_overrides();
        let (solved, compiled) = self.solve_candidate_columns(&self.columns, &overrides)?;
        self.commit_solved_columns(solved, compiled, bump_layout_epoch, is_preview);
        Ok(())
    }

    /// Sets a live column resize preview without mutating committed `manual_widths`,
    /// bumping `layout_epoch`, or permanently clearing visual selections if pin demotion occurs (P1-Q).
    pub fn preview_column_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
    ) -> Result<(), GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let prev = self.preview_width;
        let prev_baseline = self.pre_preview_committed_order.clone();
        let prev_scroll_x = self.pre_preview_scroll_x;
        if self.pre_preview_committed_order.is_none() {
            self.pre_preview_committed_order = Some(display_order_ids(&self.solved_columns));
            self.pre_preview_scroll_x = Some(self.viewport.scroll_x);
        }
        self.preview_width = Some((col_id, width_subpx));
        if let Err(err) = self.recompute_columns(false, true) {
            self.preview_width = prev;
            self.pre_preview_committed_order = prev_baseline;
            self.pre_preview_scroll_x = prev_scroll_x;
            return Err(err);
        }
        Ok(())
    }

    /// Cancels any active live column resize preview, losslessly restoring `Flex`, `Auto`,
    /// the pre-drag horizontal scroll position, and intact visual selections.
    pub fn cancel_column_width_preview(&mut self) -> Result<(), GridError> {
        if self.preview_width.is_none() {
            return Ok(());
        }
        let prev = self.preview_width.take();
        let saved_scroll_x = self.pre_preview_scroll_x;
        if let Err(err) = self.recompute_columns(false, true) {
            self.preview_width = prev;
            return Err(err);
        }
        self.pre_preview_committed_order = None;
        self.pre_preview_scroll_x = None;
        if let Some(sx) = saved_scroll_x {
            self.viewport.scroll_x = sx;
            self.clamp_scroll();
        }
        Ok(())
    }

    /// Cancels a live resize preview only if it belongs to `col_id` (P2-D).
    pub fn cancel_column_width_preview_for(&mut self, col_id: ColId) -> Result<(), GridError> {
        if self
            .preview_width
            .is_some_and(|(active_col, _)| active_col == col_id)
        {
            self.cancel_column_width_preview()?;
        }
        Ok(())
    }

    /// Commits a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let prev_manual = self.manual_widths.insert(col_id, width_subpx);
        let prev_preview = self.preview_width.take();
        if let Err(err) = self.recompute_columns(true, false) {
            match prev_manual {
                Some(w) => {
                    self.manual_widths.insert(col_id, w);
                }
                None => {
                    self.manual_widths.remove(&col_id);
                }
            }
            self.preview_width = prev_preview;
            return Err(err);
        }
        Ok(())
    }

    /// Clears any manual width override for a column and restores its `WidthPolicy` (P2-D).
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let prev_manual = self.manual_widths.remove(&col_id);
        let cleared_preview = self
            .preview_width
            .is_some_and(|(active_col, _)| active_col == col_id);
        let prev_preview = if cleared_preview {
            self.preview_width.take()
        } else {
            None
        };
        if let Err(err) = self.recompute_columns(true, false) {
            if let Some(w) = prev_manual {
                self.manual_widths.insert(col_id, w);
            }
            if cleared_preview {
                self.preview_width = prev_preview;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Shows or hides a column transactionally and invalidates column-order-scoped visual ranges.
    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        let Some(pos) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if self.columns[pos].visible == visible {
            return Ok(());
        }
        let mut candidate = self.columns.clone();
        candidate[pos].visible = visible;
        let overrides = self.effective_width_overrides();
        let (solved, compiled) = self.solve_candidate_columns(&candidate, &overrides)?;
        self.columns = candidate;
        self.commit_solved_columns(solved, compiled, true, false);
        Ok(())
    }

    /// Changes a column's desired [`PinZone`] transactionally and invalidates visual ranges if order changes.
    pub fn set_column_pin(&mut self, col_id: ColId, pin: PinZone) -> Result<(), GridError> {
        let Some(pos) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if self.columns[pos].pin == pin {
            return Ok(());
        }
        let mut candidate = self.columns.clone();
        candidate[pos].pin = pin;
        let overrides = self.effective_width_overrides();
        let (solved, compiled) = self.solve_candidate_columns(&candidate, &overrides)?;
        self.columns = candidate;
        self.commit_solved_columns(solved, compiled, true, false);
        Ok(())
    }

    /// Moves a column to `new_index` transactionally in the schema order.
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
        let mut candidate = self.columns.clone();
        let col = candidate.remove(old_index);
        candidate.insert(new_index, col);
        let overrides = self.effective_width_overrides();
        let (solved, compiled) = self.solve_candidate_columns(&candidate, &overrides)?;
        self.columns = candidate;
        self.commit_solved_columns(solved, compiled, true, false);
        Ok(())
    }

    /// Replaces the active [`SortSpec`]. Call [`Self::prepare`] to materialize.
    pub fn set_sort(&mut self, sort: SortSpec) {
        if self.query.sort != sort {
            self.query.sort = sort;
            self.view_dirty = true;
        }
    }

    /// Toggles sorting on `col_id`, preserving custom sort options. Call [`Self::prepare`] to materialize.
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        if toggle_sort_in_query(&self.columns, &mut self.query, col_id, additive) {
            self.view_dirty = true;
        }
    }

    /// Replaces or clears the active filter expression and syncs reversible tree filter scope.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        let filter_id = filter.as_ref().map(|(id, _)| *id);
        self.query.filter = filter;
        self.tree_expansion.sync_filter(filter_id);
        self.view_dirty = true;
    }

    /// Sets how matching parent nodes behave during tree filtering.
    pub fn set_parent_match_policy(&mut self, policy: ParentMatchPolicy) {
        if self.query.parent_match_policy != policy {
            self.query.parent_match_policy = policy;
            self.view_dirty = true;
        }
    }

    /// Toggles explicit expansion state for one occurrence in the active scope.
    ///
    /// Consults any explicit override written since the last `prepare` first, falling back
    /// to materialized `PreparedView` state only when its filter scope matches.
    pub fn toggle_expand(&mut self, occ: OccurrenceId) {
        let active_filter = self.tree_expansion.active_filter();
        let currently_expanded = self
            .tree_expansion
            .current_override(occ)
            .or_else(|| {
                if self.prepared_filter == active_filter {
                    self.prepared
                        .as_ref()
                        .and_then(|p| p.tree_nodes().iter().find(|n| n.occurrence == occ))
                        .map(|n| n.expanded)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| self.tree_expansion.base_expanded(occ, 0));
        self.tree_expansion.set_expanded(occ, !currently_expanded);
        self.view_dirty = true;
    }

    /// Sets explicit expansion state for one occurrence in the active scope.
    pub fn set_expanded(&mut self, occ: OccurrenceId, expanded: bool) {
        self.tree_expansion.set_expanded(occ, expanded);
        self.view_dirty = true;
    }

    /// Expands all nodes in the active scope without clobbering base intent while filtering.
    pub fn expand_all(&mut self) {
        self.tree_expansion.expand_all();
        self.view_dirty = true;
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
        self.view_dirty = true;
    }

    /// Sets an explicit user height override transactionally (never pollutes measurement cache on axis failure).
    pub fn set_row_height_override(
        &mut self,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        self.set_row_height_override_inner(None, occurrence, height_subpx)
    }

    /// Sets an explicit user height override using a live read lease so `IdentityFlat` rows update immediately too.
    pub fn set_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        if let Some(prepared) = &self.prepared {
            prepared.validate_lease(source)?;
        }
        self.set_row_height_override_inner(Some(source), occurrence, height_subpx)
    }

    fn set_row_height_override_inner(
        &mut self,
        source: Option<&dyn DataSource>,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        // Reject overrides on axes exceeding dense resident capacity BEFORE polluting measurements (P1-N).
        if self.row_axis.len() > MAX_RESIDENT_ROWS as u64
            || self
                .prepared
                .as_ref()
                .is_some_and(|p| p.row_count() > MAX_RESIDENT_ROWS as u64)
        {
            return Err(OverflowError::RowCountLimit.into());
        }
        // Validate height & apply axis mutation BEFORE committing to measurements store (P1-16).
        let rank_opt = self.locate_occurrence_rank(source, occurrence);
        let mut candidate_store = self.measurements.clone();
        candidate_store.set_override(occurrence, height_subpx)?;
        if let Some(rank) = rank_opt {
            self.apply_rank_height_and_reconcile(source, rank, height_subpx)?;
        }
        self.measurements = candidate_store;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Clears an explicit user height override transactionally.
    pub fn clear_row_height_override(&mut self, occurrence: OccurrenceId) -> Result<(), GridError> {
        self.clear_row_height_override_inner(None, occurrence)
    }

    /// Clears an explicit user height override using a live read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically (P1-M).
    pub fn clear_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        occurrence: OccurrenceId,
    ) -> Result<(), GridError> {
        if let Some(prepared) = &self.prepared {
            prepared.validate_lease(source)?;
        }
        self.clear_row_height_override_inner(Some(source), occurrence)
    }

    fn clear_row_height_override_inner(
        &mut self,
        source: Option<&dyn DataSource>,
        occurrence: OccurrenceId,
    ) -> Result<(), GridError> {
        let mut candidate_store = self.measurements.clone();
        candidate_store.clear_override(occurrence);
        let fallback = self.active_source.map_or_else(
            || candidate_store.latest_height_for(occurrence),
            |src| candidate_store.latest_height_for_source(src, occurrence),
        );
        if let Some(rank) = self.locate_occurrence_rank(source, occurrence) {
            self.apply_rank_height_and_reconcile(source, rank, fallback)?;
        }
        self.measurements = candidate_store;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Registers the active layout key for an occurrence prior to host row measurement.
    pub fn register_measurement_key(&mut self, key: MeasurementKey) -> bool {
        if self.active_source.is_some_and(|src| src != key.source) {
            return false;
        }
        self.measurements.set_current_key(key)
    }

    /// Ingests a host row measurement, rejecting unregistered/stale/out-of-bounds values
    /// without polluting the measurement cache.
    pub fn record_row_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<bool, GridError> {
        self.record_row_measurement_inner(None, key, height_subpx, reported)
    }

    /// Ingests a host row measurement under a validated read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically (P1-M).
    pub fn record_row_measurement_with_source(
        &mut self,
        source: &dyn DataSource,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<bool, GridError> {
        if let Some(prepared) = &self.prepared {
            prepared.validate_lease(source)?;
        }
        if key.source != source.source_id() {
            return Ok(false);
        }
        self.record_row_measurement_inner(Some(source), key, height_subpx, reported)
    }

    fn record_row_measurement_inner(
        &mut self,
        source: Option<&dyn DataSource>,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<bool, GridError> {
        if self.active_source.is_some_and(|src| src != key.source) {
            return Ok(false);
        }
        if self.row_axis.len() > MAX_RESIDENT_ROWS as u64
            || self
                .prepared
                .as_ref()
                .is_some_and(|p| p.row_count() > MAX_RESIDENT_ROWS as u64)
        {
            return Err(OverflowError::RowCountLimit.into());
        }
        let mut candidate_store = self.measurements.clone();
        if !candidate_store.insert_measurement(key, height_subpx, reported) {
            return Ok(false);
        }
        let effective = candidate_store.height_for(key);
        if let Some(rank) = self.locate_occurrence_rank(source, key.occurrence) {
            self.apply_rank_height_and_reconcile(source, rank, effective)?;
        }
        self.measurements = candidate_store;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(true)
    }

    fn locate_occurrence_rank(
        &self,
        source: Option<&dyn DataSource>,
        occurrence: OccurrenceId,
    ) -> Option<ViewRank> {
        let prepared = self.prepared.as_ref()?;
        if let Some(rank) = prepared.locate_display_key(DisplayKey::Data(occurrence)) {
            return Some(rank);
        }
        if prepared.is_identity_flat()
            && let Some(src) = source
            && let Some(ordinal) = src.locate_row(RowId(occurrence.0))
            && ordinal < prepared.row_count()
        {
            return Some(ViewRank(ordinal));
        }
        None
    }

    fn apply_rank_height_and_reconcile(
        &mut self,
        source: Option<&dyn DataSource>,
        rank: ViewRank,
        height_subpx: u32,
    ) -> Result<(), GridError> {
        let anchor_pair = self.resolve_anchor_rank(source);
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
        self.capture_scroll_anchor_with_source(source);
        Ok(())
    }

    fn resolve_anchor_rank(
        &self,
        source: Option<&dyn DataSource>,
    ) -> Option<(u64, ScrollAnchorState)> {
        let prepared = self.prepared.as_ref()?;
        if let Some(anchor) = self.scroll_anchor
            && let Some(rank) = prepared.locate_display_key(anchor.key)
        {
            return Some((rank.0, anchor));
        }
        match self.cached_anchor {
            Some(CachedAnchor::TreeOccurrence {
                occurrence,
                intra_offset_subpx,
            }) if prepared.is_tree() => prepared
                .locate_display_key(DisplayKey::Data(occurrence))
                .map(|rank| {
                    (
                        rank.0,
                        ScrollAnchorState {
                            key: DisplayKey::Data(occurrence),
                            sticky_ref_subpx: 0,
                            intra_offset_subpx,
                        },
                    )
                }),
            Some(CachedAnchor::FlatRow {
                row,
                intra_offset_subpx,
            }) if !prepared.is_tree() => {
                let occ = OccurrenceId::from_flat_row(row);
                if let Some(rank) = prepared.locate_display_key(DisplayKey::Data(occ)) {
                    return Some((
                        rank.0,
                        ScrollAnchorState {
                            key: DisplayKey::Data(occ),
                            sticky_ref_subpx: 0,
                            intra_offset_subpx,
                        },
                    ));
                }
                if prepared.is_identity_flat()
                    && let Some(src) = source
                    && let Some(ordinal) = src.locate_row(row)
                    && ordinal < prepared.row_count()
                {
                    return Some((
                        ordinal,
                        ScrollAnchorState {
                            key: DisplayKey::Data(occ),
                            sticky_ref_subpx: 0,
                            intra_offset_subpx,
                        },
                    ));
                }
                None
            }
            _ => None,
        }
    }

    fn refresh_resident_caches(&mut self, source: &dyn DataSource) {
        self.cached_focus_rank = None;
        self.cached_edit_rank = None;
        let focus_occ = match self.interaction.selection.focus {
            FocusTarget::Row(DisplayKey::Data(occ))
            | FocusTarget::Cell {
                key: DisplayKey::Data(occ),
                ..
            }
            | FocusTarget::TreeChevron(occ) => Some(occ),
            _ => None,
        };
        if let Some(occ) = focus_occ
            && let Some(rank) = self.locate_occurrence_rank(Some(source), occ)
        {
            self.cached_focus_rank = Some((self.interaction.selection.focus, rank));
        }
        if let Some(edit) = &self.interaction.edit
            && let Some(rank) = self.locate_occurrence_rank(Some(source), edit.origin.occurrence)
        {
            self.cached_edit_rank = Some((edit.session_id, rank));
        }
    }

    /// Synchronizes source identity, materializes [`PreparedView`], updates [`RowAxis`], and
    /// reconciles scroll anchoring **transactionally**: if preparation fails for any reason,
    /// the prior source's view, selection, history, and in-flight writes remain 100% intact.
    pub fn prepare(
        &mut self,
        source: &dyn DataSource,
        effects: &mut EffectQueue,
    ) -> Result<&PreparedView, GridError> {
        let incoming_source = source.source_id();
        let source_changed = self
            .active_source
            .is_some_and(|prev| prev != incoming_source);

        // 1. Preflight effect queue capacity for source-switch reset BEFORE touching any state (P0-08).
        if source_changed {
            let needed = self.interaction.required_source_change_effects();
            if effects.remaining() < needed {
                return Err(CapacityError {
                    kind: crate::error::CapacityKind::Effects,
                    required: needed,
                    available: effects.remaining(),
                }
                .into());
            }
        }

        // Purely compute scroll anchor candidate BEFORE fallible steps (P1-L).
        let pre_prepare_anchor = if source_changed {
            (None, None)
        } else {
            self.compute_scroll_anchor(Some(source))
        };

        // 2. Build candidate tree expansion & determine whether `view_epoch` actually advances (P1-H, P1-22).
        let mut candidate_expansion = if source_changed {
            let mut fresh = TreeExpansionState::new(self.configured_expand_depth);
            fresh.sync_filter(self.query.filter.as_ref().map(|(id, _)| *id));
            fresh
        } else {
            self.tree_expansion.clone()
        };
        candidate_expansion.sync_filter(self.query.filter.as_ref().map(|(id, _)| *id));

        let topo_rev = source
            .topology()
            .map_or(0, crate::source::TreeTopologySource::topology_revision);
        let data_changed = self.prepared.as_ref().is_none_or(|p| {
            p.token().source != incoming_source
                || p.token().data_rev != source.revision()
                || p.token().topology_rev != topo_rev
        });
        let incoming_order_rev = source
            .order_revision()
            .map_or(OrderRevState::Opaque, OrderRevState::Tracked);
        let order_rev_changed = match (self.last_order_rev, incoming_order_rev) {
            (OrderRevState::Tracked(prev), OrderRevState::Tracked(curr)) => prev != curr,
            // Unknown/opaque source ordering: conservatively treat any data revision change as a possible reorder.
            (_, OrderRevState::Opaque) => data_changed,
            (OrderRevState::Unbound | OrderRevState::Opaque, OrderRevState::Tracked(_)) => true,
            (_, OrderRevState::Unbound) => unreachable!("incoming_order_rev is never Unbound"),
        };
        let order_may_change = source_changed
            || self.view_dirty
            || order_rev_changed
            || (data_changed
                && (!self.query.sort.is_empty()
                    || self.query.filter.is_some()
                    || source.topology().is_some()));

        let next_view_epoch = if order_may_change || self.view_epoch == 0 {
            self.view_epoch.saturating_add(1)
        } else {
            self.view_epoch
        };
        let next_frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            instance_id: self.instance_id,
            view_epoch: next_view_epoch,
            layout_epoch: self.layout_epoch,
            frame_id: next_frame_id,
        };

        // 3. Build candidate PreparedView & RowAxis before mutating `self` (P0-08 & P0-09).
        let candidate_prepared =
            prepare_view(source, &self.query, Some(&candidate_expansion), epochs)?;
        let row_count = candidate_prepared.row_count();
        let row_count_changed = self
            .prepared
            .as_ref()
            .is_some_and(|prev| prev.row_count() != row_count);
        let final_view_epoch = if row_count_changed && next_view_epoch == self.view_epoch {
            self.view_epoch.saturating_add(1)
        } else {
            next_view_epoch
        };
        let candidate_prepared = if final_view_epoch == next_view_epoch {
            candidate_prepared
        } else {
            prepare_view(
                source,
                &self.query,
                Some(&candidate_expansion),
                ViewEpochs {
                    instance_id: self.instance_id,
                    view_epoch: final_view_epoch,
                    layout_epoch: self.layout_epoch,
                    frame_id: next_frame_id,
                },
            )?
        };

        let next_axis =
            if source_changed || !self.measurements.has_resolved_heights_for(incoming_source) {
                RowAxis::fixed(row_count, self.default_row_height_subpx)?
            } else {
                if row_count > MAX_RESIDENT_ROWS as u64 {
                    return Err(OverflowError::RowCountLimit.into());
                }
                let count = usize::try_from(row_count).map_err(|_| OverflowError::RowCountLimit)?;
                let mut heights = Vec::new();
                heights
                    .try_reserve_exact(count)
                    .map_err(|_| OverflowError::RowCountLimit)?;
                for r in 0..row_count {
                    let h = match candidate_prepared.row_info(ViewRank(r), Some(source)) {
                        Some(info) => match info.key {
                            DisplayKey::Data(occ) => self
                                .measurements
                                .latest_height_for_source(incoming_source, occ),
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

        // 4. All fallible work succeeded — commit atomically!
        if source_changed {
            self.interaction.on_source_changed(effects)?;
            self.measurements.clear();
            self.scroll_anchor = None;
            self.cached_anchor = None;
            self.cached_focus_rank = None;
            self.cached_edit_rank = None;
            self.viewport.scroll_x = SubPx::ZERO;
            self.viewport.scroll_y = SubPx::ZERO;
            self.page_tracker.clear();
        } else {
            // Purge any pre-registered measurements from another source on first bind (P1-O).
            self.measurements.retain_source(incoming_source);
            self.scroll_anchor = pre_prepare_anchor.0;
            self.cached_anchor = pre_prepare_anchor.1;
            if data_changed || final_view_epoch != self.view_epoch {
                self.page_tracker.invalidate_context(
                    incoming_source,
                    final_view_epoch,
                    source.revision(),
                );
            }
        }

        self.active_source = Some(incoming_source);
        self.last_caps = Some(source.capabilities());
        self.last_order_rev = incoming_order_rev;
        self.tree_expansion = candidate_expansion;
        self.prepared_filter = self.query.filter.as_ref().map(|(id, _)| *id);
        self.view_epoch = final_view_epoch;
        self.frame_id = next_frame_id;
        self.view_dirty = false;
        self.row_axis = next_axis;
        self.prepared = Some(candidate_prepared);

        let anchor_pair = self.resolve_anchor_rank(Some(source));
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
        self.capture_scroll_anchor_with_source(Some(source));
        self.refresh_resident_caches(source);
        self.interaction
            .selection
            .on_view_or_columns_changed(self.view_epoch, self.col_order_epoch);
        Ok(self.prepared.as_ref().expect("just stored"))
    }

    fn current_token(&self) -> FrameToken {
        self.prepared.as_ref().map_or(
            FrameToken {
                instance_id: self.instance_id,
                source: self.active_source.unwrap_or(SourceId(0)),
                data_rev: 0,
                topology_rev: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                instance_id: self.instance_id,
                layout_epoch: self.layout_epoch,
                frame_id: self.frame_id,
                ..p.token()
            },
        )
    }

    /// Collects up to 2 pinned resident ranks (focused row + active edit row) on the stack
    /// with zero heap allocation (works on both materialized views and `IdentityFlat`).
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
        let focus_rank = focus_key
            .and_then(|key| prepared.locate_display_key(key))
            .or_else(|| {
                self.cached_focus_rank.and_then(|(cached_target, rank)| {
                    (cached_target == self.interaction.selection.focus
                        && rank.0 < prepared.row_count())
                    .then_some(rank)
                })
            });
        if let Some(rank) = focus_rank {
            buf[len] = rank;
            len += 1;
        }
        if let Some(edit) = &self.interaction.edit {
            let edit_rank = prepared
                .locate_display_key(DisplayKey::Data(edit.origin.occurrence))
                .or_else(|| {
                    self.cached_edit_rank.and_then(|(sid, rank)| {
                        (sid == edit.session_id && rank.0 < prepared.row_count()).then_some(rank)
                    })
                });
            if let Some(rank) = edit_rank
                && (len == 0 || buf[0] != rank)
            {
                buf[len] = rank;
                len += 1;
            }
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

    /// Computes conservative O(1)-headroom zero-allocation buffer requirements for the current frame.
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

    /// Resolves a hit target against a live `&dyn DataSource` lease with instance and view-identity validation.
    pub fn resolve_hit(
        &self,
        source: &dyn DataSource,
        hit: HitTarget,
    ) -> Result<Option<ResolvedHit>, PlanError> {
        let current = self.current_token();
        if let HitTarget::BodyCell { token, .. } = hit
            && token != current
        {
            return Err(PlanError::StaleFrameToken);
        }
        validate_hit_against_prepared(self.prepared.as_ref(), &hit)?;
        raw_resolve_hit(source, hit, current)
    }

    /// Translates a device-pixel coordinate into a token-stamped reducer [`HitHint`] under a short read lease.
    ///
    /// Rejects stale snapshots across ALL hit target variants (`ResizeHandle`, `Header`, `BodyCell`)
    /// and honors `SourceCapabilities::revisioned_write` and `ColumnFlags::RESIZABLE`.
    pub fn hit_hint_for(
        &self,
        source: &dyn DataSource,
        snapshot: &GridViewSnapshot<'_>,
        phys_x: i32,
        phys_y: i32,
    ) -> Result<HitHint, PlanError> {
        let current = self.current_token();
        if snapshot.token != current {
            return Err(PlanError::StaleFrameToken);
        }
        if let Some(prepared) = &self.prepared {
            prepared.validate_lease(source)?;
        }
        let target = raw_hit_test(snapshot, phys_x, phys_y);
        match target {
            HitTarget::Empty | HitTarget::StickyGroup { .. } => Ok(HitHint::Empty),
            HitTarget::ResizeHandle {
                token, col_id, pin, ..
            } => {
                let Some(idx) = self.solved_columns.col_index_by_id(col_id) else {
                    return Ok(HitHint::Empty);
                };
                let solved_col = self.solved_columns.cols[idx];
                if !solved_col.resizable {
                    return Ok(HitHint::Empty);
                }
                Ok(HitHint::ResizeHandle {
                    token,
                    col_id,
                    pin,
                    current_width_subpx: solved_col.width_subpx,
                })
            }
            HitTarget::Header {
                token, kind, pin, ..
            } => match kind {
                HeaderKind::Leaf(col_id) | HeaderKind::Placeholder(col_id) => {
                    let display_col = self
                        .solved_columns
                        .col_index_by_id(col_id)
                        .map_or(0, |idx| self.solved_columns.cols[idx].display_index);
                    Ok(HitHint::Header {
                        token,
                        col_id,
                        pin,
                        display_col,
                    })
                }
                HeaderKind::Group(_) => Ok(HitHint::Empty),
            },
            HitTarget::BodyCell {
                token,
                rank,
                key,
                display_col,
                col_id,
                ..
            } => {
                validate_hit_against_prepared(self.prepared.as_ref(), &target)?;
                let Some(resolved) = raw_resolve_hit(source, target, current)? else {
                    return Ok(HitHint::Empty);
                };
                let Some(col_def) = self.columns.iter().find(|c| c.id == col_id) else {
                    return Ok(HitHint::Empty);
                };
                // Read per-field version for VersionScope::Field sources (defaults to record_version).
                let Read::Value(version) = source.field_version(resolved.row_id, col_def.field)
                else {
                    return Ok(HitHint::Empty);
                };
                let resolved_key = key.unwrap_or(DisplayKey::Data(OccurrenceId::from_flat_row(
                    resolved.row_id,
                )));
                let can_edit = col_def.flags.contains(ColumnFlags::EDITABLE)
                    && source.capabilities().revisioned_write;
                Ok(HitHint::BodyCell {
                    token,
                    rank,
                    key: resolved_key,
                    row: resolved.row_id,
                    version,
                    display_col,
                    col_id,
                    field: col_def.field,
                    editable: can_edit,
                })
            }
        }
    }

    /// Resolves the currently focused row/cell into a token-stamped [`HitHint::BodyCell`]
    /// under a validated read lease so keyboard inputs (`F2`, type-to-edit, `Space` select)
    /// operate with the same anti-ABA guarantees as pointer hits.
    pub fn focus_hit_hint(&self, source: &dyn DataSource) -> Result<HitHint, PlanError> {
        let Some(prepared) = &self.prepared else {
            return Ok(HitHint::Empty);
        };
        prepared.validate_lease(source)?;
        let (occ, col_id) = match self.interaction.selection.focus {
            FocusTarget::Cell {
                key: DisplayKey::Data(occ),
                col,
            } => (occ, col),
            FocusTarget::Row(DisplayKey::Data(occ)) => {
                let Some(first) = self.solved_columns.cols.first() else {
                    return Ok(HitHint::Empty);
                };
                (occ, first.col_id)
            }
            _ => return Ok(HitHint::Empty),
        };
        let Some(rank) = self.locate_occurrence_rank(Some(source), occ) else {
            return Ok(HitHint::Empty);
        };
        let Some(row) = prepared.row_info(rank, Some(source)).and_then(|i| i.row) else {
            return Ok(HitHint::Empty);
        };
        let Some(col_idx) = self.solved_columns.col_index_by_id(col_id) else {
            return Ok(HitHint::Empty);
        };
        let display_col = self.solved_columns.cols[col_idx].display_index;
        let Some(col_def) = self.columns.iter().find(|c| c.id == col_id) else {
            return Ok(HitHint::Empty);
        };
        let Read::Value(version) = source.field_version(row, col_def.field) else {
            return Ok(HitHint::Empty);
        };
        let editable =
            col_def.flags.contains(ColumnFlags::EDITABLE) && source.capabilities().revisioned_write;
        Ok(HitHint::BodyCell {
            token: self.current_token(),
            rank,
            key: DisplayKey::Data(occ),
            row,
            version,
            display_col,
            col_id,
            field: col_def.field,
            editable,
        })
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
        let can_write_history = self
            .last_caps
            .is_some_and(|c| c.revisioned_write && c.atomic_batch_write);
        let ctx = ReduceContext {
            token: self.current_token(),
            col_order_epoch: self.col_order_epoch,
            row_count: self.row_axis.len(),
            col_count: self.solved_columns.cols.len() as u32,
            center_x0_subpx,
            center_x1_subpx,
            can_write_history,
            hit,
        };
        let dirty = self.interaction.reduce(input, &ctx, effects)?;
        if let HitHint::BodyCell { rank, .. } = hit {
            if dirty.contains(DirtyFlags::FOCUS) {
                self.cached_focus_rank = Some((self.interaction.selection.focus, rank));
            }
            if let Some(edit) = &self.interaction.edit
                && dirty.contains(DirtyFlags::EDIT)
                && self
                    .cached_edit_rank
                    .is_none_or(|(sid, _)| sid != edit.session_id)
            {
                self.cached_edit_rank = Some((edit.session_id, rank));
            }
        }
        if self.interaction.edit.is_none() {
            self.cached_edit_rank = None;
        }
        Ok(dirty)
    }

    /// Applies grid-owned layout/navigation/query effects emitted by [`Self::reduce`].
    ///
    /// Returns `Ok(true)` if handled internally by the engine, or `Ok(false)` for host-owned effects.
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
            Effect::ColumnResizePreview { col, width_subpx } => {
                self.preview_column_width(col, width_subpx)?;
                Ok(true)
            }
            Effect::ColumnResizeCommit { col, width_subpx } => {
                self.set_column_width(col, width_subpx)?;
                Ok(true)
            }
            Effect::ColumnResizeCancel { col, .. } => {
                self.cancel_column_width_preview_for(col)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Exports a visual [`CellRange`] as TSV into a bounded [`ClipboardSink`] under a validated read lease.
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

    /// Exports a visual [`CellRange`] as RFC-4180 CSV into a bounded [`ClipboardSink`] under a validated read lease.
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
        // Validate source identity, data revision, and topology revision BEFORE touching `sink` (P0-06).
        prepared.validate_lease(source)?;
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
            let Some(row_id) = prepared
                .row_info(ViewRank(rank), Some(source))
                .and_then(|info| info.row)
            else {
                return Err(GridError::IncompleteRead);
            };
            for col in &self.solved_columns.cols[col_start..col_end] {
                let Read::Value(cell) = source.cell(row_id, col.field) else {
                    return Err(GridError::IncompleteRead);
                };
                scratch.push(cell);
            }
            write_row(&scratch, sink, rank + 1 == row_end)?;
        }
        Ok(())
    }

    /// Plans deduplicated, anti-ABA OCC [`CellPatch`]es for pasting parsed clipboard cells
    /// starting at `(anchor_rank, anchor_display_col)`.
    ///
    /// Strictly validates the read lease (`SourceId`, `data_rev`, `topology_rev`), enforces
    /// write capabilities, and rejects `Read::Missing`/`Read::Failed` originals instead of
    /// fabricating `OwnedValue::Null` (which would destroy data on Undo).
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
        // Strict lease check against the prepared snapshot (P0-05).
        prepared.validate_lease(source)?;
        let caps = source.capabilities();
        if !caps.revisioned_write {
            return Err(PlanError::UnsupportedAtomicBatchWrite.into());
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
                return Err(GridError::IncompleteRead);
            };
            if !info.key.is_writable() {
                continue;
            }
            let Some(row_id) = info.row else {
                return Err(GridError::IncompleteRead);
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
                // Read per-field version for VersionScope::Field sources (defaults to record_version) (P1-D).
                let Read::Value(version) = source.field_version(row_id, solved_col.field) else {
                    return Err(GridError::IncompleteRead);
                };
                // Never fabricate OwnedValue::Null from Missing/Failed (P0-07 / P1-27).
                let Read::Value(before_cell) = source.cell(row_id, solved_col.field) else {
                    return Err(GridError::IncompleteRead);
                };
                patches.push(CellPatch {
                    target: WriteTarget {
                        source: source.source_id(),
                        row: row_id,
                        field: solved_col.field,
                        expected_version: version,
                    },
                    before: before_cell.to_owned_value(),
                    after: crate::source::OwnedValue::Text(text.clone()),
                });
            }
        }
        let deduped = dedup_batch_patches(patches, policy)?;
        if deduped.len() > 1 && !caps.atomic_batch_write {
            return Err(PlanError::UnsupportedAtomicBatchWrite.into());
        }
        Ok(deduped)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::clipboard::{BoundedStringSink, parse_tsv};
    use crate::column::{ColumnGroupChild, WidthPolicy};
    use crate::id::{FieldId, HeaderId, RecordVersion, RowId};
    use crate::source::{Count, OwnedValue, Read, SourceCapabilities};

    struct StaticSource {
        id: SourceId,
        rev: u64,
        rows: [(RowId, i64, &'static str); 3],
    }

    impl DataSource for StaticSource {
        fn source_id(&self) -> SourceId {
            self.id
        }

        fn revision(&self) -> u64 {
            self.rev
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
            rev: 1,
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
    fn grid_engine_validates_lease_on_export_and_paste_and_preserves_flex_on_resize_cancel() {
        let src_a = StaticSource {
            id: SourceId(1),
            rev: 1,
            rows: [
                (RowId(10), 1, "one"),
                (RowId(20), 2, "two"),
                (RowId(30), 3, "three"),
            ],
        };
        let src_b = StaticSource {
            id: SourceId(2),
            rev: 1,
            rows: [
                (RowId(10), 9, "evil"),
                (RowId(20), 8, "data"),
                (RowId(30), 7, "leak"),
            ],
        };
        let groups = vec![ColumnGroup {
            id: HeaderId(1),
            children: vec![
                ColumnGroupChild::Leaf(ColId(1)),
                ColumnGroupChild::Leaf(ColId(2)),
            ],
        }];
        let mut engine = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX)
            .unwrap()
            .with_header_groups(groups)
            .unwrap();
        assert_eq!(engine.interaction().history_owner(), HistoryOwner::Host);
        let mut effects = EffectQueue::new(16);
        engine.prepare(&src_a, &mut effects).unwrap();

        // P0-06: export against wrong source MUST fail before writing to sink!
        let mut bad_sink = BoundedStringSink::new(1024);
        assert!(matches!(
            engine.export_range_tsv(
                &src_b,
                CellRange::from_corners(0, 0, 1, 1),
                TsvDialect::Quoted,
                &mut bad_sink,
            ),
            Err(GridError::Plan(PlanError::SourceMismatch { .. }))
        ));
        assert_eq!(bad_sink.as_str(), "");

        // P0-05: paste against stale data revision MUST fail with StaleFrameToken!
        let stale_a = StaticSource { rev: 2, ..src_a };
        let parsed = parse_tsv("99\tupdated", TsvDialect::Quoted, 16).unwrap();
        assert!(matches!(
            engine.plan_paste_patches(
                &stale_a,
                ViewRank(0),
                0,
                &parsed,
                DuplicateTargetPolicy::RejectConflict,
            ),
            Err(GridError::Plan(PlanError::StaleFrameToken))
        ));

        // Valid export + paste round-trip
        let mut sink = BoundedStringSink::new(1024);
        engine
            .export_range_tsv(
                &src_a,
                CellRange::from_corners(0, 0, 1, 1),
                TsvDialect::Quoted,
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.as_str(), "1\tone\n2\ttwo");

        let patches = engine
            .plan_paste_patches(
                &src_a,
                ViewRank(0),
                0,
                &parsed,
                DuplicateTargetPolicy::RejectConflict,
            )
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].target.row, RowId(10));
        assert_eq!(patches[0].before, OwnedValue::Text(Box::from("one")));
        assert_eq!(patches[0].after, OwnedValue::Text(Box::from("updated")));

        // P1-10: Resize preview + cancel restores Flex policy without sticking manual width!
        assert_eq!(engine.manual_width(ColId(2)), None);
        let layout_before = engine.epochs().layout_epoch;
        engine
            .apply_grid_effect(Effect::ColumnResizePreview {
                col: ColId(2),
                width_subpx: 200 * SUBPX_PER_PX,
            })
            .unwrap();
        // P1-09: preview MUST NOT bump layout_epoch (so resize gesture does not self-cancel)!
        assert_eq!(engine.epochs().layout_epoch, layout_before);
        engine
            .apply_grid_effect(Effect::ColumnResizeCancel {
                col: ColId(2),
                original_width_subpx: 700 * SUBPX_PER_PX,
            })
            .unwrap();
        assert_eq!(engine.manual_width(ColId(2)), None);

        // P1-12: Hiding a grouped column succeeds cleanly!
        engine.set_column_visible(ColId(2), false).unwrap();
        assert_eq!(engine.solved_columns().cols.len(), 1);
    }

    #[test]
    fn grid_engine_prepare_is_transactional_when_source_switch_fails() {
        struct WindowedNoSort;
        impl DataSource for WindowedNoSort {
            fn source_id(&self) -> SourceId {
                SourceId(2)
            }
            fn revision(&self) -> u64 {
                1
            }
            fn capabilities(&self) -> SourceCapabilities {
                SourceCapabilities {
                    remote_sort: false,
                    ..SourceCapabilities::remote_paged()
                }
            }
            fn count(&self) -> Count {
                Count::Exact(3)
            }
            fn row_at(&self, _: u64) -> Read<RowId> {
                Read::Missing
            }
            fn record_version(&self, _: RowId) -> Read<RecordVersion> {
                Read::Missing
            }
            fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
                Read::Missing
            }
        }

        let src_a = StaticSource {
            id: SourceId(1),
            rev: 1,
            rows: [(RowId(1), 1, "a"), (RowId(2), 2, "b"), (RowId(3), 3, "c")],
        };

        let mut engine = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
        let mut effects = EffectQueue::new(16);
        engine.prepare(&src_a, &mut effects).unwrap();
        engine
            .interaction_mut()
            .selection
            .selected_rows
            .insert(RowId(1));
        engine.toggle_sort(ColId(1), false);
        effects.clear();

        // Switching to WindowedNoSort fails UnsupportedGlobalSort -> source A state MUST remain intact (P0-08)!
        assert!(matches!(
            engine.prepare(&WindowedNoSort, &mut effects),
            Err(GridError::Plan(PlanError::UnsupportedGlobalSort))
        ));
        assert!(
            engine
                .interaction()
                .selection
                .selected_rows
                .contains(&RowId(1))
        );
        assert_eq!(effects.as_slice(), []);
        assert_eq!(engine.prepared().unwrap().token().source, SourceId(1));
    }
}
