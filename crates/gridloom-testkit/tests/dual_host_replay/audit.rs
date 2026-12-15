use gridloom::OwnedTableSource;
use gridloom_core::{
    DisplayKey, EffectQueue, FieldId, FrameBuffers, GridEngine, HistoryOwner, HitHint, Input,
    KeyCode, LayoutDirection, Modifiers, OwnedValue, PinnedRowSpec, PointerButton, PointerId,
    ResizeEdge, RowId, SUBPX_PER_PX, SourceId, SummaryId, VerticalBand, ViewRank,
};
use gridloom_testkit::{
    replay::{SimHost, SimHostMode, TraceStep, digest_frame},
    standard_pinned_columns,
};

fn records() -> OwnedTableSource {
    let mut table = OwnedTableSource::new(SourceId(1), 3);
    table.insert_row(vec![OwnedValue::Int(1), OwnedValue::Null, OwnedValue::Null]);
    table.insert_row(vec![OwnedValue::Int(1), OwnedValue::Null, OwnedValue::Null]);
    table
}

#[test]
fn grouped_replay_prepares_after_mouse_and_keyboard_folds() {
    let make_host = |mode| {
        let mut host = SimHost::new(
            mode,
            standard_pinned_columns(1),
            24 * SUBPX_PER_PX,
            HistoryOwner::Host,
            records(),
        );
        host.engine.set_group_by(vec![FieldId(0)]).unwrap();
        host.engine
            .prepare(&host.backend, &mut EffectQueue::new(4))
            .unwrap();
        host
    };
    let mut immediate = make_host(SimHostMode::ImmediatePull);
    let mut retained = make_host(SimHostMode::RetainedPush);
    let key_step = |key| TraceStep::KeyDown {
        key,
        modifiers: Modifiers::NONE,
        ime_composing: false,
    };
    let click = TraceStep::PointerDown {
        pointer: PointerId(1),
        phys_x: 400,
        phys_y: 32,
        button: PointerButton::Primary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    };
    let Some(DisplayKey::Group(group)) = immediate
        .engine
        .prepared()
        .unwrap()
        .display_key_at(ViewRank(0))
    else {
        panic!("expected an inline group")
    };
    for (step, row_count) in [
        (click.clone(), 1),
        (click, 3),
        (key_step(KeyCode::Space), 1),
        (key_step(KeyCode::Enter), 3),
    ] {
        let digest = immediate.step(&step);
        assert_eq!(digest, retained.step(&step));
        assert_eq!(digest.visible_rows, row_count);
        for host in [&immediate, &retained] {
            assert_eq!(
                host.engine.prepared().unwrap().row_count(),
                row_count as u64
            );
            assert_eq!(
                host.engine.group_expansion().is_expanded(group),
                row_count > 1
            );
            assert!(host.engine.column_facets(&host.backend, FieldId(0)).is_ok());
        }
    }
}

#[test]
fn digest_is_sensitive_to_each_new_geometry_and_identity_field() {
    let mut grid = GridEngine::new(standard_pinned_columns(1), 24 * SUBPX_PER_PX).unwrap();
    grid.set_pinned_top_rows(vec![PinnedRowSpec::Summary(SummaryId(1))]);
    grid.set_pinned_bottom_rows(vec![PinnedRowSpec::Summary(SummaryId(2))]);
    grid.prepare(&records(), &mut EffectQueue::new(4)).unwrap();
    assert!(grid.begin_selection_range(1, 0, false));
    let mut buffers = FrameBuffers::with_requirements(grid.frame_requirements().unwrap());
    let snapshot = grid.project_into(&mut buffers).unwrap();
    let digest = digest_frame(&grid, &snapshot);
    assert_eq!(digest.visible_rows, 4);
    let mut top = snapshot.pinned_top_rows.to_vec();
    top[0].key = Some(DisplayKey::Summary(SummaryId(9)));
    let mut bottom = snapshot.pinned_bottom_rows.to_vec();
    bottom[0].key = Some(DisplayKey::Summary(SummaryId(9)));
    let mut rows = snapshot.rows.to_vec();
    rows[0].source_ordinal = Some(rows[0].source_ordinal.unwrap() + 1);
    let mut cols = snapshot.cols.to_vec();
    cols[0].visual_col += 1;
    let mut handles = snapshot.handles.to_vec();
    handles[0].edge = match handles[0].edge {
        ResizeEdge::Left => ResizeEdge::Right,
        ResizeEdge::Right => ResizeEdge::Left,
    };
    let mut selections = snapshot.selections.to_vec();
    assert_eq!(selections[0].band, VerticalBand::Body);
    selections[0].band = VerticalBand::PinnedTop;
    let shift_start = |(start, end)| (start + 1, end);
    for modified in [
        gridloom_core::GridViewSnapshot {
            pinned_top_rows: &top,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            pinned_bottom_rows: &bottom,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            header_clip_y: shift_start(snapshot.header_clip_y),
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            pinned_top_clip_y: shift_start(snapshot.pinned_top_clip_y),
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            body_clip_y: shift_start(snapshot.body_clip_y),
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            pinned_bottom_clip_y: shift_start(snapshot.pinned_bottom_clip_y),
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            rows: &rows,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            cols: &cols,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            handles: &handles,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            selections: &selections,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            direction: LayoutDirection::Rtl,
            ..snapshot
        },
        gridloom_core::GridViewSnapshot {
            token: gridloom_core::FrameToken {
                query_epoch: snapshot.token.query_epoch + 1,
                ..snapshot.token
            },
            ..snapshot
        },
    ] {
        assert_ne!(digest_frame(&grid, &modified).hash, digest.hash);
    }
}

#[test]
fn digest_distinguishes_select_all_and_its_exclusions_without_geometry_changes() {
    let mut grid = GridEngine::new(standard_pinned_columns(1), 24 * SUBPX_PER_PX).unwrap();
    grid.set_group_by(vec![FieldId(0)]).unwrap();
    let mut effects = EffectQueue::new(4);
    grid.prepare(&records(), &mut effects).unwrap();
    let mut buffers = FrameBuffers::with_requirements(grid.frame_requirements().unwrap());
    let snapshot = grid.project_into(&mut buffers).unwrap();
    let initial = digest_frame(&grid, &snapshot);
    grid.reduce(
        Input::KeyDown {
            key: KeyCode::SelectAll,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    let all = digest_frame(&grid, &snapshot);
    assert_ne!(all.hash, initial.hash);
    assert!(grid.is_row_selected(RowId(1)));
    assert!(grid.toggle_row_selection(RowId(1)));
    assert!(!grid.is_row_selected(RowId(1)));
    assert!(grid.interaction().selection.selected_rows.is_empty());
    assert_ne!(digest_frame(&grid, &snapshot).hash, all.hash);
    assert!(grid.toggle_row_selection(RowId(1)));
    assert_eq!(digest_frame(&grid, &snapshot), all);
}
