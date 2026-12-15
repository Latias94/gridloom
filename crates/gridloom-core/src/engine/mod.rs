//! Full single-authority headless Data Grid and `TreeGrid` engine.
//!
//! Orchestrates `ColumnLayoutState`, `BoundDataset`, and [`InteractionState`]
//! under strict transactional boundaries without retaining host data borrows.

mod analytics;
mod clipboard;
mod query;

use alloc::vec::Vec;

use crate::axis::{AnchorMode, RowAxis};
use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, HeaderKind, PinDemotionPolicy,
    SolvedColumns,
};
use crate::dataset::{AnchorViewport, BoundDataset};
use crate::edit::{HistoryOwner, VersionScope};
use crate::error::{CapacityError, GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    VerticalLayout, Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit_for_field,
};
use crate::group::{DEFAULT_GROUP_BUDGET, GroupExpansionState, GroupInterner};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FrameToken, OccurrenceId, RowId, ViewRank, WriteTarget,
};
use crate::interaction::{
    DirtyFlags, Effect, EffectQueue, HitHint, Input, InteractionState, ReduceContext,
};
use crate::layout_state::{
    ColumnLayoutState, DEFAULT_MIN_CENTER_SUBPX, LayoutMutation, next_view_instance_id,
    validate_hit_against_prepared,
};
use crate::pipeline::{PinnedRowSpec, PreparedView, RemoteTreeBudgets, ViewEpochs};
use crate::plan::{PageRequestTracker, QuerySpec};
use crate::selection::{CellRange, FocusTarget, MatchMembership};
use crate::source::{DataSource, OwnedValue};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{LayoutDirection, PinZone, SUBPX_PER_PX, SubPx, VerticalBand};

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
    group_expansion: GroupExpansionState,
    group_interner: GroupInterner,
    group_budget: usize,
    remote_tree_budgets: RemoteTreeBudgets,
    expansion_policy_dirty: bool,
    dataset: BoundDataset,
    anchor_mode: AnchorMode,
    viewport: Viewport,
    vertical_layout: VerticalLayout,
    pinned_rows: [Vec<PinnedRowSpec>; 2],
    resident_keys: Vec<DisplayKey>,
    resident_ranks: Vec<ViewRank>,
    cancelled_gesture: crate::gesture::GestureFsm,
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
        let vertical_layout = VerticalLayout::new(
            viewport.height_subpx,
            u64::from(layout.compiled_headers().depth)
                * u64::from(viewport.header_row_height_subpx),
            0,
            0,
        );
        Ok(Self {
            instance_id: next_view_instance_id(),
            layout,
            query: QuerySpec::default(),
            configured_expand_depth: ExpandDepth::None,
            tree_expansion: TreeExpansionState::default(),
            group_expansion: GroupExpansionState::default(),
            group_interner: GroupInterner::default(),
            group_budget: DEFAULT_GROUP_BUDGET,
            remote_tree_budgets: RemoteTreeBudgets::default(),
            expansion_policy_dirty: false,
            dataset,
            anchor_mode: AnchorMode::Anchor,
            viewport,
            vertical_layout,
            pinned_rows: [Vec::new(), Vec::new()],
            resident_keys: Vec::new(),
            resident_ranks: Vec::new(),
            cancelled_gesture: crate::gesture::GestureFsm::Idle,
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
        self.set_header_groups(groups)?;
        Ok(self)
    }

    /// Replaces multi-level column header groups transactionally.
    pub fn set_header_groups(&mut self, groups: Vec<ColumnGroup>) -> Result<(), GridError> {
        if let Some(saved_scroll_x) = self.layout.set_header_groups(groups)? {
            self.viewport.scroll_x = saved_scroll_x;
        }
        self.refresh_vertical_layout();
        self.clamp_scroll();
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Replaces the column schema transactionally, pruning removed leaves from active
    /// header groups, clearing manual width overrides, and cancelling active layout gestures.
    ///
    /// Returns [`GridError::InvalidInput`] without mutating state if an active edit session
    /// targets a column that is removed, hidden, non-editable, or rebound to a different field.
    pub fn set_columns(&mut self, columns: Vec<ColumnDef>) -> Result<(), GridError> {
        if let Some(edit) = &self.interaction.edit {
            let compatible = columns.iter().any(|col| {
                col.id == edit.origin.col
                    && col.visible
                    && col.flags.contains(ColumnFlags::EDITABLE)
                    && col.field == edit.target.field
            });
            if !compatible {
                return Err(GridError::InvalidInput);
            }
        }
        let mutation = self
            .layout
            .set_columns(columns, self.viewport.width_subpx)?;
        match self.interaction.selection.focus {
            FocusTarget::Header(col) | FocusTarget::Cell { col, .. }
                if !self.layout.columns().iter().any(|c| c.id == col) =>
            {
                self.interaction.selection.focus = FocusTarget::None;
                let _ = self.dataset.sync_focus_resident(None, FocusTarget::None);
            }
            _ => {}
        }
        self.cancel_layout_gesture();
        let preview_scroll = self
            .layout
            .invalidate_resize_gestures(self.interaction.next_resize_id());
        self.finish_layout_mutation(LayoutMutation {
            restored_scroll_x: mutation.restored_scroll_x.or(preview_scroll),
            ..mutation
        });
        Ok(())
    }

    /// Sets the configured default tree expansion depth (also restored on source switches)
    /// while preserving any active filter scope and [`FilterExpandPolicy`](crate::FilterExpandPolicy).
    #[must_use]
    pub fn with_tree_expand_depth(mut self, depth: ExpandDepth) -> Self {
        self.set_tree_expand_depth(depth);
        self
    }

    /// Sets the minimum center pane width preserved before demoting pinned columns.
    pub fn with_min_center_subpx(mut self, min_center_subpx: u64) -> Result<Self, GridError> {
        self.set_pin_demotion_policy(PinDemotionPolicy::PreserveCenter(min_center_subpx))?;
        Ok(self)
    }

    /// Returns the active pinned-column demotion policy.
    pub fn pin_demotion_policy(&self) -> PinDemotionPolicy {
        self.layout.pin_demotion_policy()
    }

    /// Configures how pinned columns behave when the viewport is narrow.
    pub fn with_pin_demotion_policy(
        mut self,
        policy: PinDemotionPolicy,
    ) -> Result<Self, GridError> {
        self.set_pin_demotion_policy(policy)?;
        Ok(self)
    }

    /// Updates how pinned columns behave when the viewport is narrow.
    pub fn set_pin_demotion_policy(&mut self, policy: PinDemotionPolicy) -> Result<(), GridError> {
        if self.layout.pin_demotion_policy() == policy {
            return Ok(());
        }
        let mutation = self
            .layout
            .set_pin_demotion_policy(policy, self.viewport.width_subpx)?;
        self.finish_layout_mutation(mutation);
        Ok(())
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

    pub fn vertical_layout(&self) -> VerticalLayout {
        self.vertical_layout
    }

    #[must_use]
    pub fn with_direction(mut self, direction: LayoutDirection) -> Self {
        self.set_direction(direction);
        self
    }

    pub fn set_direction(&mut self, direction: LayoutDirection) {
        if self.viewport.direction != direction {
            self.viewport.direction = direction;
            self.layout.bump_col_order_epoch();
            self.finish_layout_mutation(LayoutMutation {
                order_changed: true,
                ..LayoutMutation::default()
            });
        }
    }

    /// Stages the top band for the next successful [`Self::prepare`]. Top wins over bottom.
    /// Pinning data in a flat identity view requires `DataSource::locate_row`, or a row ID
    /// equal to the source ordinal. A pin outside the prepared row order is omitted.
    pub fn set_pinned_top_rows(&mut self, rows: Vec<PinnedRowSpec>) {
        self.set_pinned_rows(0, rows);
    }

    /// Stages the bottom band for the next successful [`Self::prepare`].
    pub fn set_pinned_bottom_rows(&mut self, rows: Vec<PinnedRowSpec>) {
        self.set_pinned_rows(1, rows);
    }

    fn set_pinned_rows(&mut self, band: usize, rows: Vec<PinnedRowSpec>) {
        if self.pinned_rows[band] != rows {
            self.pinned_rows[band] = rows;
            self.view_dirty = true;
        }
    }

    /// Keeps additional body rows in projected buffers without changing their position or clip.
    /// Identity-flat data keys that need a read lease resolve at the next [`Self::prepare`].
    pub fn set_resident_keys(&mut self, keys: Vec<DisplayKey>) {
        self.resident_keys = keys;
        self.refresh_resident_ranks(None);
        self.frame_id = self.frame_id.saturating_add(1);
    }

    /// Resolves host residents immediately, including identity-flat data keys.
    pub fn set_resident_keys_with_source(
        &mut self,
        source: &dyn DataSource,
        keys: Vec<DisplayKey>,
    ) -> Result<(), PlanError> {
        self.prepared()
            .ok_or(PlanError::DirtyView)?
            .validate_lease(source)?;
        self.resident_keys = keys;
        self.refresh_resident_ranks(Some(source));
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    fn refresh_resident_ranks(&mut self, source: Option<&dyn DataSource>) {
        self.resident_ranks.clear();
        if let Some(view) = self.dataset.prepared() {
            self.resident_ranks.extend(
                self.resident_keys.iter().filter_map(|&key| {
                    view.visual_to_body(view.locate_key_with_source(key, source)?)
                }),
            );
            self.resident_ranks.sort_unstable();
            self.resident_ranks.dedup();
        }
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

    /// Reports explicit row selection or confirmed membership in the committed select-all.
    /// Unmaterialized identities require a source lease to establish membership.
    pub fn is_row_selected(&self, row: RowId) -> bool {
        self.prepared().is_some_and(|view| {
            self.interaction.selection.is_row_selected(
                row,
                view.token().source,
                view.query_epoch(),
                view.is_direct_match_row(row),
            )
        })
    }

    /// Resolves selection for a display rank under the committed lease. This also works
    /// for identity-flat sources that do not provide a reverse lookup for business IDs.
    pub fn is_row_selected_at(
        &self,
        source: &dyn DataSource,
        rank: ViewRank,
    ) -> Result<bool, PlanError> {
        let Some(view) = self.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        Ok(view.row_info(rank, Some(source)).is_some_and(|info| {
            info.row.is_some_and(|row| {
                self.interaction.selection.is_row_selected(
                    row,
                    view.token().source,
                    view.query_epoch(),
                    info.direct_match || view.is_direct_match_row(row),
                )
            })
        }))
    }

    /// Toggles row-identity selection for `row` against the currently bound source.
    ///
    /// Returns `false` without changing selection if no source has been prepared or
    /// select-all is active and the row's membership is unknown. Use
    /// [`Self::toggle_row_selection_at`] to resolve an unmaterialized row with a lease.
    pub fn toggle_row_selection(&mut self, row: RowId) -> bool {
        let Some(view) = self.dataset.prepared() else {
            return false;
        };
        self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            view.row_membership(row),
        )
    }

    /// Toggles the row identity at `rank` under the committed read lease.
    /// With select-all active, a matching row is toggled in the exclusions instead.
    /// Returns `Ok(false)` if unbound or the rank has no loaded data row.
    pub fn toggle_row_selection_at(
        &mut self,
        source: &dyn DataSource,
        rank: ViewRank,
    ) -> Result<bool, GridError> {
        let Some(view) = self.dataset.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        let Some(info) = view.row_info(rank, Some(source)) else {
            return Ok(false);
        };
        let Some(row) = info.row else {
            return Ok(false);
        };
        let membership = if info.direct_match {
            MatchMembership::Matched
        } else {
            view.row_membership(row)
        };
        Ok(self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            membership,
        ))
    }

    /// Toggles selection by row identity under the committed read lease.
    /// For an unmaterialized identity-flat row, returns `Ok(false)` unless the lease can
    /// locate and read that identity. For a non-resident remote-tree row while select-all is
    /// active, returns `Ok(false)` without mutating selection. Use [`Self::toggle_row_selection_at`]
    /// if the rank is known.
    pub fn toggle_row_selection_with_source(
        &mut self,
        source: &dyn DataSource,
        row: RowId,
    ) -> Result<bool, GridError> {
        let Some(view) = self.dataset.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        let mut membership = view.row_membership(row);
        if membership == MatchMembership::Unknown {
            if view.is_identity_flat() {
                let key = DisplayKey::Data(OccurrenceId::from_flat_row(row));
                let info = view
                    .locate_key_with_source(key, Some(source))
                    .and_then(|rank| view.row_info(rank, Some(source)));
                if !info.is_some_and(|info| info.row == Some(row) && info.direct_match) {
                    return Ok(false);
                }
                membership = MatchMembership::Matched;
            } else if self
                .interaction
                .selection
                .has_active_all_matching(view.token().source, view.query_epoch())
            {
                return Ok(false);
            }
        }
        Ok(self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            membership,
        ))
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
            (
                self.dataset.view_epoch(),
                self.layout.col_order_epoch(),
                self.viewport.direction,
            ),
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
            (
                self.dataset.view_epoch(),
                self.layout.col_order_epoch(),
                self.viewport.direction,
            ),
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
            query_epoch: self.dataset.query_epoch(),
            paging_epoch: self.prepared().map_or(0, PreparedView::paging_epoch),
            view_epoch: self.dataset.view_epoch(),
            layout_epoch: self.layout.layout_epoch(),
            frame_id: self.frame_id,
        }
    }

    pub fn col_order_epoch(&self) -> u64 {
        self.layout.col_order_epoch()
    }

    fn refresh_vertical_layout(&mut self) {
        let [top, bottom] = self.dataset.pinned_extents();
        self.vertical_layout = VerticalLayout::new(
            self.viewport.height_subpx,
            u64::from(self.layout.compiled_headers().depth)
                * u64::from(self.viewport.header_row_height_subpx),
            top,
            bottom,
        );
    }

    fn anchor_viewport(&self) -> AnchorViewport {
        AnchorViewport {
            body_height: self.vertical_layout.body_height(),
            max_sticky_depth: self.viewport.sticky_depth(),
        }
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

        let body_h = self.vertical_layout.body_height();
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
        let mut restored_scroll_x = mutation.restored_scroll_x;
        if mutation.order_changed {
            self.cancel_layout_gesture();
            let preview_scroll = self
                .layout
                .invalidate_resize_gestures(self.interaction.next_resize_id());
            restored_scroll_x = restored_scroll_x.or(preview_scroll);
            self.interaction.selection.on_view_or_columns_changed(
                self.dataset.view_epoch(),
                self.layout.col_order_epoch(),
                self.viewport.direction,
            );
        }
        if let Some(saved_scroll_x) = restored_scroll_x {
            self.viewport.scroll_x = saved_scroll_x;
        }
        self.refresh_vertical_layout();
        self.clamp_scroll();
    }

    fn cancel_layout_gesture(&mut self) {
        if self.interaction.gesture != crate::gesture::GestureFsm::Idle {
            self.cancelled_gesture = core::mem::take(&mut self.interaction.gesture);
        }
        self.interaction.clear_pending_nav_focus();
    }

    /// Delivers pointer release and tick cancellation after a direction or pin-layout change.
    /// The next [`Self::reduce`] also delivers them if the host has not flushed them yet.
    pub fn flush_layout_effects(&mut self, effects: &mut EffectQueue) -> Result<(), CapacityError> {
        if self.cancelled_gesture != crate::gesture::GestureFsm::Idle {
            let mut staged = crate::gesture::StagedEffects::from([Effect::NeedsRedraw]);
            self.cancelled_gesture.stage_release(&mut staged);
            effects.try_push_slice(staged.as_slice())?;
            self.cancelled_gesture = crate::gesture::GestureFsm::Idle;
        }
        Ok(())
    }

    /// Updates viewport parameters, re-solving column widths if the width changed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        if viewport == self.viewport {
            return Ok(());
        }
        let width_changed = viewport.width_subpx != self.viewport.width_subpx;
        let direction_changed = viewport.direction != self.viewport.direction;
        let explicit_scroll_x = viewport.scroll_x != self.viewport.scroll_x;
        let explicit_scroll_y = viewport.scroll_y != self.viewport.scroll_y;
        let layout_changed = width_changed
            || viewport.height_subpx != self.viewport.height_subpx
            || viewport.scale != self.viewport.scale
            || viewport.header_row_height_subpx != self.viewport.header_row_height_subpx;
        let mut mutation = if width_changed {
            self.layout
                .on_viewport_width_changed(viewport.width_subpx)?
        } else {
            LayoutMutation::default()
        };
        if direction_changed && !mutation.order_changed {
            self.layout.bump_col_order_epoch();
            mutation.order_changed = true;
        } else if layout_changed && !mutation.layout_changed {
            self.layout.bump_layout_epoch();
        }
        self.viewport = viewport;
        self.finish_layout_mutation(mutation);
        if explicit_scroll_x {
            self.viewport.scroll_x = viewport.scroll_x;
            self.clamp_scroll();
        }
        if explicit_scroll_y {
            self.dataset.clear_pending_height_anchor();
        }
        self.dataset
            .capture_scroll_anchor(self.anchor_viewport(), self.viewport.scroll_y, None);
        Ok(())
    }

    /// Scrolls by signed subpixel deltas with saturating arithmetic, clamping to content bounds.
    pub fn scroll_by(&mut self, horizontal_subpx: i64, vertical_subpx: i64) {
        let prev_x = self.viewport.scroll_x;
        let prev_y = self.viewport.scroll_y;
        self.viewport.scroll_x = SubPx(prev_x.0.saturating_add_signed(horizontal_subpx));
        self.viewport.scroll_y = SubPx(prev_y.0.saturating_add_signed(vertical_subpx));
        self.clamp_scroll();
        if self.viewport.scroll_y != prev_y {
            self.dataset.clear_pending_height_anchor();
        }
        if self.viewport.scroll_x != prev_x || self.viewport.scroll_y != prev_y {
            self.frame_id = self.frame_id.saturating_add(1);
            self.dataset.capture_scroll_anchor(
                self.anchor_viewport(),
                self.viewport.scroll_y,
                None,
            );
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
        self.dataset.clear_pending_height_anchor();
        if self.viewport.scroll_x != prev_x || self.viewport.scroll_y != prev_y {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        self.dataset
            .capture_scroll_anchor(self.anchor_viewport(), self.viewport.scroll_y, None);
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
            self.finish_width_preview();
        }
        Ok(())
    }

    fn finish_width_preview(&mut self) {
        if self.layout.preview_order_diverged()
            && matches!(
                self.interaction.gesture,
                crate::gesture::GestureFsm::ResizingCol { .. }
                    | crate::gesture::GestureFsm::BoxSelecting { .. }
            )
        {
            self.layout.bump_col_order_epoch();
            self.finish_layout_mutation(LayoutMutation {
                order_changed: true,
                ..LayoutMutation::default()
            });
        } else {
            self.frame_id = self.frame_id.saturating_add(1);
            self.clamp_scroll();
        }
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
    ) -> Result<(), GridError> {
        let mutation = self.layout.move_column_relative(
            source,
            target,
            before_visual,
            self.viewport.direction,
            self.viewport.width_subpx,
        )?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    pub fn current_token(&self) -> FrameToken {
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
            && ranges.direction == self.viewport.direction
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

    fn projection_input<'a>(
        &'a self,
        interaction_residents: &'a [ViewRank],
    ) -> ProjectionInput<'a> {
        let headers = self.layout.compiled_headers();
        let [pinned_top_axis, pinned_bottom_axis] = self.dataset.pinned_axes();
        ProjectionInput {
            token: self.current_token(),
            rows: self.dataset.row_axis(),
            columns: self.layout.solved_columns(),
            headers: (headers.depth > 0).then_some(headers),
            viewport: self.viewport,
            vertical_layout: self.vertical_layout,
            pinned_top_axis,
            pinned_bottom_axis,
            pinned_resident_ranks: &self.resident_ranks,
            interaction_residents,
            group_spans: self.prepared().and_then(PreparedView::group_spans),
            resize_handle_half_width_subpx: self.resize_handle_half_width_subpx,
        }
    }

    /// Computes the current buffer requirements without allocating, reserving up to nine
    /// fragments per logical selection.
    pub fn frame_requirements(&self) -> Result<FrameRequirements, OverflowError> {
        let (pinned_buf, pinned_len) = self.pinned_residents();
        let (sel_stack, sel_current) = self.active_selection_ranges();
        let selection_count = sel_stack
            .len()
            .saturating_add(usize::from(sel_current.is_some()));
        let input = self.projection_input(&pinned_buf[..pinned_len]);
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
        let input = self.projection_input(&pinned_buf[..pinned_len]);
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
        let field = validate_hit_against_prepared(
            self.prepared(),
            self.solved_columns(),
            hit,
            current,
            source,
        )?;
        match field {
            Some(field) => resolve_hit_for_field(source, hit, current, field),
            None => Ok(None),
        }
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
            HitTarget::Empty => Ok(HitHint::Empty),
            HitTarget::StickyGroup {
                token,
                group_id,
                rank,
                depth,
            }
            | HitTarget::InlineGroup {
                token,
                group_id,
                rank,
                depth,
            } => Ok(HitHint::GroupHeader {
                token,
                group_id,
                rank,
                depth,
                sticky: matches!(target, HitTarget::StickyGroup { .. }),
            }),
            HitTarget::ResizeHandle {
                token,
                col_id,
                pin,
                edge,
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
                    edge,
                    current_width_subpx: solved_col.width_subpx,
                })
            }
            HitTarget::Header {
                token, kind, pin, ..
            } => match kind {
                HeaderKind::Leaf(col_id) => {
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
                HeaderKind::Group(_) | HeaderKind::Placeholder(_) => Ok(HitHint::Empty),
            },
            HitTarget::BodyCell {
                rank, display_col, ..
            } => {
                validate_hit_against_prepared(
                    self.prepared(),
                    self.solved_columns(),
                    target,
                    current,
                    source,
                )?;
                Ok(self.row_hit_hint(source, rank, display_col as usize))
            }
        }
    }

    fn row_hit_hint(&self, source: &dyn DataSource, rank: ViewRank, display_col: usize) -> HitHint {
        let Some(view) = self.prepared() else {
            return HitHint::Empty;
        };
        let Some(info) = view.row_info(rank, Some(source)) else {
            return HitHint::Empty;
        };
        let token = self.current_token();
        if let DisplayKey::Group(group_id) = info.key {
            return HitHint::GroupHeader {
                token,
                group_id,
                rank,
                depth: info.group_depth,
                sticky: false,
            };
        }
        let solved = self.solved_columns();
        let Some(visual_col) = solved.display_to_visual(display_col, self.viewport.direction)
        else {
            return HitHint::Empty;
        };
        let col = solved.cols[display_col];
        let col_def = &self.columns()[col.schema_index];
        let version = info
            .row
            .and_then(|row| source.field_version(row, col.field).value());
        HitHint::Cell {
            token,
            band: view.row_band(rank).expect("rank in view"),
            rank,
            key: info.key,
            row: info.row,
            version,
            visual_col: visual_col as u32,
            col_id: col.col_id,
            field: col.field,
            editable: version.is_some()
                && col_def.flags.contains(ColumnFlags::EDITABLE)
                && source.capabilities().revisioned_write,
        }
    }

    /// Resolves the currently focused row/cell (or the active visual lead cell after keyboard
    /// navigation) into a token-stamped [`HitHint`] under a validated read lease so
    /// keyboard inputs (`F2`, type-to-edit, `Space` select) preserve full anti-ABA guarantees.
    pub fn focus_hit_hint(&self, source: &dyn DataSource) -> Result<HitHint, PlanError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(HitHint::Empty);
        };
        prepared.validate_lease(source)?;
        let solved = self.layout.solved_columns();
        let direction = self.viewport.direction;
        let focus = self.interaction.selection.focus;
        let locate = |key| self.dataset.focus_rank_with_source(focus, key, source);
        let position = match focus {
            FocusTarget::Cell { key, col } => locate(key).zip(solved.col_index_by_id(col)),
            FocusTarget::Row(key) => {
                locate(key).map(|rank| (rank, solved.visual_to_display(0, direction).unwrap_or(0)))
            }
            FocusTarget::None
                if self.interaction.has_pending_nav_focus()
                    && !self.layout.preview_order_diverged() =>
            {
                let Some((lead_row, lead_col)) = self.interaction.visual_lead_cell(
                    (
                        self.dataset.view_epoch(),
                        self.layout.col_order_epoch(),
                        direction,
                    ),
                    prepared.row_count(),
                    solved.cols.len() as u32,
                ) else {
                    return Ok(HitHint::Empty);
                };
                solved
                    .visual_to_display(lead_col as usize, direction)
                    .map(|display| (ViewRank(lead_row), display))
            }
            _ => None,
        };
        Ok(position.map_or(HitHint::Empty, |(rank, display)| {
            self.row_hit_hint(source, rank, display)
        }))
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
        let effect_checkpoint = effects.as_slice().len();
        let cancelled = self.cancelled_gesture;
        self.flush_layout_effects(effects)?;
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
            direction: self.viewport.direction,
            vertical_layout: self.vertical_layout,
            band: match hit {
                HitHint::Cell { band, .. } => band,
                HitHint::ResizeHandle { .. } | HitHint::Header { .. } => VerticalBand::Header,
                _ => VerticalBand::Body,
            },
            group_expanded: match hit {
                HitHint::GroupHeader { group_id, .. } => self.group_expansion.is_expanded(group_id),
                _ => true,
            },
            row_count: self.prepared().map_or(0, PreparedView::row_count),
            col_count: self.layout.solved_columns().cols.len() as u32,
            center_x0_subpx,
            center_x1_subpx,
            can_write_history,
            hit_direct_match: match hit {
                HitHint::Cell {
                    row: Some(row),
                    key,
                    ..
                } => self.prepared().is_some_and(|view| {
                    view.is_direct_match_row(row)
                        || (view.is_identity_flat()
                            && key == DisplayKey::Data(OccurrenceId::from_flat_row(row)))
                }),
                _ => false,
            },
            hit,
        };
        let dirty = match self.interaction.reduce_with_layout_guard(
            input,
            &ctx,
            effects,
            self.layout.preview_order_diverged(),
        ) {
            Ok(dirty) => dirty,
            Err(err) => {
                effects.truncate(effect_checkpoint);
                self.cancelled_gesture = cancelled;
                return Err(err);
            }
        };
        let valid_hit = match hit {
            HitHint::Cell {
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
            Effect::SetGroupExpanded { group_id, expanded } => {
                self.set_group_expanded(group_id, expanded);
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
                    self.finish_width_preview();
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
}
