use gridloom_core::*;

const PX: u32 = SUBPX_PER_PX;
struct Rows(u64);
impl DataSource for Rows {
    fn source_id(&self) -> SourceId {
        SourceId(1)
    }
    fn revision(&self) -> u64 {
        self.0
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(self.0)
    }
    fn row_at(&self, i: u64) -> Read<RowId> {
        if i < self.0 {
            Read::Value(RowId(i + 1))
        } else {
            Read::Missing
        }
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0.checked_sub(1).filter(|&i| i < self.0)
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        Read::Value(RecordVersion(1))
    }
    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Int(((row.0 - 1) / 4) as i64))
    }
}
fn columns() -> Vec<ColumnDef> {
    (0..4)
        .map(|n| ColumnDef {
            id: ColId(n),
            field: FieldId(n),
            width: WidthPolicy::Fixed(100 * PX),
            min_subpx: PX,
            max_subpx: 500 * PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE | ColumnFlags::HEIGHT_DRIVING,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        })
        .collect()
}
fn viewport() -> Viewport {
    Viewport {
        width_subpx: 150 * PX,
        height_subpx: 60 * PX,
        header_row_height_subpx: 0,
        ..Viewport::default()
    }
}
fn px(n: u32) -> SubPx {
    SubPx(u64::from(n * PX))
}
fn grid() -> GridEngine {
    let mut g = GridEngine::new(columns(), 20 * PX).unwrap();
    g.set_viewport(viewport()).unwrap();
    g.prepare(&Rows(20), &mut EffectQueue::new(8)).unwrap();
    g
}
fn table() -> TableView {
    let mut t = TableView::new(columns(), 20 * PX).unwrap();
    t.set_viewport(viewport()).unwrap();
    t.prepare(&Rows(20)).unwrap();
    t
}
fn item(id: u32) -> ColumnLayoutItemPatch {
    ColumnLayoutItemPatch {
        col_id: ColId(id),
        visible: None,
        pin: None,
        manual_width_subpx: None,
    }
}
fn patch() -> ColumnLayoutPatch {
    ColumnLayoutPatch {
        order: Some(vec![ColId(3), ColId(1)]),
        items: vec![
            ColumnLayoutItemPatch {
                visible: Some(false),
                manual_width_subpx: Some(None),
                ..item(0)
            },
            ColumnLayoutItemPatch {
                pin: Some(PinZone::Right),
                manual_width_subpx: Some(Some(75 * PX)),
                ..item(1)
            },
        ],
        direction: Some(LayoutDirection::Rtl),
        pin_demotion_policy: Some(PinDemotionPolicy::Never),
    }
}
fn ids(cols: &[ColumnDef]) -> Vec<u32> {
    cols.iter().map(|c| c.id.0).collect()
}
#[test]
fn patch_commits_once_and_replay_is_a_noop() {
    let mut g = grid();
    g.set_column_width(ColId(0), 140 * PX).unwrap();
    let before = g.current_token();
    let order = g.col_order_epoch();
    assert_eq!(g.apply_column_layout(&patch()), Ok(true));
    assert_eq!(ids(g.columns()), [3, 1, 0, 2]);
    assert!(!g.columns()[2].visible);
    assert_eq!(g.columns()[1].pin, PinZone::Right);
    assert_eq!(g.manual_width(ColId(0)), None);
    assert_eq!(g.manual_width(ColId(1)), Some(75 * PX));
    assert_eq!(g.viewport().direction, LayoutDirection::Rtl);
    assert_eq!(g.pin_demotion_policy(), PinDemotionPolicy::Never);
    let after = g.current_token();
    assert_eq!(after.layout_epoch, before.layout_epoch + 1);
    assert_eq!(after.frame_id, before.frame_id + 1);
    assert_eq!(g.col_order_epoch(), order + 1);
    assert_eq!(g.apply_column_layout(&patch()), Ok(false));
    assert_eq!(g.current_token(), after);
    assert_eq!(g.col_order_epoch(), order + 1);
    let full = ColumnLayoutPatch {
        order: Some((0..4).rev().map(ColId).collect()),
        ..Default::default()
    };
    assert_eq!(g.apply_column_layout(&full), Ok(true));
    assert_eq!(ids(g.columns()), [3, 2, 1, 0]);
}
#[test]
fn malformed_patches_preserve_preview_and_both_views() {
    let mut g = grid();
    let mut t = table();
    g.preview_column_width(ColId(1), 130 * PX).unwrap();
    let before = (
        g.current_token(),
        g.col_order_epoch(),
        t.current_token(),
        t.col_order_epoch(),
    );
    for bad in [
        ColumnLayoutPatch {
            order: Some(vec![ColId(2), ColId(2)]),
            ..patch()
        },
        ColumnLayoutPatch {
            order: Some(vec![ColId(9)]),
            ..patch()
        },
        ColumnLayoutPatch {
            items: vec![item(1), item(1)],
            ..patch()
        },
        ColumnLayoutPatch {
            items: vec![item(9)],
            ..patch()
        },
        ColumnLayoutPatch {
            items: vec![ColumnLayoutItemPatch {
                manual_width_subpx: Some(Some(0)),
                ..item(0)
            }],
            ..patch()
        },
    ] {
        assert_eq!(g.apply_column_layout(&bad), Err(GridError::InvalidInput));
        assert_eq!(t.apply_column_layout(&bad), Err(GridError::InvalidInput));
        assert_eq!(
            before,
            (
                g.current_token(),
                g.col_order_epoch(),
                t.current_token(),
                t.col_order_epoch()
            )
        );
        assert_eq!(g.columns(), columns());
        assert_eq!(t.columns(), columns());
        assert_eq!(g.viewport(), viewport());
        assert_eq!(t.viewport(), viewport());
        assert_eq!(g.solved_columns().cols[1].width_subpx, 130 * PX);
    }
    assert!(
        !g.apply_column_layout(&ColumnLayoutPatch::default())
            .unwrap()
    );
    assert_eq!(g.solved_columns().cols[1].width_subpx, 130 * PX);
    assert!(g.apply_column_layout(&patch()).unwrap());
    assert_eq!(g.solved_columns().cols.last().unwrap().width_subpx, 75 * PX);
}
#[test]
fn active_editor_vetoes_the_whole_patch() {
    let mut g = grid();
    let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    let snap = g.project_into(&mut buf).unwrap();
    let hint = g.hit_hint_for(&Rows(20), &snap, 15, 10).unwrap();
    g.reduce(
        Input::PointerDown {
            pointer: PointerId(1),
            x_subpx: 15 * 64,
            y_subpx: 10 * 64,
            modifiers: Modifiers::NONE,
            button: PointerButton::Primary,
            click_count: 2,
        },
        hint,
        &mut EffectQueue::new(8),
    )
    .unwrap();
    let edit = g.interaction().active_edit().unwrap().session_id;
    let before = g.current_token();
    assert_eq!(
        g.apply_column_layout(&patch()),
        Err(GridError::ActiveEditConflict)
    );
    assert_eq!(g.current_token(), before);
    assert_eq!(g.interaction().active_edit().unwrap().session_id, edit);
    assert_eq!(g.columns(), columns());
    assert_eq!(g.viewport(), viewport());
    assert_eq!(g.manual_width(ColId(1)), None);
}
#[test]
fn anchors_and_height_invalidation_share_a_single_commit() {
    let mut g = grid()
        .with_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn)
        .with_auto_invalidate_height_driving(true);
    let mut t = table().with_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
    let key = MeasurementKey {
        source: SourceId(1),
        target: OccurrenceId(1).into(),
        content_rev: 1,
        width_sig: g.height_driving_width_signature(),
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 0,
        request_gen: 1,
    };
    assert!(g.register_measurement_key(key));
    g.record_row_measurement_with_source(&Rows(20), key, 45 * PX, true)
        .unwrap();
    assert_eq!(g.row_height_at(ViewRank(0)), Some(45 * PX));
    g.scroll_to(px(115), px(0), AnchorMode::Anchor);
    t.scroll_to(px(115), px(0));
    let p = ColumnLayoutPatch {
        items: vec![ColumnLayoutItemPatch {
            manual_width_subpx: Some(Some(150 * PX)),
            ..item(0)
        }],
        ..Default::default()
    };
    let before = g.current_token();
    assert!(g.apply_column_layout(&p).unwrap());
    assert!(t.apply_column_layout(&p).unwrap());
    assert_eq!(g.viewport().scroll_x, px(165));
    assert_eq!(g.viewport(), t.viewport());
    assert_eq!(g.current_token().frame_id, before.frame_id + 1);
    assert_eq!(g.row_height_at(ViewRank(0)), Some(20 * PX));
    assert_eq!(g.clear_row_measurements().unwrap(), 0);
    t.clear_column_width(ColId(0)).unwrap();
    assert_eq!(t.viewport().scroll_x, px(115));
    t.reorder_column(ColId(3), 0).unwrap();
    assert_eq!(t.viewport().scroll_x, px(215));
    t.move_column_relative(ColId(3), ColId(2), false).unwrap();
    assert_eq!(t.viewport().scroll_x, px(115));
}
#[test]
fn table_clamps_each_axis_to_current_geometry() {
    let mut t = table();
    let far = SubPx(u64::MAX);
    t.set_viewport(Viewport {
        scroll_x: far,
        scroll_y: far,
        ..viewport()
    })
    .unwrap();
    assert_eq!(
        (t.viewport().scroll_x, t.viewport().scroll_y),
        (px(250), px(340))
    );
    t.prepare(&Rows(8)).unwrap();
    assert_eq!(t.viewport().scroll_y, px(100));
    t.set_default_row_height(10 * PX).unwrap();
    assert_eq!(t.viewport().scroll_y, px(20));
    t.set_column_visible(ColId(0), false).unwrap();
    assert_eq!(t.viewport().scroll_x, px(150));
    t.set_column_width(ColId(1), 50 * PX).unwrap();
    assert_eq!(t.viewport().scroll_x, px(100));
    t.set_pin_demotion_policy(PinDemotionPolicy::Never).unwrap();
    t.set_column_pin(ColId(2), PinZone::Left).unwrap();
    t.set_column_pin(ColId(3), PinZone::Right).unwrap();
    assert_eq!(t.viewport().scroll_x, px(50));
    let p = ColumnLayoutPatch {
        items: vec![ColumnLayoutItemPatch {
            visible: Some(false),
            ..item(1)
        }],
        ..Default::default()
    };
    assert!(t.apply_column_layout(&p).unwrap());
    assert_eq!(t.viewport().scroll_x, px(0));
    let token = t.current_token();
    assert!(!t.apply_column_layout(&p).unwrap());
    assert_eq!(t.current_token(), token);
    t.set_columns(columns()).unwrap();
    t.scroll_by(i64::MAX, i64::MIN);
    assert_eq!(
        (t.viewport().scroll_x, t.viewport().scroll_y),
        (px(250), px(0))
    );
    t.set_columns(vec![columns()[0].clone()]).unwrap();
    assert_eq!(t.viewport().scroll_x, px(0));
}
#[test]
fn table_passes_remote_stages_and_exact_seek_through_query() {
    let mut t = table().with_projection_mode(ProjectionMode::RemotePassthrough);
    t.set_group_by(vec![FieldId(0)]).unwrap();
    t.set_sort(SortSpec::single(SortKeySpec {
        compare_id: 99,
        ..Default::default()
    }));
    t.set_filter_expr(Some(FilterExpr::Custom {
        id: CustomFilterId(99),
        field: None,
    }));
    t.set_seek_ordinal(Some(7));
    let v = t.prepare(&Rows(20)).unwrap();
    let plan = v.plan();
    assert_eq!(
        [plan.sort, plan.filter, plan.grouping],
        [StageExecutor::Remote; 3]
    );
    assert_eq!(plan.seek, StageExecutor::Local);
    assert_eq!(v.query().seek_ordinal, Some(7));
    assert!(v.is_identity_flat());
    assert_eq!(t.epochs().paging_epoch, t.current_token().paging_epoch);
}
#[test]
fn table_groups_and_external_headers_match_engine_navigation() {
    let mut t = table();
    let mut g = grid();
    let q = QuerySpec {
        group_by: vec![FieldId(0)],
        group_key_mode: GroupKeyMode::TypedExact,
        ..Default::default()
    };
    t.set_query(q.clone()).unwrap();
    g.set_query(q).unwrap();
    let intent = (vec![(FieldId(0), GroupValue::Int(0))], false);
    t.set_group_expansion_paths([intent.clone()]);
    g.set_group_expansion_paths([intent]);
    let view = t.prepare(&Rows(20)).unwrap();
    assert_eq!(view.row_count(), 21);
    let Some(DisplayKey::Group(id)) = view.display_key_at(ViewRank(0)) else {
        panic!()
    };
    g.prepare(&Rows(20), &mut EffectQueue::new(8)).unwrap();
    let height = 60 * PX;
    let rank = ViewRank(8);
    let y = t.scroll_offset_for_rank(rank, px(0), height, 2).unwrap();
    assert_eq!(Some(y), g.scroll_offset_for_rank(rank, px(0), height, 2));
    assert_eq!(
        t.reveal_row_scroll_offset(rank, px(0), height, 2),
        g.reveal_row_scroll_offset(rank, px(0), height, 2)
    );
    assert_eq!(
        t.reveal_column_scroll_offset(ColId(3), px(0), 150 * PX),
        Some(px(250))
    );
    let headers = t.project_logical_headers(false);
    assert_eq!(headers.len(), 1);
    assert_eq!(headers, g.project_logical_headers(false));
    let mut flat = Vec::new();
    t.project_logical_headers_into(false, &mut flat);
    assert_eq!(flat, headers.into_iter().flatten().collect::<Vec<_>>());
    assert!(t.toggle_group_expanded(id));
    assert_eq!(t.prepare(&Rows(20)).unwrap().row_count(), 25);
    assert!(t.set_group_expanded(id, false));
    assert_eq!(t.retain_group_expansion_overrides(|_| false), 1);
    assert!(t.set_group_expanded(id, false));
    assert!(t.clear_group_expansion_override(id));
    assert!(t.set_group_expanded(id, false));
    assert!(t.clear_group_expansion_overrides());
}
