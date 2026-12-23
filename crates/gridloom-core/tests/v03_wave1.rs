use gridloom_core::*;
use std::cell::Cell;

struct Source {
    id: SourceId,
    rev: u64,
    snapshot: u64,
    checks: Cell<usize>,
    caps: SourceCapabilities,
    count: Count,
    rows: Vec<Vec<CellValue<'static>>>,
    tree: bool,
}
impl Source {
    fn new(n: usize) -> Self {
        Self {
            id: SourceId(1),
            rev: 1,
            snapshot: 1,
            checks: Cell::new(0),
            caps: SourceCapabilities::local_complete(),
            count: Count::Exact(n as u64),
            tree: false,
            rows: (0..n)
                .map(|i| {
                    vec![
                        CellValue::Int((i / 4) as i64),
                        CellValue::Int((i / 2 % 2) as i64),
                        CellValue::UInt(i as u64),
                    ]
                })
                .collect(),
        }
    }
    fn tree() -> Self {
        Self {
            tree: true,
            ..Self::new(2)
        }
    }
}
impl DataSource for Source {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        self.checks.set(self.checks.get() + 1);
        self.rev
    }
    fn snapshot_revision(&self) -> u64 {
        self.snapshot
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.caps
    }
    fn count(&self) -> Count {
        self.count
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < self.rows.len() as u64 {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0.checked_sub(1).filter(|&i| i < self.rows.len() as u64)
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.locate_row(row)
            .map_or(Read::Missing, |_| Read::Value(RecordVersion(1)))
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.locate_row(row)
            .and_then(|i| self.rows[i as usize].get(field.0 as usize).copied())
            .map_or(Read::Missing, Read::Value)
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        self.tree.then_some(self)
    }
}
impl TreeTopologySource for Source {
    fn topology_revision(&self) -> u64 {
        1
    }
    fn occurrence_count(&self) -> Count {
        self.count
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.node(OccurrenceId(u64::from(slot) + 1))
    }
    fn root_count(&self) -> Count {
        if self.is_complete() {
            Count::Exact(1)
        } else {
            Count::LowerBound(1)
        }
    }
    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        if index == 0 {
            self.occurrence_at(0)
        } else {
            Read::Missing
        }
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(u64::from(parent.0 == 1))
    }
    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        if parent.0 == 1 && index == 0 {
            self.occurrence_at(1)
        } else {
            Read::Missing
        }
    }
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        if !(1..=2).contains(&occurrence.0) {
            return Read::Missing;
        }
        Read::Value(TreeNodeMeta {
            occurrence,
            row: RowId(occurrence.0),
            parent: (occurrence.0 == 2).then_some(OccurrenceId(1)),
            sibling_rank: 0,
            has_children: occurrence.0 == 1,
            child_coverage: SubtreeCoverage::Complete,
        })
    }
    fn is_complete(&self) -> bool {
        self.caps.coverage == DataCoverage::Complete
    }
}
fn column(id: u32) -> ColumnDef {
    ColumnDef {
        id: ColId(id),
        field: FieldId(id),
        width: WidthPolicy::Fixed(100),
        min_subpx: 1,
        max_subpx: 100_000,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: if id == 0 {
            ColumnFlags::HEIGHT_DRIVING
        } else {
            ColumnFlags::NONE
        },
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }
}
fn grid() -> GridEngine {
    let mut g = GridEngine::new(vec![column(0), column(1)], 20).unwrap();
    g.set_viewport(Viewport {
        width_subpx: 500,
        height_subpx: 100,
        header_row_height_subpx: 0,
        overscan_rows: 0,
        ..Viewport::default()
    })
    .unwrap();
    g
}
fn prepare<'a>(g: &'a mut GridEngine, s: &Source) -> &'a PreparedView {
    g.prepare(s, &mut EffectQueue::new(16)).unwrap()
}
fn key(i: u64) -> MeasurementKey {
    MeasurementKey {
        source: SourceId(1),
        target: OccurrenceId(i).into(),
        content_rev: 1,
        width_sig: i,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    }
}
fn update(i: u64, h: u32) -> RowMeasurementUpdate {
    RowMeasurementUpdate {
        key: key(i),
        height_subpx: h,
        reported: true,
        register_if_needed: true,
    }
}
fn data(i: u64) -> DisplayKey {
    DisplayKey::Data(OccurrenceId(i))
}
fn pin(i: u64) -> PinnedRowSpec {
    PinnedRowSpec::Data(OccurrenceId(i))
}

#[test]
fn batch_validates_once_and_restores_anchor_across_all_bands() {
    let mut s = Source::new(20);
    let mut g = grid().with_max_measured_entries(Some(6));
    g.set_pinned_top_rows([pin(1)]);
    g.set_pinned_bottom_rows([pin(20)]);
    prepare(&mut g, &s);
    g.scroll_to(SubPx::ZERO, SubPx(65), AnchorMode::Anchor);
    let before = g.current_token();
    s.checks.set(0);
    let unregistered = RowMeasurementUpdate {
        register_if_needed: false,
        ..update(7, 99)
    };
    let estimate = RowMeasurementUpdate {
        reported: false,
        ..update(2, 55)
    };
    let result = g
        .record_row_measurements_with_source(
            &s,
            &[
                update(1, 25),
                update(2, 30),
                estimate,
                update(20, 27),
                update(100, 33),
                unregistered,
                update(6, 0),
            ],
        )
        .unwrap();
    assert_eq!(s.checks.get(), 1);
    assert_eq!(
        result,
        MeasurementBatchResult {
            applied: 4,
            pending_unlocated: 1,
            rejected: 2,
            effective_changed: true
        }
    );
    assert_eq!(g.current_token().frame_id, before.frame_id + 1);
    assert_eq!(g.row_axis().height_at(0), Some(30));
    assert_eq!(g.viewport().scroll_y, SubPx(75));
    assert_eq!(g.vertical_layout().clip(VerticalBand::PinnedTop), (0, 25));
    assert_eq!(
        g.vertical_layout().clip(VerticalBand::PinnedBottom),
        (73, 100)
    );
    s.rev += 1;
    let before = g.current_token();
    assert_eq!(
        g.record_row_measurements_with_source(&s, &[update(2, 31)]),
        Err(GridError::Plan(PlanError::StaleFrameToken))
    );
    assert!(g.reconcile_measurement_identities(&s).is_err());
    assert!(g.clear_row_measurements_with_source(&s).is_err());
    assert_eq!(g.current_token(), before);
    prepare(&mut g, &s);
    assert_eq!(g.reconcile_measurement_identities(&s), Ok(1));
    assert_eq!(g.clear_row_measurements(), Ok(3));
    assert_eq!(g.viewport().scroll_y, SubPx(65));
    assert_eq!(
        g.vertical_layout().clip(VerticalBand::PinnedBottom),
        (80, 100)
    );
    assert_eq!(g.max_measured_entries(), Some(6));
    assert_eq!(g.row_axis().height_at(0), Some(20));
    assert_eq!(g.record_row_measurement(key(2), 99, true), Ok(None));
}
#[test]
fn prebind_retention_and_override_precedence() {
    let s = Source::new(6);
    let mut g = grid().with_max_measured_entries(Some(3));
    let r = g
        .record_row_measurements(&[update(1, 30), update(2, 40), update(3, 50), update(4, 60)])
        .unwrap();
    assert_eq!((r.rejected, r.pending_unlocated), (1, 3));
    assert_eq!(g.retain_row_measurements(|_, k| k.width_sig < 3), Ok(1));
    g.set_row_height_override(OccurrenceId(1), 80).unwrap();
    g.set_row_height_override(OccurrenceId(2), 90).unwrap();
    assert_eq!(
        g.retain_row_height_overrides_with_source(&s, |t| t == key(1).target),
        Ok(1)
    );
    prepare(&mut g, &s);
    assert_eq!(g.row_height_override(OccurrenceId(1)), Some(80));
    assert_eq!(g.row_height_override(OccurrenceId(2)), None);
    assert_eq!(g.row_axis().height_at(1), Some(40));
    assert_eq!(
        g.invalidate_row_measurements_except_width_sig_with_source(&s, 1),
        Ok(1)
    );
    assert_eq!(g.row_axis().height_at(1), Some(20));
    assert_eq!(g.retain_row_height_overrides(|_| false), Ok(1));
    assert_eq!(g.row_axis().height_at(0), Some(30));
    assert_eq!(g.invalidate_row_measurements_except_width_sig(9), Ok(1));
    assert_eq!(g.row_axis().height_at(0), Some(20));
    g.set_row_height_override_with_source(&s, OccurrenceId(1), 80)
        .unwrap();
    assert_eq!(g.clear_row_height_overrides(), Ok(1));
    g.set_row_height_override_with_source(&s, OccurrenceId(2), 80)
        .unwrap();
    assert_eq!(g.clear_row_height_overrides_with_source(&s), Ok(1));
    assert_eq!(g.row_axis().total_extent(), SubPx(120));
    assert_eq!(g.max_measured_entries(), Some(3));
}
#[test]
fn replacing_keys_is_generation_checked_and_policy_controls_fallback() {
    let source = Source::new(10);
    let mut engine = grid();
    prepare(&mut engine, &source);
    let key_v1 = key(1);
    let key_v2 = MeasurementKey {
        request_gen: 2,
        ..key_v1
    };
    let key_v3 = MeasurementKey {
        request_gen: 3,
        ..key_v1
    };
    let key_v4 = MeasurementKey {
        request_gen: 4,
        ..key_v1
    };
    let revert = StaleHeightPolicy::RevertToFallback;
    assert_eq!(
        engine.register_measurement_key_with_source(&source, key_v1, revert),
        Ok(MeasurementRegistration::Registered)
    );
    assert_eq!(
        engine.register_measurement_key_with_source(&source, key_v1, revert),
        Ok(MeasurementRegistration::Unchanged)
    );
    engine
        .record_row_measurement_with_source(&source, key_v1, 45, true)
        .unwrap();
    assert_eq!(
        engine.register_measurement_key_with_source(
            &source,
            key_v2,
            StaleHeightPolicy::KeepUntilMeasured
        ),
        Ok(MeasurementRegistration::Invalidated)
    );
    assert_eq!(engine.row_axis().height_at(0), Some(45));
    assert_eq!(
        engine.set_default_row_height_with_source(&source, 20),
        Ok(true)
    );
    assert_eq!(engine.row_axis().height_at(0), Some(20));
    engine
        .record_row_measurement_with_source(&source, key_v2, 46, true)
        .unwrap();
    let frame = engine.current_token().frame_id;
    assert_eq!(
        engine.register_measurement_key_with_source(&source, key_v3, revert),
        Ok(MeasurementRegistration::Invalidated)
    );
    assert_eq!(engine.current_token().frame_id, frame + 1);
    assert_eq!(engine.row_axis().height_at(0), Some(20));
    assert_eq!(
        engine.register_measurement_key_with_source(&source, key_v2, revert),
        Ok(MeasurementRegistration::Rejected)
    );
    engine
        .record_row_measurement_with_source(&source, key_v3, 47, true)
        .unwrap();
    assert!(engine.register_measurement_key(key_v4));
    assert_eq!(engine.row_axis().height_at(0), Some(47));
    assert_eq!(
        engine.set_default_row_height_with_source(&source, 20),
        Ok(true)
    );
    assert_eq!(engine.row_axis().height_at(0), Some(20));
}
#[test]
fn height_driving_invalidation_tracks_only_solved_visible_widths() {
    let s = Source::new(5);
    let mut g = grid()
        .with_max_measured_entries(Some(1))
        .with_auto_invalidate_height_driving(true);
    prepare(&mut g, &s);
    assert!(g.auto_invalidate_height_driving());
    let sig = g.height_driving_width_signature();
    g.record_row_measurements_with_source(&s, &[update(1, 45)])
        .unwrap();
    g.set_column_width(ColId(1), 120).unwrap();
    assert_eq!(g.height_driving_width_signature(), sig);
    assert_eq!(g.row_axis().height_at(0), Some(45));
    g.set_column_width(ColId(0), 150).unwrap();
    assert_ne!(g.height_driving_width_signature(), sig);
    assert_eq!(g.row_axis().height_at(0), Some(20));
    for i in 0..3 {
        g.record_row_measurements_with_source(&s, &[update(1, 55)])
            .unwrap();
        match i {
            0 => g.set_column_visible(ColId(0), false).unwrap(),
            1 => g
                .set_columns(vec![ColumnDef {
                    width: WidthPolicy::Flex { weight: 1 },
                    ..column(0)
                }])
                .unwrap(),
            _ => g
                .set_viewport(Viewport {
                    width_subpx: 800,
                    ..g.viewport()
                })
                .unwrap(),
        }
        assert_eq!(g.row_axis().height_at(0), Some(20));
        assert_eq!(g.clear_row_measurements_with_source(&s), Ok(0));
        assert_eq!(g.max_measured_entries(), Some(1));
    }
    g.set_auto_invalidate_height_driving(false);
    g.record_row_measurements_with_source(&s, &[update(1, 45)])
        .unwrap();
    g.set_column_visible(ColId(0), false).unwrap();
    assert_eq!(g.clear_row_measurements_with_source(&s), Ok(1));
}
#[test]
fn overflowing_body_rolls_back_pin_cache_and_axis() {
    let mut s = Source::new(2);
    s.count = Count::Exact(u64::MAX / 20 + 1);
    s.caps = SourceCapabilities::remote_paged();
    let mut g = grid();
    g.set_pinned_top_rows([pin(1)]);
    prepare(&mut g, &s);
    let before = g.current_token();
    assert_eq!(
        g.record_row_measurements_with_source(&s, &[update(1, 30), update(2, 60)]),
        Err(GridError::Overflow(OverflowError::TotalExtentOverflow))
    );
    assert_eq!(g.current_token(), before);
    assert_eq!(g.clear_row_measurements(), Ok(0));
    assert_eq!(g.vertical_layout().clip(VerticalBand::PinnedTop), (0, 20));
    assert_eq!(g.row_axis().height_at(0), Some(20));
}

fn remote_query() -> QuerySpec {
    QuerySpec {
        projection_mode: ProjectionMode::RemotePassthrough,
        sort: SortSpec {
            keys: vec![SortKeySpec {
                field: FieldId(0),
                compare_id: 42,
                ..SortKeySpec::default()
            }],
        },
        filter: Some((
            FilterId(3),
            FilterExpr::Custom {
                id: CustomFilterId(7),
                field: None,
            },
        )),
        group_by: vec![FieldId(0)],
        ..QuerySpec::default()
    }
}
#[test]
fn passthrough_preserves_metadata_anchors_and_tree_order_without_hooks() {
    let s = Source::new(20);
    let mut g = grid().with_projection_mode(ProjectionMode::RemotePassthrough);
    prepare(&mut g, &s);
    g.scroll_to(SubPx::ZERO, SubPx(83), AnchorMode::Anchor);
    let query = remote_query();
    g.set_query(query.clone()).unwrap();
    let view = prepare(&mut g, &s);
    assert_eq!(view.query(), &query);
    assert!(view.is_identity_flat());
    assert_eq!(view.data_row_count(), 20);
    let plan = view.plan();
    assert_eq!(
        [plan.sort, plan.filter, plan.grouping],
        [StageExecutor::Remote; 3]
    );
    assert_eq!(
        view.locate_display_key_with_source(&s, data(5)),
        Ok(Some(ViewRank(4)))
    );
    assert_eq!(g.viewport().scroll_y, SubPx(83));
    g.set_seek_ordinal(Some(4));
    assert_eq!(prepare(&mut g, &s).plan().seek, StageExecutor::Local);
    g.set_seek_ordinal(None);
    assert_eq!(
        g.set_query(QuerySpec {
            group_by: vec![FieldId(0); MAX_GROUP_DEPTH + 1],
            ..query.clone()
        }),
        Err(PlanError::GroupDepthLimit)
    );
    assert_eq!(g.query(), &query);
    g.set_projection_mode(ProjectionMode::Local);
    assert_eq!(g.projection_mode(), ProjectionMode::Local);
    assert!(matches!(
        g.prepare(&s, &mut EffectQueue::new(8)),
        Err(GridError::Plan(PlanError::UnsupportedComparator(42)))
    ));
    g.set_projection_mode(ProjectionMode::RemotePassthrough);
    g.set_tree_expand_depth(ExpandDepth::All);
    let mut tree = Source::tree();
    tree.id = SourceId(2);
    let view = prepare(&mut g, &tree);
    assert!(view.is_tree());
    assert_eq!(view.display_key_at(ViewRank(1)), Some(data(2)));
    assert_eq!(view.data_row_count(), 2);
    tree.caps = SourceCapabilities::remote_paged();
    tree.rev += 1;
    let view = prepare(&mut g, &tree);
    assert_eq!(view.plan().tree, StageExecutor::Remote);
    assert_eq!(view.next_page_hint(), Some((PageRoute::TreeRoots, 1)));
    assert_eq!(view.data_row_count(), 2);
    assert_eq!(view.nth_data_rank(1), Some(ViewRank(1)));
    assert_eq!(view.nth_data_rank(2), None);
}
#[test]
fn remote_grouping_and_flat_tail_never_materialize_local_groups() {
    let mut s = Source::new(4);
    s.caps = SourceCapabilities::remote_paged();
    s.caps.remote_grouping = true;
    let mut g = grid().with_flat_tail_policy(FlatTailPolicy::Placeholder);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    for count in [Count::Unknown, Count::LowerBound(3), Count::Exact(4)] {
        s.rev += 1;
        s.count = count;
        let n = count.known_floor();
        let v = prepare(&mut g, &s);
        assert!(v.is_identity_flat());
        assert_eq!(v.plan().grouping, StageExecutor::Remote);
        assert_eq!(v.data_row_count(), n);
        assert_eq!(
            v.next_page_hint(),
            count.exact().is_none().then_some((PageRoute::Flat, n))
        );
        assert_eq!(v.nth_data_rank(n), None);
        assert_eq!(v.row_count(), n + u64::from(count.exact().is_none()));
        if count.exact().is_none() {
            let gap = DisplayKey::Gap {
                source: s.id,
                paging_epoch: v.paging_epoch(),
                route: PageRoute::Flat,
                ordinal: n,
            };
            assert_eq!(v.row_info(ViewRank(n), Some(&s)).unwrap().key, gap);
            assert_eq!(v.locate_display_key(gap), Some(ViewRank(n)));
        }
    }
    g.set_flat_tail_policy(FlatTailPolicy::Hidden);
    s.count = Count::Unknown;
    s.rev += 1;
    assert_eq!(g.flat_tail_policy(), FlatTailPolicy::Hidden);
    assert_eq!(prepare(&mut g, &s).row_count(), 0);
}
#[test]
fn request_identity_budget_and_sibling_backfill() {
    let mut g = grid();
    let mut s = Source::new(5);
    s.caps = SourceCapabilities::remote_paged();
    s.snapshot = 9;
    g.set_page_request_budget(2);
    let epoch = prepare(&mut g, &s).paging_epoch();
    let a = PageKey {
        source: s.id,
        paging_epoch: epoch,
        snapshot_rev: s.snapshot,
        route: PageRoute::Flat,
        projection_hash: 0,
        start: 0,
        limit: 2,
        request_id: RequestId(1),
    };
    let b = PageKey {
        start: 2,
        request_id: RequestId(2),
        ..a
    };
    let retry = PageKey {
        request_id: RequestId(3),
        ..a
    };
    let tracker = g.page_tracker_mut();
    tracker.register(a).unwrap();
    tracker.register(b).unwrap();
    tracker.register(retry).unwrap();
    assert!(!tracker.cancel(a));
    assert_eq!(tracker.remaining(), 0);
    assert_eq!(
        tracker.iter_pending().copied().collect::<Vec<_>>(),
        [retry, b]
    );
    assert!(tracker.accept(retry, s.id, epoch, s.snapshot));
    s.rev += 1;
    assert_eq!(prepare(&mut g, &s).paging_epoch(), epoch);
    assert_eq!(g.page_tracker().pending(PageRoute::Flat, 2), Some(&b));
    g.set_page_request_budget(0);
    assert!(g.page_tracker_mut().register(a).is_err());
    assert_eq!(g.page_tracker().remaining(), 0);
    assert!(g.page_tracker_mut().cancel(b));
    g.set_page_request_budget(3);
    g.page_tracker_mut().register(a).unwrap();
    g.page_tracker_mut().register(b).unwrap();
    assert_eq!(g.page_tracker_mut().retain(|k| k.start == 2), 1);
    s.snapshot += 1;
    prepare(&mut g, &s);
    assert!(g.page_tracker().is_empty());
    s.id = SourceId(2);
    prepare(&mut g, &s);
    assert_eq!(g.page_tracker().capacity(), 3);
}
fn assert_data_order(view: &PreparedView, source: &Source) {
    let expected: Vec<_> = (0..view.row_count())
        .map(ViewRank)
        .filter(|&rank| view.row_info(rank, Some(source)).unwrap().key.is_writable())
        .collect();
    assert_eq!(view.data_row_count(), expected.len() as u64);
    for (i, rank) in expected.into_iter().enumerate() {
        assert_eq!(view.nth_data_rank(i as u64), Some(rank));
    }
    assert_eq!(view.nth_data_rank(view.data_row_count()), None);
}
#[test]
fn grouped_paths_apply_on_first_successful_prepare_and_rank_across_nested_headers() {
    let s = Source::new(12);
    let mut g = grid();
    g.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
    let path = vec![
        (FieldId(0), GroupValue::Int(0)),
        (FieldId(1), GroupValue::Int(1)),
    ];
    g.set_group_expansion_paths([(path.clone(), false)]);
    g.set_group_budget(1);
    assert!(g.prepare(&s, &mut EffectQueue::new(4)).is_err());
    g.set_group_budget(12);
    g.set_pinned_top_rows([PinnedRowSpec::Summary(SummaryId(4)), pin(6)]);
    g.set_pinned_bottom_rows([pin(1), PinnedRowSpec::Summary(SummaryId(5))]);
    let view = prepare(&mut g, &s);
    assert_eq!(view.data_row_count(), 10);
    assert_data_order(view, &s);
    let id = g.find_group_by_path(&path).unwrap();
    assert_eq!(g.collapsed_group_paths(), core::slice::from_ref(&path));
    assert!(g.set_group_pinned(id, true));
    assert_eq!(g.pinned_group_ids(), [id]);
    assert_eq!(
        g.group_cache_stats(),
        GroupCacheStats {
            active: 9,
            pinned: 1,
            collapsed: 1,
            retained: 9,
            budget: 12
        }
    );
    assert_eq!(g.clear_group_pins(), 1);
    assert!(g.begin_selection_range(1, 0, false));
    let epoch = g.epochs().view_epoch;
    g.set_group_budget(13);
    g.set_remote_tree_budgets(RemoteTreeBudgets {
        max_segments: 50,
        max_depth: 3,
    });
    prepare(&mut g, &s);
    assert_eq!(g.epochs().view_epoch, epoch);
    assert!(g.interaction().selection.ranges.current.is_some());
    g.set_group_expansion_paths([(path, true)]);
    let view = prepare(&mut g, &s);
    assert_eq!(view.data_row_count(), 12);
    assert_data_order(view, &s);
    assert!(g.set_group_expanded(id, false));
    assert_eq!(g.retain_group_expansion_overrides(|_| false), 1);
    assert!(!g.clear_group_expansion_overrides());
    assert!(g.set_group_expanded(id, false));
    assert!(g.clear_group_expansion_override(id));
}
#[test]
fn tree_toggle_uses_default_after_clear_and_depth_preserves_intent() {
    let mut s = Source::tree();
    let mut g = grid();
    let root = OccurrenceId(1);
    g.set_expanded(root, true);
    assert_eq!(prepare(&mut g, &s).data_row_count(), 2);
    let epoch = g.epochs().view_epoch;
    g.set_expanded(root, true);
    g.set_tree_expand_depth(ExpandDepth::None);
    assert_eq!(prepare(&mut g, &s).view_epoch(), epoch);
    assert!(g.clear_tree_expansion_override(root));
    g.toggle_expand(root);
    assert_eq!(prepare(&mut g, &s).data_row_count(), 2);
    assert_eq!(g.tree_expansion().current_override(root), Some(true));
    g.set_expanded(root, false);
    g.set_tree_expand_depth(ExpandDepth::All);
    assert_eq!(g.tree_expand_depth(), ExpandDepth::All);
    assert_eq!(prepare(&mut g, &s).row_count(), 1);
    assert_eq!(g.retain_tree_expansion_overrides(|_| false), 1);
    assert_data_order(prepare(&mut g, &s), &s);
    g.set_expanded(root, false);
    assert!(g.clear_tree_expansion_overrides());
    assert!(!g.clear_tree_expansion_overrides());
    g.set_expanded(root, true);
    g.reset_tree_expansion(ExpandDepth::None);
    assert_eq!(prepare(&mut g, &s).row_count(), 1);
    g.record_row_measurements(&[update(2, 40), update(3, 50)])
        .unwrap();
    assert_eq!(g.reconcile_measurement_identities(&s), Ok(1));
    let mut staged = TreeExpansionState::default();
    staged.set_expanded(root, true);
    s.id = SourceId(2);
    g.set_tree_expansion_for_source(s.id, staged);
    assert_eq!(prepare(&mut g, &s).row_count(), 2);
    assert_eq!(g.row_axis().height_at(1), Some(20));
}

fn residents(g: &GridEngine) -> Vec<ViewRank> {
    let mut buffers = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    g.project_into(&mut buffers)
        .unwrap()
        .rows
        .iter()
        .filter(|r| r.pinned_resident)
        .map(|r| r.rank)
        .collect()
}
#[test]
fn only_summaries_cross_sources_and_staged_pins_survive_a_failed_switch() {
    let mut s = Source::new(30);
    let mut g = grid();
    let summary = PinnedRowSpec::Summary(SummaryId(9));
    g.set_pinned_top_rows([pin(6), summary]);
    g.set_pinned_bottom_rows([pin(8)]);
    g.set_resident_keys([data(29)]);
    let v = prepare(&mut g, &s);
    assert_data_order(v, &s);
    assert_eq!(v.source_ordinal_at(ViewRank(7)), Some(6));
    assert_eq!(
        v.locate_display_key_with_source(&s, data(6)),
        Ok(Some(ViewRank(0)))
    );
    assert_eq!(residents(&g), [ViewRank(28)]);
    g.set_resident_keys_with_source(&s, [data(30)]).unwrap();
    assert_eq!(residents(&g), [ViewRank(29)]);
    s.id = SourceId(2);
    assert!(
        g.prepared()
            .unwrap()
            .locate_display_key_with_source(&s, data(6))
            .is_err()
    );
    let v = prepare(&mut g, &s);
    assert_eq!(v.row_count(), 31);
    assert_eq!(v.pinned_rows(VerticalBand::PinnedTop).len(), 1);
    assert_eq!(
        v.display_key_at(ViewRank(0)),
        Some(DisplayKey::Summary(SummaryId(9)))
    );
    assert_eq!(v.pinned_rows(VerticalBand::PinnedBottom), []);
    assert_eq!(residents(&g), []);
    s.id = SourceId(3);
    g.set_pinned_rows_for_source(s.id, VerticalBand::PinnedBottom, [pin(7)]);
    g.set_resident_keys_for_source(s.id, [data(30)]);
    g.set_group_by(vec![FieldId(1)]).unwrap();
    g.set_group_budget(0);
    assert!(g.prepare(&s, &mut EffectQueue::new(4)).is_err());
    assert_eq!(g.current_token().source, SourceId(2));
    g.set_group_by(vec![]).unwrap();
    let v = prepare(&mut g, &s);
    assert_eq!(v.pinned_rows(VerticalBand::PinnedBottom)[0].key, data(7));
    assert_eq!(residents(&g), [ViewRank(29)]);
    prepare(&mut g, &s);
    assert_eq!(residents(&g), [ViewRank(29)]);
}
#[test]
fn typed_group_keys_separate_numeric_types_and_signed_zero() {
    let mut s = Source::new(5);
    for (row, value) in s.rows.iter_mut().zip([
        CellValue::Int(1),
        CellValue::UInt(1),
        CellValue::Float(1.0),
        CellValue::Float(-0.0),
        CellValue::Float(0.0),
    ]) {
        row[0] = value;
    }
    let mut g = grid().with_group_key_mode(GroupKeyMode::TypedExact);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    assert_eq!(prepare(&mut g, &s).row_count(), 10);
    assert_eq!(g.group_cache_stats().active, 5);
    for row in &s.rows {
        assert!(
            g.find_group_by_path(&[(FieldId(0), GroupValue::from_cell_typed_exact(row[0]))])
                .is_some()
        );
    }
    g.set_group_key_mode(GroupKeyMode::NumericCoalesce);
    assert_eq!(prepare(&mut g, &s).row_count(), 7);
    assert_eq!(g.group_cache_stats().active, 2);
}
#[test]
fn query_facets_and_contextual_final_sigma_work_before_reprepare() {
    let mut s = Source::new(3);
    s.rows[0][0] = CellValue::Text("ΟΣ");
    s.rows[1][0] = CellValue::Text("οσ");
    s.rows[2][0] = CellValue::Text("ος");
    let mut g = grid();
    prepare(&mut g, &s);
    let mut last = FilterId(0);
    for op in [
        FilterOp::EqualsUnicodeLowercase("ος".into()),
        FilterOp::ContainsUnicodeLowercase("ΟΣ".into()),
    ] {
        let id = g
            .set_filter_expr(Some(FilterExpr::Predicate {
                field: FieldId(0),
                op,
            }))
            .unwrap();
        assert!(id > last);
        last = id;
        assert_eq!(g.column_facets(&s, FieldId(2)), Err(PlanError::DirtyView));
        let facets = g
            .column_facets_for_query(&s, FieldId(2), FacetOrder::FirstSeen)
            .unwrap();
        assert_eq!(facets.unique_counts.len(), 2);
        assert_eq!(facets.unique_counts[1].1, OwnedValue::UInt(2));
        assert_eq!(prepare(&mut g, &s).data_row_count(), 2);
    }
    assert_eq!(g.set_filter_expr(None), None);
    assert_eq!(
        g.column_facets_for_query(&s, FieldId(2), FacetOrder::ByValue)
            .unwrap()
            .unique_counts
            .len(),
        3
    );
}
#[test]
fn exact_aggregates_share_membership_and_check_both_integer_limits() {
    let mut s = Source::new(2);
    let mut g = grid();
    g.set_group_by(vec![FieldId(0)]).unwrap();
    let large = 9_007_199_254_740_993_i64;
    s.rows[0] = vec![
        CellValue::Int(0),
        CellValue::Int(large),
        CellValue::UInt(u64::MAX),
        CellValue::Int(i64::MIN),
        CellValue::Float(0.5),
        CellValue::Null,
    ];
    s.rows[1] = vec![
        CellValue::Int(0),
        CellValue::Int(2),
        CellValue::UInt(1),
        CellValue::Int(-1),
        CellValue::Int(2),
        CellValue::Null,
    ];
    prepare(&mut g, &s);
    let id = g
        .find_group_by_path(&[(FieldId(0), GroupValue::Int(0))])
        .unwrap();
    g.set_group_expanded(id, false);
    prepare(&mut g, &s);
    let requests = [1, 2, 3, 4, 5].map(|field| (FieldId(field), Aggregation::SumExact));
    let expected = [
        AggregateValue::Int(large + 2),
        AggregateValue::Int128(i128::from(u64::MAX) + 1),
        AggregateValue::Int128(i128::from(i64::MIN) - 1),
        AggregateValue::Float(2.5),
        AggregateValue::Null,
    ];
    assert_eq!(
        g.group_aggregates_exact(&s, id, &requests).unwrap(),
        expected
    );
    assert_eq!(g.footer_aggregates_exact(&s, &requests).unwrap(), expected);
    assert_eq!(
        g.footer_aggregates(&s, &requests[1..2]),
        Err(PlanError::AggregateOverflow)
    );
    assert_eq!(
        g.group_aggregates(&s, id, &requests[2..3]),
        Err(PlanError::AggregateOverflow)
    );
    assert_eq!(
        g.group_aggregates(&s, id, &requests[..1]).unwrap(),
        [OwnedValue::Int(large + 2)]
    );
    assert_eq!(
        g.footer_aggregates(&s, &requests[3..]).unwrap(),
        [OwnedValue::Float(2.5), OwnedValue::Null]
    );
    s.rows[1][2] = CellValue::UInt(0);
    s.rev += 1;
    prepare(&mut g, &s);
    assert_eq!(
        g.footer_aggregates(&s, &requests[1..2]).unwrap(),
        [OwnedValue::UInt(u64::MAX)]
    );
}
