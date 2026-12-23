use super::{AMOUNT, FixtureSource, GROUP, MATCH, Topology, engine, equals, group_at, node};
use gridloom_core::{
    Aggregation, CellRange, CellValue, ColId, ColumnDef, ColumnFlags, Count, CustomFilterId,
    DataCoverage, DataSource, DisplayKey, EffectQueue, ExpandDepth, FilterExpr, FilterId,
    GridEngine, GridError, HitHint, Input, KeyCode, MeasureTarget, MeasurementKey, Modifiers,
    OccurrenceId, OwnedValue, PageKey, PageRoute, PinZone, PlanError, RequestId, RowId,
    SUBPX_PER_PX, SortDirection, SortKeySpec, SortSpec, SourceCapabilities, SourceId,
    StageExecutor, ViewRank, WidthPolicy,
};

fn select_all(grid: &mut GridEngine, effects: &mut EffectQueue) {
    grid.reduce(
        Input::KeyDown {
            key: KeyCode::SelectAll,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        HitHint::Empty,
        effects,
    )
    .unwrap();
    effects.clear();
}

fn measurement_key(source: SourceId, target: MeasureTarget) -> MeasurementKey {
    MeasurementKey {
        source,
        target,
        content_rev: 1,
        width_sig: 0,
        indent_level: 0,
        font_rev: 0,
        wrap_mode: 0,
        scale_rev: 0,
        request_gen: 1,
    }
}

#[test]
fn remote_tree_paging_context_rejects_replies_and_gaps_after_semantic_or_topology_drift() {
    let topology = Topology::new(false, Count::Exact(2), vec![node(0, 10, 1, None)]);
    let mut source = FixtureSource::local([vec![CellValue::Int(1)], vec![CellValue::Int(2)]]);
    source.caps = SourceCapabilities::remote_paged();
    source.topology = Some(&topology);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    grid.set_sort(SortSpec::single(SortKeySpec {
        compare_id: 1,
        ..SortKeySpec::default()
    }));
    grid.prepare(&source, &mut effects).unwrap();
    let mut changed_topology = topology.clone();
    changed_topology.revision += 1;
    for semantic_only in [true, false] {
        let before = grid.epochs();
        let gap = grid
            .prepared()
            .unwrap()
            .display_key_at(ViewRank(1))
            .unwrap();
        let request = PageKey {
            source: source.source,
            paging_epoch: before.paging_epoch,
            snapshot_rev: source.revision,
            route: PageRoute::TreeRoots,
            projection_hash: 1,
            start: 1,
            limit: 1,
            request_id: RequestId(before.paging_epoch),
        };
        assert_eq!(
            grid.prepared().unwrap().locate_display_key(gap),
            Some(ViewRank(1))
        );
        grid.page_tracker_mut().register(request).unwrap();
        if semantic_only {
            source.semantic_revision += 1;
        } else {
            source.topology = Some(&changed_topology);
        }
        let view = grid.prepare(&source, &mut effects).unwrap();
        assert_eq!(view.query_epoch(), before.query_epoch);
        assert_eq!(view.plan().sort, StageExecutor::Remote);
        assert_eq!(view.locate_display_key(gap), None);
        let paging_epoch = view.paging_epoch();
        assert!(paging_epoch > before.paging_epoch);
        assert!(grid.page_tracker().is_empty());
        assert!(!grid.page_tracker_mut().accept(
            request,
            source.source,
            paging_epoch,
            source.revision
        ));
    }
}

#[test]
fn flat_gap_recovers_on_page_fill_but_not_across_remote_sort() {
    let mut source = FixtureSource::local([vec![CellValue::Int(1)], vec![CellValue::Int(2)]]);
    source.caps = SourceCapabilities::remote_paged();
    source.unloaded = Some(1);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    let rank = ViewRank(1);
    let view = grid.prepare(&source, &mut effects).unwrap();
    let gap = view.row_info(rank, Some(&source)).unwrap().key;
    let paging_epoch = view.paging_epoch();
    let query_epoch = view.query_epoch();
    assert!(matches!(
        gap,
        DisplayKey::Gap {
            route: PageRoute::Flat,
            ordinal: 1,
            ..
        }
    ));
    source.unloaded = None;
    source.revision += 1;
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.paging_epoch(), paging_epoch);
    assert_eq!(view.locate_display_key(gap), Some(rank));
    assert_eq!(
        view.row_info(rank, Some(&source)).unwrap().key,
        DisplayKey::Data(OccurrenceId(2))
    );
    grid.set_sort(SortSpec::single(SortKeySpec {
        direction: SortDirection::Descending,
        ..SortKeySpec::default()
    }));
    source.rows.swap(0, 1);
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.query_epoch(), query_epoch);
    assert!(view.paging_epoch() > paging_epoch);
    assert_eq!(view.locate_display_key(gap), None);
    assert_eq!(
        view.row_info(rank, Some(&source)).unwrap().key,
        DisplayKey::Data(OccurrenceId(1))
    );
}

#[test]
fn remote_tree_residency_shift_invalidates_ranges_without_changing_paging_scope() {
    let first_page = Topology::new(
        false,
        Count::Exact(2),
        vec![node(0, 10, 1, None), node(0, 11, 2, Some(10))],
    );
    let second_page = Topology::new(
        false,
        Count::Exact(2),
        vec![node(1, 20, 3, None), node(0, 21, 4, Some(20))],
    );
    let mut source = FixtureSource::local((1..=4).map(|value| vec![CellValue::Int(value)]));
    source.caps = SourceCapabilities::remote_paged();
    source.topology = Some(&first_page);
    let columns = vec![ColumnDef {
        id: ColId(1),
        field: GROUP,
        width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
        min_subpx: 1,
        max_subpx: 200 * SUBPX_PER_PX,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::NONE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }];
    let mut grid = GridEngine::new(columns, 20 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::All);
    let mut effects = EffectQueue::new(4);
    let view = grid.prepare(&source, &mut effects).unwrap();
    let before = view.token();
    let gap = DisplayKey::Gap {
        source: source.source,
        paging_epoch: before.paging_epoch,
        route: PageRoute::TreeRoots,
        ordinal: 1,
    };
    assert_eq!(view.row_count(), 3);
    assert_eq!(
        view.display_key_at(ViewRank(0)),
        Some(DisplayKey::Data(OccurrenceId(10)))
    );
    assert_eq!(
        view.display_key_at(ViewRank(1)),
        Some(DisplayKey::Data(OccurrenceId(11)))
    );
    assert_eq!(view.display_key_at(ViewRank(2)), Some(gap));
    assert!(grid.begin_selection_range(0, 0, false));
    assert!(grid.extend_selection_range(2, 0));
    assert_eq!(
        grid.interaction().selection.ranges.current,
        Some(CellRange::from_corners(0, 0, 2, 0))
    );

    source.topology = Some(&second_page);
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.row_count(), 3);
    assert_eq!(view.token().data_rev, before.data_rev);
    assert_eq!(view.token().topology_rev, before.topology_rev);
    assert_eq!(view.paging_epoch(), before.paging_epoch);
    assert!(view.view_epoch() > before.view_epoch);
    assert_eq!(
        view.display_key_at(ViewRank(0)),
        Some(DisplayKey::Gap {
            source: source.source,
            paging_epoch: before.paging_epoch,
            route: PageRoute::TreeRoots,
            ordinal: 0,
        })
    );
    assert_eq!(view.locate_display_key(gap), Some(ViewRank(1)));
    assert_eq!(
        view.display_key_at(ViewRank(1)),
        Some(DisplayKey::Data(OccurrenceId(20)))
    );
    assert_eq!(
        view.display_key_at(ViewRank(2)),
        Some(DisplayKey::Data(OccurrenceId(21)))
    );
    let view_epoch = view.view_epoch();
    assert_eq!(grid.interaction().selection.ranges.current, None);
    assert!(!grid.extend_selection_range(2, 0));
    assert_eq!(
        grid.prepare(&source, &mut effects).unwrap().view_epoch(),
        view_epoch
    );
}

#[test]
fn remote_tree_non_resident_row_toggle_refuses_unknown_membership_under_select_all() {
    let first_page = Topology::new(
        false,
        Count::Exact(2),
        vec![node(0, 10, 1, None), node(0, 11, 2, Some(10))],
    );
    let second_page = Topology::new(
        false,
        Count::Exact(2),
        vec![node(1, 20, 3, None), node(0, 21, 4, Some(20))],
    );
    let mut source = FixtureSource::local((1..=4).map(|value| vec![CellValue::Int(value)]));
    source.caps = SourceCapabilities::remote_paged();
    source.topology = Some(&first_page);
    let columns = vec![ColumnDef {
        id: ColId(1),
        field: GROUP,
        width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
        min_subpx: 1,
        max_subpx: 200 * SUBPX_PER_PX,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::NONE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }];
    let mut grid = GridEngine::new(columns, 20 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::All);
    let mut effects = EffectQueue::new(8);
    let view = grid.prepare(&source, &mut effects).unwrap();
    let query_epoch = view.query_epoch();
    let _ = grid
        .reduce(
            Input::KeyDown {
                key: KeyCode::SelectAll,
                modifiers: Modifiers::default(),
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(grid.is_row_selected(RowId(1)));

    // Shift to the second resident window with identical backend revisions (query_epoch preserved).
    source.topology = Some(&second_page);
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.query_epoch(), query_epoch);
    assert_eq!(
        view.row_membership(RowId(1)),
        gridloom_core::MatchMembership::Unknown
    );
    assert_eq!(
        view.row_membership(RowId(3)),
        gridloom_core::MatchMembership::Matched
    );

    // Non-resident RowId(1) must be refused by both toggle APIs without mutating selection state.
    assert!(!grid.toggle_row_selection(RowId(1)));
    assert!(
        !grid
            .toggle_row_selection_with_source(&source, RowId(1))
            .unwrap()
    );
    assert!(grid.interaction().selection.selected_rows.is_empty());
    assert!(
        grid.interaction()
            .selection
            .all_matching
            .as_ref()
            .unwrap()
            .exclusions
            .is_empty()
    );

    // Resident RowId(3) can still be excluded cleanly.
    assert!(
        grid.toggle_row_selection_with_source(&source, RowId(3))
            .unwrap()
    );
    assert!(!grid.is_row_selected(RowId(3)));
    assert!(grid.interaction().selection.selected_rows.is_empty());

    // Returning to the first window keeps RowId(1) selected (never leaked into selected_rows)
    // and now allows excluding it cleanly.
    source.topology = Some(&first_page);
    grid.prepare(&source, &mut effects).unwrap();
    assert!(grid.is_row_selected(RowId(1)));
    assert!(grid.toggle_row_selection(RowId(1)));
    assert!(!grid.is_row_selected(RowId(1)));
    assert!(grid.interaction().selection.selected_rows.is_empty());

    // Filtered remote tree: a resident non-matching ancestor is NotMatched (explicitly
    // toggleable consistently across public APIs and Space), while a non-resident row stays Unknown.
    let mut filtered_topo = Topology::new(
        false,
        Count::Exact(2),
        vec![node(0, 10, 1, None), node(0, 11, 2, Some(10))],
    );
    filtered_topo.direct_matches.push(OccurrenceId(11));
    let mut filtered_source =
        FixtureSource::local((1..=4).map(|value| vec![CellValue::Int(value)]));
    filtered_source.caps = SourceCapabilities::remote_paged();
    filtered_source.caps.ancestor_closure = true;
    filtered_source.topology = Some(&filtered_topo);
    let mut filtered_grid = GridEngine::new(
        vec![ColumnDef {
            id: ColId(1),
            field: GROUP,
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 1,
            max_subpx: 200 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::NONE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        }],
        20 * SUBPX_PER_PX,
    )
    .unwrap()
    .with_tree_expand_depth(ExpandDepth::All);
    filtered_grid.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: GROUP,
            op: gridloom_core::FilterOp::Equals(gridloom_core::TypedValueKey::Int(2)),
        },
    )));
    let fview = filtered_grid
        .prepare(&filtered_source, &mut effects)
        .unwrap();
    assert_eq!(
        fview.row_membership(RowId(1)),
        gridloom_core::MatchMembership::NotMatched
    );
    assert_eq!(
        fview.row_membership(RowId(2)),
        gridloom_core::MatchMembership::Matched
    );
    assert_eq!(
        fview.row_membership(RowId(3)),
        gridloom_core::MatchMembership::Unknown
    );
    let _ = filtered_grid
        .reduce(
            Input::KeyDown {
                key: KeyCode::SelectAll,
                modifiers: Modifiers::default(),
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(!filtered_grid.is_row_selected(RowId(1)));
    assert!(filtered_grid.is_row_selected(RowId(2)));
    assert!(filtered_grid.toggle_row_selection(RowId(1)));
    assert!(filtered_grid.is_row_selected(RowId(1)));
    assert!(
        filtered_grid
            .toggle_row_selection_at(&filtered_source, ViewRank(0))
            .unwrap()
    );
    assert!(!filtered_grid.is_row_selected(RowId(1)));
    assert!(!filtered_grid.toggle_row_selection(RowId(3)));
}

#[test]
fn remote_select_all_uses_committed_direct_marks_even_for_hidden_residents() {
    let mut topology = Topology::new(
        false,
        Count::Exact(1),
        vec![node(0, 10, 1, None), node(0, 20, 2, Some(10))],
    );
    topology.direct_matches.push(OccurrenceId(20));
    let mut source =
        FixtureSource::local([vec![CellValue::Bool(false)], vec![CellValue::Bool(true)]]);
    source.topology = Some(&topology);
    source.caps = SourceCapabilities {
        ancestor_closure: true,
        ..SourceCapabilities::remote_paged()
    };
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    grid.set_filter(Some((FilterId(1), equals(GROUP, CellValue::Bool(true)))));
    grid.set_expanded(OccurrenceId(10), false);
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.row_count(), 1);
    assert!(view.is_direct_match_row(RowId(2)));
    select_all(&mut grid, &mut effects);
    assert!(!grid.is_row_selected(RowId(1)));
    assert!(grid.is_row_selected(RowId(2)));
    assert!(!grid.is_row_selected(RowId(3)));
}

#[test]
fn comparator_semantics_preserve_builtin_filter_selection_but_custom_filter_changes_invalidate_it()
{
    let mut source = FixtureSource::local(vec![vec![CellValue::Bool(true)]; 2]);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    grid.set_sort(SortSpec::single(SortKeySpec {
        compare_id: 1,
        ..SortKeySpec::default()
    }));
    grid.set_filter(Some((FilterId(1), equals(GROUP, CellValue::Bool(true)))));
    assert_eq!(
        grid.prepare(&source, &mut effects)
            .unwrap()
            .row_id_at(ViewRank(0)),
        Some(RowId(1))
    );
    select_all(&mut grid, &mut effects);
    assert!(grid.toggle_row_selection(RowId(1)));
    let epoch = grid.epochs().query_epoch;
    source.semantic_revision += 1;
    assert_eq!(
        grid.prepare(&source, &mut effects)
            .unwrap()
            .row_id_at(ViewRank(0)),
        Some(RowId(2))
    );
    assert_eq!(grid.epochs().query_epoch, epoch);
    assert!(!grid.is_row_selected(RowId(1)));
    assert!(grid.is_row_selected(RowId(2)));

    grid.set_filter(Some((
        FilterId(2),
        FilterExpr::Not(Box::new(FilterExpr::Not(Box::new(FilterExpr::Custom {
            id: CustomFilterId(1),
            field: None,
        })))),
    )));
    grid.prepare(&source, &mut effects).unwrap();
    select_all(&mut grid, &mut effects);
    let epoch = grid.epochs().query_epoch;
    source.semantic_revision += 1;
    grid.prepare(&source, &mut effects).unwrap();
    assert!(grid.epochs().query_epoch > epoch);
    assert!(grid.interaction().selection.all_matching.is_none());
}

#[test]
fn duplicate_dag_occurrences_preserve_select_all_and_exclusions() {
    let topology = Topology::new(
        true,
        Count::Exact(2),
        vec![
            node(0, 10, 1, None),
            node(1, 20, 2, None),
            node(0, 30, 3, Some(10)),
        ],
    );
    let mut next_topology = topology.clone();
    next_topology.nodes.push(node(0, 31, 3, Some(20)));
    next_topology.revision += 1;
    let mut source = FixtureSource::local(vec![vec![CellValue::Bool(true)]; 3]);
    source.topology = Some(&topology);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    grid.set_filter(Some((FilterId(1), equals(GROUP, CellValue::Bool(true)))));
    assert_eq!(
        grid.prepare(&source, &mut effects)
            .unwrap()
            .direct_matches()
            .unwrap()
            .len(),
        3
    );
    select_all(&mut grid, &mut effects);
    assert!(grid.toggle_row_selection(RowId(3)));
    let epoch = grid.epochs().query_epoch;
    source.topology = Some(&next_topology);
    source.revision += 1;
    assert_eq!(
        grid.prepare(&source, &mut effects)
            .unwrap()
            .direct_matches()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(grid.epochs().query_epoch, epoch);
    assert!(grid.is_row_selected(RowId(1)));
    assert!(!grid.is_row_selected(RowId(3)));
    source.rows[2].1[0] = CellValue::Bool(false);
    source.revision += 1;
    grid.prepare(&source, &mut effects).unwrap();
    assert!(grid.epochs().query_epoch > epoch);
    assert!(grid.interaction().selection.all_matching.is_none());
}

fn assert_incomplete_analytics(
    grid: &GridEngine,
    source: &dyn DataSource,
    group: gridloom_core::GroupId,
) {
    let requests = [(GROUP, Aggregation::CountRows)];
    assert_eq!(
        grid.group_aggregates(source, group, &requests),
        Err(PlanError::IncompleteData)
    );
    assert_eq!(
        grid.footer_aggregates(source, &requests),
        Err(PlanError::IncompleteData)
    );
    assert_eq!(
        grid.column_facets(source, GROUP),
        Err(PlanError::IncompleteData)
    );
}

#[test]
fn analytics_reject_unknown_committed_filter_results_in_flat_and_tree_views() {
    let topology = Topology::new(
        true,
        Count::Exact(2),
        vec![node(0, 10, 1, None), node(1, 20, 2, None)],
    );
    for tree in [None, Some(&topology)] {
        let mut source = FixtureSource::local(vec![vec![CellValue::Bool(true)]; 2]);
        source.topology = tree;
        let mut grid = engine(20);
        grid.set_group_by(vec![GROUP]).unwrap();
        grid.set_filter(Some((
            FilterId(1),
            FilterExpr::Custom {
                id: CustomFilterId(2),
                field: None,
            },
        )));
        let view = grid.prepare(&source, &mut EffectQueue::new(4)).unwrap();
        assert_eq!(view.direct_matches().unwrap().len(), 1);
        assert_incomplete_analytics(&grid, &source, group_at(&grid, 0));
    }
}

#[test]
fn facets_reject_unknown_exposed_by_removing_the_target_conjunct() {
    let source = FixtureSource::local(vec![vec![CellValue::Bool(true)]; 2]);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    let unknown = FilterExpr::Custom {
        id: CustomFilterId(2),
        field: None,
    };
    let excluded = equals(GROUP, CellValue::Bool(false));
    let false_for_second = FilterExpr::Custom {
        id: CustomFilterId(1),
        field: Some(MATCH),
    };
    grid.set_filter(Some((
        FilterId(1),
        FilterExpr::And(vec![unknown.clone(), excluded.clone()]),
    )));
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(
        grid.footer_aggregates(&source, &[(GROUP, Aggregation::CountRows)])
            .unwrap(),
        [OwnedValue::UInt(0)]
    );
    assert_eq!(
        grid.column_facets(&source, GROUP),
        Err(PlanError::IncompleteData)
    );
    grid.set_filter(Some((
        FilterId(2),
        FilterExpr::And(vec![unknown, excluded, false_for_second]),
    )));
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(
        grid.column_facets(&source, GROUP).unwrap().unique_counts,
        [(
            gridloom_core::TypedValueKey::Bool(true),
            OwnedValue::Bool(true),
            1
        )]
    );
}

#[test]
fn analytics_require_live_coverage_and_topology_even_with_a_valid_lease() {
    let topology = Topology::new(true, Count::Exact(1), vec![node(0, 10, 1, None)]);
    let mut incomplete = topology.clone();
    incomplete.complete = false;
    let mut source = FixtureSource::local([vec![CellValue::Int(1)]]);
    source.topology = Some(&topology);
    let mut grid = engine(20);
    let mut effects = EffectQueue::new(4);
    grid.set_group_by(vec![GROUP]).unwrap();
    grid.prepare(&source, &mut effects).unwrap();
    let group = group_at(&grid, 0);
    assert_eq!(
        grid.group_aggregates(&source, group, &[(GROUP, Aggregation::CountRows)])
            .unwrap(),
        [OwnedValue::UInt(1)]
    );
    source.caps.coverage = DataCoverage::Windowed;
    assert_eq!(grid.prepared().unwrap().validate_lease(&source), Ok(()));
    assert_incomplete_analytics(&grid, &source, group);
    source.caps.coverage = DataCoverage::Complete;
    source.topology = Some(&incomplete);
    assert_eq!(grid.prepared().unwrap().validate_lease(&source), Ok(()));
    assert_incomplete_analytics(&grid, &source, group);
}

#[test]
fn mixed_sum_cancels_exact_integer_and_float_parts_without_losing_low_bits() {
    use CellValue::{Float, Int, UInt};
    let source = FixtureSource::local([
        vec![
            UInt(9_007_199_254_740_993),
            UInt(9_007_199_254_740_993),
            Int(-9_007_199_254_740_993),
        ],
        vec![
            Int(-9_007_199_254_740_992),
            Float(-9_007_199_254_740_992.0),
            Float(9_007_199_254_740_992.0),
        ],
        vec![Float(0.0); 3],
    ]);
    let mut grid = engine(20);
    grid.prepare(&source, &mut EffectQueue::new(4)).unwrap();
    assert_eq!(
        grid.footer_aggregates(
            &source,
            &[
                (GROUP, Aggregation::Sum),
                (super::SUBGROUP, Aggregation::Sum),
                (AMOUNT, Aggregation::Sum)
            ]
        )
        .unwrap(),
        [
            OwnedValue::Float(1.0),
            OwnedValue::Float(1.0),
            OwnedValue::Float(-1.0)
        ]
    );
}

#[test]
fn group_budget_is_reclaimed_after_all_ways_to_restore_the_default_expansion() {
    for method in 0..3 {
        let mut source = FixtureSource::local([vec![CellValue::Text("A")]]);
        let mut grid = engine(20);
        grid.set_group_budget(1);
        grid.set_group_by(vec![GROUP]).unwrap();
        let mut effects = EffectQueue::new(4);
        grid.prepare(&source, &mut effects).unwrap();
        let first = group_at(&grid, 0);
        assert!(grid.set_group_expanded(first, false));
        assert_eq!(grid.prepare(&source, &mut effects).unwrap().row_count(), 1);
        source.rows[0].1[0] = CellValue::Text("B");
        source.revision += 1;
        assert_eq!(
            grid.prepare(&source, &mut effects).unwrap_err(),
            GridError::Plan(PlanError::GroupBudgetExceeded)
        );
        match method {
            0 => assert!(grid.set_group_expanded(first, true)),
            1 => assert!(grid.clear_group_expansion_override(first)),
            _ => assert!(grid.clear_group_expansion_overrides()),
        }
        assert!(grid.group_expansion().is_expanded(first));
        assert_eq!(grid.prepare(&source, &mut effects).unwrap().row_count(), 2);
        assert_ne!(group_at(&grid, 0), first);
        assert!(grid.group_path(first).is_none());
    }
}

#[test]
fn measurement_cap_applies_before_and_after_bind_and_resets_evicted_axis_heights() {
    let mut source = FixtureSource::local(vec![vec![CellValue::Int(1)]; 4]);
    let mut grid = engine(20).with_max_measured_entries(Some(2));
    let key = |source, row| measurement_key(source, MeasureTarget::Data(OccurrenceId(row)));
    let first = key(source.source, 1);
    let second = key(source.source, 2);
    assert!(grid.register_measurement_key(first));
    assert!(grid.register_measurement_key(second));
    assert!(!grid.register_measurement_key(key(source.source, 3)));
    assert!(
        grid.record_row_measurement(first, 30, true)
            .unwrap()
            .is_some()
    );
    assert!(
        grid.record_row_measurement(second, 40, true)
            .unwrap()
            .is_some()
    );
    let mut effects = EffectQueue::new(4);
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(grid.row_axis().height_at(0), Some(30));
    assert_eq!(grid.row_axis().height_at(1), Some(40));
    assert!(!grid.register_measurement_key(key(source.source, 3)));
    grid.set_max_measured_entries(Some(1));
    assert_eq!(grid.record_row_measurement(second, 50, true).unwrap(), None);
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(grid.row_axis().height_at(0), Some(30));
    assert_eq!(grid.row_axis().height_at(1), Some(20));
    source.source = SourceId(2);
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(grid.row_axis().height_at(0), Some(20));
    assert!(grid.register_measurement_key(key(source.source, 1)));
    assert!(!grid.register_measurement_key(key(source.source, 2)));
}

#[test]
fn evicted_groups_release_measurement_registrations_and_height_overrides() {
    let mut source = FixtureSource::local([vec![CellValue::Text("A")]]);
    let mut grid = engine(20).with_max_measured_entries(Some(1));
    grid.set_group_budget(1);
    grid.set_group_by(vec![GROUP]).unwrap();
    let mut effects = EffectQueue::new(4);
    grid.prepare(&source, &mut effects).unwrap();
    let old_group = group_at(&grid, 0);
    let key = |id| measurement_key(SourceId(1), MeasureTarget::Group(id));
    let old_key = key(old_group);
    assert!(grid.register_measurement_key(old_key));
    assert!(
        grid.record_row_measurement(old_key, 30, true)
            .unwrap()
            .is_some()
    );
    grid.set_row_height_override(old_key.target, 40).unwrap();
    assert_eq!(grid.row_axis().height_at(0), Some(40));
    source.rows[0].1[0] = CellValue::Text("B");
    source.revision += 1;
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(
        grid.record_row_measurement(old_key, 35, true).unwrap(),
        None
    );
    assert!(!grid.register_measurement_key(old_key));
    assert_eq!(grid.row_axis().height_at(0), Some(20));
    assert!(grid.register_measurement_key(key(group_at(&grid, 0))));
}
