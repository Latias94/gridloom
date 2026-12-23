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
pub(crate) mod staging;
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
    ColumnLayoutState, LayoutMutation, MeasuredWidthEdit, ViewportLayoutKernel,
    next_view_instance_id, validate_hit_against_prepared,
};
use crate::pipeline::{PreparedView, RemoteTreeBudgets, ViewEpochs};
use crate::plan::{PageRequestTracker, QuerySpec};
use crate::selection::{CellRange, FocusTarget, MatchMembership};
use crate::source::{DataSource, OwnedValue};
use crate::tree::{ExpandDepth, TreeExpansionState};
use crate::units::{LayoutDirection, PinZone, SUBPX_PER_PX, VerticalBand};
use crate::{GridAction, GridMove, InteractionConfig};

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
    staging: staging::SourceStagingTable,
    bound_scroll: Option<(crate::SubPx, crate::SubPx)>,
    last_filter_id: u64,
    remote_tree_budgets: RemoteTreeBudgets,

    dataset: BoundDataset,
    anchor_mode: AnchorMode,

    pins: PinnedAndResidentState,
    cancelled_gestures: Vec<crate::gesture::GestureFsm>,
    resize_handle_half_width_subpx: u32,
    interaction: InteractionState,
    dirty: PrepareDirty,
    driving_signature: Option<u64>,
    frame_id: u64,
}

#[derive(Clone, Copy, Default)]
struct LayoutOptions<'a> {
    cancel_gesture: bool,
    default_height: Option<u32>,
    source: Option<&'a dyn DataSource>,
    explicit_y: bool,
}

impl GridEngine {
    /// Takes a verified reply by transaction ID. Only the last 256 undrained replies are kept.
    pub fn take_write_settlement(&mut self, tx_id: crate::TxId) -> Option<crate::WriteSettlement> {
        self.interaction.take_write_settlement(tx_id)
    }

    /// Undrained settlements evicted since the last take or source reset.
    pub fn dropped_write_settlements(&self) -> u64 {
        self.interaction.dropped_write_settlements()
    }

    /// Returns the eviction count and resets it without draining retained settlements.
    pub fn take_dropped_write_settlements(&mut self) -> u64 {
        self.interaction.take_dropped_write_settlements()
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
            view,
            query: QuerySpec::default(),
            configured_expand_depth: ExpandDepth::None,
            tree_expansion: TreeExpansionState::default(),
            groups: GroupState::default(),
            staging: staging::SourceStagingTable::default(),
            bound_scroll: None,
            last_filter_id: 0,
            remote_tree_budgets: RemoteTreeBudgets::default(),

            dataset,
            anchor_mode: AnchorMode::Anchor,

            pins: PinnedAndResidentState::default(),
            cancelled_gestures: Vec::new(),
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
        let mut next = self.view.clone();
        let mutation = next.columns.set_header_groups(groups)?;
        self.commit_layout(next, mutation, LayoutOptions::default())?;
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
        let mut next = self.view.clone();
        let mutation = next.mutate_columns(|layout, width| layout.set_columns(columns, width))?;
        self.commit_layout(
            next,
            mutation,
            LayoutOptions {
                cancel_gesture: true,
                ..LayoutOptions::default()
            },
        )?;
        match self.interaction.selection.focus {
            FocusTarget::Header(col) | FocusTarget::Cell { col, .. }
                if !self.view.columns.columns().iter().any(|c| c.id == col) =>
            {
                self.interaction.selection.focus = FocusTarget::None;
                let _ = self.dataset.sync_focus_resident(None, FocusTarget::None);
            }
            _ => {}
        }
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
        self.mutate_columns(|layout, width| layout.set_pin_demotion_policy(policy, width))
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

    /// Sets direction atomically. On extent overflow the current preview remains active.
    pub fn set_direction(&mut self, direction: LayoutDirection) {
        let _ = self.try_set_direction(direction);
    }

    /// Fallible direction change for callers that need to detect measurement overflow.
    pub fn try_set_direction(&mut self, direction: LayoutDirection) -> Result<(), GridError> {
        self.set_viewport(Viewport {
            direction,
            ..self.view.viewport
        })
    }

    pub const fn interaction_config(&self) -> InteractionConfig {
        self.interaction.interaction_config()
    }

    pub fn set_interaction_config(&mut self, config: InteractionConfig) {
        self.interaction.set_interaction_config(config);
    }

    #[must_use]
    pub fn with_interaction_config(mut self, config: InteractionConfig) -> Self {
        self.set_interaction_config(config);
        self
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

    /// Returns the active edit session, if an inline editor overlay is open.
    pub fn active_edit(&self) -> Option<&crate::EditSession> {
        self.interaction.active_edit()
    }

    /// Borrows an in-flight write transaction by [`TxId`](crate::TxId) when handling [`Effect::ApplyWrite`].
    pub fn in_flight_write(&self, tx_id: crate::TxId) -> Option<&crate::InFlightWrite> {
        self.interaction.in_flight.get(tx_id)
    }

    /// Lowering the budget leaves existing requests live and limits new registrations.
    pub fn set_page_request_budget(&mut self, max_in_flight: usize) {
        self.page_tracker_mut().set_capacity(max_in_flight);
    }

    /// Builds a [`PageKey`](crate::PageKey) stamped with the currently prepared source,
    /// paging epoch, and backend [`PreparedView::snapshot_revision`], returning `None` if unbound.
    pub fn make_page_key(
        &self,
        route: crate::PageRoute,
        start: u64,
        limit: u32,
        projection_hash: u64,
        request_id: crate::RequestId,
    ) -> Option<crate::PageKey> {
        let view = self.prepared()?;
        Some(crate::PageKey {
            source: view.token().source,
            paging_epoch: view.paging_epoch(),
            snapshot_rev: view.snapshot_revision(),
            route,
            projection_hash,
            start,
            limit,
            request_id,
        })
    }

    /// Accepts a completed remote page reply against the currently prepared source, paging epoch,
    /// and backend snapshot revision. Rejects stale or unregistered replies, including
    /// those arriving while order changes await preparation.
    pub fn accept_page_reply(&mut self, reply: crate::PageKey) -> bool {
        if self.dirty.affects_order() {
            return false;
        }
        let Some(view) = self.prepared() else {
            return false;
        };
        let source = view.token().source;
        let paging_epoch = view.paging_epoch();
        let snapshot_rev = view.snapshot_revision();
        self.page_tracker_mut()
            .accept(reply, source, paging_epoch, snapshot_rev)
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

    /// Finish solving the candidate, including implicit preview cancellation, before
    /// the last fallible operation (building the final body and pinned axes).
    fn commit_layout(
        &mut self,
        mut next: ViewportLayoutKernel,
        mutation: LayoutMutation,
        options: LayoutOptions<'_>,
    ) -> Result<ViewportLayoutKernel, GridError> {
        let cancel = mutation.order_changed || options.cancel_gesture;
        let saved = if cancel {
            next.columns
                .invalidate_resize_gestures(self.interaction.next_resize_id())
        } else {
            None
        };
        if let Some(x) = mutation.restored_scroll_x.or(saved) {
            next.viewport.scroll_x = x;
        }
        next.vertical =
            next.vertical_layout(next.viewport.height_subpx, self.dataset.pinned_extents());
        let signature = self.driving_signature.map(|_| {
            Self::driving_width_signature(next.columns.columns(), next.columns.solved_columns())
        });
        let clear = signature != self.driving_signature;
        let height = options
            .default_height
            .unwrap_or_else(|| self.default_row_height_subpx());
        if clear || height != self.default_row_height_subpx() {
            if !mutation.layout_changed && height != self.default_row_height_subpx() {
                next.columns.bump_layout_epoch();
            }
            let ctx = crate::dataset::HeightContext {
                staging: &mut self.staging,
                groups: self.dataset.prepared().map(|_| &self.groups.interner),
                mode: if options.explicit_y {
                    AnchorMode::ExplicitJump
                } else {
                    self.anchor_mode
                },
                layout: &mut next.vertical,
                depth: next.viewport.sticky_depth(),
                scroll: &mut next.viewport.scroll_y,
            };
            self.dataset
                .reconcile_layout_heights(options.source, height, clear, ctx)?;
        }
        next.clamp_scroll(self.dataset.row_axis().total_extent());
        let prior = core::mem::replace(&mut self.view, next);
        self.driving_signature = signature;
        self.frame_id = self.frame_id.saturating_add(1);
        if cancel && self.interaction.gesture != crate::gesture::GestureFsm::Idle {
            self.cancelled_gestures
                .push(self.interaction.take_gesture());
        }
        if mutation.order_changed {
            self.interaction.clear_pending_nav_focus();
            self.interaction.selection.on_view_or_columns_changed(
                self.dataset.view_epoch(),
                self.view.columns.col_order_epoch(),
                self.view.viewport.direction,
            );
        }
        Ok(prior)
    }

    /// Delivers pointer release and tick cancellation after a direction or pin-layout change.
    /// The next [`Self::reduce`] also delivers them if the host has not flushed them yet.
    pub fn flush_layout_effects(&mut self, effects: &mut EffectQueue) -> Result<(), CapacityError> {
        self.append_layout_effects(effects)?;
        self.cancelled_gestures.clear();
        Ok(())
    }

    // Retain the queue until the enclosing operation has also committed.
    fn append_layout_effects(&self, effects: &mut EffectQueue) -> Result<(), CapacityError> {
        if self.cancelled_gestures.is_empty() {
            return Ok(());
        }
        let releases = self.cancelled_gestures.iter().map(|gesture| {
            let mut batch = crate::gesture::StagedEffects::from([]);
            gesture.stage_release(&mut batch);
            batch
        });
        let required = 1 + releases
            .clone()
            .map(|batch| batch.as_slice().len())
            .sum::<usize>();
        let available = effects.remaining();
        if required > available {
            return Err(CapacityError {
                kind: crate::CapacityKind::Effects,
                required,
                available,
            });
        }
        effects.try_push_slice(&[Effect::NeedsRedraw])?;
        for batch in releases {
            effects.try_push_slice(batch.as_slice())?;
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
        self.preview_width(col_id, width_subpx, None).map(|_| ())
    }

    fn preview_width(
        &mut self,
        col: ColId,
        width: u32,
        id: Option<u64>,
    ) -> Result<bool, GridError> {
        let mut next = self.view.clone();
        let accepted = next.preview_width(col, width, id)?;
        if accepted {
            let order_changed = next.columns.preview_order_diverged()
                && matches!(
                    self.interaction.gesture,
                    crate::GestureFsm::ResizingCol { .. } | crate::GestureFsm::BoxSelecting { .. }
                );
            if order_changed {
                next.columns.bump_col_order_epoch();
            }
            self.commit_layout(
                next,
                LayoutMutation {
                    order_changed,
                    ..LayoutMutation::default()
                },
                LayoutOptions::default(),
            )?;
            if let Some(id) = id {
                self.interaction.advance_resize_id_past(id);
            }
        }
        Ok(accepted)
    }

    /// Restores committed widths and the pre-drag horizontal scroll position.
    pub fn cancel_column_width_preview(&mut self) -> Result<(), GridError> {
        self.cancel_preview(None, None).map(|_| ())
    }

    /// Cancels a live resize preview only if it belongs to the given column.
    pub fn cancel_column_width_preview_for(&mut self, col: ColId) -> Result<(), GridError> {
        self.cancel_preview(Some(col), None).map(|_| ())
    }

    fn cancel_preview(&mut self, col: Option<ColId>, id: Option<u64>) -> Result<bool, GridError> {
        let mut next = self.view.clone();
        let (accepted, restored_scroll_x) = match col {
            Some(col) => next.columns.cancel_preview_for(col, id),
            None => (true, next.columns.cancel_preview()),
        };
        if !accepted {
            return Ok(false);
        }
        if restored_scroll_x.is_some() {
            self.commit_layout(
                next,
                LayoutMutation {
                    restored_scroll_x,
                    ..LayoutMutation::default()
                },
                LayoutOptions::default(),
            )?;
        } else if id.is_some() {
            self.view = next;
        }
        if let Some(id) = id {
            self.interaction.advance_resize_id_past(id);
        }
        Ok(true)
    }

    fn mutate_columns(
        &mut self,
        apply: impl FnOnce(&mut ColumnLayoutState, u32) -> Result<LayoutMutation, GridError>,
    ) -> Result<(), GridError> {
        let mut next = self.view.clone();
        let mutation = next.mutate_columns(apply)?;
        if mutation.layout_changed {
            self.commit_layout(next, mutation, LayoutOptions::default())?;
        }
        Ok(())
    }

    /// Applies all column changes together. An unchanged patch preserves live gestures and epochs.
    pub fn apply_column_layout(
        &mut self,
        patch: &crate::ColumnLayoutPatch,
    ) -> Result<bool, GridError> {
        self.apply_column_layout_with_default_height(patch, None)
    }

    /// Applies columns and an optional default height in one transaction, validating
    /// the net extent after any width-dependent measurements have been discarded.
    pub fn apply_column_layout_with_default_height(
        &mut self,
        patch: &crate::ColumnLayoutPatch,
        default_height: Option<u32>,
    ) -> Result<bool, GridError> {
        let candidate = self
            .view
            .prepare_patch(patch, self.interaction.active_edit())?;
        if candidate.is_none()
            && default_height.is_none_or(|h| h == self.default_row_height_subpx())
        {
            return Ok(false);
        }
        let mut next = self.view.clone();
        let mutation = candidate.map(|c| next.commit_patch(c)).unwrap_or_default();
        self.commit_layout(
            next,
            mutation,
            LayoutOptions {
                cancel_gesture: mutation.layout_changed,
                default_height,
                ..LayoutOptions::default()
            },
        )?;
        Ok(true)
    }

    /// Last host measurement in subpixels, including values hidden by manual widths.
    pub fn measured_column_width(&self, col_id: ColId) -> Option<u32> {
        self.view.columns.measured_width(col_id)
    }

    /// Stores a transient `WidthPolicy::Auto` measurement. Unknown IDs and zero widths are invalid.
    /// Other policies ignore measurements. Returns true only for a change to the
    /// displayed layout. Shadowed measurements remain available after the override ends.
    pub fn set_measured_column_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
    ) -> Result<bool, GridError> {
        self.edit_measured_widths(MeasuredWidthEdit::Set(col_id, width_subpx))
    }
    /// Removes a measurement, returning whether it existed. Unknown IDs are invalid.
    pub fn clear_measured_column_width(&mut self, col_id: ColId) -> Result<bool, GridError> {
        let present = self.measured_column_width(col_id).is_some();
        self.edit_measured_widths(MeasuredWidthEdit::Clear(col_id))?;
        Ok(present)
    }
    /// Clears all transient width measurements in one layout transaction.
    pub fn clear_measured_column_widths(&mut self) -> Result<usize, GridError> {
        let count = self.view.columns.measured_count();
        self.edit_measured_widths(MeasuredWidthEdit::ClearAll)?;
        Ok(count)
    }
    fn edit_measured_widths(&mut self, edit: MeasuredWidthEdit) -> Result<bool, GridError> {
        let Some((next, mutation)) = self.view.prepare_measurement(edit)? else {
            return Ok(false);
        };
        let prior_epoch = self.view.columns.layout_epoch();
        let before = if mutation.layout_changed {
            self.commit_layout(next, mutation, LayoutOptions::default())?
        } else {
            core::mem::replace(&mut self.view, next)
        };
        if let crate::GestureFsm::ResizingCol {
            layout_epoch, col, ..
        } = &mut self.interaction.gesture
            && *layout_epoch == prior_epoch
            && self.view.columns.committed_width(*col) == before.columns.committed_width(*col)
        {
            *layout_epoch = self.view.columns.layout_epoch();
        }
        Ok(before.columns.solved_columns() != self.solved_columns())
    }

    /// Commits a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.commit_width(col_id, width_subpx, width))
    }

    /// Clears any manual width override for a column and restores its measured or intrinsic width.
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.clear_width(col_id, width))
    }

    /// Shows or hides a column transactionally and invalidates column-order-scoped visual ranges.
    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        let mut next = self.view.clone();
        let edit = self.interaction.active_edit();
        let mutation =
            next.mutate_columns(|layout, width| layout.set_visible(edit, col_id, visible, width))?;
        if mutation.layout_changed {
            self.commit_layout(next, mutation, LayoutOptions::default())?;
        }
        Ok(())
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
        mut input: Input<'_>,
        hit: HitHint,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        if self.interaction.ignores_editor_input(&input) {
            return Ok(DirtyFlags::NONE);
        }
        let effect_checkpoint = effects.as_slice().len();
        let entry_available = effects.remaining();
        self.append_layout_effects(effects)?;
        let flushed_count = effects.as_slice().len() - effect_checkpoint;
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
            edit_origin: None,
            drag_edge: None,
            tree_nav: None,
            wheel_line_subpx: self.default_row_height_subpx(),
            drag_scroll_config: self.interaction.interaction_config().drag_scroll,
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
        self.interaction.translate_key_down(&mut input, &ctx);
        let settling = matches!(input, Input::WriteReply { .. });
        if settling || matches!(input, Input::Action(GridAction::CommitEdit { .. })) {
            ctx.edit_origin = self.live_edit_origin();
        }
        match &input {
            Input::Action(GridAction::SetFocusedExpanded(_)) => {
                ctx.navigation_target = self.navigation_target();
                if let Some((rank, col)) = ctx.navigation_target {
                    ctx.tree_nav = self.tree_nav_context(rank, col);
                }
            }
            Input::Action(GridAction::Move {
                direction,
                extend,
                tree_aware,
                ..
            }) => {
                ctx.navigation_target = self.navigation_target();
                let page = matches!(direction, GridMove::PageUp | GridMove::PageDown);
                let tree = *tree_aware && matches!(direction, GridMove::Left | GridMove::Right);
                if page || tree {
                    let mut nav = ctx;
                    if hit.token().is_some_and(|token| token != current_token) {
                        nav.hit = HitHint::Empty;
                    }
                    if let Some((row, col)) = self.interaction.navigation_start(&nav, *extend) {
                        if tree {
                            ctx.tree_nav = self.tree_nav_context(ViewRank(row), col);
                        } else {
                            ctx.page_target = self.page_row(
                                ViewRank(row),
                                self.view.vertical.body_height(),
                                *direction == GridMove::PageDown,
                            );
                        }
                    }
                }
            }
            Input::WriteReply { .. } => {
                if let Some(((rank, _), forward)) =
                    ctx.edit_origin.zip(self.interaction.pending_page_move())
                {
                    ctx.page_target =
                        self.page_row(rank, self.view.vertical.body_height(), forward);
                }
            }
            Input::PointerMove { .. } | Input::PointerUp { .. } | Input::AnimationTick { .. }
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
                    if hit == HitHint::Empty {
                        ctx.drag_edge = self.drag_edge(&input, ctx.sticky_inset_subpx);
                    }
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
                return Err(CapacityError {
                    kind: err.kind,
                    required: err.required.saturating_add(flushed_count),
                    available: entry_available,
                });
            }
        };
        self.cancelled_gestures.clear();
        if settling
            && dirty.contains(DirtyFlags::FOCUS)
            && let Some((focus, _)) = self.advance_focus(None)
        {
            self.set_focus(focus);
        }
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
            Effect::EnsureCellVisible {
                source,
                view_epoch,
                col_order_epoch,
                rank,
                visual_col,
            } if self.dataset.source_id() == Some(source)
                && self.dataset.view_epoch() == view_epoch
                && self.col_order_epoch() == col_order_epoch
                && !self.view.columns.preview_order_diverged() =>
            {
                Ok(self.ensure_cell_visible(rank, visual_col))
            }
            Effect::SetExpanded {
                source,
                view_epoch,
                occurrence,
                expanded,
            } if Some(source) == self.dataset.source_id()
                && view_epoch == self.current_token().view_epoch
                && self.prepared().is_some_and(|v| {
                    v.query().local_filter_id() == self.query.local_filter_id()
                }) =>
            {
                self.set_expanded(occurrence, expanded);
                Ok(true)
            }
            Effect::SetGroupExpanded {
                source,
                group_id,
                expanded,
            } if Some(source) == self.dataset.source_id() => {
                Ok(self.set_group_expanded(group_id, expanded))
            }
            Effect::ColumnResizePreview {
                gesture_id,
                col,
                width_subpx,
            } => self.preview_width(col, width_subpx, Some(gesture_id)),
            Effect::ColumnResizeCommit {
                gesture_id,
                col,
                width_subpx,
            } => {
                let mut next = self.view.clone();
                if let Some(mutation) = next.commit_resize(col, width_subpx, gesture_id)? {
                    if mutation.layout_changed {
                        self.commit_layout(next, mutation, LayoutOptions::default())?;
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
                    } else {
                        self.view = next;
                    }
                    self.interaction.advance_resize_id_past(gesture_id);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Effect::ColumnResizeCancel {
                gesture_id, col, ..
            } => self.cancel_preview(Some(col), Some(gesture_id)),
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CursorHint, GestureFsm, PointerId, SourceId};
    #[test]
    fn queued_cancellations_preflight_the_whole_batch() {
        let mut g = GridEngine::new(Vec::new(), 20).unwrap();
        // The public reducer normally flushes prior releases on the next input.
        // Interrupt successive gestures directly to exercise multiple outstanding releases.
        for n in 1..=8 {
            g.interaction.gesture = GestureFsm::PressingHeader {
                source: SourceId(1),
                pointer: PointerId(n),
                col: ColId(1),
                display_col: 0,
                start_x_subpx: 0,
                additive: false,
            };
            g.set_columns(Vec::new()).unwrap();
        }
        let mut q = EffectQueue::new(17);
        q.try_push_slice(&[Effect::HostUndoRequest]).unwrap();
        let before = q.clone();
        let err = g.flush_layout_effects(&mut q).unwrap_err();
        assert_eq!((err.required, err.available), (17, 16));
        assert_eq!(q, before);
        q.clear();
        let input = Input::PointerDown {
            pointer: PointerId(9),
            x_subpx: 0,
            y_subpx: 0,
            modifiers: crate::Modifiers::NONE,
            button: crate::PointerButton::Primary,
            click_count: 1,
        };
        let hit = HitHint::ResizeHandle {
            token: g.current_token(),
            col_id: ColId(1),
            pin: PinZone::Center,
            edge: crate::ResizeEdge::Right,
            current_width_subpx: 80,
        };
        let err = g.reduce(input, hit, &mut q).unwrap_err();
        assert_eq!((err.required, err.available), (19, 17));
        assert_eq!(q.as_slice(), []);
        g.flush_layout_effects(&mut q).unwrap();
        let mut expected = alloc::vec![Effect::NeedsRedraw];
        for n in 1..=8 {
            expected.extend([
                Effect::ReleasePointer(PointerId(n)),
                Effect::CursorChanged(CursorHint::Default),
            ]);
        }
        assert_eq!(q.as_slice(), expected);
        assert_eq!(g.cancelled_gestures, []);
    }
}
