use gridloom::prelude::*;

#[test]
fn indexed_slice_checks_stable_keys() {
    let rows = [13_u64, 21, 34, 21];
    let src = SliceSource::new(SourceId(1), 2, &rows[..3], |v, _| CellValue::UInt(*v))
        .try_with_row_id_indexed(|v, _| RowId(*v))
        .unwrap();
    assert_eq!(src.locate_row(RowId(34)), Some(2));
    assert_eq!(src.row_at(1), Read::Value(RowId(21)));
    let err = SliceSource::new(SourceId(1), 2, &rows, |v, _| CellValue::UInt(*v))
        .try_with_row_id_indexed(|v, _| RowId(*v))
        .unwrap_err();
    assert_eq!(
        err,
        DuplicateRowIdError {
            row_id: RowId(21),
            first_index: 1,
            duplicate_index: 3
        }
    );
    assert!(err.to_string().contains("21"));
}

#[cfg(feature = "serde")]
mod snapshots {
    use super::*;
    const PX: u32 = SUBPX_PER_PX;
    fn columns() -> Vec<ColumnDef> {
        (0..3)
            .map(|i| ColumnDef {
                id: ColId(i),
                field: FieldId(i),
                width: WidthPolicy::Fixed(100 * PX),
                min_subpx: PX,
                max_subpx: 500 * PX,
                pin: PinZone::Center,
                visible: true,
                pin_priority: 0,
                flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: None,
            })
            .collect()
    }
    fn engine() -> GridEngine {
        let mut g = GridEngine::new(columns(), 20 * PX).unwrap();
        g.set_viewport(Viewport {
            width_subpx: 120 * PX,
            height_subpx: 60 * PX,
            header_row_height_subpx: 0,
            ..Viewport::default()
        })
        .unwrap();
        g
    }
    fn layout() -> LayoutSnapshot {
        let mut g = engine();
        g.set_direction(LayoutDirection::Rtl);
        g.set_column_visible(ColId(0), false).unwrap();
        g.set_column_width(ColId(1), 75 * PX).unwrap();
        g.set_column_pin(ColId(2), PinZone::Left).unwrap();
        g.reorder_column(ColId(2), 0).unwrap();
        g.toggle_sort(ColId(1), false);
        g.set_group_by(vec![FieldId(1)]).unwrap();
        g.set_group_key_mode(GroupKeyMode::TypedExact);
        g.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
        g.set_pin_demotion_policy(PinDemotionPolicy::Never).unwrap();
        g.set_default_row_height(32 * PX).unwrap();
        g.set_projection_mode(ProjectionMode::RemotePassthrough);
        g.set_tree_expand_depth(ExpandDepth::Levels(3));
        g.set_filter_expand_policy(FilterExpandPolicy::PreserveExpansion);
        capture_layout(&g)
    }
    fn json<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
    }
    #[test]
    fn v6_layout_round_trips_across_both_hosts() {
        let expected = layout();
        assert_eq!(expected.version, 6);
        assert_eq!(
            expected.tree.unwrap().expand_depth,
            SerializedExpandDepth::Levels(3)
        );
        assert_eq!(
            expected.presentation.unwrap().default_row_height_subpx,
            Some(32 * PX)
        );
        let mut saved = json(&expected);
        saved.columns.insert(
            0,
            ColumnLayoutEntry {
                col_id: 99,
                ..saved.columns[0]
            },
        );
        let mut g = engine();
        apply_layout(&mut g, &saved).unwrap();
        assert_eq!(capture_layout(&g), expected);
        let mut table = TableView::new(columns(), 10 * PX).unwrap();
        apply_table_layout(&mut table, &saved).unwrap();
        let table_saved = json(&capture_table_layout(&table));
        assert_eq!(
            table_saved,
            LayoutSnapshot {
                tree: None,
                ..expected.clone()
            }
        );
        let mut other = TableView::new(columns(), PX).unwrap();
        apply_table_layout(&mut other, &table_saved).unwrap();
        assert_eq!(capture_table_layout(&other), table_saved);
        let mut portable = serde_json::to_value(&saved).unwrap();
        portable.as_object_mut().unwrap().remove("tree");
        portable.as_object_mut().unwrap().remove("presentation");
        let minimal: LayoutSnapshot = serde_json::from_value(portable).unwrap();
        assert_eq!((minimal.tree, minimal.presentation), (None, None));
        apply_layout(&mut g, &minimal).unwrap();
        assert_eq!(capture_layout(&g), expected);
    }
    #[test]
    fn invalid_layouts_reject_before_publication() {
        let mut g = engine();
        let mut t = TableView::new(columns(), 20 * PX).unwrap();
        let before = (
            g.current_token(),
            t.current_token(),
            capture_layout(&g),
            capture_table_layout(&t),
        );
        for case in 0..5 {
            let mut bad = layout();
            match case {
                0 => bad.version = 5,
                1 => bad.columns.push(bad.columns[0]),
                2 => bad.columns[1].manual_width_subpx = Some(0),
                3 => bad.presentation.as_mut().unwrap().default_row_height_subpx = Some(0),
                _ => bad.group_by = vec![0; MAX_GROUP_DEPTH + 1],
            }
            assert!(apply_layout(&mut g, &bad).is_err());
            assert!(apply_table_layout(&mut t, &bad).is_err());
            assert_eq!(
                before,
                (
                    g.current_token(),
                    t.current_token(),
                    capture_layout(&g),
                    capture_table_layout(&t)
                )
            );
        }
    }
    #[test]
    fn editor_conflict_keeps_sort_groups_tree_and_presentation() {
        let mut g = engine();
        let mut src = OwnedTableSource::new(SourceId(1), 3);
        src.insert_row(vec![OwnedValue::Int(1); 3]);
        let mut q = EffectQueue::new(16);
        g.prepare(&src, &mut q).unwrap();
        let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
        let snap = g.project_into(&mut buf).unwrap();
        let hint = g.hit_hint_for(&src, &snap, 10, 10).unwrap();
        g.reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 640,
                y_subpx: 640,
                modifiers: Modifiers::NONE,
                button: PointerButton::Primary,
                click_count: 2,
            },
            hint,
            &mut q,
        )
        .unwrap();
        assert_eq!(g.interaction().active_edit().unwrap().origin.col, ColId(0));
        let before = (g.current_token(), capture_layout(&g));
        assert_eq!(
            apply_layout(&mut g, &layout()),
            Err(GridError::ActiveEditConflict)
        );
        assert_eq!(before, (g.current_token(), capture_layout(&g)));
    }
    #[test]
    fn exact_group_keys_survive_json() {
        let keys = [
            GroupValue::Null,
            GroupValue::Bool(false),
            GroupValue::Int(i64::MIN),
            GroupValue::UInt(u64::MAX),
            GroupValue::Float((-0.0_f64).to_bits()),
            GroupValue::Float(0x7ff8_0000_0000_1234),
            GroupValue::NaN,
            GroupValue::Text("λ".into()),
            GroupValue::Bytes(vec![0, 255].into()),
            GroupValue::Custom(10),
        ];
        for key in keys {
            let encoded = SerializedGroupValue::from(key.clone());
            assert_eq!(GroupValue::from(json(&encoded)), key);
        }
    }
    fn grouped() -> GridEngine {
        let mut g = engine();
        g.set_group_by(vec![FieldId(0)]).unwrap();
        g.set_group_key_mode(GroupKeyMode::TypedExact);
        g
    }
    #[test]
    fn switching_sources_before_prepare_does_not_replay_bound_paths() {
        let rows = [0, 0, 1];
        let first = SliceSource::new(SourceId(1), 1, &rows, |i, _| CellValue::Int(*i));
        let second = SliceSource::new(SourceId(2), 1, &rows, |i, _| CellValue::Int(*i));
        let mut grid = grouped();
        let mut effects = EffectQueue::new(16);
        grid.prepare(&first, &mut effects).unwrap();
        let mut state = capture_view_state(&grid).unwrap();
        state
            .collapsed_group_paths
            .push(vec![(0, SerializedGroupValue::Int(0))]);
        apply_view_state(&mut grid, &state).unwrap();
        assert_eq!(grid.prepare(&second, &mut effects).unwrap().row_count(), 5);
        assert_eq!(grid.collapsed_group_paths().len(), 0);
    }

    #[test]
    fn restore_source_state_before_or_after_prepare() {
        let rows: Vec<_> = (0..20).collect();
        let src = SliceSource::new(SourceId(42), 1, &rows, |i, _| match *i {
            0 => CellValue::Float(-0.0),
            1 => CellValue::UInt(1),
            i => CellValue::Int(i),
        });
        let mut q = EffectQueue::new(32);
        let mut g = grouped();
        assert!(capture_view_state(&g).is_none());
        g.set_group_expansion_paths(
            [GroupValue::Float((-0.0_f64).to_bits()), GroupValue::UInt(1)]
                .map(|v| (vec![(FieldId(0), v)], false)),
        );
        g.set_expanded(OccurrenceId(7), true);
        g.set_expanded(OccurrenceId(8), false);
        g.prepare(&src, &mut q).unwrap();
        g.scroll_to(SubPx(805), SubPx(3250), AnchorMode::Anchor);
        let saved = json(&capture_view_state(&g).unwrap());
        assert_eq!(
            (saved.source_id, saved.scroll_x_subpx, saved.scroll_y_subpx),
            (42, 805, 3250)
        );
        assert_eq!(saved.tree_expansion_overrides, [(7, true), (8, false)]);
        assert_eq!(saved.collapsed_group_paths.len(), 2);
        assert!(
            saved
                .collapsed_group_paths
                .contains(&vec![(0, SerializedGroupValue::FloatBits(1 << 63))])
        );
        assert!(
            saved
                .collapsed_group_paths
                .contains(&vec![(0, SerializedGroupValue::UInt(1))])
        );
        for bound in [true, false] {
            let mut target = grouped();
            if bound {
                target.prepare(&src, &mut q).unwrap();
                target.set_expanded(OccurrenceId(21), true);
            }
            apply_view_state(&mut target, &saved).unwrap();
            target.prepare(&src, &mut q).unwrap();
            assert_eq!(capture_view_state(&target).unwrap(), saved);
        }
        let other = SliceSource::new(SourceId(8), 1, &rows, |i, _| CellValue::Int(*i));
        let mut target = grouped();
        apply_view_state(&mut target, &saved).unwrap();
        target.prepare(&other, &mut q).unwrap();
        let before = capture_view_state(&target).unwrap();
        assert_eq!((before.scroll_x_subpx, before.scroll_y_subpx), (0, 0));
        assert!(
            before.tree_expansion_overrides.is_empty() && before.collapsed_group_paths.is_empty()
        );
        assert_eq!(
            apply_view_state(&mut target, &saved),
            Err(PlanError::SourceMismatch {
                expected: SourceId(8),
                actual: SourceId(42)
            }
            .into())
        );
        assert_eq!(capture_view_state(&target).unwrap(), before);
        target.prepare(&src, &mut q).unwrap();
        assert_eq!(capture_view_state(&target).unwrap(), saved);
        for duplicate in [true, false] {
            let mut bad = saved.clone();
            bad.scroll_x_subpx = 0;
            if duplicate {
                bad.tree_expansion_overrides.push((7, false));
            } else {
                bad.version = 0;
            }
            assert_eq!(
                apply_view_state(&mut target, &bad),
                Err(GridError::InvalidInput)
            );
            assert_eq!(capture_view_state(&target).unwrap(), saved);
        }
    }
}
