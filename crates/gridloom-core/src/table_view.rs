//! Lightweight flat-table [`TableView`] built on the shared `ColumnLayoutState` kernel.
//!
//! For full `TreeGrid`, variable row heights, scroll anchoring, interaction reduction, and
//! transactional editing/undo, see [`GridEngine`].

use alloc::vec::Vec;

use crate::axis::RowAxis;
use crate::column::{ColumnDef, ColumnGroup, CompiledHeaders, PinDemotionPolicy, SolvedColumns};
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::{
    FrameBuffers, FrameRequirements, GridViewSnapshot, HitTarget, ProjectionInput, ResolvedHit,
    VerticalLayout, Viewport, compute_frame_requirements, hit_test as raw_hit_test,
    project_into_with_view_and_selections, resolve_hit_for_field,
};
use crate::group::{
    DEFAULT_GROUP_BUDGET, GroupExpansionState, GroupInterner, GroupSortPolicy, MAX_GROUP_DEPTH,
};
use crate::id::{ColId, FieldId, FilterId, FrameToken, SourceId};
use crate::layout_state::{
    ColumnLayoutState, DEFAULT_MIN_CENTER_SUBPX, next_view_instance_id, toggle_sort_in_query,
    validate_hit_against_prepared,
};
use crate::pipeline::{
    CandidateExpansion, PreparedView, RemoteTreeBudgets, ViewEpochs, prepare_view_candidate,
};
use crate::plan::{FilterExpr, QuerySpec, SortSpec};
use crate::source::DataSource;
use crate::tree::TreeExpansionState;
use crate::units::SUBPX_PER_PX;

pub use crate::engine::GridEngine;

const DEFAULT_HANDLE_HALF_WIDTH_SUBPX: u32 = 4 * SUBPX_PER_PX;

/// Lightweight headless flat-table view without tree expansion, editing, or undo machinery.
#[derive(Debug)]
pub struct TableView {
    instance_id: u64,
    layout: ColumnLayoutState,
    query: QuerySpec,
    group_interner: GroupInterner,
    prepared: Option<PreparedView>,
    row_axis: RowAxis,
    row_height_subpx: u32,
    viewport: Viewport,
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
        let layout =
            ColumnLayoutState::new(columns, viewport.width_subpx, DEFAULT_MIN_CENTER_SUBPX)?;
        Ok(Self {
            instance_id: next_view_instance_id(),
            layout,
            query: QuerySpec::default(),
            group_interner: GroupInterner::default(),
            prepared: None,
            row_axis,
            row_height_subpx,
            viewport,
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
        let _ = self.layout.set_header_groups(groups)?;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Replaces the column schema transactionally and prunes removed leaves from header groups.
    pub fn set_columns(&mut self, columns: Vec<ColumnDef>) -> Result<(), GridError> {
        let _ = self
            .layout
            .set_columns(columns, self.viewport.width_subpx)?;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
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
        let _ = self
            .layout
            .set_pin_demotion_policy(policy, self.viewport.width_subpx)?;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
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
        self.layout.bump_layout_epoch();
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(true)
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
            || viewport.direction != self.viewport.direction;
        if width_changed {
            let _ = self
                .layout
                .on_viewport_width_changed(viewport.width_subpx)?;
        } else if layout_changed {
            self.layout.bump_layout_epoch();
        }
        self.viewport = viewport;
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    /// Replaces the active sort specification.
    pub fn set_sort(&mut self, sort: SortSpec) {
        self.query.sort = sort;
    }

    /// Toggles sorting on `col_id` (`Asc -> Desc -> None`, or additive multi-column sort).
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        let _ = toggle_sort_in_query(self.layout.columns(), &mut self.query, col_id, additive);
    }

    /// Replaces or clears the active filter expression.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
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
        let next_view_epoch = self.view_epoch.saturating_add(1);
        let next_frame_id = self.frame_id.saturating_add(1);
        let epochs = ViewEpochs {
            instance_id: self.instance_id,
            query_epoch: 1,
            paging_epoch: 1,
            view_epoch: next_view_epoch,
            layout_epoch: self.layout.layout_epoch(),
            frame_id: next_frame_id,
        };
        let source_changed = self
            .prepared
            .as_ref()
            .is_some_and(|view| view.token().source != source.source_id());
        let mut interner = self
            .group_interner
            .stage(source_changed, DEFAULT_GROUP_BUDGET);
        let mut prepared = prepare_view_candidate(
            source,
            &self.query,
            epochs,
            &mut CandidateExpansion {
                tree: &mut TreeExpansionState::default(),
                groups: &GroupExpansionState::default(),
                interner: &mut interner,
                remote_budgets: RemoteTreeBudgets::default(),
            },
        )?;
        prepared.reconcile_epochs(self.prepared.as_ref());
        let axis = RowAxis::fixed(prepared.row_count(), self.row_height_subpx)?;
        self.group_interner = interner;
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
        self.layout.solved_columns()
    }

    pub fn compiled_headers(&self) -> &CompiledHeaders {
        self.layout.compiled_headers()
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
                order_rev: None,
                membership_rev: None,
                topology_rev: 0,
                semantic_rev: 0,
                query_epoch: 0,
                paging_epoch: 0,
                view_epoch: self.view_epoch,
                layout_epoch: self.layout.layout_epoch(),
                frame_id: self.frame_id,
            },
            |p| FrameToken {
                instance_id: self.instance_id,
                layout_epoch: self.layout.layout_epoch(),
                frame_id: self.frame_id,
                ..p.token()
            },
        )
    }

    fn projection_input(&self) -> ProjectionInput<'_> {
        let headers = self.layout.compiled_headers();
        ProjectionInput {
            token: self.current_token(),
            rows: &self.row_axis,
            columns: self.layout.solved_columns(),
            headers: (headers.depth > 0).then_some(headers),
            viewport: self.viewport,
            vertical_layout: VerticalLayout::new(
                self.viewport.height_subpx,
                u64::from(headers.depth) * u64::from(self.viewport.header_row_height_subpx),
                0,
                0,
            ),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            pinned_resident_ranks: &[],
            interaction_residents: &[],
            group_spans: self.prepared().and_then(PreparedView::group_spans),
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
