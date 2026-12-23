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

#[test]
fn prelude_exposes_const_effect_routing() {
    const OWNER: EffectOwner = Effect::RequestTick(true).owner();
    assert_eq!(OWNER, EffectOwner::Host);
    assert!(
        Effect::ColumnResizeCancel {
            gesture_id: 1,
            col: ColId(0),
            original_width_subpx: 100
        }
        .is_engine_effect()
    );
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
    fn v6_captures_only_manual_widths_on_both_hosts() {
        let mut cols = columns();
        cols[0].width = WidthPolicy::Auto {
            fallback_subpx: 80 * PX,
        };
        let mut grid = GridEngine::new(cols.clone(), 20 * PX).unwrap();
        let mut table = TableView::new(cols, 20 * PX).unwrap();
        macro_rules! verify {
            ($host:ident,$capture:ident,$apply:ident) => {{
                let id = ColId(0);
                $host.set_measured_column_width(id, 95 * PX).unwrap();
                let saved = json(&$capture(&$host));
                assert_eq!(saved.version, 6);
                assert_eq!(saved.columns[0].manual_width_subpx, None);
                $host.set_column_width(id, 125 * PX).unwrap();
                $host.preview_column_width(id, 150 * PX).unwrap();
                assert_eq!(
                    $capture(&$host).columns[0].manual_width_subpx,
                    Some(125 * PX)
                );
                $apply(&mut $host, &saved).unwrap();
                assert_eq!($host.measured_column_width(id), Some(95 * PX));
                assert_eq!($host.solved_columns().cols[0].width_subpx, 95 * PX);
                assert_eq!($capture(&$host), saved);
            }};
        }
        verify!(grid, capture_layout, apply_layout);
        verify!(table, capture_table_layout, apply_table_layout);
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
    fn hidden_disclosure_intent_round_trips_while_filtered() {
        let rows = [0, 0, 1, 1];
        let src = SliceSource::new(SourceId(1), 1, &rows, |v, _| CellValue::Int(*v));
        let mut grid = grouped();
        let mut effects = EffectQueue::new(16);
        grid.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
        grid.set_filter_expr(Some(FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::Equals(TypedValueKey::Int(0)),
        }));
        grid.prepare(&src, &mut effects).unwrap();
        let mut saved = capture_view_state(&grid).unwrap();
        saved.collapsed_group_paths = vec![
            vec![(0, SerializedGroupValue::Int(0))],
            vec![
                (0, SerializedGroupValue::Int(0)),
                (1, SerializedGroupValue::Int(0)),
            ],
            vec![(0, SerializedGroupValue::Int(1))],
        ];
        apply_view_state(&mut grid, &saved).unwrap();
        let epoch = grid.prepare(&src, &mut effects).unwrap().view_epoch();
        assert_eq!(grid.group_cache_stats().collapsed, 1);
        assert_eq!(capture_view_state(&grid).unwrap(), saved);
        assert_eq!(
            grid.prepare(&src, &mut effects).unwrap().view_epoch(),
            epoch
        );
        let parent = grid
            .find_group_by_path(&[(FieldId(0), GroupValue::Int(0))])
            .unwrap();
        grid.set_group_expanded(parent, true);
        grid.set_filter_expr(None);
        assert_eq!(
            grid.prepare(&src, &mut effects).unwrap().data_row_count(),
            0
        );
        assert_eq!(grid.group_cache_stats().collapsed, 2);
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

    struct Huge(u64);
    impl DataSource for Huge {
        fn source_id(&self) -> SourceId {
            SourceId(1)
        }
        fn revision(&self) -> u64 {
            1
        }
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::local_complete()
        }
        fn count(&self) -> Count {
            Count::Exact(self.0)
        }
        fn row_at(&self, i: u64) -> Read<RowId> {
            Read::Value(RowId(i + 1))
        }
        fn locate_row(&self, row: RowId) -> Option<u64> {
            row.0.checked_sub(1)
        }
        fn record_version(&self, _: RowId) -> Read<RecordVersion> {
            Read::Value(RecordVersion(1))
        }
        fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
            Read::Missing
        }
    }

    #[test]
    fn layout_validates_final_sparse_extent_before_publishing_any_preferences() {
        let data = Huge(1 << 63);
        let mut defs = columns();
        defs[0].flags = ColumnFlags::HEIGHT_DRIVING;
        let mut g = GridEngine::new(defs, 1)
            .unwrap()
            .with_auto_invalidate_height_driving(true);
        g.prepare(&data, &mut EffectQueue::new(8)).unwrap();
        g.set_row_height_override_with_source(&data, OccurrenceId(1), 1)
            .unwrap();
        let mut saved = layout();
        saved
            .presentation
            .as_mut()
            .unwrap()
            .default_row_height_subpx = Some(2);
        g.set_row_height_override_with_source(&data, OccurrenceId(2), 3)
            .unwrap();
        let before = format!("{g:?}");
        assert_eq!(
            apply_layout(&mut g, &saved),
            Err(GridError::Overflow(
                gridloom_core::OverflowError::TotalExtentOverflow
            ))
        );
        assert_eq!(format!("{g:?}"), before);
        g.clear_row_height_override_with_source(&data, OccurrenceId(2))
            .unwrap();
        apply_layout(&mut g, &saved).unwrap();
        assert_eq!(g.row_axis().total_extent(), SubPx(u64::MAX));
        assert_eq!(capture_layout(&g), saved);
    }

    #[test]
    fn snapshot_with_fitting_uniform_extent_can_still_overflow_after_overrides() {
        let data = Huge(u64::MAX / 2);
        let mut g = GridEngine::new(columns(), 1).unwrap();
        g.prepare(&data, &mut EffectQueue::new(8)).unwrap();
        g.set_row_height_override_with_source(&data, OccurrenceId(1), 4)
            .unwrap();
        let mut saved = layout();
        saved
            .presentation
            .as_mut()
            .unwrap()
            .default_row_height_subpx = Some(2);
        let before = format!("{g:?}");
        assert_eq!(
            apply_layout(&mut g, &saved),
            Err(GridError::Overflow(
                gridloom_core::OverflowError::TotalExtentOverflow
            ))
        );
        assert_eq!(format!("{g:?}"), before);
    }

    #[test]
    fn bound_snapshot_survives_detour_and_combines_with_latest_tree_policy() {
        let rows = [0, 0, 1, 1, 2, 2, 3, 3, 4, 4];
        let a = SliceSource::new(SourceId(1), 1, &rows, |v, _| CellValue::Int(*v));
        let b = SliceSource::new(SourceId(2), 1, &rows, |v, _| CellValue::Int(*v));
        for bound in [true, false] {
            let mut g = grouped();
            let mut q = EffectQueue::new(16);
            if bound {
                g.prepare(&a, &mut q).unwrap();
            }
            let saved = ViewStateSnapshot {
                version: VIEW_STATE_SNAPSHOT_VERSION,
                source_id: 1,
                scroll_x_subpx: 121,
                scroll_y_subpx: 1900,
                collapsed_group_paths: vec![vec![(0, SerializedGroupValue::Int(0))]],
                tree_expansion_overrides: vec![(7, false), (8, true)],
            };
            g.set_tree_expansion_for_source(SourceId(1), TreeExpansionState::new(ExpandDepth::All));
            apply_view_state(&mut g, &saved).unwrap();
            assert_eq!(g.staged_source_count(), 1);
            let mut portable = capture_layout(&g);
            portable.tree = layout().tree;
            apply_layout(&mut g, &portable).unwrap();
            if bound {
                g.prepare(&b, &mut q).unwrap();
                assert_eq!(g.staged_source_count(), 1);
                let other = capture_view_state(&g).unwrap();
                assert!(
                    other.collapsed_group_paths.is_empty()
                        && other.tree_expansion_overrides.is_empty()
                );
                assert_eq!((other.scroll_x_subpx, other.scroll_y_subpx), (0, 0));
            }
            g.prepare(&a, &mut q).unwrap();
            assert_eq!(g.staged_source_count(), 0);
            assert_eq!(capture_view_state(&g).unwrap(), saved);
            assert_eq!(g.tree_expand_depth(), ExpandDepth::Levels(3));
            assert_eq!(
                g.filter_expand_policy(),
                FilterExpandPolicy::PreserveExpansion
            );
        }
    }
    #[test]
    fn reapplying_flat_view_state_preserves_epoch_and_visual_range() {
        let rows = [1, 2, 3, 4];
        let s = SliceSource::new(SourceId(1), 1, &rows, |v, _| CellValue::Int(*v));
        let mut g = engine();
        let mut q = EffectQueue::new(8);
        g.prepare(&s, &mut q).unwrap();
        assert!(g.begin_selection_range(1, 0, false));
        assert!(g.extend_selection_range(3, 2));
        let epoch = g.epochs().view_epoch;
        let selection = g.interaction().selection.clone();
        let state = capture_view_state(&g).unwrap();
        for _ in 0..2 {
            apply_view_state(&mut g, &state).unwrap();
            g.prepare(&s, &mut q).unwrap();
            assert_eq!(g.epochs().view_epoch, epoch);
            assert_eq!(g.interaction().selection, selection);
        }
    }
}
