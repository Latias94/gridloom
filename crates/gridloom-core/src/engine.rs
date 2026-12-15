//! Full single-authority headless Data Grid and `TreeGrid` engine.
//!
//! Orchestrates `ColumnLayoutState`, `BoundDataset`, and [`InteractionState`]
//! under strict transactional boundaries without retaining host data borrows.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::axis::{AnchorMode, HeightMutationStatus, RowAxis};
use crate::clipboard::{
    ClipboardSink, TsvDialect, encode_csv_row, encode_tsv_row, export_view_range,
    plan_view_paste_patches,
};
use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, HeaderKind, SolvedColumns,
};
use crate::dataset::{BoundDataset, CommitContext, PrepareContext, RowHeightOp};
use crate::edit::{CellPatch, DuplicateTargetPolicy, HistoryOwner, VersionScope};
use crate::error::{CapacityError, CapacityKind, GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit as raw_resolve_hit,
};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FilterId, FrameToken, MeasureTarget, MeasurementKey,
    OccurrenceId, RowId, TxId, ViewRank, WriteTarget,
};
use crate::interaction::{
    DirtyFlags, Effect, EffectQueue, HitHint, Input, InteractionState, ReduceContext,
};
use crate::layout_state::{
    ColumnLayoutState, DEFAULT_MIN_CENTER_SUBPX, LayoutMutation, next_view_instance_id,
    toggle_sort_in_query, validate_hit_against_prepared,
};
use crate::pipeline::{PreparedView, ViewEpochs};
use crate::plan::{FilterExpr, PageRequestTracker, ParentMatchPolicy, QuerySpec, SortSpec};
use crate::selection::{CellRange, FocusTarget};
use crate::source::{DataSource, OwnedValue, Read};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{LayoutDirection, PinZone, SUBPX_PER_PX, SubPx};

const DEFAULT_HANDLE_HALF_WIDTH_SUBPX: u32 = 4 * SUBPX_PER_PX;
const DEFAULT_CLIPBOARD_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Full single-authority headless Data Grid and `TreeGrid` engine.
///
/// Owns column layout, sort/filter/tree query state, fixed or variable `RowAxis`,
/// scroll anchoring, bounded atomic [`InteractionState`], and remote [`PageRequestTracker`].
/// Never retains references to host data (`Send + Sync`, zero business generics).
#[derive(Debug)]
pub struct GridEngine {
    instance_id: u64,
    layout: ColumnLayoutState,
    query: QuerySpec,
    configured_expand_depth: ExpandDepth,
    tree_expansion: TreeExpansionState,
    expansion_policy_dirty: bool,
    dataset: BoundDataset,
    anchor_mode: AnchorMode,
    viewport: Viewport,
    resize_handle_half_width_subpx: u32,
    interaction: InteractionState,
    view_dirty: bool,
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
        let layout =
            ColumnLayoutState::new(columns, viewport.width_subpx, DEFAULT_MIN_CENTER_SUBPX)?;
        let dataset = BoundDataset::new(default_row_height_subpx)?;
        Ok(Self {
            instance_id: next_view_instance_id(),
            layout,
            query: QuerySpec::default(),
            configured_expand_depth: ExpandDepth::None,
            tree_expansion: TreeExpansionState::default(),
            expansion_policy_dirty: false,
            dataset,
            anchor_mode: AnchorMode::Anchor,
            viewport,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            interaction: InteractionState::new_for_engine(
                HistoryOwner::Host,
                DEFAULT_CLIPBOARD_MAX_BYTES,
            ),
            view_dirty: true,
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
        if let Some(saved_scroll_x) = self.layout.set_header_groups(groups)? {
            self.viewport.scroll_x = saved_scroll_x;
            self.clamp_scroll();
        }
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(self)
    }

    /// Sets the configured default tree expansion depth (also restored on source switches)
    /// while preserving any already-configured active filter scope.
    #[must_use]
    pub fn with_tree_expand_depth(mut self, depth: ExpandDepth) -> Self {
        self.configured_expand_depth = depth;
        self.tree_expansion = TreeExpansionState::new(depth);
        self.tree_expansion
            .sync_filter(self.query.filter.as_ref().map(|(id, _)| *id));
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
        self
    }

    /// Sets the minimum center pane width preserved before demoting pinned columns.
    pub fn with_min_center_subpx(mut self, min_center_subpx: u64) -> Result<Self, GridError> {
        let mutation = self
            .layout
            .set_min_center_subpx(min_center_subpx, self.viewport.width_subpx)?;
        self.finish_layout_mutation(mutation);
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
        self.layout.columns()
    }

    /// Returns the committed manual width override for `col_id`, if any (excluding live drag preview).
    pub fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.layout.manual_width(col_id)
    }

    pub fn solved_columns(&self) -> &SolvedColumns {
        self.layout.solved_columns()
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        self.layout.compiled_headers()
    }

    pub fn query(&self) -> &QuerySpec {
        &self.query
    }

    pub fn tree_expansion(&self) -> &TreeExpansionState {
        &self.tree_expansion
    }

    pub fn prepared(&self) -> Option<&PreparedView> {
        self.dataset.prepared()
    }

    pub fn row_axis(&self) -> &RowAxis {
        self.dataset.row_axis()
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub fn interaction(&self) -> &InteractionState {
        &self.interaction
    }

    /// Configures an explicit fallback [`VersionScope`] for write receipt validation when
    /// `history_owner` is [`HistoryOwner::Host`] or [`HistoryOwner::Disabled`] and the bound
    /// [`DataSource`] does not declare `version_scope()`.
    pub fn set_version_scope(&mut self, scope: Option<VersionScope>) {
        self.interaction.set_version_scope(scope);
    }

    /// Clears the last recorded history conflict after the host handles or dismisses it.
    pub fn clear_history_conflict(&mut self) {
        self.interaction.clear_history_conflict();
    }

    /// Supplies the authoritative baseline cell value for a newly opened edit overlay.
    pub fn initialize_edit(
        &mut self,
        session_id: EditSessionId,
        target: WriteTarget,
        original: OwnedValue,
    ) -> bool {
        self.interaction
            .initialize_edit(session_id, target, original)
    }

    /// Sets logical focus directly without bypassing engine interaction invariants.
    ///
    /// For materialized/tree views, synchronously refreshes the offscreen resident pin cache.
    /// On an already-prepared `IdentityFlat` view where the target row is offscreen, call
    /// [`Self::set_focus_with_source`] (or call [`Self::prepare`] afterward) so the offscreen
    /// resident rank is resolved against `DataSource::locate_row`.
    pub fn set_focus(&mut self, focus: FocusTarget) {
        self.interaction.selection.focus = focus;
        self.interaction.clear_pending_nav_focus();
        let _ = self.dataset.sync_focus_resident(None, focus);
    }

    /// Sets logical focus under a validated read lease so offscreen `IdentityFlat` targets are
    /// pinned immediately in [`Self::frame_requirements`] and [`Self::project_into`] without
    /// requiring a redundant [`Self::prepare`].
    pub fn set_focus_with_source(
        &mut self,
        source: &dyn DataSource,
        focus: FocusTarget,
    ) -> Result<(), PlanError> {
        self.dataset.sync_focus_resident(Some(source), focus)?;
        self.interaction.selection.focus = focus;
        self.interaction.clear_pending_nav_focus();
        Ok(())
    }

    /// Toggles row-identity selection for `row` against the currently bound source.
    ///
    /// Returns `false` if no source has been prepared yet.
    pub fn toggle_row_selection(&mut self, row: RowId) -> bool {
        let Some(source) = self.dataset.source_id() else {
            return false;
        };
        self.interaction
            .selection
            .toggle_row_selection(row, source, self.dataset.view_epoch());
        true
    }

    /// Starts a visual cell range selection synchronously against the engine's **current**
    /// committed layout and authoritative view & column-order epochs.
    ///
    /// For UI-sourced or deferred visual coordinates, use [`Self::begin_selection_range_with_token`]
    /// or [`Self::reduce`] with a token-stamped [`HitHint`] so stale preview/sort coordinates are
    /// rejected per ADR-0001.
    ///
    /// Returns `false` if unbound, out of bounds, or while a live resize preview temporarily
    /// diverges from committed column display order.
    pub fn begin_selection_range(&mut self, row: u64, col: u32, additive: bool) -> bool {
        let Some(prepared) = self.dataset.prepared() else {
            return false;
        };
        if self.layout.preview_order_diverged()
            || row >= prepared.row_count()
            || col >= self.layout.solved_columns().cols.len() as u32
        {
            return false;
        }
        self.interaction.selection.ranges.begin(
            self.dataset.view_epoch(),
            self.layout.col_order_epoch(),
            row,
            col,
            additive,
        );
        self.interaction.clear_pending_nav_focus();
        true
    }

    /// Starts a visual cell range selection verified against its originating [`FrameToken`].
    ///
    /// Rejects stale tokens (such as coordinates captured during a now-cancelled resize preview,
    /// before a sort/filter update, or from another engine/source), out-of-bounds coordinates, or
    /// calls made while preview column order diverges.
    pub fn begin_selection_range_with_token(
        &mut self,
        token: FrameToken,
        row: u64,
        col: u32,
        additive: bool,
    ) -> bool {
        if token != self.current_token() {
            return false;
        }
        self.begin_selection_range(row, col, additive)
    }

    /// Extends the active visual cell range selection synchronously against the current committed layout.
    ///
    /// For UI-sourced or deferred coordinates, use [`Self::extend_selection_range_with_token`].
    ///
    /// Returns `false` if unbound, out of bounds, or while preview display order diverges.
    pub fn extend_selection_range(&mut self, row: u64, col: u32) -> bool {
        let Some(prepared) = self.dataset.prepared() else {
            return false;
        };
        if self.layout.preview_order_diverged()
            || row >= prepared.row_count()
            || col >= self.layout.solved_columns().cols.len() as u32
        {
            return false;
        }
        self.interaction.selection.ranges.extend(
            self.dataset.view_epoch(),
            self.layout.col_order_epoch(),
            row,
            col,
        )
    }

    /// Extends the active visual cell range selection verified against its originating [`FrameToken`].
    ///
    /// Rejects stale tokens, out-of-bounds coordinates, or diverged preview column order.
    pub fn extend_selection_range_with_token(
        &mut self,
        token: FrameToken,
        row: u64,
        col: u32,
    ) -> bool {
        if token != self.current_token() {
            return false;
        }
        self.extend_selection_range(row, col)
    }

    /// Clears all visual ranges and identity row selections cleanly.
    pub fn clear_selection(&mut self) {
        self.interaction.selection.on_source_changed();
        self.interaction.clear_pending_nav_focus();
    }

    pub fn page_tracker(&self) -> &PageRequestTracker {
        self.dataset.page_tracker()
    }

    pub fn page_tracker_mut(&mut self) -> &mut PageRequestTracker {
        self.dataset.page_tracker_mut()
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
            view_epoch: self.dataset.view_epoch(),
            layout_epoch: self.layout.layout_epoch(),
            frame_id: self.frame_id,
        }
    }

    pub fn col_order_epoch(&self) -> u64 {
        self.layout.col_order_epoch()
    }

    fn viewport_body_height_subpx(&self) -> u64 {
        let height = u64::from(self.viewport.height_subpx);
        let depth = u64::from(self.layout.compiled_headers().depth);
        let header_end = (depth * u64::from(self.viewport.header_row_height_subpx)).min(height);
        let body_start =
            (header_end + u64::from(self.viewport.pinned_top_height_subpx)).min(height);
        let body_end = height
            .saturating_sub(u64::from(self.viewport.pinned_bottom_height_subpx))
            .max(body_start);
        body_end - body_start
    }

    fn clamp_scroll(&mut self) {
        let (cx0, cx1) = self
            .layout
            .center_pane_bounds_subpx(self.viewport.width_subpx);
        let center_window = (cx1 - cx0).max(0) as u64;
        let max_x = self
            .layout
            .solved_columns()
            .center_width
            .0
            .saturating_sub(center_window);
        self.viewport.scroll_x = SubPx(self.viewport.scroll_x.0.min(max_x));

        let body_h = self.viewport_body_height_subpx();
        let max_y = self
            .dataset
            .row_axis()
            .total_extent()
            .0
            .saturating_sub(body_h);
        self.viewport.scroll_y = SubPx(self.viewport.scroll_y.0.min(max_y));
    }

    fn finish_layout_mutation(&mut self, mutation: LayoutMutation) {
        self.frame_id = self.frame_id.saturating_add(1);
        if mutation.order_changed {
            self.interaction.selection.on_view_or_columns_changed(
                self.dataset.view_epoch(),
                self.layout.col_order_epoch(),
            );
        }
        if let Some(saved_scroll_x) = mutation.restored_scroll_x {
            self.viewport.scroll_x = saved_scroll_x;
        }
        self.clamp_scroll();
    }

    /// Updates viewport parameters, re-solving column widths if the width changed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        if viewport == self.viewport {
            return Ok(());
        }
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        let explicit_scroll_x = viewport.scroll_x != self.viewport.scroll_x;
        let layout_changed = width_changed
            || viewport.height_subpx != self.viewport.height_subpx
            || viewport.scale != self.viewport.scale
            || viewport.header_row_height_subpx != self.viewport.header_row_height_subpx
            || viewport.pinned_top_height_subpx != self.viewport.pinned_top_height_subpx
            || viewport.pinned_bottom_height_subpx != self.viewport.pinned_bottom_height_subpx;
        if width_changed {
            let mut mutation = self
                .layout
                .on_viewport_width_changed(viewport.width_subpx)?;
            self.viewport = viewport;
            if explicit_scroll_x {
                mutation.restored_scroll_x = None;
            }
            self.finish_layout_mutation(mutation);
        } else {
            self.viewport = viewport;
            if layout_changed {
                self.layout.bump_layout_epoch();
            }
            self.frame_id = self.frame_id.saturating_add(1);
            self.clamp_scroll();
        }
        self.dataset
            .capture_scroll_anchor(self.viewport.scroll_y, None);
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
            self.dataset
                .capture_scroll_anchor(self.viewport.scroll_y, None);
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
        self.dataset
            .capture_scroll_anchor(self.viewport.scroll_y, None);
    }

    /// Sets a live column resize preview without mutating committed `manual_widths`,
    /// bumping `layout_epoch`, or permanently clearing visual selections if pin demotion occurs.
    pub fn preview_column_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
    ) -> Result<(), GridError> {
        if self.layout.preview_width(
            col_id,
            width_subpx,
            self.viewport.width_subpx,
            self.viewport.scroll_x,
            None,
        )? {
            self.frame_id = self.frame_id.saturating_add(1);
            self.clamp_scroll();
        }
        Ok(())
    }

    /// Cancels any active live column resize preview, losslessly restoring `Flex`, `Auto`,
    /// the pre-drag horizontal scroll position, and intact visual selections.
    pub fn cancel_column_width_preview(&mut self) -> Result<(), GridError> {
        if let Some(saved_scroll_x) = self.layout.cancel_preview() {
            self.frame_id = self.frame_id.saturating_add(1);
            self.viewport.scroll_x = saved_scroll_x;
            self.clamp_scroll();
        }
        Ok(())
    }

    /// Cancels a live resize preview only if it belongs to `col_id`.
    pub fn cancel_column_width_preview_for(&mut self, col_id: ColId) -> Result<(), GridError> {
        let (_, restored) = self.layout.cancel_preview_for(col_id, None);
        if let Some(saved_scroll_x) = restored {
            self.frame_id = self.frame_id.saturating_add(1);
            self.viewport.scroll_x = saved_scroll_x;
            self.clamp_scroll();
        }
        Ok(())
    }

    /// Commits a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        let mutation = self
            .layout
            .commit_width(col_id, width_subpx, self.viewport.width_subpx)?;
        self.finish_layout_mutation(mutation);
        Ok(())
    }

    /// Clears any manual width override for a column and restores its `WidthPolicy`.
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        let mutation = self.layout.clear_width(col_id, self.viewport.width_subpx)?;
        self.finish_layout_mutation(mutation);
        Ok(())
    }

    /// Shows or hides a column transactionally and invalidates column-order-scoped visual ranges.
    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        let mutation = self
            .layout
            .set_visible(col_id, visible, self.viewport.width_subpx)?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    /// Changes a column's desired [`PinZone`] transactionally and invalidates visual ranges if order changes.
    pub fn set_column_pin(&mut self, col_id: ColId, pin: PinZone) -> Result<(), GridError> {
        let mutation = self
            .layout
            .set_pin(col_id, pin, self.viewport.width_subpx)?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    /// Moves a column to `new_index` transactionally in the schema order.
    pub fn reorder_column(&mut self, col_id: ColId, new_index: usize) -> Result<(), GridError> {
        let mutation = self
            .layout
            .reorder(col_id, new_index, self.viewport.width_subpx)?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    /// Moves a visible column relative to another column in its effective pin zone.
    pub fn move_column_relative(
        &mut self,
        source: ColId,
        target: ColId,
        before_visual: bool,
        direction: LayoutDirection,
    ) -> Result<(), GridError> {
        let mutation = self.layout.move_column_relative(
            source,
            target,
            before_visual,
            direction,
            self.viewport.width_subpx,
        )?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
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
        if toggle_sort_in_query(self.layout.columns(), &mut self.query, col_id, additive) {
            self.view_dirty = true;
        }
    }

    /// Replaces or clears the active filter expression and syncs reversible tree filter scope.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        if self.query.filter == filter {
            return;
        }
        let filter_id = filter.as_ref().map(|(id, _)| *id);
        self.query.filter = filter;
        self.tree_expansion.sync_filter(filter_id);
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
    }

    /// Sets how matching parent nodes behave during tree filtering.
    pub fn set_parent_match_policy(&mut self, policy: ParentMatchPolicy) {
        if self.query.parent_match_policy != policy {
            self.query.parent_match_policy = policy;
            self.expansion_policy_dirty = true;
            self.view_dirty = true;
        }
    }

    /// Toggles explicit expansion state for one occurrence in the active scope.
    ///
    /// For currently visible nodes under the materialized policy, records `!node.expanded`
    /// immediately as an explicit boolean (immune to node remounts before the next `prepare`,
    /// per ADR-0004). When expansion policy or filtering changed since the last `prepare`,
    /// queues resolution against authoritative `u32` structural depth and live filter closure.
    pub fn toggle_expand(&mut self, occ: OccurrenceId) {
        if !self.expansion_policy_dirty
            && !self.tree_expansion.has_pending_toggle_in_active_scope(occ)
            && let Some(node) = self
                .dataset
                .prepared()
                .and_then(|p| p.tree_nodes().iter().find(|n| n.occurrence == occ))
        {
            let cur = self
                .tree_expansion
                .fresh_visible_override(occ)
                .unwrap_or(node.expanded);
            self.tree_expansion.set_expanded(occ, !cur);
            self.view_dirty = true;
            return;
        }
        self.tree_expansion.queue_toggle(occ);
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
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
    }

    /// Collapses all nodes in the active scope (closing visible ancestors when filtering).
    pub fn collapse_all(&mut self) {
        let ancestors: Vec<OccurrenceId> = self
            .dataset
            .prepared()
            .map(|p| {
                p.tree_nodes()
                    .iter()
                    .filter(|n| n.has_children)
                    .map(|n| n.occurrence)
                    .collect()
            })
            .unwrap_or_default();
        self.tree_expansion.collapse_all(&ancestors);
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
    }

    /// Sets an explicit height override. An unlocated row receives it during preparation.
    pub fn set_row_height_override(
        &mut self,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            None,
            RowHeightOp::SetOverride {
                target: MeasureTarget::Data(occurrence),
                height_subpx,
            },
        )
    }

    /// Sets an explicit user height override using a live read lease so `IdentityFlat` rows update immediately too.
    pub fn set_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            Some(source),
            RowHeightOp::SetOverride {
                target: MeasureTarget::Data(occurrence),
                height_subpx,
            },
        )
    }

    /// Clears an explicit user height override transactionally.
    pub fn clear_row_height_override(
        &mut self,
        occurrence: OccurrenceId,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            None,
            RowHeightOp::ClearOverride {
                target: MeasureTarget::Data(occurrence),
            },
        )
    }

    /// Clears an explicit user height override using a live read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically.
    pub fn clear_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        occurrence: OccurrenceId,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            Some(source),
            RowHeightOp::ClearOverride {
                target: MeasureTarget::Data(occurrence),
            },
        )
    }

    fn override_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
    ) -> Result<HeightMutationStatus, GridError> {
        Ok(self
            .mutate_row_height(source, op)?
            .expect("a valid override is always accepted"))
    }

    /// Registers the active layout key for a target prior to host row measurement.
    pub fn register_measurement_key(&mut self, key: MeasurementKey) -> bool {
        self.dataset.register_measurement_key(key)
    }

    /// Ingests a host row measurement. Returns `None` if the key is stale, unregistered,
    /// or the height is zero.
    pub fn record_row_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        self.mutate_row_height(
            None,
            RowHeightOp::RecordMeasurement {
                key,
                height_subpx,
                reported,
            },
        )
    }

    /// Ingests a host row measurement under a validated read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically.
    pub fn record_row_measurement_with_source(
        &mut self,
        source: &dyn DataSource,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        self.mutate_row_height(
            Some(source),
            RowHeightOp::RecordMeasurement {
                key,
                height_subpx,
                reported,
            },
        )
    }

    fn mutate_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        let body_h = self.viewport_body_height_subpx();
        let status = self.dataset.mutate_row_height(
            source,
            op,
            self.anchor_mode,
            body_h,
            &mut self.viewport.scroll_y,
        )?;
        if status.is_some() {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(status)
    }

    /// Synchronizes source identity, materializes [`PreparedView`], updates [`RowAxis`], and
    /// reconciles scroll anchoring **transactionally**: if preparation fails for any reason,
    /// the prior source's view, selection, history, and in-flight writes remain 100% intact.
    pub fn prepare(
        &mut self,
        source: &dyn DataSource,
        effects: &mut EffectQueue,
    ) -> Result<&PreparedView, GridError> {
        // Authoritative VersionScope safety gate: never allow Grid-owned UndoStack to rebase
        // under a scope conflicting with the source's declared OCC granularity.
        if let (HistoryOwner::Grid(budget), Some(src_scope)) =
            (self.interaction.history_owner(), source.version_scope())
            && budget.version_scope != src_scope
        {
            return Err(GridError::InvalidInput);
        }

        let source_changed = self.dataset.is_source_switch(source.source_id());
        if source_changed {
            let needed = self.interaction.required_source_change_effects();
            if effects.remaining() < needed {
                return Err(CapacityError {
                    kind: CapacityKind::Effects,
                    required: needed,
                    available: effects.remaining(),
                }
                .into());
            }
        }

        let mut candidate_expansion = if source_changed {
            TreeExpansionState::new(self.configured_expand_depth)
        } else {
            self.tree_expansion.clone()
        };
        candidate_expansion.sync_filter(self.query.filter.as_ref().map(|(id, _)| *id));

        let next_frame_id = self.frame_id.saturating_add(1);
        let candidate = self.dataset.build_prepare_candidate(
            source,
            &mut PrepareContext {
                query: &self.query,
                candidate_expansion: &mut candidate_expansion,
                view_dirty: self.view_dirty,
                instance_id: self.instance_id,
                layout_epoch: self.layout.layout_epoch(),
                next_frame_id,
                scroll_y: self.viewport.scroll_y,
            },
        )?;

        // All fallible work succeeded — commit atomically!
        if source_changed {
            self.interaction.on_source_changed(effects)?;
            self.layout
                .discard_preview_on_source_switch(self.interaction.next_resize_id());
            self.viewport.scroll_x = SubPx::ZERO;
            self.viewport.scroll_y = SubPx::ZERO;
        }
        self.interaction
            .bind_source(source.source_id(), source.version_scope());
        candidate_expansion.clear_visible_toggle_cache();
        self.tree_expansion = candidate_expansion;
        self.expansion_policy_dirty = false;
        self.frame_id = next_frame_id;
        self.view_dirty = false;

        let body_h = self.viewport_body_height_subpx();
        let focus = self.interaction.selection.focus;
        let edit_info = self
            .interaction
            .edit
            .as_ref()
            .map(|e| (e.session_id, e.origin.occurrence));
        let _ = self.dataset.commit_prepared(
            candidate,
            source,
            CommitContext {
                anchor_mode: self.anchor_mode,
                body_height_subpx: body_h,
                focus,
                edit: edit_info,
            },
            &mut self.viewport.scroll_y,
        );
        self.clamp_scroll();
        self.dataset
            .capture_scroll_anchor(self.viewport.scroll_y, Some(source));
        self.interaction
            .selection
            .on_view_or_columns_changed(self.dataset.view_epoch(), self.layout.col_order_epoch());
        Ok(self.dataset.prepared().expect("just committed"))
    }

    fn current_token(&self) -> FrameToken {
        self.dataset
            .current_token(self.instance_id, self.layout.layout_epoch(), self.frame_id)
    }

    fn active_selection_ranges(&self) -> (&[CellRange], Option<CellRange>) {
        if self.layout.preview_order_diverged() {
            return (&[], None);
        }
        let ranges = &self.interaction.selection.ranges;
        if ranges.view_epoch == self.dataset.view_epoch()
            && ranges.col_order_epoch == self.layout.col_order_epoch()
        {
            (&ranges.stack, ranges.current)
        } else {
            (&[], None)
        }
    }

    fn pinned_residents(&self) -> ([ViewRank; 2], usize) {
        let edit_info = self
            .interaction
            .edit
            .as_ref()
            .map(|e| (e.session_id, e.origin.occurrence));
        self.dataset
            .collect_pinned_residents(self.interaction.selection.focus, edit_info)
    }

    /// Computes exact zero-allocation buffer requirements for the current frame.
    pub fn frame_requirements(&self) -> Result<FrameRequirements, OverflowError> {
        let (pinned_buf, pinned_len) = self.pinned_residents();
        let (sel_stack, sel_current) = self.active_selection_ranges();
        let selection_count = sel_stack
            .len()
            .saturating_add(usize::from(sel_current.is_some()));
        let headers = self.layout.compiled_headers();
        let input = ProjectionInput {
            token: self.current_token(),
            rows: self.dataset.row_axis(),
            columns: self.layout.solved_columns(),
            headers: (headers.depth > 0).then_some(headers),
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
        let (pinned_buf, pinned_len) = self.pinned_residents();
        let (sel_stack, sel_current) = self.active_selection_ranges();
        let headers = self.layout.compiled_headers();
        let input = ProjectionInput {
            token: self.current_token(),
            rows: self.dataset.row_axis(),
            columns: self.layout.solved_columns(),
            headers: (headers.depth > 0).then_some(headers),
            viewport: self.viewport,
            pinned_resident_ranks: &pinned_buf[..pinned_len],
            sticky_groups: &[],
            resize_handle_half_width_subpx: self.resize_handle_half_width_subpx,
        };
        project_into_with_view_and_selections(
            &input,
            self.dataset.prepared(),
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
        validate_hit_against_prepared(self.dataset.prepared(), &hit)?;
        raw_resolve_hit(source, hit, current)
    }

    /// Translates a device-pixel coordinate into a token-stamped reducer [`HitHint`] under a short read lease.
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
        if let Some(prepared) = self.dataset.prepared() {
            prepared.validate_lease(source)?;
        }
        let target = raw_hit_test(snapshot, phys_x, phys_y);
        match target {
            HitTarget::Empty | HitTarget::StickyGroup { .. } => Ok(HitHint::Empty),
            HitTarget::ResizeHandle {
                token, col_id, pin, ..
            } => {
                let solved = self.layout.solved_columns();
                let Some(idx) = solved.col_index_by_id(col_id) else {
                    return Ok(HitHint::Empty);
                };
                let solved_col = solved.cols[idx];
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
                    let solved = self.layout.solved_columns();
                    let display_col = solved
                        .col_index_by_id(col_id)
                        .map_or(0, |idx| solved.cols[idx].display_index);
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
                validate_hit_against_prepared(self.dataset.prepared(), &target)?;
                let Some(resolved) = raw_resolve_hit(source, target, current)? else {
                    return Ok(HitHint::Empty);
                };
                let Some(col_def) = self.layout.columns().iter().find(|c| c.id == col_id) else {
                    return Ok(HitHint::Empty);
                };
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

    /// Resolves the currently focused row/cell (or the active visual lead cell after keyboard
    /// navigation) into a token-stamped [`HitHint::BodyCell`] under a validated read lease so
    /// keyboard inputs (`F2`, type-to-edit, `Space` select) preserve full anti-ABA guarantees.
    pub fn focus_hit_hint(&self, source: &dyn DataSource) -> Result<HitHint, PlanError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(HitHint::Empty);
        };
        prepared.validate_lease(source)?;
        let solved = self.layout.solved_columns();
        let (rank, occ, row, col_id, display_col) = match self.interaction.selection.focus {
            FocusTarget::Cell {
                key: DisplayKey::Data(occ),
                col,
            } => {
                let Some(rank) = self.dataset.locate_occurrence_rank(Some(source), occ) else {
                    return Ok(HitHint::Empty);
                };
                let Some(row) = prepared.row_info(rank, Some(source)).and_then(|i| i.row) else {
                    return Ok(HitHint::Empty);
                };
                let Some(col_idx) = solved.col_index_by_id(col) else {
                    return Ok(HitHint::Empty);
                };
                (rank, occ, row, col, solved.cols[col_idx].display_index)
            }
            FocusTarget::Row(DisplayKey::Data(occ)) => {
                let Some(first) = solved.cols.first() else {
                    return Ok(HitHint::Empty);
                };
                let Some(rank) = self.dataset.locate_occurrence_rank(Some(source), occ) else {
                    return Ok(HitHint::Empty);
                };
                let Some(row) = prepared.row_info(rank, Some(source)).and_then(|i| i.row) else {
                    return Ok(HitHint::Empty);
                };
                (rank, occ, row, first.col_id, first.display_index)
            }
            FocusTarget::None
                if self.interaction.has_pending_nav_focus()
                    && !self.layout.preview_order_diverged() =>
            {
                let Some((lead_row, lead_col)) = self.interaction.visual_lead_cell(
                    self.dataset.view_epoch(),
                    self.layout.col_order_epoch(),
                    prepared.row_count(),
                    solved.cols.len() as u32,
                ) else {
                    return Ok(HitHint::Empty);
                };
                let rank = ViewRank(lead_row);
                let Some(info) = prepared.row_info(rank, Some(source)) else {
                    return Ok(HitHint::Empty);
                };
                let (DisplayKey::Data(occ), Some(row)) = (info.key, info.row) else {
                    return Ok(HitHint::Empty);
                };
                let Some(solved_col) = solved.cols.get(lead_col as usize) else {
                    return Ok(HitHint::Empty);
                };
                (rank, occ, row, solved_col.col_id, solved_col.display_index)
            }
            _ => return Ok(HitHint::Empty),
        };
        let Some(col_def) = self.layout.columns().iter().find(|c| c.id == col_id) else {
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
        let (center_x0_subpx, center_x1_subpx) = self
            .layout
            .center_pane_bounds_subpx(self.viewport.width_subpx);
        let can_write_history = self
            .dataset
            .capabilities()
            .is_some_and(|c| c.revisioned_write && c.atomic_batch_write);
        let current_token = self.current_token();
        let ctx = ReduceContext {
            token: current_token,
            col_order_epoch: self.layout.col_order_epoch(),
            row_count: self.dataset.row_axis().len(),
            col_count: self.layout.solved_columns().cols.len() as u32,
            center_x0_subpx,
            center_x1_subpx,
            can_write_history,
            hit,
        };
        let dirty = self.interaction.reduce_with_layout_guard(
            input,
            &ctx,
            effects,
            self.layout.preview_order_diverged(),
        )?;
        let valid_hit = match hit {
            HitHint::BodyCell {
                token,
                rank,
                key,
                col_id,
                ..
            } if token == current_token => Some((rank, key, col_id)),
            _ => None,
        };
        let focus_hit_rank =
            valid_hit.and_then(
                |(rank, key, col_id)| match self.interaction.selection.focus {
                    FocusTarget::Cell { key: fk, col: fc } if fk == key && fc == col_id => {
                        Some(rank)
                    }
                    FocusTarget::Row(fk) if fk == key => Some(rank),
                    FocusTarget::TreeChevron(occ) if key == DisplayKey::Data(occ) => Some(rank),
                    _ => None,
                },
            );
        let edit_hit_rank = valid_hit.and_then(|(rank, key, col_id)| {
            self.interaction.edit.as_ref().and_then(|e| {
                (DisplayKey::Data(e.origin.occurrence) == key && e.origin.col == col_id)
                    .then_some(rank)
            })
        });
        self.dataset.update_resident_caches_after_reduce(
            self.interaction.selection.focus,
            dirty.contains(DirtyFlags::FOCUS),
            focus_hit_rank,
            self.interaction.edit.as_ref().map(|e| e.session_id),
            dirty.contains(DirtyFlags::EDIT),
            edit_hit_rank,
        );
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
            Effect::ColumnResizePreview {
                gesture_id,
                col,
                width_subpx,
            } => {
                if self.layout.preview_width(
                    col,
                    width_subpx,
                    self.viewport.width_subpx,
                    self.viewport.scroll_x,
                    Some(gesture_id),
                )? {
                    self.interaction.advance_resize_id_past(gesture_id);
                    self.frame_id = self.frame_id.saturating_add(1);
                    self.clamp_scroll();
                }
                Ok(true)
            }
            Effect::ColumnResizeCommit {
                gesture_id,
                col,
                width_subpx,
            } => {
                if let Some(mutation) = self.layout.commit_resize_drag(
                    col,
                    width_subpx,
                    gesture_id,
                    self.viewport.width_subpx,
                )? {
                    self.interaction.advance_resize_id_past(gesture_id);
                    if mutation.layout_changed {
                        self.finish_layout_mutation(mutation);
                        if !mutation.order_changed {
                            let active_w = match self.interaction.gesture {
                                crate::gesture::GestureFsm::ResizingCol {
                                    col: active_col, ..
                                } if active_col != col => self.layout.committed_width(active_col),
                                _ => None,
                            };
                            self.interaction.sync_resize_gesture_after_unrelated_commit(
                                col,
                                self.layout.layout_epoch(),
                                active_w,
                            );
                        }
                    }
                }
                Ok(true)
            }
            Effect::ColumnResizeCancel {
                gesture_id, col, ..
            } => {
                let (accepted, restored) = self.layout.cancel_preview_for(col, Some(gesture_id));
                if accepted {
                    self.interaction.advance_resize_id_past(gesture_id);
                }
                if let Some(saved_scroll_x) = restored {
                    self.frame_id = self.frame_id.saturating_add(1);
                    self.viewport.scroll_x = saved_scroll_x;
                    self.clamp_scroll();
                }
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
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        export_view_range(
            prepared,
            self.layout.solved_columns(),
            source,
            range,
            sink,
            |cells, sink, is_last| {
                encode_tsv_row(cells, dialect, sink)?;
                if !is_last {
                    sink.write_str("\n").map_err(GridError::Capacity)?;
                }
                Ok(())
            },
        )
    }

    /// Exports a visual [`CellRange`] as RFC-4180 CSV into a bounded [`ClipboardSink`] under a validated read lease.
    pub fn export_range_csv(
        &self,
        source: &dyn DataSource,
        range: CellRange,
        crlf: bool,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        export_view_range(
            prepared,
            self.layout.solved_columns(),
            source,
            range,
            sink,
            |cells, sink, _| encode_csv_row(cells, crlf, sink),
        )
    }

    /// Plans deduplicated, anti-ABA OCC [`CellPatch`]es for pasting parsed clipboard cells
    /// starting at `(anchor_rank, anchor_display_col)`.
    pub fn plan_paste_patches(
        &self,
        source: &dyn DataSource,
        anchor_rank: ViewRank,
        anchor_display_col: u32,
        grid_cells: &[Vec<Box<str>>],
        policy: DuplicateTargetPolicy,
    ) -> Result<Vec<CellPatch>, GridError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(Vec::new());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        plan_view_paste_patches(
            prepared,
            self.layout.solved_columns(),
            self.layout.columns(),
            source,
            (anchor_rank, anchor_display_col),
            grid_cells,
            policy,
        )
    }

    /// Validates that `patches` belong to the currently bound dataset and submits them
    /// atomically into the interaction write pipeline.
    pub fn submit_paste_write(
        &mut self,
        patches: Vec<CellPatch>,
        atomic: bool,
        effects: &mut EffectQueue,
    ) -> Result<TxId, GridError> {
        let Some(bound) = self.dataset.source_id() else {
            return Err(GridError::InvalidInput);
        };
        if patches.first().is_none_or(|p| p.target.source != bound) {
            return Err(GridError::InvalidInput);
        }
        self.interaction
            .submit_paste_write(patches, atomic, effects)
    }
}
