//! Deterministic dual-host replay tests (flat edit/undo/redo, 40-wheel regression,
//! live drag-resize commit & Escape cancel, DAG `TreeGrid`) and complexity-scaling checks.

use gridloom::{OwnedTableSource, OwnedTreeSource};
use gridloom_core::{
    CellValue, ColId, DataSource, FieldId, FilterExpr, FilterId, FilterOp, FrameBuffers,
    HistoryBudget, HistoryOwner, KeyCode, Modifiers, OccurrenceId, OwnedValue, PointerButton,
    PointerId, ProjectionInput, Read, RecordVersion, RowAxis, RowId, SUBPX_PER_PX, ScaleQ16,
    SortDirection, SortKeySpec, SortSpec, SourceId, SubPx, ViewRank, Viewport, WheelUnit,
    compute_frame_requirements, project_into, solve_column_widths,
};
use gridloom_testkit::replay::{SimHost, SimHostMode, TraceStep, run_dual_host_replay};
use gridloom_testkit::standard_pinned_columns;

#[path = "dual_host_replay/audit.rs"]
mod audit;

#[test]
fn dual_host_replay_flat_grid_edit_sort_undo_redo_targets_exact_row_and_version() {
    let cols = standard_pinned_columns(3);
    let make_backend = || {
        let mut table = OwnedTableSource::new(SourceId(1), 5);
        for i in 0..40_i64 {
            table.insert_row(vec![
                OwnedValue::Int(40 - i),
                OwnedValue::Text(Box::from(format!("item-{i:02}"))),
                OwnedValue::Float(i as f64 * 1.5),
                OwnedValue::Bool(i % 2 == 0),
                OwnedValue::Text(Box::from("right")),
            ]);
        }
        table
    };

    // Viewport at 1.5x DPI: header = 28px (42 phys px), row_h = 24px.
    // Four lines scroll 96 logical px. At physical y=60 the click is 12 logical px
    // into the body, so global y=108 lands on rank 4, RowId(5) ("item-04").
    let trace_edit = vec![
        TraceStep::SetViewport(Viewport {
            width_subpx: 640 * SUBPX_PER_PX,
            height_subpx: 360 * SUBPX_PER_PX,
            header_row_height_subpx: 28 * SUBPX_PER_PX,
            scale: ScaleQ16::try_from_f32(1.5).unwrap(),
            overscan_rows: 2,
            overscan_cols: 1,
            ..Viewport::default()
        }),
        // Click & drag box selection across center pane
        TraceStep::PointerDown {
            pointer: PointerId(1),
            phys_x: 200,
            phys_y: 80,
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerMove {
            pointer: PointerId(1),
            phys_x: 350,
            phys_y: 160,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerUp {
            pointer: PointerId(1),
            phys_x: 350,
            phys_y: 160,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        // Wheel scroll 4 lines (96 logical px)
        TraceStep::Wheel {
            dx_subpx: 0,
            dy_subpx: 4,
            unit: WheelUnit::Lines,
            modifiers: Modifiers::NONE,
        },
        // Double-click editable center cell -> MUST hit RowId(5) ("item-04")!
        TraceStep::PointerDown {
            pointer: PointerId(1),
            phys_x: 220,
            phys_y: 60,
            button: PointerButton::Primary,
            click_count: 2,
            modifiers: Modifiers::NONE,
        },
        // CJK IME composing must suspend Enter!
        TraceStep::ImeComposition { active: true },
        TraceStep::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            ime_composing: true,
        },
        TraceStep::ImeComposition { active: false },
        TraceStep::TextInput {
            text: String::from("edited-value"),
            ime_composing: false,
        },
        TraceStep::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
    ];

    let (mut host_a, mut host_b, digests) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Grid(HistoryBudget::default()),
        make_backend,
        &trace_edit,
    );
    assert_eq!(digests.len(), trace_edit.len());
    // Verify exact scroll (96px = 6144 subpx) and exact target RowId(5) was edited to v2!
    assert_eq!(host_a.engine.viewport().scroll_y, SubPx::from_px(4 * 24));
    assert_eq!(
        host_a.backend.cell(RowId(5), FieldId(1)),
        Read::Value(CellValue::Text("edited-value"))
    );
    assert_eq!(host_a.backend.row_version(RowId(5)), Some(RecordVersion(2)));
    assert_eq!(
        host_b.backend.cell(RowId(5), FieldId(1)),
        Read::Value(CellValue::Text("edited-value"))
    );

    // Undo MUST restore RowId(5) to "item-04" at v3 on BOTH hosts!
    let undo_step = TraceStep::KeyDown {
        key: KeyCode::Undo,
        modifiers: Modifiers::CTRL,
        ime_composing: false,
    };
    assert_eq!(host_a.step(&undo_step), host_b.step(&undo_step));
    assert_eq!(
        host_a.backend.cell(RowId(5), FieldId(1)),
        Read::Value(CellValue::Text("item-04"))
    );
    assert_eq!(host_a.backend.row_version(RowId(5)), Some(RecordVersion(3)));

    // Redo MUST reapply "edited-value" at v4 on BOTH hosts!
    let redo_step = TraceStep::KeyDown {
        key: KeyCode::Redo,
        modifiers: Modifiers::CTRL,
        ime_composing: false,
    };
    assert_eq!(host_a.step(&redo_step), host_b.step(&redo_step));
    assert_eq!(
        host_a.backend.cell(RowId(5), FieldId(1)),
        Read::Value(CellValue::Text("edited-value"))
    );
    assert_eq!(host_a.backend.row_version(RowId(5)), Some(RecordVersion(4)));

    // Sort + Filter + Reorder + Row height override
    for step in [
        TraceStep::SetSort(SortSpec::single(SortKeySpec {
            field: FieldId(0),
            direction: SortDirection::Ascending,
            ..SortKeySpec::default()
        })),
        TraceStep::SetFilter(Some((
            FilterId(1),
            FilterExpr::Predicate {
                field: FieldId(1),
                op: FilterOp::Contains(Box::from("edited")),
            },
        ))),
        TraceStep::ReorderColumn {
            col_id: ColId(3),
            new_index: 1,
        },
        TraceStep::SetRowHeightOverride {
            occurrence: OccurrenceId(5),
            height_subpx: 48 * SUBPX_PER_PX,
        },
    ] {
        assert_eq!(host_a.step(&step), host_b.step(&step));
    }
    assert_eq!(host_a.engine.prepared().unwrap().row_count(), 1);
    assert_eq!(
        host_a.engine.prepared().unwrap().row_id_at(ViewRank(0)),
        Some(RowId(5))
    );
}

#[test]
fn dual_host_replay_handles_40_consecutive_wheel_events_and_real_drag_resize_commit_and_cancel() {
    let cols = standard_pinned_columns(3);
    let make_backend = || {
        let mut table = OwnedTableSource::new(SourceId(2), 5);
        for i in 0..200_i64 {
            table.insert_row(vec![
                OwnedValue::Int(i),
                OwnedValue::Text(Box::from("row")),
                OwnedValue::Float(0.0),
                OwnedValue::Bool(false),
                OwnedValue::Text(Box::from("r")),
            ]);
        }
        table
    };

    // P0-13 regression: 40 consecutive non-zero Wheel events MUST drain effects cleanly without panicking!
    let mut trace = vec![TraceStep::SetViewport(Viewport {
        width_subpx: 800 * SUBPX_PER_PX,
        height_subpx: 400 * SUBPX_PER_PX,
        header_row_height_subpx: 28 * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    })];
    for _ in 0..40 {
        trace.push(TraceStep::Wheel {
            dx_subpx: 0,
            dy_subpx: 1,
            unit: WheelUnit::Lines,
            modifiers: Modifiers::NONE,
        });
    }

    // P1-09 regression: live drag-resize on Left column ColId(1) (handle [92, 96) inside Left pane, header y=10px)
    // Preview MUST NOT cancel its own drag; PointerUp MUST commit the new width (+40px => 136px)!
    trace.push(TraceStep::PointerDown {
        pointer: PointerId(1),
        phys_x: 94,
        phys_y: 10,
        button: PointerButton::Primary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    });
    trace.push(TraceStep::PointerMove {
        pointer: PointerId(1),
        phys_x: 114,
        phys_y: 10,
        modifiers: Modifiers::NONE,
    });
    trace.push(TraceStep::PointerMove {
        pointer: PointerId(1),
        phys_x: 134,
        phys_y: 10,
        modifiers: Modifiers::NONE,
    });
    trace.push(TraceStep::PointerUp {
        pointer: PointerId(1),
        phys_x: 134,
        phys_y: 10,
        button: PointerButton::Primary,
        modifiers: Modifiers::NONE,
    });

    let (mut host_a, mut host_b, _) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Host,
        make_backend,
        &trace,
    );
    assert_eq!(host_a.engine.viewport().scroll_y, SubPx::from_px(40 * 24));
    assert_eq!(
        host_a.engine.manual_width(ColId(1)),
        Some(136 * SUBPX_PER_PX),
        "live column resize drag must commit new width"
    );
    assert_eq!(
        host_b.engine.manual_width(ColId(1)),
        Some(136 * SUBPX_PER_PX)
    );

    // P1-10 regression: drag Flex ColId(2) then press Escape -> manual_width(ColId(2)) MUST remain None!
    let col2_handle_x =
        (host_a.engine.solved_columns().edges[2] / u64::from(SUBPX_PER_PX)) as i32 - 1;
    for step in [
        TraceStep::PointerDown {
            pointer: PointerId(2),
            phys_x: col2_handle_x,
            phys_y: 10,
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerMove {
            pointer: PointerId(2),
            phys_x: col2_handle_x + 30,
            phys_y: 10,
            modifiers: Modifiers::NONE,
        },
        TraceStep::KeyDown {
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
    ] {
        assert_eq!(host_a.step(&step), host_b.step(&step));
    }
    assert_eq!(
        host_a.engine.manual_width(ColId(2)),
        None,
        "cancelling resize on Flex column must not freeze it into a manual width"
    );
    let _ = SimHost::new(
        SimHostMode::ImmediatePull,
        cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Host,
        make_backend(),
    );
}

#[test]
fn dual_host_replay_dag_treegrid_preserves_independent_occurrences_and_filter_reversibility() {
    let cols = standard_pinned_columns(2);
    let make_backend = || {
        let mut tree = OwnedTreeSource::new(SourceId(77), 4);
        let root_a = tree.insert_entity(vec![
            OwnedValue::Text(Box::from("SceneA")),
            OwnedValue::Text(Box::from("group")),
            OwnedValue::Int(1),
            OwnedValue::Text(Box::from("ok")),
        ]);
        let root_b = tree.insert_entity(vec![
            OwnedValue::Text(Box::from("SceneB")),
            OwnedValue::Text(Box::from("group")),
            OwnedValue::Int(2),
            OwnedValue::Text(Box::from("ok")),
        ]);
        let mesh42 = tree.insert_entity(vec![
            OwnedValue::Text(Box::from("Mesh42")),
            OwnedValue::Text(Box::from("shared")),
            OwnedValue::Int(42),
            OwnedValue::Text(Box::from("ok")),
        ]);
        let occ_a = tree.attach_occurrence(root_a, None, 0);
        let occ_b = tree.attach_occurrence(root_b, None, 1);
        let _occ_mesh_a = tree.attach_occurrence(mesh42, Some(occ_a), 0);
        let _occ_mesh_b = tree.attach_occurrence(mesh42, Some(occ_b), 0);
        tree
    };

    let trace = vec![
        TraceStep::ToggleExpand(OccurrenceId(1)),
        TraceStep::SetFilter(Some((
            FilterId(10),
            FilterExpr::Predicate {
                field: FieldId(0),
                op: FilterOp::Contains(Box::from("Mesh42")),
            },
        ))),
        TraceStep::SetFilter(None),
    ];

    let (host_a, host_b, _) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Host,
        make_backend,
        &trace,
    );
    assert_eq!(host_a.engine.prepared().unwrap().row_count(), 3);
    assert_eq!(host_b.engine.prepared().unwrap().row_count(), 3);
}

#[test]
fn complexity_scaling_verify_output_sensitive_projection_and_chunked_seek() {
    let fixed_1m = RowAxis::fixed(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    assert_eq!(fixed_1m.logical_index_bytes(), 0);
    assert_eq!(
        fixed_1m.locate(SubPx(500_000 * 24 * u64::from(SUBPX_PER_PX) + 7)),
        Some((500_000, SubPx(7)))
    );

    let chunked_1m = RowAxis::chunked_uniform(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    assert!(
        chunked_1m.logical_index_bytes() <= 4_100_000,
        "Chunked256 index too large: {} bytes",
        chunked_1m.logical_index_bytes()
    );

    let cols = standard_pinned_columns(198);
    let solved = solve_column_widths(
        &cols,
        u64::from(1280 * SUBPX_PER_PX),
        120 * u64::from(SUBPX_PER_PX),
        &[],
    )
    .unwrap();
    let vp = Viewport {
        width_subpx: 1280 * SUBPX_PER_PX,
        height_subpx: 720 * SUBPX_PER_PX,
        header_row_height_subpx: 26 * SUBPX_PER_PX,
        scroll_y: SubPx(12_000 * 24 * u64::from(SUBPX_PER_PX)),
        scale: ScaleQ16::ONE,
        overscan_rows: 2,
        overscan_cols: 1,
        ..Viewport::default()
    };
    let token = gridloom_core::FrameToken {
        instance_id: 0,
        source: SourceId(1),
        data_rev: 1,
        order_rev: None,
        membership_rev: None,
        topology_rev: 0,
        semantic_rev: 0,
        query_epoch: 1,
        paging_epoch: 1,
        view_epoch: 1,
        layout_epoch: 1,
        frame_id: 1,
    };
    let input_small = ProjectionInput {
        token,
        rows: &RowAxis::fixed(20_000, 24 * SUBPX_PER_PX).unwrap(),
        columns: &solved,
        headers: None,
        viewport: vp,
        vertical_layout: gridloom_core::VerticalLayout::new(vp.height_subpx, 0, 0, 0),
        pinned_top_axis: None,
        pinned_bottom_axis: None,
        interaction_residents: &[],
        pinned_resident_ranks: &[],
        group_spans: None,
        resize_handle_half_width_subpx: 4 * SUBPX_PER_PX,
    };
    let input_large = ProjectionInput {
        rows: &chunked_1m,
        ..input_small
    };
    let req_small = compute_frame_requirements(&input_small, 0).unwrap();
    let req_large = compute_frame_requirements(&input_large, 0).unwrap();
    assert_eq!(req_small, req_large);

    let mut bufs = FrameBuffers::with_requirements(req_large);
    let snap = project_into(&input_large, &mut bufs).unwrap();
    assert!(snap.rows.len() <= 40);
    assert!(snap.cols.len() <= 20);
}

#[test]
fn dual_host_replay_exercises_keyboard_f2_edit_and_space_selection() {
    // P2-I: Verify ReplayHost supplies live focus_hit_hint on KeyDown/TextInput so F2 opens
    // edit and Space toggles row selection identically across both hosts!
    let cols = standard_pinned_columns(3);
    let make_backend = || {
        let mut table = OwnedTableSource::new(SourceId(808), 5);
        for i in 0..20_i64 {
            table.insert_row(vec![
                OwnedValue::Int(i),
                OwnedValue::Text(Box::from(format!("row_{i}"))),
                OwnedValue::Int(i * 10),
                OwnedValue::Text(Box::from("init")),
                OwnedValue::Int(1),
            ]);
        }
        table
    };

    let steps = vec![
        TraceStep::SetViewport(Viewport {
            width_subpx: 960 * SUBPX_PER_PX,
            height_subpx: 480 * SUBPX_PER_PX,
            header_row_height_subpx: 26 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            overscan_rows: 2,
            overscan_cols: 1,
            ..Viewport::default()
        }),
        // Single-click editable Center cell at rank 2 (y = 26 + 2*24 + 12 = 86), col 2 (x = 120).
        TraceStep::PointerDown {
            pointer: PointerId(1),
            phys_x: 120,
            phys_y: 86,
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerUp {
            pointer: PointerId(1),
            phys_x: 120,
            phys_y: 86,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        // Press Space to select focused row (RowId(3)).
        TraceStep::KeyDown {
            key: KeyCode::Space,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        // Press F2 to open keyboard edit overlay on focused editable cell!
        TraceStep::KeyDown {
            key: KeyCode::F2,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        TraceStep::TextInput {
            text: "via_f2".into(),
            ime_composing: false,
        },
        TraceStep::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
    ];

    let (imm, ret, digests) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Grid(HistoryBudget::default()),
        make_backend,
        &steps,
    );
    assert_eq!(digests.len(), steps.len());
    assert!(
        imm.engine
            .interaction()
            .selection
            .selected_rows
            .contains(&RowId(3)),
        "Space must select focused RowId(3)"
    );
    assert_eq!(
        imm.backend.cell(RowId(3), FieldId(1)),
        Read::Value(CellValue::Text("via_f2")),
        "F2 keyboard edit must commit to focused RowId(3) FieldId(1)"
    );
    assert_eq!(
        ret.backend.cell(RowId(3), FieldId(1)),
        Read::Value(CellValue::Text("via_f2"))
    );
    assert_eq!(imm.engine.interaction().undo().unwrap().undo_len(), 1);
}

#[test]
fn arrow_sort_f2_keeps_the_same_edit_identity() {
    let key = |key| TraceStep::KeyDown {
        key,
        modifiers: Modifiers::NONE,
        ime_composing: false,
    };
    let steps = [
        TraceStep::PointerDown {
            pointer: PointerId(1),
            phys_x: 120,
            phys_y: 40,
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerUp {
            pointer: PointerId(1),
            phys_x: 120,
            phys_y: 40,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        key(KeyCode::ArrowDown),
        TraceStep::SetSort(SortSpec::single(SortKeySpec {
            field: FieldId(0),
            direction: SortDirection::Descending,
            ..Default::default()
        })),
        key(KeyCode::F2),
    ];
    let (a, b, _) = run_dual_host_replay(
        &standard_pinned_columns(3),
        24 * SUBPX_PER_PX,
        HistoryOwner::Host,
        || {
            let mut table = OwnedTableSource::new(SourceId(81), 5);
            for i in 0..6 {
                table.insert_row(vec![OwnedValue::Int(i); 5]);
            }
            table
        },
        &steps,
    );
    for host in [a, b] {
        let edit = host.engine.active_edit().unwrap();
        assert_eq!(
            (edit.target.row, edit.origin.occurrence, edit.origin.col),
            (RowId(2), OccurrenceId(2), ColId(2))
        );
        assert_eq!(host.engine.navigation_target(), Some((ViewRank(4), 1)));
    }
}
