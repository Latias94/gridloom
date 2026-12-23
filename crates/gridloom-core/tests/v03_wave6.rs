//! Source intent, routing, and measurement transactions.
#![forbid(unsafe_code)]
use gridloom_core::*;
use std::sync::atomic::{AtomicUsize, Ordering};
const SOURCE: SourceId = SourceId(17);
const PX: u32 = SUBPX_PER_PX;
struct Rows {
    id: SourceId,
    count: u64,
    locates: AtomicUsize,
}
impl Default for Rows {
    fn default() -> Self {
        Self {
            id: SOURCE,
            count: 24,
            locates: AtomicUsize::new(0),
        }
    }
}
impl DataSource for Rows {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(self.count)
    }
    fn row_at(&self, i: u64) -> Read<RowId> {
        if i < self.count {
            Read::Value(RowId(i + 1))
        } else {
            Read::Missing
        }
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.locates.fetch_add(1, Ordering::Relaxed);
        row.0.checked_sub(1).filter(|&i| i < self.count)
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        Read::Value(RecordVersion(10))
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Text(match (row.0, field.0) {
            (1..=16, 0) => "Eng",
            (_, 0) => "Sales",
            (1..=8, _) => "Core",
            _ => "Other",
        }))
    }
}
fn prepare<'a>(g: &'a mut GridEngine, s: &Rows) -> &'a PreparedView {
    g.prepare(s, &mut EffectQueue::new(16)).unwrap()
}
fn column(i: u32) -> ColumnDef {
    ColumnDef {
        id: ColId(i),
        field: FieldId(i),
        width: WidthPolicy::Auto {
            fallback_subpx: 80 * PX,
        },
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

fn path(values: &[&str]) -> Vec<(FieldId, GroupValue)> {
    values
        .iter()
        .enumerate()
        .map(|(i, v)| (FieldId(i as u32), GroupValue::Text((*v).into())))
        .collect()
}
fn header(view: &PreparedView, index: u64) -> (GroupId, bool) {
    let row = view.row_info(ViewRank(index), None).unwrap();
    let DisplayKey::Group(id) = row.key else {
        panic!("expected group header")
    };
    (id, row.expanded)
}
fn only_eng() -> FilterExpr {
    FilterExpr::Predicate {
        field: FieldId(0),
        op: FilterOp::EqualsUnicodeLowercase("Eng".into()),
    }
}
macro_rules! check_paths {
    ($host:expr, $bind:expr) => {{
        let mut host = $host;
        let data = Rows::default();

        host.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
        host.set_group_expansion_paths([
            (path(&["Eng"]), false),
            (path(&["Eng", "Core"]), false),
            (path(&["Sales"]), false),
        ]);
        host.set_filter_expr(Some(only_eng()));
        let first = ($bind)(&mut host, &data);
        assert_eq!(first.row_count(), 1);
        let (parent, expanded) = header(first, 0);
        assert!(!expanded);
        let epoch = first.view_epoch();
        assert_eq!(($bind)(&mut host, &data).view_epoch(), epoch);
        assert!(host.set_group_expanded(parent, true));
        let second = ($bind)(&mut host, &data);
        let (child, expanded) = header(second, 1);
        assert!(!expanded);
        assert_eq!(second.group_path(child).unwrap(), path(&["Eng", "Core"]));
        assert_eq!(second.data_row_count(), 8);
        let epoch = second.view_epoch();
        assert_eq!(($bind)(&mut host, &data).view_epoch(), epoch);
        host.set_filter_expr(None);
        let all = ($bind)(&mut host, &data);
        assert_eq!(all.data_row_count(), 8);
        let (sales, expanded) = header(all, all.row_count() - 1);
        assert_eq!(all.group_path(sales).unwrap(), path(&["Sales"]));
        assert!(!expanded);
        assert!(host.clear_group_expansion_overrides());
        assert_eq!(($bind)(&mut host, &data).data_row_count(), 24);
        // The child is absent from the trie while only the first level is grouped.
        host.set_group_by(vec![FieldId(0)]).unwrap();
        ($bind)(&mut host, &data);
        host.set_group_expansion_paths([(path(&["Sales", "Other"]), false)]);
        let epoch = ($bind)(&mut host, &data).view_epoch();
        assert_eq!(($bind)(&mut host, &data).view_epoch(), epoch);
        host.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
        assert_eq!(($bind)(&mut host, &data).data_row_count(), 16);
        host.set_group_expansion_paths([(path(&["Eng"]), false)]);
        assert!(host.clear_group_expansion_override(parent));
        assert_eq!(($bind)(&mut host, &data).data_row_count(), 16);
    }};
}
#[test]
fn nested_and_filtered_paths_survive_clean_frames_on_both_hosts() {
    fn prepare_table<'a>(table: &'a mut TableView, data: &Rows) -> &'a PreparedView {
        table.prepare(data).unwrap()
    }
    check_paths!(engine(vec![column(0)], 20 * PX), prepare);
    check_paths!(
        TableView::new(vec![column(0)], 20 * PX).unwrap(),
        prepare_table
    );
}
#[test]
fn unresolved_paths_are_bounded_clearable_and_source_scoped() {
    let a = Rows::default();
    let b = Rows {
        id: SourceId(2),
        ..Rows::default()
    };
    for clear in [true, false] {
        let mut g = engine(vec![column(0)], 20 * PX);
        g.set_group_by(vec![FieldId(0)]).unwrap();
        g.set_group_budget(2);
        g.set_filter_expr(Some(only_eng()));
        let mut consumed = 0;
        g.set_group_expansion_paths(std::iter::from_fn(|| {
            consumed += 1;
            assert!(consumed <= 2);
            Some((path(&["Sales"]), false))
        }));
        assert_eq!(consumed, 2);
        prepare(&mut g, &a);
        if clear {
            assert!(g.clear_group_expansion_overrides());
        }
        g.set_filter_expr(None);
        assert_eq!(
            prepare(&mut g, if clear { &a } else { &b }).data_row_count(),
            24
        );
    }
}
#[test]
fn eviction_and_explicit_clear_share_one_source_budget() {
    let mut g = engine(vec![column(0)], 20 * PX);
    let (a, b, c) = (SOURCE, SourceId(2), SourceId(3));
    assert_eq!(g.max_staged_sources(), 64);
    g.set_max_staged_sources(2);
    assert!(g.register_measurement_key(measurement(1)));
    g.set_resident_keys_for_source(b, []);
    g.restore_tree_base_for_source(c, [(OccurrenceId(1), false)]);
    assert_eq!(g.staged_source_count(), 2);
    assert!(!g.clear_staged_source(a));
    g.restore_view_position_for_source(b, [], SubPx(0), SubPx(3));
    g.set_max_staged_sources(1);
    assert!(!g.clear_staged_source(c));
    assert!(g.clear_staged_source(b));
    g.set_max_staged_sources(2);
    assert!(g.register_measurement_key(measurement(1)));
    g.set_resident_keys_for_source(a, []);
    g.set_tree_expansion_for_source(b, TreeExpansionState::default());
    assert_eq!(g.clear_all_staged_sources(), 2);
    assert_eq!(g.clear_all_staged_sources(), 0);
    g.set_resident_keys_for_source(a, []);
    g.set_max_staged_sources(0);
    assert!(!g.register_measurement_key(measurement(1)));
    g.restore_tree_base_for_source(a, [(OccurrenceId(1), true)]);
    assert_eq!(g.staged_source_count(), 0);
    prepare(&mut g, &Rows::default());
    assert_eq!(g.record_row_measurement(measurement(1), 42, true), Ok(None));
    assert_eq!(g.tree_expansion().base_overrides().count(), 0);
}
#[test]
fn staged_fields_and_prebind_heights_are_consumed_together_only_on_success() {
    let data = Rows::default();
    for clear in [true, false] {
        let mut g = engine((0..4).map(column).collect(), 20 * PX);
        g.set_group_by(vec![FieldId(0)]).unwrap();
        g.set_row_height_override(OccurrenceId(2), 123).unwrap();
        g.clear_row_height_override_with_source(&data, OccurrenceId(2))
            .unwrap();
        g.set_row_height_override_with_source(&data, OccurrenceId(1), 777)
            .unwrap();
        assert!(g.register_measurement_key(measurement(3)));
        g.restore_tree_base_for_source(SOURCE, [(OccurrenceId(1), true)]);
        g.restore_view_position_for_source(SOURCE, [path(&["Sales"])], SubPx(75), SubPx(150));
        for band in [VerticalBand::PinnedTop, VerticalBand::PinnedBottom] {
            g.set_pinned_rows_for_source(
                SOURCE,
                band,
                [PinnedRowSpec::Summary(SummaryId(
                    if band == VerticalBand::PinnedTop {
                        1
                    } else {
                        2
                    },
                ))],
            );
        }
        g.set_resident_keys_for_source(SOURCE, [DisplayKey::Data(OccurrenceId(16))]);
        g.set_group_budget(0);
        assert!(g.prepare(&data, &mut EffectQueue::new(8)).is_err());
        assert_eq!(g.staged_source_count(), 1);
        if clear {
            assert!(g.clear_staged_source(SOURCE));
            assert!(!g.clear_staged_source(SOURCE));
        }
        g.set_group_budget(8);
        let v = prepare(&mut g, &data);
        for band in [VerticalBand::PinnedTop, VerticalBand::PinnedBottom] {
            assert_eq!(v.pinned_rows(band).len(), usize::from(!clear));
        }
        assert_eq!(v.data_row_count(), if clear { 24 } else { 16 });
        assert_eq!(g.staged_source_count(), 0);
        assert_eq!(
            g.tree_expansion().current_override(OccurrenceId(1)),
            (!clear).then_some(true)
        );
        assert_eq!(g.viewport().scroll_y, SubPx(if clear { 0 } else { 150 }));
        assert_eq!(g.viewport().scroll_x, SubPx(if clear { 0 } else { 75 }));
        assert_eq!(
            g.row_height_override(OccurrenceId(1)),
            (!clear).then_some(777)
        );
        assert_eq!(g.row_height_override(OccurrenceId(2)), clear.then_some(123));
        assert_eq!(
            g.record_row_measurement(measurement(3), 42, true)
                .unwrap()
                .is_some(),
            !clear
        );
        let mut buffers = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
        assert_eq!(
            g.project_into(&mut buffers)
                .unwrap()
                .rows
                .iter()
                .any(|r| r.pinned_resident),
            !clear
        );
    }
}
#[test]
fn tree_intent_is_last_writer_wins() {
    for full_last in [false, true] {
        let mut g = engine(vec![column(0)], 20);
        let mut full = TreeExpansionState::new(ExpandDepth::All);
        full.set_expanded(OccurrenceId(1), false);
        g.set_tree_expansion_for_source(SOURCE, full.clone());
        g.restore_tree_base_for_source(SOURCE, [(OccurrenceId(2), true)]);
        if full_last {
            g.set_tree_expansion_for_source(SOURCE, full);
        }
        g.set_tree_expand_depth(ExpandDepth::Levels(3));
        prepare(&mut g, &Rows::default());
        let expected = if full_last {
            (OccurrenceId(1), false)
        } else {
            (OccurrenceId(2), true)
        };
        assert_eq!(
            g.tree_expansion().base_overrides().collect::<Vec<_>>(),
            [expected]
        );
        assert_eq!(
            g.tree_expand_depth(),
            if full_last {
                ExpandDepth::All
            } else {
                ExpandDepth::Levels(3)
            }
        );
    }
}

fn target() -> WriteTarget {
    WriteTarget {
        source: SOURCE,
        row: RowId(1),
        field: FieldId(0),
        expected_version: RecordVersion(10),
    }
}
#[test]
fn fifo_loss_is_observable_and_independent_of_draining() {
    let mut g = grid(&Rows::default());
    let mut q = EffectQueue::new(16);
    for i in 0..261 {
        q.clear();
        let tx_id = g
            .submit_paste_write(
                vec![CellPatch {
                    target: target(),
                    before: OwnedValue::UInt(0),
                    after: OwnedValue::Int(42),
                }],
                true,
                &mut q,
            )
            .unwrap();
        g.reduce(
            Input::WriteReply {
                tx_id,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![(RowId(1), FieldId(0), RecordVersion(11))],
                },
            },
            HitHint::Empty,
            &mut q,
        )
        .unwrap();
        if i == 259 {
            assert_eq!(g.interaction().dropped_write_settlements(), 4);
            let mut state = g.interaction().clone();
            assert_eq!(state.take_dropped_write_settlements(), 4);
            assert_eq!(state.take_dropped_write_settlements(), 0);
            assert_eq!(g.take_dropped_write_settlements(), 4);
            assert_eq!(g.dropped_write_settlements(), 0);
        }
    }
    assert_eq!(g.drain_write_settlements().len(), 256);
    assert_eq!(g.dropped_write_settlements(), 1);
    prepare(
        &mut g,
        &Rows {
            id: SourceId(2),
            ..Rows::default()
        },
    );
    assert_eq!(g.take_dropped_write_settlements(), 0);
}
#[test]
fn every_effect_routes_to_the_declared_owner() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    let (group_id, _) = header(prepare(&mut g, &data), 0);
    let source = SOURCE;
    let col = ColId(0);
    let occurrence = OccurrenceId(1);
    let session_id = EditSessionId(1);
    let tx_id = TxId(1);
    let target = target();
    let host = [
        Effect::NeedsRedraw,
        Effect::CapturePointer(PointerId(1)),
        Effect::ReleasePointer(PointerId(1)),
        Effect::RequestTick(true),
        Effect::CursorChanged(CursorHint::Default),
        Effect::ScrollBy {
            dx_subpx: 30,
            dy_subpx: 40,
        },
        Effect::BeginEditOverlay {
            session_id,
            origin: VisualOrigin { occurrence, col },
            seed_char: None,
        },
        Effect::CloseEditOverlay { session_id },
        Effect::RequestValidation {
            session_id,
            draft_rev: 1,
            req_id: RequestId(1),
        },
        Effect::ApplyWrite {
            tx_id,
            atomic: true,
        },
        Effect::WriteSettled { tx_id },
        Effect::HistoryBarrier { tx_id },
        Effect::RequestClipboardCopy { max_bytes: 42 },
        Effect::RequestClipboardPaste,
        Effect::RequestClipboardCut,
        Effect::HostUndoRequest,
        Effect::HostRedoRequest,
        Effect::HistoryConflict(HistoryConflict {
            direction: HistoryDirection::Undo,
            tx_id,
            target,
            actual_version: None,
        }),
        Effect::AtomicWriteViolated {
            tx_id,
            target,
            actual_version: None,
        },
        Effect::InvalidateSourceCache,
    ];
    let before = format!("{g:?}");
    for e in host {
        assert_eq!(e.owner(), EffectOwner::Host);
        assert!(!e.is_engine_effect());
        assert_eq!(g.apply_grid_effect(e), Ok(false));
    }
    assert_eq!(format!("{g:?}"), before);
    let view_epoch = g.epochs().view_epoch;
    for e in [
        Effect::EnsureCellVisible {
            source,
            view_epoch,
            col_order_epoch: g.col_order_epoch(),
            rank: ViewRank(18),
            visual_col: 0,
        },
        Effect::ColumnResizePreview {
            gesture_id: 1,
            col,
            width_subpx: 90 * PX,
        },
        Effect::ColumnResizeCancel {
            gesture_id: 1,
            col,
            original_width_subpx: 80 * PX,
        },
        Effect::ColumnResizeCommit {
            gesture_id: 2,
            col,
            width_subpx: 95 * PX,
        },
        Effect::ToggleSort {
            source,
            col,
            additive: false,
        },
        Effect::ToggleExpand {
            source,
            view_epoch,
            occurrence,
        },
        Effect::SetExpanded {
            view_epoch,
            source,
            occurrence,
            expanded: true,
        },
        Effect::SetGroupExpanded {
            source,
            group_id,
            expanded: false,
        },
    ] {
        assert_eq!(e.owner(), EffectOwner::Engine);
        assert!(e.is_engine_effect());
        assert_eq!(g.apply_grid_effect(e), Ok(true), "{e:?}");
    }
}
fn down(pointer: PointerId) -> Input<'static> {
    Input::PointerDown {
        pointer,
        x_subpx: 10,
        y_subpx: 10,
        modifiers: Modifiers::NONE,
        button: PointerButton::Primary,
        click_count: 1,
    }
}
fn resize_hit(g: &GridEngine) -> HitHint {
    HitHint::ResizeHandle {
        token: g.current_token(),
        col_id: ColId(0),
        pin: PinZone::Center,
        edge: ResizeEdge::Right,
        current_width_subpx: 80 * PX,
    }
}
#[test]
fn cancelled_pointers_survive_both_capacity_failures_and_release_once() {
    let mut g = grid(&Rows::default());
    let mut q = EffectQueue::new(16);
    g.reduce(down(PointerId(7)), resize_hit(&g), &mut q)
        .unwrap();
    g.set_columns(g.columns().to_vec()).unwrap();
    let mut small = EffectQueue::new(3);
    small.try_push_slice(&[Effect::HostUndoRequest]).unwrap();
    let before = format!("{g:?}");
    let err = g.flush_layout_effects(&mut small).unwrap_err();
    assert_eq!((err.required, err.available), (3, 2));
    assert_eq!(small.as_slice(), [Effect::HostUndoRequest]);
    assert_eq!(format!("{g:?}"), before);
    small.clear();
    let err = g
        .reduce(down(PointerId(8)), resize_hit(&g), &mut small)
        .unwrap_err();
    assert_eq!((err.required, err.available), (5, 3));
    assert_eq!(small.as_slice(), []);
    assert_eq!(format!("{g:?}"), before);
    let mut q = EffectQueue::new(err.required);
    g.reduce(down(PointerId(8)), resize_hit(&g), &mut q)
        .unwrap();
    g.set_columns(g.columns().to_vec()).unwrap();
    assert_eq!(q.as_slice().len(), err.required);
    let mut batch = EffectQueue::new(3);
    g.flush_layout_effects(&mut batch).unwrap();
    g.flush_layout_effects(&mut q).unwrap();
    let released: Vec<_> = q
        .as_slice()
        .iter()
        .chain(batch.as_slice())
        .filter_map(|e| {
            if let Effect::ReleasePointer(p) = e {
                Some(*p)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(released, [PointerId(7), PointerId(8)]);
}
#[test]
fn full_measurement_clear_rebuilds_three_fixed_axes_without_identity_lookups() {
    let data = Rows {
        count: 1 << 40,
        ..Rows::default()
    };
    let mut g = engine(vec![column(0)], 20);
    g.set_pinned_top_rows([PinnedRowSpec::Data(OccurrenceId(1))]);
    g.set_pinned_bottom_rows([PinnedRowSpec::Data(OccurrenceId(3))]);
    assert!(prepare(&mut g, &data).is_identity_flat());
    for retain in [true, false] {
        for id in 1..=4 {
            measure(&mut g, &data, id, 31);
        }
        g.scroll_to(SubPx(0), SubPx(68), AnchorMode::Anchor);
        data.locates.store(0, Ordering::Relaxed);
        let removed = if retain {
            g.retain_row_measurements_with_source(&data, |_, _| false)
        } else {
            g.clear_row_measurements_with_source(&data)
        };
        assert_eq!(removed, Ok(4));
        assert_eq!(data.locates.load(Ordering::Relaxed), 0);
        assert_eq!(g.row_axis().total_extent(), SubPx((data.count - 2) * 20));
        assert_eq!(g.viewport().scroll_y, SubPx(46));
        let mut buffers = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
        let frame = g.project_into(&mut buffers).unwrap();
        for row in [frame.pinned_top_rows[0], frame.pinned_bottom_rows[0]] {
            assert_eq!(row.local_y1 - row.local_y0, 20);
        }
    }
}

macro_rules! check_widths {
    ($host:expr) => {{
        let mut h = $host;
        let id = ColId(0);
        assert_eq!(
            h.set_measured_column_width(ColId(99), 11),
            Err(GridError::InvalidInput)
        );
        assert_eq!(
            h.clear_measured_column_width(ColId(99)),
            Err(GridError::InvalidInput)
        );
        assert_eq!(
            h.set_measured_column_width(id, 0),
            Err(GridError::InvalidInput)
        );
        let original = h.epochs();
        assert_eq!(h.set_measured_column_width(ColId(2), 100), Ok(false));
        assert_eq!(h.measured_column_width(ColId(2)), None);
        assert_eq!(h.epochs(), original);
        assert_eq!(h.solved_columns().cols[0].width_subpx, 80 * PX);
        assert_eq!(h.set_measured_column_width(id, 100 * PX), Ok(true));
        assert_eq!(h.manual_width(id), None);
        assert_eq!(h.solved_columns().cols[0].width_subpx, 100 * PX);
        let measured = h.epochs();
        assert_eq!(h.set_measured_column_width(id, 100 * PX), Ok(false));
        assert_eq!(h.epochs(), measured);
        h.set_column_width(id, 120 * PX).unwrap();
        let manual = h.epochs();
        assert_eq!(h.set_measured_column_width(id, 105 * PX), Ok(false));
        assert_eq!(h.epochs(), manual);
        assert_eq!(h.measured_column_width(id), Some(105 * PX));
        assert_eq!(h.solved_columns().cols[0].width_subpx, 120 * PX);
        h.preview_column_width(id, 140 * PX).unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 140 * PX);
        assert_eq!(h.manual_width(id), Some(120 * PX));
        h.cancel_column_width_preview().unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 120 * PX);
        h.clear_column_width(id).unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 105 * PX);
        h.preview_column_width(id, 140 * PX).unwrap();
        let preview = h.epochs();
        assert_eq!(h.set_measured_column_width(id, 110 * PX), Ok(false));
        assert_eq!(h.epochs(), preview);
        assert_eq!(h.solved_columns().cols[0].width_subpx, 140 * PX);
        h.cancel_column_width_preview().unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 110 * PX);
        h.apply_column_layout(&ColumnLayoutPatch {
            items: vec![ColumnLayoutItemPatch {
                col_id: id,
                visible: None,
                pin: None,
                manual_width_subpx: Some(Some(125 * PX)),
            }],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 125 * PX);
        h.clear_column_width(id).unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 110 * PX);
        assert_eq!(h.clear_measured_column_width(id), Ok(true));
        assert_eq!(h.clear_measured_column_width(id), Ok(false));
        assert_eq!(h.solved_columns().cols[0].width_subpx, 80 * PX);
        h.set_measured_column_width(id, 600 * PX).unwrap();
        assert_eq!(h.solved_columns().cols[0].width_subpx, 500 * PX);
        h.set_measured_column_width(ColId(1), 90 * PX).unwrap();
        let before = h.epochs();
        assert_eq!(h.clear_measured_column_widths(), Ok(2));
        assert_eq!(h.epochs().layout_epoch, before.layout_epoch + 1);
        assert_eq!(h.clear_measured_column_widths(), Ok(0));
        h.set_measured_column_width(id, 150 * PX).unwrap();
        h.set_measured_column_width(ColId(1), 90 * PX).unwrap();
        h.set_columns(vec![column(1)]).unwrap();
        assert_eq!(h.measured_column_width(id), None);
        assert_eq!(h.solved_columns().cols[0].width_subpx, 90 * PX);
        h.set_columns(vec![ColumnDef {
            width: WidthPolicy::Flex { weight: 1 },
            ..column(1)
        }])
        .unwrap();
        assert_eq!(h.measured_column_width(ColId(1)), None);
        assert_eq!(h.set_measured_column_width(ColId(1), 60 * PX), Ok(false));
    }};
}
#[test]
fn auto_width_layers_and_schema_pruning_match_on_both_hosts() {
    let cols = vec![
        column(0),
        column(1),
        ColumnDef {
            width: WidthPolicy::Fixed(80 * PX),
            ..column(2)
        },
    ];
    check_widths!(engine(cols.clone(), 20));
    check_widths!(TableView::new(cols, 20).unwrap());
}
#[test]
fn measurement_preserves_leading_column_and_invalidates_driving_heights() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
    g.scroll_to(SubPx(90 * 64), SubPx(0), AnchorMode::Anchor);
    measure(&mut g, &data, 1, 555);
    assert_eq!(g.row_axis().height_at(0), Some(555));
    g.set_measured_column_width(ColId(0), 110 * PX).unwrap();
    assert_eq!(g.viewport().scroll_x, SubPx(120 * 64));
    assert_eq!(g.row_axis().height_at(0), Some(20 * PX));
    assert_eq!(
        g.record_row_measurement(measurement(1), 555, true),
        Ok(None)
    );
    g.preview_column_width(ColId(0), 150 * PX).unwrap();
    g.clear_measured_column_widths().unwrap();
    assert_eq!(g.solved_columns().cols[0].width_subpx, 150 * PX);
    g.cancel_column_width_preview().unwrap();
    assert_eq!(g.viewport().scroll_x, SubPx(90 * 64));
    let mut table = TableView::new((0..4).map(column).collect(), 20).unwrap();
    table.set_viewport(g.viewport()).unwrap();
    table.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
    table.set_measured_column_width(ColId(0), 110 * PX).unwrap();
    assert_eq!(table.viewport().scroll_x, SubPx(120 * 64));
}
#[test]
fn measured_width_changes_roll_back_on_extent_overflow() {
    let s = Rows {
        count: 1 << 63,
        ..Rows::default()
    };
    let mut g = engine(vec![column(0), column(1)], 1);
    prepare(&mut g, &s);
    g.set_measured_column_width(ColId(0), 100 * PX).unwrap();
    measure(&mut g, &s, 1, 1);
    g.set_default_row_height(2).unwrap();
    let before = format!("{g:?}");
    for i in 0..4 {
        let result = match i {
            0 => g.set_measured_column_width(ColId(0), 115 * PX).map(drop),
            1 => g.clear_measured_column_width(ColId(0)).map(drop),
            2 => g.clear_measured_column_widths().map(drop),
            _ => g.retain_row_measurements(|_, _| false).map(drop),
        };
        assert_eq!(
            result,
            Err(GridError::Overflow(OverflowError::TotalExtentOverflow))
        );
        assert_eq!(format!("{g:?}"), before);
    }
}

#[test]
fn partial_retention_visits_each_key_once_and_preserves_the_first_survivor() {
    let data = Rows::default();
    let mut g = grid(&data);
    for id in 1..=4 {
        measure(&mut g, &data, id, 31);
    }
    let mut calls = 0;
    let removed = g.retain_row_measurements_with_source(&data, |_, _| {
        calls += 1;
        calls == 3
    });
    assert_eq!(removed, Ok(3));
    assert_eq!(calls, 4);
    assert_eq!(g.row_axis().height_at(2), Some(31));
    assert_eq!(g.row_axis().total_extent(), SubPx(23 * 20 * 64 + 31));
}

#[test]
fn eviction_then_retain_invalidates_the_measured_frame() {
    let data = Rows::default();
    let mut g = grid(&data);
    measure(&mut g, &data, 1, 50 * PX);
    g.set_max_measured_entries(Some(0));
    let mut buffers = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    let frame = g.project_into(&mut buffers).unwrap();
    assert!(matches!(
        g.hit_hint_for(&data, &frame, 10, 50),
        Ok(HitHint::Cell {
            rank: ViewRank(0),
            ..
        })
    ));
    assert_eq!(g.retain_row_measurements(|_, _| false), Ok(0));
    assert_eq!(g.row_height_at(ViewRank(0)), Some(20 * PX));
    assert_eq!(
        g.hit_hint_for(&data, &frame, 10, 50),
        Err(PlanError::StaleFrameToken)
    );
}
#[test]
fn rejected_measurements_do_not_promote_or_allocate_staged_sources() {
    for case in 0..4 {
        let mut g = engine(vec![column(0)], 20 * PX);
        g.set_max_staged_sources(2);
        g.set_max_measured_entries(Some(1));
        let a = measurement(1);
        let b = MeasurementKey {
            source: SourceId(2),
            ..a
        };
        let c = MeasurementKey {
            source: SourceId(3),
            ..a
        };
        assert!(g.register_measurement_key(a));
        assert!(g.register_measurement_key(b));
        let stale = MeasurementKey {
            request_gen: 0,
            ..a
        };
        match case {
            0 => assert!(!g.register_measurement_key(stale)),
            1 => assert!(!g.register_measurement_key(measurement(2))),
            _ => {
                for key in [c, stale] {
                    let update = RowMeasurementUpdate {
                        key,
                        reported: true,
                        height_subpx: 50,
                        register_if_needed: case == 3 && key == stale,
                    };
                    assert_eq!(g.record_row_measurements(&[update]).unwrap().rejected, 1);
                    assert!(!g.clear_staged_source(c.source));
                }
            }
        }
        assert!(g.register_measurement_key(c));
        assert!(!g.clear_staged_source(a.source));
        assert!(g.clear_staged_source(b.source));
        assert!(g.clear_staged_source(c.source));
    }
}
#[test]
fn pin_demotion_reports_the_final_displayed_width() {
    let cols = vec![
        column(0),
        ColumnDef {
            pin: PinZone::Left,
            ..column(1)
        },
        column(2),
    ];
    let mut g = engine(cols.clone(), 20 * PX);
    let mut table = TableView::new(cols, 20 * PX).unwrap();
    table.set_viewport(g.viewport()).unwrap();
    macro_rules! check {
        ($host:expr) => {{
            $host
                .set_pin_demotion_policy(PinDemotionPolicy::PreserveCenter(60 * u64::from(PX)))
                .unwrap();
            $host.preview_column_width(ColId(1), 90 * PX).unwrap();
            let before = $host.solved_columns().clone();
            assert_eq!(before.cols[0].effective_pin, PinZone::Left);
            assert_eq!(
                $host.set_measured_column_width(ColId(1), 130 * PX),
                Ok(true)
            );
            assert_ne!($host.solved_columns(), &before);
            assert_eq!($host.solved_columns().cols[1].width_subpx, 130 * PX);
            assert_eq!(
                $host.solved_columns().cols[1].effective_pin,
                PinZone::Center
            );
        }};
    }
    check!(g);
    check!(table);
    assert_eq!(g.solved_columns(), table.solved_columns());
}
#[test]
fn unrelated_measurement_cannot_revive_a_stale_resize() {
    let mut g = grid(&Rows::default());
    let mut q = EffectQueue::new(16);
    g.reduce(down(PointerId(2)), resize_hit(&g), &mut q)
        .unwrap();
    g.set_column_width(ColId(0), 104 * PX).unwrap();
    assert!(g.set_measured_column_width(ColId(1), 120 * PX).unwrap());
    q.clear();
    g.reduce(
        Input::PointerMove {
            pointer: PointerId(2),
            x_subpx: 3000,
            y_subpx: 10,
            modifiers: Modifiers::NONE,
        },
        HitHint::Empty,
        &mut q,
    )
    .unwrap();
    assert_eq!(g.interaction().gesture, GestureFsm::Idle);
    assert!(q.as_slice().contains(&Effect::ReleasePointer(PointerId(2))));
    for effect in q.drain() {
        g.apply_grid_effect(effect).unwrap();
    }
    assert_eq!(g.manual_width(ColId(0)), Some(104 * PX));
}
#[test]
fn preview_scroll_parity_across_headers_direction_and_source_switch() {
    let a = Rows::default();
    let b = Rows {
        id: SourceId(9),
        ..Rows::default()
    };
    let mut g = grid(&a);
    let mut table = TableView::new(g.columns().to_vec(), 20 * PX).unwrap();
    table.set_viewport(g.viewport()).unwrap();
    table.prepare(&a).unwrap();
    for phase in 0..3 {
        let x = SubPx(u64::from(120 * PX));
        g.scroll_to(x, SubPx::ZERO, AnchorMode::Anchor);
        table.scroll_to(x, SubPx::ZERO);
        g.preview_column_width(ColId(0), 10 * PX).unwrap();
        table.preview_column_width(ColId(0), 10 * PX).unwrap();
        assert!(g.viewport().scroll_x < x);
        match phase {
            0 => {
                g.set_header_groups(vec![]).unwrap();
                table.set_header_groups(vec![]).unwrap();
            }
            1 => {
                g.set_direction(LayoutDirection::Rtl);
                table.set_direction(LayoutDirection::Rtl);
            }
            _ => {
                prepare(&mut g, &b);
                table.prepare(&b).unwrap();
            }
        }
        assert_eq!(g.solved_columns(), table.solved_columns());
        assert_eq!(g.viewport(), table.viewport());
        assert_eq!(table.solved_columns().cols[0].width_subpx, 80 * PX);
        table.cancel_column_width_preview().unwrap();
        assert_eq!(
            table.viewport().scroll_x,
            if phase == 2 { SubPx::ZERO } else { x }
        );
    }
}
