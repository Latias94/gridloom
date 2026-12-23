//! Full single-authority headless Data Grid and `TreeGrid` engine.
//!
//! Orchestrates `ViewportLayoutKernel`, `BoundDataset`, and [`InteractionState`]
//! under strict transactional boundaries without retaining host data borrows.

mod analytics;
mod clipboard;
mod measurements;
mod navigation;
mod pins;
mod query;
mod selection;
use crate::SourceId;
use alloc::collections::BTreeMap;
use pins::PinnedAndResidentState;
use query::PrepareDirty;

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
use crate::group::GroupState;
use crate::id::{
    ColId, DisplayKey, EditSessionId, FrameToken, OccurrenceId, RowId, ViewRank, WriteTarget,
};
use crate::interaction::{
    DirtyFlags, Effect, EffectQueue, HitHint, Input, InteractionState, ReduceContext,
};
use crate::layout_state::{
    ColumnLayoutState, LayoutMutation, ViewportLayoutKernel, next_view_instance_id,
    validate_hit_against_prepared,
};
use crate::pipeline::{PreparedView, RemoteTreeBudgets, ViewEpochs};
use crate::plan::{PageRequestTracker, QuerySpec};
use crate::selection::{CellRange, FocusTarget, MatchMembership};
use crate::source::{DataSource, OwnedValue};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{LayoutDirection, PinZone, SUBPX_PER_PX, VerticalBand};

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
    view: ViewportLayoutKernel,
    query: QuerySpec,
    configured_expand_depth: ExpandDepth,
    tree_expansion: TreeExpansionState,
    groups: GroupState,
    staged_trees: BTreeMap<SourceId, TreeExpansionState>,
    staged_positions: BTreeMap<SourceId, query::SavedPosition>,
    last_filter_id: u64,
    remote_tree_budgets: RemoteTreeBudgets,

    dataset: BoundDataset,
    anchor_mode: AnchorMode,

    pins: PinnedAndResidentState,
    cancelled_gesture: crate::gesture::GestureFsm,
    resize_handle_half_width_subpx: u32,
    drag_scroll_config: crate::DragScrollConfig,
    interaction: InteractionState,
    dirty: PrepareDirty,
    driving_signature: Option<u64>,
    frame_id: u64,
}

impl GridEngine {
    /// Takes a verified reply by transaction ID. Only the last 256 undrained replies are kept.
    pub fn take_write_settlement(&mut self, tx_id: crate::TxId) -> Option<crate::WriteSettlement> {
        self.interaction.take_write_settlement(tx_id)
    }

    /// Removes all retained settlements in reply order, oldest first.
    pub fn drain_write_settlements(&mut self) -> Vec<crate::WriteSettlement> {
        self.interaction.drain_write_settlements()
    }

    /// Creates a new [`GridEngine`] with default [`HistoryOwner::Host`] (ADR-0004).
    pub fn new(columns: Vec<ColumnDef>, default_row_height_subpx: u32) -> Result<Self, GridError> {
        let viewport = Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 600 * SUBPX_PER_PX,
            header_row_height_subpx: 28 * SUBPX_PER_PX,
            ..Viewport::default()
        };
        let view = ViewportLayoutKernel::new(columns, viewport)?;
        let dataset = BoundDataset::new(default_row_height_subpx)?;
        Ok(Self {
            instance_id: next_view_instance_id(),
            drag_scroll_config: crate::DragScrollConfig::default(),
            view,
            query: QuerySpec::default(),
            configured_expand_depth: ExpandDepth::None,
            tree_expansion: TreeExpansionState::default(),
            groups: GroupState::default(),
            staged_trees: BTreeMap::new(),
            staged_positions: BTreeMap::new(),
            last_filter_id: 0,
            remote_tree_budgets: RemoteTreeBudgets::default(),

            dataset,
            anchor_mode: AnchorMode::Anchor,

            pins: PinnedAndResidentState::default(),
            cancelled_gesture: crate::gesture::GestureFsm::Idle,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            interaction: InteractionState::new_for_engine(
                HistoryOwner::Host,
                DEFAULT_CLIPBOARD_MAX_BYTES,
            ),
            dirty: PrepareDirty::ORDER,
            driving_signature: None,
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
        if let Some(saved_scroll_x) = self.view.columns.set_header_groups(groups)? {
            self.view.viewport.scroll_x = saved_scroll_x;
            self.invalidate_driving_widths()?;
        }
        self.refresh_vertical_layout();
        self.clamp_scroll();
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Replaces the column schema transactionally, pruning removed leaves from active
    /// header groups, clearing manual width overrides, and cancelling active layout gestures.
    ///
    /// Returns [`GridError::ActiveEditConflict`] without mutating state if an active edit session
    /// targets a column that is removed, hidden, non-editable, or rebound to a different field.
    pub fn set_columns(&mut self, columns: Vec<ColumnDef>) -> Result<(), GridError> {
        crate::layout_state::ensure_columns_edit_compatible(
            &columns,
            self.interaction.active_edit(),
        )?;
        let mutation = self
            .view
            .mutate_columns(|layout, width| layout.set_columns(columns, width))?;
        match self.interaction.selection.focus {
            FocusTarget::Header(col) | FocusTarget::Cell { col, .. }
                if !self.view.columns.columns().iter().any(|c| c.id == col) =>
            {
                self.interaction.selection.focus = FocusTarget::None;
                let _ = self.dataset.sync_focus_resident(None, FocusTarget::None);
            }
            _ => {}
        }
        self.cancel_layout_gesture();
        let preview_scroll = self
            .view
            .columns
            .invalidate_resize_gestures(self.interaction.next_resize_id());
        self.finish_layout_mutation(LayoutMutation {
            restored_scroll_x: mutation.restored_scroll_x.or(preview_scroll),
            ..mutation
        });
        self.invalidate_driving_widths()?;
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
        self.view.columns.pin_demotion_policy()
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
        if self.view.columns.pin_demotion_policy() == policy {
            return Ok(());
        }
        let mutation = self
            .view
            .mutate_columns(|layout, width| layout.set_pin_demotion_policy(policy, width))?;
        self.finish_layout_mutation(mutation);
        self.invalidate_driving_widths()?;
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
        self.view.columns.columns()
    }

    /// Returns the committed manual width override for `col_id`, if any (excluding live drag preview).
    pub fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.view.columns.manual_width(col_id)
    }

    pub fn solved_columns(&self) -> &SolvedColumns {
        self.view.columns.solved_columns()
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        self.view.columns.compiled_headers()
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
        self.view.viewport
    }

    pub fn vertical_layout(&self) -> VerticalLayout {
        self.view.vertical
    }

    #[must_use]
    pub fn with_direction(mut self, direction: LayoutDirection) -> Self {
        self.set_direction(direction);
        self
    }

    pub fn set_direction(&mut self, direction: LayoutDirection) {
        if self.view.viewport.direction != direction {
            self.view.viewport.direction = direction;
            self.view.columns.bump_col_order_epoch();
            self.finish_layout_mutation(LayoutMutation {
                order_changed: true,
                ..LayoutMutation::default()
            });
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

    /// Lowering the budget leaves existing requests live and limits new registrations.
    pub fn set_page_request_budget(&mut self, max_in_flight: usize) {
        self.page_tracker_mut().set_capacity(max_in_flight);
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
            layout_epoch: self.view.columns.layout_epoch(),
            frame_id: self.frame_id,
        }
    }

    pub fn col_order_epoch(&self) -> u64 {
        self.view.columns.col_order_epoch()
    }

    fn refresh_vertical_layout(&mut self) {
        self.view.vertical = self.view.vertical_layout(
            self.view.viewport.height_subpx,
            self.dataset.pinned_extents(),
        );
    }

    fn anchor_viewport(&self) -> AnchorViewport {
        AnchorViewport {
            body_height: self.view.vertical.body_height(),
            max_sticky_depth: self.view.viewport.sticky_depth(),
        }
    }

    fn clamp_scroll(&mut self) {
        self.view
            .clamp_scroll(self.dataset.row_axis().total_extent());
    }

    fn finish_layout_mutation(&mut self, mutation: LayoutMutation) {
        self.frame_id = self.frame_id.saturating_add(1);
        let mut restored_scroll_x = mutation.restored_scroll_x;
        if mutation.order_changed {
            self.cancel_layout_gesture();
            let preview_scroll = self
                .view
                .columns
                .invalidate_resize_gestures(self.interaction.next_resize_id());
            restored_scroll_x = restored_scroll_x.or(preview_scroll);
            self.interaction.selection.on_view_or_columns_changed(
                self.dataset.view_epoch(),
                self.view.columns.col_order_epoch(),
                self.view.viewport.direction,
            );
        }
        if let Some(saved_scroll_x) = restored_scroll_x {
            self.view.viewport.scroll_x = saved_scroll_x;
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

    /// Sets a live column resize preview without mutating committed `manual_widths`,
    /// bumping `layout_epoch`, or permanently clearing visual selections if pin demotion occurs.
    pub fn preview_column_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
    ) -> Result<(), GridError> {
        if self.view.columns.preview_width(
            col_id,
            width_subpx,
            self.view.viewport.width_subpx,
            self.view.viewport.scroll_x,
            None,
        )? {
            self.finish_width_preview();
            self.invalidate_driving_widths()?;
        }
        Ok(())
    }

    fn finish_width_preview(&mut self) {
        if self.view.columns.preview_order_diverged()
            && matches!(
                self.interaction.gesture,
                crate::gesture::GestureFsm::ResizingCol { .. }
                    | crate::gesture::GestureFsm::BoxSelecting { .. }
            )
        {
            self.view.columns.bump_col_order_epoch();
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
        if let Some(saved_scroll_x) = self.view.columns.cancel_preview() {
            self.frame_id = self.frame_id.saturating_add(1);
            self.view.viewport.scroll_x = saved_scroll_x;
            self.invalidate_driving_widths()?;
            self.clamp_scroll();
        }
        Ok(())
    }

    /// Cancels a live resize preview only if it belongs to `col_id`.
    pub fn cancel_column_width_preview_for(&mut self, col_id: ColId) -> Result<(), GridError> {
        let (_, restored) = self.view.columns.cancel_preview_for(col_id, None);
        if let Some(saved_scroll_x) = restored {
            self.frame_id = self.frame_id.saturating_add(1);
            self.view.viewport.scroll_x = saved_scroll_x;
            self.invalidate_driving_widths()?;
            self.clamp_scroll();
        }
        Ok(())
    }

    fn mutate_columns(
        &mut self,
        apply: impl FnOnce(&mut ColumnLayoutState, u32) -> Result<LayoutMutation, GridError>,
    ) -> Result<(), GridError> {
        let mutation = self.view.mutate_columns(apply)?;
        self.finish_column_change(mutation)
    }

    fn finish_column_change(&mut self, mutation: LayoutMutation) -> Result<(), GridError> {
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
            self.invalidate_driving_widths()?;
        }
        Ok(())
    }

    /// Applies all column changes together. An unchanged patch preserves live gestures and epochs.
    pub fn apply_column_layout(
        &mut self,
        patch: &crate::ColumnLayoutPatch,
    ) -> Result<bool, GridError> {
        let Some(next) = self
            .view
            .prepare_patch(patch, self.interaction.active_edit())?
        else {
            return Ok(false);
        };
        // Height reconciliation is the last fallible step before publishing the candidate.
        if self.driving_signature.is_some() {
            self.invalidate_for_signature(
                Self::driving_width_signature(&next.columns, &next.solved),
                None,
            )?;
        }
        let mutation = self.view.commit_patch(next);
        if !mutation.order_changed {
            self.cancel_layout_gesture();
            self.view
                .columns
                .invalidate_resize_gestures(self.interaction.next_resize_id());
        }
        self.finish_layout_mutation(mutation);
        Ok(true)
    }

    /// Commits a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.commit_width(col_id, width_subpx, width))
    }

    /// Clears any manual width override for a column and restores its `WidthPolicy`.
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.clear_width(col_id, width))
    }

    /// Shows or hides a column transactionally and invalidates column-order-scoped visual ranges.
    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        let edit = self.interaction.active_edit();
        let mutation = self
            .view
            .mutate_columns(|layout, width| layout.set_visible(edit, col_id, visible, width))?;
        self.finish_column_change(mutation)
    }

    /// Changes a column's desired [`PinZone`] transactionally and invalidates visual ranges if order changes.
    pub fn set_column_pin(&mut self, col_id: ColId, pin: PinZone) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.set_pin(col_id, pin, width))
    }

    /// Moves a column to `new_index` transactionally in the schema order.
    pub fn reorder_column(&mut self, col_id: ColId, new_index: usize) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.reorder(col_id, new_index, width))
    }

    /// Moves a visible column relative to another column in its effective pin zone.
    pub fn move_column_relative(
        &mut self,
        source: ColId,
        target: ColId,
        before_visual: bool,
    ) -> Result<(), GridError> {
        let direction = self.view.viewport.direction;
        self.mutate_columns(|layout, width| {
            layout.move_column_relative(source, target, before_visual, direction, width)
        })
    }

    /// External headers by depth and visual order, even with zero internal header height.
    /// Retains zero-span placeholders and all pinned cells, including fully clipped ones.
    /// The center window optionally includes the viewport's column overscan.
    pub fn project_logical_headers(
        &self,
        include_overscan: bool,
    ) -> Vec<Vec<crate::LogicalHeaderCell>> {
        self.view.project_logical_headers(include_overscan)
    }

    /// Flat, depth-major form of [`Self::project_logical_headers`]. Reuses the output capacity.
    pub fn project_logical_headers_into(
        &self,
        include_overscan: bool,
        out: &mut Vec<crate::LogicalHeaderCell>,
    ) {
        self.view
            .project_logical_headers_into(include_overscan, out);
    }

    pub fn current_token(&self) -> FrameToken {
        self.dataset.current_token(
            self.instance_id,
            self.view.columns.layout_epoch(),
            self.frame_id,
        )
    }

    fn active_selection_ranges(&self) -> (&[CellRange], Option<CellRange>) {
        if self.view.columns.preview_order_diverged() {
            return (&[], None);
        }
        let ranges = &self.interaction.selection.ranges;
        if ranges.view_epoch == self.dataset.view_epoch()
            && ranges.col_order_epoch == self.view.columns.col_order_epoch()
            && ranges.direction == self.view.viewport.direction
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
        let [pinned_top_axis, pinned_bottom_axis] = self.dataset.pinned_axes();
        ProjectionInput {
            pinned_top_axis,
            pinned_bottom_axis,
            pinned_resident_ranks: &self.pins.ranks,
            interaction_residents,
            ..self.view.projection_input(
                self.current_token(),
                self.row_axis(),
                self.prepared(),
                self.resize_handle_half_width_subpx,
            )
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

    /// Reduces one normalized input atomically into bounded `effects`.
    ///
    /// On [`CapacityError`], neither engine interaction state nor `effects` is mutated.
    pub fn reduce(
        &mut self,
        input: Input<'_>,
        hit: HitHint,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        if self.interaction.ignores_editor_input(&input) {
            return Ok(DirtyFlags::NONE);
        }
        let effect_checkpoint = effects.as_slice().len();
        let cancelled = self.cancelled_gesture;
        self.flush_layout_effects(effects)?;
        let (center_x0_subpx, center_x1_subpx) = self
            .view
            .columns
            .solved_columns()
            .center_clip_subpx(self.view.viewport.width_subpx);
        let can_write_history = self
            .dataset
            .capabilities()
            .is_some_and(|c| c.revisioned_write && c.atomic_batch_write);
        let current_token = self.current_token();
        let mut ctx = ReduceContext {
            drag_scroll_config: self.drag_scroll_config,
            sticky_inset_subpx: 0,
            page_target: None,
            navigation_target: None,
            token: current_token,
            col_order_epoch: self.view.columns.col_order_epoch(),
            direction: self.view.viewport.direction,
            vertical_layout: self.view.vertical,
            band: match hit {
                HitHint::Cell { band, .. } => band,
                HitHint::ResizeHandle { .. } | HitHint::Header { .. } => VerticalBand::Header,
                _ => VerticalBand::Body,
            },
            group_expanded: match hit {
                HitHint::GroupHeader { group_id, .. } => {
                    self.groups.expansion.is_expanded(group_id)
                }
                _ => true,
            },
            row_count: self.prepared().map_or(0, PreparedView::row_count),
            col_count: self.view.columns.solved_columns().cols.len() as u32,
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
        match &input {
            Input::KeyDown { key, modifiers, .. } => {
                ctx.navigation_target = self.navigation_target();
                if matches!(key, crate::KeyCode::PageDown | crate::KeyCode::PageUp) {
                    let mut nav = ctx;
                    if hit.token().is_some_and(|token| token != current_token) {
                        nav.hit = HitHint::Empty;
                    }
                    if let Some((row, _)) = self.interaction.navigation_start(&nav, *modifiers) {
                        ctx.page_target = self.page_row(
                            ViewRank(row),
                            self.view.vertical.body_height(),
                            *key == crate::KeyCode::PageDown,
                        );
                    }
                }
            }
            Input::PointerMove { .. } | Input::AnimationTick { .. }
                if matches!(
                    self.interaction.gesture,
                    crate::GestureFsm::BoxSelecting { .. }
                ) =>
            {
                if let Some(view) = self.prepared() {
                    let vp = self.anchor_viewport();
                    ctx.sticky_inset_subpx = vp
                        .sticky(
                            view,
                            self.row_axis(),
                            self.view.viewport.scroll_y.0,
                            vp.max_sticky_depth,
                        )
                        .sticky_inset_subpx as i64;
                }
            }
            _ => {}
        }
        let dirty = match self.interaction.reduce_with_layout_guard(
            input,
            &ctx,
            effects,
            self.view.columns.preview_order_diverged(),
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
    /// Returns false for stale or host-owned effects and for cells already in view.
    pub fn apply_grid_effect(&mut self, effect: Effect) -> Result<bool, GridError> {
        match effect {
            Effect::ScrollBy { dx_subpx, dy_subpx } => {
                self.scroll_by(dx_subpx, dy_subpx);
                Ok(true)
            }
            Effect::ToggleSort {
                source,
                col,
                additive,
            } if Some(source) == self.dataset.source_id() => {
                self.toggle_sort(col, additive);
                Ok(true)
            }
            Effect::ToggleExpand {
                source,
                view_epoch,
                occurrence,
            } if Some(source) == self.dataset.source_id()
                && view_epoch == self.current_token().view_epoch =>
            {
                self.toggle_expand(occurrence);
                Ok(true)
            }
            Effect::EnsureCellVisible { rank, visual_col } => {
                Ok(self.ensure_cell_visible(rank, visual_col))
            }
            Effect::SetExpanded {
                source,
                occurrence,
                expanded,
            } if Some(source) == self.dataset.source_id() => {
                self.set_expanded(occurrence, expanded);
                Ok(true)
            }
            Effect::SetGroupExpanded {
                source,
                group_id,
                expanded,
            } if Some(source) == self.dataset.source_id() => {
                self.set_group_expanded(group_id, expanded);
                Ok(true)
            }
            Effect::ColumnResizePreview {
                gesture_id,
                col,
                width_subpx,
            } => {
                if self.view.columns.preview_width(
                    col,
                    width_subpx,
                    self.view.viewport.width_subpx,
                    self.view.viewport.scroll_x,
                    Some(gesture_id),
                )? {
                    self.interaction.advance_resize_id_past(gesture_id);
                    self.finish_width_preview();
                    self.invalidate_driving_widths()?;
                }
                Ok(true)
            }
            Effect::ColumnResizeCommit {
                gesture_id,
                col,
                width_subpx,
            } => {
                if let Some(mutation) = self.view.columns.commit_resize_drag(
                    col,
                    width_subpx,
                    gesture_id,
                    self.view.viewport.width_subpx,
                )? {
                    self.interaction.advance_resize_id_past(gesture_id);
                    if mutation.layout_changed {
                        self.finish_layout_mutation(mutation);
                        self.invalidate_driving_widths()?;
                        if !mutation.order_changed {
                            let active_w = match self.interaction.gesture {
                                crate::gesture::GestureFsm::ResizingCol {
                                    col: active_col, ..
                                } if active_col != col => {
                                    self.view.columns.committed_width(active_col)
                                }
                                _ => None,
                            };
                            self.interaction.sync_resize_gesture_after_unrelated_commit(
                                col,
                                self.view.columns.layout_epoch(),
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
                let (accepted, restored) =
                    self.view.columns.cancel_preview_for(col, Some(gesture_id));
                if accepted {
                    self.interaction.advance_resize_id_past(gesture_id);
                }
                if let Some(saved_scroll_x) = restored {
                    self.frame_id = self.frame_id.saturating_add(1);
                    self.view.viewport.scroll_x = saved_scroll_x;
                    self.invalidate_driving_widths()?;
                    self.clamp_scroll();
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}
