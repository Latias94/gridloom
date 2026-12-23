//! Adversarial host sequences for the v0.3 transaction and identity contracts.
#![forbid(unsafe_code)]
use gridloom_core::*;
const PX: u32 = SUBPX_PER_PX;
const SOURCE: SourceId = SourceId(17);
const HUGE: u64 = 1 << 63;
const OVERFLOW: GridError = GridError::Overflow(OverflowError::TotalExtentOverflow);

#[derive(Clone)]
struct Rows {
    id: SourceId,
    count: Count,
    coverage: DataCoverage,
    tree: Option<bool>,
    failed: Option<u64>,
    reversed: bool,
}
impl Default for Rows {
    fn default() -> Self {
        Self {
            id: SOURCE,
            count: Count::Exact(24),
            coverage: DataCoverage::Complete,
            tree: None,
            failed: None,
            reversed: false,
        }
    }
}
impl DataSource for Rows {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        1 + u64::from(self.reversed)
    }
    fn count(&self) -> Count {
        self.count
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            coverage: self.coverage,
            child_pages: true,
            ..SourceCapabilities::local_complete()
        }
    }
    fn row_at(&self, i: u64) -> Read<RowId> {
        let n = self.count.known_floor();
        assert!(i < n, "virtual paging slot must not reach row_at");
        Read::Value(RowId(if self.reversed { n - i } else { i + 1 }))
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        let n = self.count.known_floor();
        if row.0 == 0 || row.0 > n {
            return None;
        }
        Some(if self.reversed { n - row.0 } else { row.0 - 1 })
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if self.failed == Some(row.0) {
            Read::Failed(7)
        } else if self.locate_row(row).is_some() {
            Read::Value(RecordVersion(1))
        } else {
            Read::Missing
        }
    }
    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        assert!(
            self.tree.is_none(),
            "passthrough must skip local evaluation"
        );
        Read::Value(CellValue::Int(i64::from(row.0 > 8)))
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        self.tree.map(|_| self as &dyn TreeTopologySource)
    }
}
impl TreeTopologySource for Rows {
    fn topology_revision(&self) -> u64 {
        1
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(3)
    }
    fn occurrence_at(&self, i: u32) -> Read<TreeNodeMeta> {
        self.node(OccurrenceId(1 + u64::from(i)))
    }
    fn is_complete(&self) -> bool {
        self.tree.unwrap()
    }
    fn remote_direct_match(&self, occ: OccurrenceId) -> bool {
        occ.0 == 3
    }
    fn root_count(&self) -> Count {
        Count::Exact(1)
    }
    fn root_at(&self, i: u64) -> Read<TreeNodeMeta> {
        if i == 0 {
            self.node(OccurrenceId(1))
        } else {
            Read::Missing
        }
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(if parent.0 == 1 { 2 } else { 0 })
    }
    fn child_at(&self, parent: OccurrenceId, i: u64) -> Read<TreeNodeMeta> {
        if parent.0 == 1 && i < 2 {
            self.node(OccurrenceId(2 + i))
        } else {
            Read::Missing
        }
    }
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        let id = occurrence.0;
        if self.failed == Some(id) {
            return Read::Failed(7);
        }
        if !(1..=3).contains(&id) {
            return Read::Missing;
        }
        Read::Value(TreeNodeMeta {
            occurrence,
            row: RowId(id),
            parent: (id != 1).then_some(OccurrenceId(1)),
            sibling_rank: u32::from(id == 3),
            has_children: id == 1,
            child_coverage: SubtreeCoverage::Complete,
        })
    }
}
fn column(i: u32) -> ColumnDef {
    ColumnDef {
        id: ColId(i),
        field: FieldId(i),
        width: WidthPolicy::Fixed(80 * PX),
        min_subpx: PX,
        max_subpx: 500 * PX,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::HEIGHT_DRIVING | ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }
}
fn prepare(g: &mut GridEngine, s: &Rows) {
    g.prepare(s, &mut EffectQueue::new(16)).unwrap();
}
fn engine(columns: Vec<ColumnDef>, h: u32) -> GridEngine {
    let mut g = GridEngine::new(columns, h)
        .unwrap()
        .with_auto_invalidate_height_driving(true);
    g.set_viewport(Viewport {
        width_subpx: 160 * PX,
        height_subpx: 100 * PX,
        header_row_height_subpx: 20 * PX,
        ..Viewport::default()
    })
    .unwrap();
    g
}
fn grid(s: &Rows) -> GridEngine {
    let mut g = engine((0..4).map(column).collect(), 20 * PX);
    prepare(&mut g, s);
    g
}
fn flex() -> ColumnDef {
    ColumnDef {
        width: WidthPolicy::Flex { weight: 1 },
        ..column(0)
    }
}
fn measurement(id: u64) -> MeasurementKey {
    MeasurementKey {
        source: SOURCE,
        target: OccurrenceId(id).into(),
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    }
}
fn measure(g: &mut GridEngine, s: &Rows, id: u64, h: u32) {
    let k = MeasurementKey {
        source: s.id,
        ..measurement(id)
    };
    assert!(g.register_measurement_key(k));
    assert_eq!(
        g.record_row_measurement_with_source(s, k, h, true).unwrap(),
        Some(HeightMutationStatus::Applied)
    );
}
fn patch(w: u32) -> ColumnLayoutPatch {
    ColumnLayoutPatch {
        items: vec![ColumnLayoutItemPatch {
            col_id: ColId(0),
            manual_width_subpx: Some(Some(w)),
            visible: None,
            pin: None,
        }],
        ..ColumnLayoutPatch::default()
    }
}
fn resize(phase: u8) -> Effect {
    let col = ColId(0);
    match phase {
        0 => Effect::ColumnResizePreview {
            gesture_id: 8,
            col,
            width_subpx: 120 * PX,
        },
        1 => Effect::ColumnResizeCommit {
            gesture_id: 8,
            col,
            width_subpx: 120 * PX,
        },
        _ => Effect::ColumnResizeCancel {
            gesture_id: 8,
            col,
            original_width_subpx: 80 * PX,
        },
    }
}
fn key(key: KeyCode) -> Input<'static> {
    Input::KeyDown {
        key,
        modifiers: Modifiers::NONE,
        ime_composing: false,
    }
}
fn dispatch(g: &mut GridEngine, input: Input<'_>) -> Vec<Effect> {
    let mut q = EffectQueue::new(16);
    g.reduce(input, HitHint::Empty, &mut q).unwrap();
    q.as_slice().to_vec()
}
fn focus(id: u64, col: u32) -> FocusTarget {
    FocusTarget::Cell {
        key: DisplayKey::Data(OccurrenceId(id)),
        col: ColId(col),
    }
}
fn other() -> Rows {
    Rows {
        id: SourceId(18),
        ..Rows::default()
    }
}

#[test]
fn sparse_net_extent_and_combined_default_commit() {
    let s = Rows {
        count: Count::Exact(HUGE),
        ..Rows::default()
    };
    let mut g = engine(vec![column(0)], 2);
    g.set_row_height_override(OccurrenceId(1), 1).unwrap();
    prepare(&mut g, &s);
    assert_eq!(g.row_axis().total_extent(), SubPx(u64::MAX));
    g.set_default_row_height(1).unwrap();
    g.set_default_row_height(2).unwrap();
    assert_eq!(g.row_axis().total_extent(), SubPx(u64::MAX));
    g.set_default_row_height(1).unwrap();
    g.clear_row_height_override(OccurrenceId(1)).unwrap();
    measure(&mut g, &s, 1, 1);
    g.set_default_row_height(2).unwrap();
    // Clearing the measurement alone would overflow. The final default fits.
    assert!(
        g.apply_column_layout_with_default_height(&patch(110 * PX), Some(1))
            .unwrap()
    );
    assert_eq!(g.clear_row_measurements().unwrap(), 0);
    assert_eq!(g.row_axis().total_extent(), SubPx(HUGE));
}

#[test]
fn overflow_leaves_entire_layout_and_interaction_unchanged() {
    let s = Rows {
        count: Count::Exact(HUGE),
        ..Rows::default()
    };
    for case in 0..14 {
        let mut g = engine(vec![flex()], 1);
        prepare(&mut g, &s);
        if case >= 8 {
            g.apply_grid_effect(resize(0)).unwrap();
        }
        measure(&mut g, &s, 1, 1);
        g.set_default_row_height(2).unwrap();
        g.set_focus_with_source(&s, focus(1, 0)).unwrap();
        let vp = Viewport {
            width_subpx: 180 * PX,
            scroll_y: SubPx(12),
            ..g.viewport()
        };
        let before = format!("{g:?}");
        let result = match case {
            0 => g.set_column_width(ColId(0), 120 * PX),
            1 => g.set_columns(vec![column(1)]),
            2 => g.set_viewport(vp),
            3 => g.set_viewport_with_source(&s, vp),
            4 => g.preview_column_width(ColId(0), 120 * PX),
            5 => g.apply_grid_effect(resize(0)).map(drop),
            6 => g.apply_grid_effect(resize(1)).map(drop),
            7 => g.apply_column_layout(&patch(120 * PX)).map(drop),
            8 => g.cancel_column_width_preview(),
            9 => g.cancel_column_width_preview_for(ColId(0)),
            10 => g.apply_grid_effect(resize(2)).map(drop),
            11 => g.try_set_direction(LayoutDirection::Rtl),
            12 => g.set_header_groups(vec![]),
            _ => g.set_column_visible(ColId(0), false),
        };
        assert_eq!(result, Err(OVERFLOW), "case {case}");
        assert_eq!(format!("{g:?}"), before, "case {case}");
    }
}

#[test]
fn implicit_cancel_and_source_switch_refresh_driving_widths() {
    let s = Rows::default();
    for case in 0..10 {
        let mut g = grid(&s);
        g.apply_grid_effect(resize(0)).unwrap();
        measure(&mut g, &s, 1, 27 * PX);
        match case {
            0 => g.set_direction(LayoutDirection::Rtl),
            1 => g.set_column_visible(ColId(1), false).unwrap(),
            2 => g.set_column_pin(ColId(1), PinZone::Left).unwrap(),
            3 => g.reorder_column(ColId(2), 1).unwrap(),
            4 => g.move_column_relative(ColId(1), ColId(2), false).unwrap(),
            5 => g.set_columns((0..4).map(column).collect()).unwrap(),
            6 => g.set_pin_demotion_policy(PinDemotionPolicy::Never).unwrap(),
            7 => {
                g.apply_column_layout(&patch(95 * PX)).unwrap();
            }
            8 => {
                g.apply_grid_effect(resize(2)).unwrap();
            }
            _ => prepare(&mut g, &other()),
        }
        assert_eq!(g.row_axis().height_at(0), Some(20 * PX), "case {case}");
        let data = if case == 9 { other() } else { s.clone() };
        measure(&mut g, &data, 1, 30 * PX);
        g.set_column_width(ColId(0), 120 * PX).unwrap();
        assert_eq!(g.row_axis().height_at(0), Some(20 * PX));
    }
}

#[test]
fn same_rank_durable_anchor_survives_reconciliation_then_reorder() {
    let mut s = Rows::default();
    let mut g = grid(&s);
    g.scroll_to_with_source(&s, SubPx::ZERO, SubPx(3 * 1280 + 7), AnchorMode::Anchor)
        .unwrap();
    g.set_default_row_height(1500).unwrap();
    assert_eq!(g.viewport().scroll_y, SubPx(4507));
    s.reversed = true;
    prepare(&mut g, &s);
    assert_eq!(g.viewport().scroll_y, SubPx(20 * 1500 + 7));
}
#[test]
fn explicit_viewport_scroll_supersedes_pending_anchor() {
    for lease in [false, true] {
        let s = Rows::default();
        let mut g = engine(vec![flex()], 1000);
        prepare(&mut g, &s);
        measure(&mut g, &s, 1, 2000);
        g.scroll_to_with_source(&s, SubPx::ZERO, SubPx(4500), AnchorMode::Anchor)
            .unwrap();
        g.set_row_height_override(OccurrenceId(2), 1200).unwrap();
        g.set_default_row_height(1100).unwrap();
        let vp = Viewport {
            scroll_y: SubPx(9000),
            width_subpx: 140 * PX,
            ..g.viewport()
        };
        if lease {
            g.set_viewport_with_source(&s, vp).unwrap();
        } else {
            g.set_viewport(vp).unwrap();
        }
        assert_eq!(g.viewport().scroll_y, SubPx(9000));
        prepare(&mut g, &s);
        assert_eq!(
            g.viewport().scroll_y,
            SubPx(if lease { 9000 } else { 9100 })
        );
    }
}
#[test]
fn clearing_after_eviction_rebuilds_body_and_both_pins() {
    let s = Rows::default();
    for case in 0..3 {
        let mut g = grid(&s);
        g.set_pinned_top_rows([PinnedRowSpec::Data(OccurrenceId(1))]);
        g.set_pinned_bottom_rows([PinnedRowSpec::Data(OccurrenceId(24))]);
        prepare(&mut g, &s);
        for id in [1, 2, 24] {
            measure(&mut g, &s, id, 25 * PX);
        }
        g.set_row_height_override_with_source(&s, OccurrenceId(3), 17 * PX)
            .unwrap();
        g.set_max_measured_entries(Some(0));
        match case {
            0 => assert_eq!(g.clear_row_measurements().unwrap(), 0),
            1 => assert_eq!(g.clear_row_measurements_with_source(&s).unwrap(), 0),
            _ => g.set_column_width(ColId(0), 90 * PX).unwrap(),
        }
        assert_eq!(
            g.vertical_layout().clip(VerticalBand::Body),
            (40 * PX, 80 * PX)
        );
        assert_eq!(g.row_axis().height_at(0), Some(20 * PX));
        assert_eq!(g.row_axis().height_at(1), Some(17 * PX));
    }
}
#[test]
fn interactive_resize_uses_pre_drag_leading_column() {
    for commit in [true, false] {
        let mut g = grid(&Rows::default());
        g.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
        g.scroll_to(SubPx::from_px(90), SubPx::ZERO, AnchorMode::Anchor);
        g.apply_grid_effect(resize(0)).unwrap();
        g.apply_grid_effect(Effect::ColumnResizePreview {
            gesture_id: 8,
            col: ColId(0),
            width_subpx: 140 * PX,
        })
        .unwrap();
        g.apply_grid_effect(resize(if commit { 1 } else { 2 }))
            .unwrap();
        assert_eq!(
            g.viewport().scroll_x,
            SubPx::from_px(if commit { 130 } else { 90 })
        );
    }
}

#[test]
fn passthrough_tree_preserves_order_and_counts_only_remote_matches() {
    for complete in [true, false] {
        let s = Rows {
            tree: Some(complete),
            count: Count::Exact(3),
            ..Rows::default()
        };
        let mut g = engine(vec![column(0)], 20 * PX);
        g.set_projection_mode(ProjectionMode::RemotePassthrough);
        g.set_filter_expr(Some(FilterExpr::Or(vec![])));
        g.toggle_sort(ColId(0), false);
        g.set_group_by(vec![FieldId(0)]).unwrap();
        prepare(&mut g, &s);
        assert_eq!(g.prepared().unwrap().row_count(), 1);
        g.set_tree_expand_depth(ExpandDepth::All);
        prepare(&mut g, &s);
        let v = g.prepared().unwrap();
        assert_eq!(
            v.plan().tree,
            if complete {
                StageExecutor::Local
            } else {
                StageExecutor::Remote
            }
        );
        for i in 0..3 {
            let info = v.row_info(ViewRank(i), None).unwrap();
            assert_eq!(info.row, Some(RowId(i + 1)));
            assert_eq!(info.direct_match, i == 2);
        }
        if complete {
            assert_eq!(v.direct_matches().unwrap().len(), 1);
            assert_eq!(
                g.footer_aggregates_exact(&s, &[(FieldId(0), Aggregation::CountRows)])
                    .unwrap(),
                [AggregateValue::UInt(1)]
            );
        }
        dispatch(&mut g, key(KeyCode::SelectAll));
        assert!(!g.is_row_selected(RowId(1)));
        assert!(g.is_row_selected(RowId(3)));
    }
}
#[test]
fn virtual_tail_projects_an_explicit_gap_without_reading_its_ordinal() {
    for count in [Count::LowerBound(2), Count::Unknown] {
        let s = Rows {
            count,
            coverage: DataCoverage::Windowed,
            ..Rows::default()
        };
        let mut g = grid(&s);
        g.set_flat_tail_policy(FlatTailPolicy::Placeholder);
        prepare(&mut g, &s);
        let v = g.prepared().unwrap();
        let ordinal = count.known_floor();
        let rank = ViewRank(ordinal);
        let gap = DisplayKey::Gap {
            source: SOURCE,
            paging_epoch: v.paging_epoch(),
            route: PageRoute::Flat,
            ordinal,
        };
        assert!(v.is_flat_placeholder_tail(rank));
        assert_eq!(v.materialized_display_key_at(rank), Some(gap));
        assert_eq!(v.source_ordinal_at(rank), Some(ordinal));
        assert_eq!(v.next_page_hint(), Some((PageRoute::Flat, ordinal)));
        let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
        let frame = g.project_into(&mut buf).unwrap();
        let row = frame.rows.iter().find(|r| r.rank == rank).unwrap();
        assert_eq!(row.key, Some(gap));
        let hit = g.hit_test(&frame, 40, row.phys_y0 + 2);
        assert!(
            matches!(hit,HitTarget::BodyCell{key:Some(key),source_ordinal:Some(i),..} if key==gap && i==ordinal)
        );
        assert_eq!(g.resolve_hit(&s, hit), Ok(None));
        assert_eq!(resolve_hit(&s, hit, frame.token), Ok(None));
    }
}
#[test]
fn retirement_distinguishes_absence_eviction_and_failed_probes() {
    for tree in [false, true] {
        for complete in [false, true] {
            let mut s = Rows {
                tree: tree.then_some(complete),
                coverage: if complete {
                    DataCoverage::Complete
                } else {
                    DataCoverage::Windowed
                },
                ..Rows::default()
            };
            let mut g = grid(&s);
            g.replace_selected_rows([RowId(1), RowId(50)]);
            g.replace_selected_occurrences([OccurrenceId(1), OccurrenceId(50), OccurrenceId(51)]);
            g.set_focus(focus(50, 0));
            for id in [1, 50, 51] {
                assert!(g.register_measurement_key(measurement(id)));
            }
            s.failed = Some(51);
            let before = format!("{g:?}");
            assert_eq!(
                g.retire_selection_identities(&s),
                Err(PlanError::ReadFailed)
            );
            assert_eq!(
                g.reconcile_measurement_identities(&s),
                Err(GridError::Plan(PlanError::ReadFailed))
            );
            assert_eq!(format!("{g:?}"), before);
            s.failed = None;
            assert_eq!(
                g.retire_selection_identities(&s).unwrap(),
                if complete { 3 } else { 0 }
            );
            assert_eq!(g.is_occurrence_selected(OccurrenceId(50)), !complete);
            assert!(g.is_occurrence_selected(OccurrenceId(1)));
            assert_eq!(
                g.interaction().selection.focus,
                if complete {
                    FocusTarget::None
                } else {
                    focus(50, 0)
                }
            );
            assert_eq!(
                g.reconcile_measurement_identities(&s).unwrap(),
                if complete { 2 } else { 0 }
            );
            assert_eq!(
                g.clear_row_measurements().unwrap(),
                if complete { 1 } else { 3 }
            );
        }
    }
}
#[test]
fn evicted_select_all_exclusion_survives_reconciliation() {
    let s = Rows {
        coverage: DataCoverage::Windowed,
        ..Rows::default()
    };
    let mut g = grid(&s);
    dispatch(&mut g, key(KeyCode::SelectAll));
    assert!(g.toggle_row_selection_at(&s, ViewRank(3)).unwrap());
    let evicted = Rows {
        count: Count::Exact(2),
        ..s.clone()
    };
    assert_eq!(g.retire_selection_identities(&evicted), Ok(0));
    assert!(!g.is_row_selected_at(&s, ViewRank(3)).unwrap());
}
fn first_group(v: &PreparedView) -> GroupId {
    let DisplayKey::Group(id) = v.display_key_at(ViewRank(0)).unwrap() else {
        panic!()
    };
    id
}
#[test]
fn group_paths_are_owned_by_source_and_later_intent_wins() {
    let a = Rows::default();
    let b = other();
    let mut g = grid(&a);
    let mut t = TableView::new(vec![column(0)], 20 * PX).unwrap();
    g.set_group_by(vec![FieldId(0)]).unwrap();
    t.set_group_by(vec![FieldId(0)]).unwrap();
    prepare(&mut g, &a);
    t.prepare(&a).unwrap();
    for case in 0..5 {
        let gv = g.prepared().unwrap();
        let tv = t.prepared().unwrap();
        let gi = first_group(gv);
        let ti = first_group(tv);
        let path = gv.group_path(gi).unwrap();
        assert_eq!(tv.group_path(ti).unwrap(), path);
        let expanded = case == 3;
        g.set_group_expansion_paths([(path.clone(), expanded)]);
        t.set_group_expansion_paths([(path, expanded)]);
        match case {
            0 => {
                assert!(g.clear_group_expansion_overrides());
                assert!(t.clear_group_expansion_overrides());
            }
            1 => {
                assert!(g.clear_group_expansion_override(gi));
                assert!(t.clear_group_expansion_override(ti));
            }
            2 => {
                assert!(g.set_group_expanded(gi, true));
                assert!(t.set_group_expanded(ti, true));
            }
            3 => {
                assert!(g.toggle_group_expanded(gi));
                assert!(t.toggle_group_expanded(ti));
            }
            _ => (),
        }
        let data = if case == 4 { &b } else { &a };
        prepare(&mut g, data);
        let expected = if case == 3 { 18 } else { 26 };
        assert_eq!(g.prepared().unwrap().row_count(), expected);
        assert_eq!(t.prepare(data).unwrap().row_count(), expected);
    }
}
#[test]
fn table_preserves_epoch_for_resources_and_resets_scroll_on_switch() {
    let s = Rows::default();
    let mut t = TableView::new((0..3).map(column).collect(), 20 * PX).unwrap();
    t.set_viewport(grid(&s).viewport()).unwrap();
    let epoch = t.prepare(&s).unwrap().view_epoch();
    t.scroll_to(SubPx(42), SubPx(55));
    t.set_group_budget(10);
    assert_eq!(t.prepare(&s).unwrap().view_epoch(), epoch);
    assert_eq!(t.prepare(&s).unwrap().view_epoch(), epoch);
    assert_eq!(t.viewport().scroll_x, SubPx(42));
    let order = t.col_order_epoch();
    t.set_direction(LayoutDirection::Rtl);
    assert!(t.col_order_epoch() > order);
    assert!(t.prepare(&other()).unwrap().view_epoch() > epoch);
    assert_eq!(
        (t.viewport().scroll_x, t.viewport().scroll_y),
        (SubPx::ZERO, SubPx::ZERO)
    );
}
#[test]
fn filter_allocator_wraps_past_external_max_and_skips_current() {
    let mut g = grid(&Rows::default());
    let mut t = TableView::new(vec![column(0)], 100).unwrap();
    let expr = FilterExpr::And(vec![]);
    g.set_filter(Some((FilterId(u64::MAX), expr.clone())));
    t.set_filter(Some((FilterId(u64::MAX), expr.clone())));
    for i in 1..4 {
        assert_eq!(g.set_filter_expr(Some(expr.clone())), Some(FilterId(i)));
        assert_eq!(t.set_filter_expr(Some(expr.clone())), Some(FilterId(i)));
    }
}

#[test]
fn whitespace_never_reaches_right_pinned_interior() {
    for dir in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        for right in [true, false] {
            let mut columns = vec![column(0), column(1)];
            columns[0].pin = PinZone::Left;
            if right {
                columns.push(ColumnDef {
                    pin: PinZone::Right,
                    ..column(2)
                });
            }
            let mut g = engine(columns, 20 * PX);
            g.set_viewport(Viewport {
                direction: dir,
                width_subpx: 400 * PX,
                ..g.viewport()
            })
            .unwrap();
            prepare(&mut g, &Rows::default());
            let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
            let frame = g.project_into(&mut buf).unwrap();
            let end = if right { 320 } else { 400 };
            let x = if dir == LayoutDirection::Ltr {
                end - 1
            } else {
                80
            };
            assert_eq!(frame.content_point_subpx(x * 64, 0).0, SubPx::from_px(160));
            assert_eq!(
                frame.content_point_subpx(end * 64, 0).0,
                SubPx::from_px(160)
            );
            assert_eq!(
                frame.content_point_subpx(410 * 64, 0).0,
                SubPx::from_px(if right { 240 } else { 160 })
            );
        }
    }
}
#[test]
fn stale_reveal_cannot_mutate_scroll_or_staged_offsets() {
    let s = Rows::default();
    let mut g = grid(&s);
    g.set_focus_with_source(&s, focus(10, 0)).unwrap();
    let effects = dispatch(&mut g, key(KeyCode::ArrowDown));
    let reveal = *effects
        .iter()
        .find(|e| matches!(e, Effect::EnsureCellVisible { .. }))
        .unwrap();
    let stamp = g.current_token();
    let order = g.col_order_epoch();
    assert!(
        matches!(reveal,Effect::EnsureCellVisible{source:SOURCE,view_epoch,col_order_epoch,rank:ViewRank(10),..} if view_epoch==stamp.view_epoch && col_order_epoch==order)
    );
    g.restore_view_position_for_source(SOURCE, [], SubPx(100), SubPx(100));
    for (source, view_epoch, col_order_epoch) in [
        (SourceId(55), stamp.view_epoch, order),
        (SOURCE, stamp.view_epoch + 1, order),
        (SOURCE, stamp.view_epoch, order + 1),
    ] {
        let before = format!("{g:?}");
        assert!(
            !g.apply_grid_effect(Effect::EnsureCellVisible {
                source,
                view_epoch,
                col_order_epoch,
                rank: ViewRank(10),
                visual_col: 3
            })
            .unwrap()
        );
        assert_eq!(format!("{g:?}"), before);
    }
    g.set_direction(LayoutDirection::Rtl);
    assert!(g.col_order_epoch() > order);
    assert!(!g.apply_grid_effect(reveal).unwrap());
    prepare(&mut g, &s);
    assert_eq!(g.viewport().scroll_y, SubPx(100));
    prepare(&mut g, &other());
    assert!(!g.apply_grid_effect(reveal).unwrap());
}
#[test]
fn resolved_group_cell_keeps_column_across_tab_and_vertical_navigation() {
    let s = Rows::default();
    let mut g = grid(&s);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    prepare(&mut g, &s);
    let group = first_group(g.prepared().unwrap());
    g.set_focus(FocusTarget::Row(DisplayKey::Group(group)));
    for col in [1, 2] {
        dispatch(&mut g, key(KeyCode::Tab));
        assert!(g.resolve_pending_focus(&s).unwrap());
        assert_eq!(
            g.interaction().selection.focus,
            FocusTarget::Cell {
                key: DisplayKey::Group(group),
                col: ColId(col)
            }
        );
        assert_eq!(g.navigation_target(), Some((ViewRank(0), col)));
    }
    dispatch(&mut g, key(KeyCode::ArrowDown));
    assert_eq!(g.navigation_target(), Some((ViewRank(1), 2)));
}
#[test]
fn width_patch_preserves_lead_and_programmatic_extension_resynchronizes_it() {
    let s = Rows::default();
    let mut g = grid(&s);
    g.set_focus_with_source(&s, focus(1, 0)).unwrap();
    dispatch(&mut g, key(KeyCode::ArrowDown));
    assert!(g.apply_column_layout(&patch(120 * PX)).unwrap());
    assert_eq!(g.navigation_target(), Some((ViewRank(1), 0)));
    assert!(g.extend_selection_range(6, 2));
    assert_eq!(g.navigation_target(), Some((ViewRank(6), 2)));
    assert!(matches!(
        g.focus_hit_hint(&s).unwrap(),
        HitHint::Cell {
            rank: ViewRank(6),
            visual_col: 2,
            ..
        }
    ));
    dispatch(
        &mut g,
        Input::KeyDown {
            key: KeyCode::ArrowDown,
            modifiers: Modifiers::SHIFT,
            ime_composing: false,
        },
    );
    assert_eq!(g.navigation_target(), Some((ViewRank(7), 2)));
}
fn down() -> Input<'static> {
    Input::PointerDown {
        pointer: PointerId(1),
        x_subpx: 30 * 64,
        y_subpx: 30 * 64,
        modifiers: Modifiers::NONE,
        button: PointerButton::Primary,
        click_count: 1,
    }
}
#[test]
fn reducer_rejects_foreign_activation_and_header_release() {
    let g = grid(&Rows::default());
    let mut interaction = g.interaction().clone();
    let mut effects = EffectQueue::new(16);
    let context = |token| ReduceContext {
        token,
        hit: HitHint::Header {
            token,
            col_id: ColId(0),
            display_col: 0,
            pin: PinZone::Center,
        },
        ..ReduceContext::default()
    };
    let a = context(g.current_token());
    let b = context(grid(&other()).current_token());
    for focus in [
        FocusTarget::TreeChevron(OccurrenceId(1)),
        FocusTarget::Header(ColId(0)),
    ] {
        interaction.selection.focus = focus;
        assert_eq!(
            interaction
                .reduce(key(KeyCode::Space), &b, &mut effects)
                .unwrap(),
            DirtyFlags::NONE
        );
        assert_eq!(effects.as_slice(), []);
    }
    interaction.reduce(down(), &a, &mut effects).unwrap();
    assert!(matches!(
        interaction.gesture,
        GestureFsm::PressingHeader { source: SOURCE, .. }
    ));
    effects.clear();
    interaction
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: 30 * 64,
                y_subpx: 30 * 64,
                modifiers: Modifiers::NONE,
                button: PointerButton::Primary,
            },
            &b,
            &mut effects,
        )
        .unwrap();
    assert!(
        !effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::ToggleSort { .. }))
    );
}
#[test]
fn fractional_drag_remainders_are_per_axis_and_atomic_on_capacity_error() {
    let s = Rows::default();
    let mut g = grid(&s).with_interaction_config(InteractionConfig {
        drag_scroll: DragScrollConfig {
            edge_zone_subpx: 4 * 64,
            max_speed_subpx_per_sec: 1,
        },
        ..InteractionConfig::default()
    });
    let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    let frame = g.project_into(&mut buf).unwrap();
    let hit = g.hit_hint_for(&s, &frame, 30, 30).unwrap();
    g.reduce(down(), hit, &mut EffectQueue::new(8)).unwrap();
    let moved = |x_subpx| Input::PointerMove {
        pointer: PointerId(1),
        x_subpx,
        y_subpx: 21 * 64,
        modifiers: Modifiers::NONE,
    };
    let tick = |dt_ms| Input::AnimationTick { dt_ms };
    dispatch(&mut g, moved(159 * 64));
    let mut empty = EffectQueue::new(0);
    assert_eq!(
        g.reduce(tick(999), HitHint::Empty, &mut empty).unwrap(),
        DirtyFlags::NONE
    );
    let before = g.interaction().clone();
    assert!(g.reduce(tick(1), HitHint::Empty, &mut empty).is_err());
    assert_eq!(g.interaction(), &before);
    assert_eq!(empty.as_slice(), []);
    assert!(dispatch(&mut g, tick(1)).contains(&Effect::ScrollBy {
        dx_subpx: 1,
        dy_subpx: -1
    }));
    assert_eq!(dispatch(&mut g, tick(700)), []);
    dispatch(&mut g, moved(80 * 64));
    dispatch(&mut g, moved(159 * 64));
    assert!(dispatch(&mut g, tick(300)).contains(&Effect::ScrollBy {
        dx_subpx: 0,
        dy_subpx: -1
    }));
    prepare(&mut g, &other());
    assert_eq!(g.interaction().gesture, GestureFsm::Idle);
}

#[test]
fn equal_sized_group_swap_invalidates_table_coordinates() {
    let data = Rows {
        count: Count::Exact(16),
        ..Rows::default()
    };
    let mut table = TableView::new(vec![column(0)], 20 * PX).unwrap();
    table.set_group_by(vec![FieldId(0)]).unwrap();
    let view = table.prepare(&data).unwrap();
    let first = first_group(view);
    let DisplayKey::Group(second) = view.display_key_at(ViewRank(9)).unwrap() else {
        panic!()
    };
    assert!(table.set_group_expanded(first, false));
    let before = table.prepare(&data).unwrap();
    assert_eq!(before.row_count(), 10);
    let epoch = before.view_epoch();
    assert!(table.set_group_expanded(first, true));
    assert!(table.set_group_expanded(second, false));
    let after = table.prepare(&data).unwrap();
    assert_eq!(after.row_count(), 10);
    assert!(after.view_epoch() > epoch);
}

#[test]
fn reveal_is_suspended_during_divergent_pin_preview() {
    let s = Rows::default();
    let mut g = engine(
        vec![
            column(0),
            ColumnDef {
                pin: PinZone::Left,
                ..column(1)
            },
        ],
        20 * PX,
    );
    g.set_pin_demotion_policy(PinDemotionPolicy::PreserveCenter(40 * 64))
        .unwrap();
    prepare(&mut g, &s);
    let effect = Effect::EnsureCellVisible {
        source: SOURCE,
        view_epoch: g.epochs().view_epoch,
        col_order_epoch: g.col_order_epoch(),
        rank: ViewRank(10),
        visual_col: 0,
    };
    assert_eq!(g.solved_columns().cols[0].col_id, ColId(1));
    g.preview_column_width(ColId(1), 140 * PX).unwrap();
    assert_eq!(g.solved_columns().cols[0].col_id, ColId(0));
    assert!(!g.apply_grid_effect(effect).unwrap());
    assert_eq!(g.viewport().scroll_y, SubPx::ZERO);
    g.cancel_column_width_preview().unwrap();
    assert!(g.apply_grid_effect(effect).unwrap());
}

#[test]
fn late_failure_preserves_live_resize_and_its_gesture_id() {
    let s = Rows {
        count: Count::Exact(HUGE),
        ..Rows::default()
    };
    let mut g = engine(vec![column(0), column(1)], 1);
    prepare(&mut g, &s);
    let hit = HitHint::ResizeHandle {
        token: g.current_token(),
        col_id: ColId(0),
        pin: PinZone::Center,
        edge: ResizeEdge::Right,
        current_width_subpx: 80 * PX,
    };
    g.reduce(down(), hit, &mut EffectQueue::new(16)).unwrap();
    let GestureFsm::ResizingCol { gesture_id, .. } = g.interaction().gesture else {
        panic!()
    };
    g.apply_grid_effect(Effect::ColumnResizePreview {
        gesture_id,
        col: ColId(0),
        width_subpx: 90 * PX,
    })
    .unwrap();
    measure(&mut g, &s, 1, 1);
    g.set_default_row_height(2).unwrap();
    let before = format!("{g:?}");
    assert_eq!(g.set_columns(vec![column(1)]), Err(OVERFLOW));
    assert_eq!(format!("{g:?}"), before);
    assert_eq!(g.reorder_column(ColId(1), 0), Err(OVERFLOW));
    assert_eq!(format!("{g:?}"), before);
    assert_eq!(
        g.move_column_relative(ColId(1), ColId(0), true),
        Err(OVERFLOW)
    );
    assert_eq!(format!("{g:?}"), before);
    assert_eq!(
        g.set_pin_demotion_policy(PinDemotionPolicy::Never),
        Err(OVERFLOW)
    );
    assert_eq!(format!("{g:?}"), before);
    assert_eq!(g.set_column_pin(ColId(1), PinZone::Right), Err(OVERFLOW));
    assert_eq!(format!("{g:?}"), before);
    let commit = Effect::ColumnResizeCommit {
        gesture_id,
        col: ColId(0),
        width_subpx: 95 * PX,
    };
    assert_eq!(g.apply_grid_effect(commit), Err(OVERFLOW));
    assert_eq!(format!("{g:?}"), before);
    g.set_default_row_height(1).unwrap();
    assert!(g.apply_grid_effect(commit).unwrap());
    assert_eq!(g.manual_width(ColId(0)), Some(95 * PX));
    measure(&mut g, &s, 1, 1);
    g.set_default_row_height(2).unwrap();
    let before = format!("{g:?}");
    assert_eq!(g.clear_column_width(ColId(0)), Err(OVERFLOW));
    assert_eq!(format!("{g:?}"), before);
}

#[test]
fn rejected_resize_effects_report_false_after_commit_or_cancel() {
    for end in [1, 2] {
        let mut g = grid(&Rows::default());
        assert_eq!(g.apply_grid_effect(resize(0)), Ok(true));
        assert_eq!(g.apply_grid_effect(resize(end)), Ok(true));
        let before = format!("{g:?}");
        for phase in 0..3 {
            assert_eq!(g.apply_grid_effect(resize(phase)), Ok(false));
            assert_eq!(format!("{g:?}"), before);
        }
    }
}
