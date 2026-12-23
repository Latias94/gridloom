//! Lightweight flat-table [`TableView`] built on the shared `ViewportLayoutKernel`.
//!
//! For full `TreeGrid`, variable row heights, scroll anchoring, interaction reduction, and
//! transactional editing/undo, see [`GridEngine`].

use alloc::vec::Vec;

use crate::axis::RowAxis;
use crate::column::{ColumnDef, ColumnGroup, CompiledHeaders, PinDemotionPolicy, SolvedColumns};
use crate::dataset::AnchorViewport;
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit_for_field,
};
use crate::group::{GroupSortPolicy, GroupState, MAX_GROUP_DEPTH};
use crate::id::{ColId, FieldId, FilterId, FrameToken, SourceId};
use crate::layout_state::{
    ColumnLayoutState, LayoutMutation, MeasuredWidthEdit, ViewportLayoutKernel,
    next_view_instance_id, toggle_sort_in_query, validate_hit_against_prepared,
};
use crate::pipeline::{
    CandidateExpansion, PreparedView, RemoteTreeBudgets, ViewEpochs, prepare_view_candidate,
};
use crate::plan::{FilterExpr, QuerySpec, SortSpec};
use crate::source::DataSource;
use crate::tree::TreeExpansionState;
use crate::units::SUBPX_PER_PX;
use crate::{
    GroupId, GroupKeyMode, GroupValue, HorizontalAnchorMode, LayoutDirection, PinZone,
    ProjectionMode, SubPx, ViewRank,
};

pub use crate::engine::GridEngine;

const DEFAULT_HANDLE_HALF_WIDTH_SUBPX: u32 = 4 * SUBPX_PER_PX;

/// Lightweight headless flat-table view without tree expansion, editing, or undo machinery.
#[derive(Debug)]
pub struct TableView {
    instance_id: u64,
    view: ViewportLayoutKernel,
    query: QuerySpec,
    groups: GroupState,
    prepared: Option<PreparedView>,
    row_axis: RowAxis,
    row_height_subpx: u32,
    last_filter_id: u64,
    resize_handle_half_width_subpx: u32,
    view_epoch: u64,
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
        let view = ViewportLayoutKernel::new(columns, viewport)?;
        Ok(Self {
            instance_id: next_view_instance_id(),
            view,
            query: QuerySpec::default(),
            groups: GroupState::default(),
            prepared: None,
            row_axis,
            row_height_subpx,
            last_filter_id: 0,
            resize_handle_half_width_subpx: DEFAULT_HANDLE_HALF_WIDTH_SUBPX,
            view_epoch: 0,
            frame_id: 0,
        })
    }

    /// Attaches multi-level header groups to this table view.
    pub fn with_header_groups(mut self, groups: Vec<ColumnGroup>) -> Result<Self, GridError> {
        self.set_header_groups(groups)?;
        Ok(self)
    }

    /// Replaces multi-level header groups transactionally.
    pub fn set_header_groups(&mut self, groups: Vec<ColumnGroup>) -> Result<(), GridError> {
        let mutation = self.view.columns.set_header_groups(groups)?;
        self.finish_layout_mutation(mutation);
        Ok(())
    }

    fn clamp_scroll(&mut self) {
        self.view.clamp_scroll(self.row_axis.total_extent());
    }

    fn finish_layout_mutation(&mut self, mutation: LayoutMutation) {
        let saved = if mutation.order_changed {
            self.view.columns.cancel_preview()
        } else {
            None
        };
        if let Some(x) = mutation.restored_scroll_x.or(saved) {
            self.view.viewport.scroll_x = x;
        }
        self.view.vertical = self
            .view
            .vertical_layout(self.view.viewport.height_subpx, [0, 0]);
        self.clamp_scroll();
        self.frame_id = self.frame_id.saturating_add(1);
    }

    fn mutate_columns(
        &mut self,
        apply: impl FnOnce(&mut ColumnLayoutState, u32) -> Result<LayoutMutation, GridError>,
    ) -> Result<(), GridError> {
        let mutation = self.view.mutate_columns(apply)?;
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    pub fn columns(&self) -> &[ColumnDef] {
        self.view.columns.columns()
    }
    pub fn query(&self) -> &QuerySpec {
        &self.query
    }
    pub fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.view.columns.manual_width(col_id)
    }
    pub fn pin_demotion_policy(&self) -> PinDemotionPolicy {
        self.view.columns.pin_demotion_policy()
    }
    pub fn col_order_epoch(&self) -> u64 {
        self.view.columns.col_order_epoch()
    }

    /// Replaces the schema and prunes removed header leaves.
    pub fn set_columns(&mut self, columns: Vec<ColumnDef>) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.set_columns(columns, width))
    }

    /// Publishes one validated patch, returning false when the committed layout already matches.
    pub fn apply_column_layout(
        &mut self,
        patch: &crate::ColumnLayoutPatch,
    ) -> Result<bool, GridError> {
        let Some(next) = self.view.prepare_patch(patch, None)? else {
            return Ok(false);
        };
        let mutation = self.view.commit_patch(next);
        self.finish_layout_mutation(mutation);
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
        let before = core::mem::replace(&mut self.view, next);
        if mutation.layout_changed {
            self.finish_layout_mutation(mutation);
        }
        Ok(before.columns.solved_columns() != self.solved_columns())
    }

    /// Shows a transient drag width without changing manual or measured widths.
    pub fn preview_column_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
    ) -> Result<(), GridError> {
        if self.view.preview_width(col_id, width_subpx, None)? {
            self.finish_layout_mutation(LayoutMutation::default());
        }
        Ok(())
    }
    /// Restores the committed layout and pre-drag scroll position.
    pub fn cancel_column_width_preview(&mut self) -> Result<(), GridError> {
        if let Some(x) = self.view.columns.cancel_preview() {
            self.finish_layout_mutation(LayoutMutation {
                restored_scroll_x: Some(x),
                ..LayoutMutation::default()
            });
        }
        Ok(())
    }

    /// Commits a manual width override for a column and re-solves column layout.
    pub fn set_column_width(&mut self, col_id: ColId, width_subpx: u32) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.commit_width(col_id, width_subpx, width))
    }

    /// Clears any manual width override for a column and restores its measured or intrinsic width.
    pub fn clear_column_width(&mut self, col_id: ColId) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.clear_width(col_id, width))
    }

    pub fn set_column_visible(&mut self, col_id: ColId, visible: bool) -> Result<(), GridError> {
        self.mutate_columns(|layout, width| layout.set_visible(None, col_id, visible, width))
    }

    /// Changes a column's desired [`PinZone`] transactionally.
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

    pub fn set_direction(&mut self, direction: LayoutDirection) {
        // A direction-only update cannot fail the width solve.
        let _ = self.set_viewport(Viewport {
            direction,
            ..self.view.viewport
        });
    }

    pub fn horizontal_anchor_mode(&self) -> HorizontalAnchorMode {
        self.view.horizontal_anchor_mode
    }

    pub fn set_horizontal_anchor_mode(&mut self, mode: HorizontalAnchorMode) {
        self.view.horizontal_anchor_mode = mode;
    }

    #[must_use]
    pub fn with_horizontal_anchor_mode(mut self, mode: HorizontalAnchorMode) -> Self {
        self.set_horizontal_anchor_mode(mode);
        self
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
        if self.pin_demotion_policy() == policy {
            return Ok(());
        }
        self.mutate_columns(|layout, width| layout.set_pin_demotion_policy(policy, width))
    }

    /// Returns the configured uniform row height in subpixels.
    pub const fn default_row_height_subpx(&self) -> u32 {
        self.row_height_subpx
    }

    /// Updates the uniform row height transactionally.
    pub fn set_default_row_height(&mut self, height_subpx: u32) -> Result<bool, GridError> {
        let next_axis = RowAxis::fixed(self.row_axis.len(), height_subpx)?;
        if height_subpx == self.row_height_subpx {
            return Ok(false);
        }
        self.row_height_subpx = height_subpx;
        self.row_axis = next_axis;
        self.view.columns.bump_layout_epoch();
        self.clamp_scroll();
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(true)
    }

    /// Updates viewport dimensions, scale, or scroll offsets and re-solves column widths if needed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        if viewport != self.view.viewport {
            let mutation = self.view.update_viewport(viewport)?;
            self.finish_layout_mutation(mutation);
        }
        Ok(())
    }

    pub fn scroll_to(&mut self, scroll_x: SubPx, scroll_y: SubPx) {
        let old = self.viewport();
        self.view.viewport.scroll_x = scroll_x;
        self.view.viewport.scroll_y = scroll_y;
        self.clamp_scroll();
        if self.viewport() != old {
            self.frame_id = self.frame_id.saturating_add(1);
        }
    }

    pub fn scroll_by(&mut self, horizontal_subpx: i64, vertical_subpx: i64) {
        let vp = self.viewport();
        self.scroll_to(
            SubPx(vp.scroll_x.0.saturating_add_signed(horizontal_subpx)),
            SubPx(vp.scroll_y.0.saturating_add_signed(vertical_subpx)),
        );
    }

    fn navigation_viewport(&self, height: u32, max_sticky_depth: u8) -> AnchorViewport {
        AnchorViewport {
            body_height: self.view.vertical_layout(height, [0, 0]).body_height(),
            max_sticky_depth,
        }
    }

    /// Align a visual body row point below sticky ancestors. Height includes headers
    /// and pinned bands. Intra-row offsets are capped at the last subpixel.
    pub fn scroll_offset_for_rank(
        &self,
        rank: ViewRank,
        intra: SubPx,
        viewport_height_subpx: u32,
        max_sticky_depth: u8,
    ) -> Option<SubPx> {
        let view = self.prepared()?;
        self.navigation_viewport(viewport_height_subpx, max_sticky_depth)
            .offset_for_rank(view, self.row_axis(), view.visual_to_body(rank)?, intra)
    }

    /// Minimal scroll to show the entire row, counting a fully visible sticky copy.
    /// Oversized rows align at the leading edge. Height includes headers and pins.
    pub fn reveal_row_scroll_offset(
        &self,
        rank: ViewRank,
        current_scroll_y: SubPx,
        viewport_height_subpx: u32,
        max_sticky_depth: u8,
    ) -> Option<SubPx> {
        let view = self.prepared()?;
        self.navigation_viewport(viewport_height_subpx, max_sticky_depth)
            .reveal_rank(
                view,
                self.row_axis(),
                view.visual_to_body(rank)?,
                current_scroll_y,
            )
    }

    /// Minimal center-pane scroll in logical leading-edge coordinates (also in RTL).
    pub fn reveal_column_scroll_offset(
        &self,
        col_id: ColId,
        current_scroll_x: SubPx,
        viewport_width_subpx: u32,
    ) -> Option<SubPx> {
        self.view
            .reveal_column_scroll_offset(col_id, current_scroll_x, viewport_width_subpx)
    }

    pub fn set_query(&mut self, query: QuerySpec) -> Result<(), PlanError> {
        if query.group_by.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        if let Some((id, _)) = &query.filter {
            self.last_filter_id = self.last_filter_id.max(id.0);
        }
        self.query = query;
        Ok(())
    }
    pub fn projection_mode(&self) -> ProjectionMode {
        self.query.projection_mode
    }
    pub fn set_projection_mode(&mut self, mode: ProjectionMode) {
        self.query.projection_mode = mode;
    }
    #[must_use]
    pub fn with_projection_mode(mut self, mode: ProjectionMode) -> Self {
        self.set_projection_mode(mode);
        self
    }
    pub fn set_seek_ordinal(&mut self, ordinal: Option<u64>) {
        self.query.seek_ordinal = ordinal;
    }
    pub fn set_group_key_mode(&mut self, mode: GroupKeyMode) {
        self.query.group_key_mode = mode;
    }
    pub fn set_group_budget(&mut self, max_groups: usize) {
        self.groups.interner.max_nodes = max_groups;
    }
    pub fn set_group_expanded(&mut self, id: GroupId, expanded: bool) -> bool {
        if self.groups.interner.node(id).is_none() {
            return false;
        }
        self.groups.set_expanded(id, expanded);
        true
    }
    pub fn toggle_group_expanded(&mut self, id: GroupId) -> bool {
        self.set_group_expanded(id, !self.groups.expansion.is_expanded(id))
    }
    /// Replaces pending paths, reading at most the group budget (at least one entry).
    /// Unresolved paths remain until matched, replaced, cleared or a source switch.
    pub fn set_group_expansion_paths(
        &mut self,
        entries: impl IntoIterator<Item = (Vec<(FieldId, GroupValue)>, bool)>,
    ) {
        self.groups.set_group_expansion_paths(entries);
    }
    pub fn clear_group_expansion_override(&mut self, id: GroupId) -> bool {
        self.groups.set_expanded(id, true)
    }
    pub fn clear_group_expansion_overrides(&mut self) -> bool {
        self.groups.clear_overrides()
    }
    pub fn retain_group_expansion_overrides(
        &mut self,
        mut keep: impl FnMut(GroupId) -> bool,
    ) -> usize {
        let ids = &mut self.groups.expansion.collapsed;
        let before = ids.len();
        ids.retain(|&id| keep(id));
        before - ids.len()
    }
    pub fn set_filter_expr(&mut self, expr: Option<FilterExpr>) -> Option<FilterId> {
        let filter = expr.map(|expr| {
            (
                crate::layout_state::allocate_filter_id(
                    &mut self.last_filter_id,
                    self.query.filter.as_ref().map(|(id, _)| *id),
                ),
                expr,
            )
        });
        self.set_filter(filter);
        self.query.filter.as_ref().map(|(id, _)| *id)
    }
    /// Replaces the active sort specification.
    pub fn set_sort(&mut self, sort: SortSpec) {
        self.query.sort = sort;
    }

    /// Toggles sorting on `col_id` (`Asc -> Desc -> None`, or additive multi-column sort).
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        let _ = toggle_sort_in_query(
            self.view.columns.columns(),
            &mut self.query,
            col_id,
            additive,
        );
    }

    /// Replaces or clears the active filter expression.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        if let Some((id, _)) = &filter {
            self.last_filter_id = self.last_filter_id.max(id.0);
        }
        self.query.filter = filter;
    }

    pub fn set_group_by(&mut self, fields: Vec<FieldId>) -> Result<(), PlanError> {
        if fields.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        self.query.group_by = fields;
        Ok(())
    }

    pub fn set_group_sort_policy(&mut self, policy: GroupSortPolicy) {
        self.query.group_sort = policy;
    }

    /// Materializes the display view transactionally against a short-lived `&dyn DataSource` lease.
    pub fn prepare(&mut self, source: &dyn DataSource) -> Result<&PreparedView, GridError> {
        let next_frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            instance_id: self.instance_id,
            query_epoch: 1,
            paging_epoch: 1,
            view_epoch: self.view_epoch,
            layout_epoch: self.view.columns.layout_epoch(),
            frame_id: next_frame_id,
        };
        let source_changed = self
            .prepared
            .as_ref()
            .is_some_and(|view| view.token().source != source.source_id());
        let mut groups = self.groups.stage(source_changed, None);
        let mut prepared = prepare_view_candidate(
            source,
            &self.query,
            epochs,
            &mut CandidateExpansion {
                tree: &mut TreeExpansionState::default(),
                groups: &mut groups,
                remote_budgets: RemoteTreeBudgets::default(),
            },
        )?;
        prepared.reconcile_epochs(self.prepared.as_ref());
        let axis = RowAxis::fixed(prepared.row_count(), self.row_height_subpx)?;
        let order_dirty = groups.pending_dirty
            || self
                .prepared
                .as_ref()
                .is_none_or(|old| old.query() != &self.query);
        let next_view_epoch = prepared.reconcile_view_epoch(self.prepared.as_ref(), order_dirty);
        if source_changed {
            self.view.columns.discard_preview_on_source_switch(0);
            self.view.viewport.scroll_x = SubPx::ZERO;
            self.view.viewport.scroll_y = SubPx::ZERO;
        }
        groups.pending_dirty = false;
        self.groups = groups;
        self.view_epoch = next_view_epoch;
        self.frame_id = next_frame_id;
        self.row_axis = axis;
        self.prepared = Some(prepared);
        self.clamp_scroll();
        Ok(self.prepared.as_ref().expect("just stored"))
    }

    pub fn prepared(&self) -> Option<&PreparedView> {
        self.prepared.as_ref()
    }

    pub fn solved_columns(&self) -> &SolvedColumns {
        self.view.columns.solved_columns()
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        self.view.columns.compiled_headers()
    }

    pub fn row_axis(&self) -> &RowAxis {
        &self.row_axis
    }

    pub fn viewport(&self) -> Viewport {
        self.view.viewport
    }

    pub fn epochs(&self) -> ViewEpochs {
        let t = self.current_token();
        ViewEpochs {
            instance_id: t.instance_id,
            query_epoch: t.query_epoch,
            paging_epoch: t.paging_epoch,
            view_epoch: t.view_epoch,
            layout_epoch: t.layout_epoch,
            frame_id: t.frame_id,
        }
    }

    pub fn current_token(&self) -> FrameToken {
        self.prepared.as_ref().map_or(
            FrameToken {
                instance_id: self.instance_id,
                source: SourceId(0),
                data_rev: 0,
                order_rev: None,
                membership_rev: None,
                topology_rev: 0,
                semantic_rev: 0,
                query_epoch: 0,
                paging_epoch: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.view.columns.layout_epoch(),
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                instance_id: self.instance_id,
                layout_epoch: self.view.columns.layout_epoch(),
                frame_id: self.frame_id,
                ..p.token()
            },
        )
    }

    fn projection_input(&self) -> ProjectionInput<'_> {
        self.view.projection_input(
            self.current_token(),
            &self.row_axis,
            self.prepared(),
            self.resize_handle_half_width_subpx,
        )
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
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::vec;

    use super::*;
    use crate::clipboard::{BoundedStringSink, TsvDialect, parse_tsv};
    use crate::column::{ColumnFlags, ColumnGroupChild, WidthPolicy};
    use crate::edit::{DuplicateTargetPolicy, HistoryOwner};
    use crate::id::{FieldId, HeaderId, RecordVersion, RowId, ViewRank};
    use crate::interaction::{Effect, EffectQueue};
    use crate::selection::CellRange;
    use crate::source::{CellValue, Count, OwnedValue, Read, SourceCapabilities};
    use crate::units::PinZone;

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

        let mut bad_sink = BoundedStringSink::new(1024);
        assert!(matches!(
            engine.export_range_tsv(
                &src_b,
                engine.current_token(),
                CellRange::from_corners(0, 0, 1, 1),
                TsvDialect::Quoted,
                &mut bad_sink,
            ),
            Err(GridError::Plan(PlanError::SourceMismatch { .. }))
        ));
        assert_eq!(bad_sink.as_str(), "");

        let stale_a = StaticSource { rev: 2, ..src_a };
        let parsed = parse_tsv("99\tupdated", TsvDialect::Quoted, 16).unwrap();
        assert!(matches!(
            engine.plan_paste_patches(
                &stale_a,
                engine.current_token(),
                (ViewRank(0), 0),
                &parsed,
                DuplicateTargetPolicy::RejectConflict,
                crate::SyntheticRowPastePolicy::Reject,
            ),
            Err(GridError::Plan(PlanError::StaleFrameToken))
        ));

        let mut sink = BoundedStringSink::new(1024);
        engine
            .export_range_tsv(
                &src_a,
                engine.current_token(),
                CellRange::from_corners(0, 0, 1, 1),
                TsvDialect::Quoted,
                &mut sink,
            )
            .unwrap();
        assert_eq!(sink.as_str(), "1\tone\n2\ttwo");

        let patches = engine
            .plan_paste_patches(
                &src_a,
                engine.current_token(),
                (ViewRank(0), 0),
                &parsed,
                DuplicateTargetPolicy::RejectConflict,
                crate::SyntheticRowPastePolicy::Reject,
            )
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].target.row, RowId(10));
        assert_eq!(patches[0].before, OwnedValue::Text(Box::from("one")));
        assert_eq!(patches[0].after, OwnedValue::Text(Box::from("updated")));

        assert_eq!(engine.manual_width(ColId(2)), None);
        let layout_before = engine.epochs().layout_epoch;
        engine
            .apply_grid_effect(Effect::ColumnResizePreview {
                gesture_id: 1,
                col: ColId(2),
                width_subpx: 200 * SUBPX_PER_PX,
            })
            .unwrap();
        assert_eq!(engine.epochs().layout_epoch, layout_before);
        engine
            .apply_grid_effect(Effect::ColumnResizeCancel {
                gesture_id: 1,
                col: ColId(2),
                original_width_subpx: 700 * SUBPX_PER_PX,
            })
            .unwrap();
        assert_eq!(engine.manual_width(ColId(2)), None);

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
        assert!(engine.toggle_row_selection(RowId(1)));
        engine.toggle_sort(ColId(1), false);
        effects.clear();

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
