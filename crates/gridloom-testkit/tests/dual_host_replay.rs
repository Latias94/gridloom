//! Deterministic dual-host replay tests and executable algorithmic complexity checks.

use gridloom::{OwnedTableSource, OwnedTreeSource};
use gridloom_core::{
    CellValue, ColId, DataSource, FieldId, FilterExpr, FilterId, FilterOp, FrameBuffers,
    HistoryBudget, HistoryOwner, KeyCode, Modifiers, OccurrenceId, OwnedValue, PointerButton,
    PointerId, ProjectionInput, Read, RowAxis, SUBPX_PER_PX, ScaleQ16, SortDirection, SortKeySpec,
    SortSpec, SourceId, SubPx, Viewport, WheelUnit, compute_frame_requirements, project_into,
    solve_column_widths,
};
use gridloom_testkit::replay::{TraceStep, run_dual_host_replay};
use gridloom_testkit::standard_pinned_columns;

#[test]
fn dual_host_replay_flat_grid_edit_sort_resize_undo_is_bit_identical() {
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

    let trace = vec![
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
        // Wheel scroll + double-click to edit an editable center cell
        TraceStep::Wheel {
            dx_subpx: 0,
            dy_subpx: 4,
            unit: WheelUnit::Lines,
            modifiers: Modifiers::NONE,
        },
        TraceStep::PointerDown {
            pointer: PointerId(1),
            phys_x: 220,
            phys_y: 90,
            button: PointerButton::Primary,
            click_count: 2,
            modifiers: Modifiers::NONE,
        },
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
        // Undo & Redo via Grid-owned OCC stack
        TraceStep::KeyDown {
            key: KeyCode::Undo,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        TraceStep::KeyDown {
            key: KeyCode::Redo,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        // Sort + filter + column reorder + height override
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
            occurrence: OccurrenceId(1),
            height_subpx: 48 * SUBPX_PER_PX,
        },
    ];

    let (host_a, host_b, digests) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Grid(HistoryBudget::default()),
        make_backend,
        &trace,
    );
    assert_eq!(digests.len(), trace.len());
    // Filter matched the single edited row on BOTH hosts identically!
    assert_eq!(host_a.engine.prepared().unwrap().row_count(), 1);
    assert_eq!(host_b.engine.prepared().unwrap().row_count(), 1);
    let row_a = host_a
        .engine
        .prepared()
        .unwrap()
        .row_id_at(gridloom_core::ViewRank(0))
        .unwrap();
    assert_eq!(
        host_a.backend.cell(row_a, FieldId(1)),
        Read::Value(CellValue::Text("edited-value"))
    );
    assert_eq!(
        host_b.backend.cell(row_a, FieldId(1)),
        Read::Value(CellValue::Text("edited-value"))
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
        // Expand SceneA only (OccurrenceId(1)), keeping SceneB (OccurrenceId(2)) collapsed
        TraceStep::ToggleExpand(OccurrenceId(1)),
        // Filter for "Mesh42" -> auto-expands BOTH SceneA and SceneB paths
        TraceStep::SetFilter(Some((
            FilterId(10),
            FilterExpr::Predicate {
                field: FieldId(0),
                op: FilterOp::Contains(Box::from("Mesh42")),
            },
        ))),
        // Clear filter -> restores exact base intent (SceneA expanded, SceneB collapsed!)
        TraceStep::SetFilter(None),
    ];

    let (host_a, host_b, _) = run_dual_host_replay(
        &cols,
        24 * SUBPX_PER_PX,
        HistoryOwner::Host,
        make_backend,
        &trace,
    );
    // Base intent restored: SceneA, Mesh42(under A), SceneB -> 3 visible rows!
    assert_eq!(host_a.engine.prepared().unwrap().row_count(), 3);
    assert_eq!(host_b.engine.prepared().unwrap().row_count(), 3);
}

#[test]
fn complexity_scaling_verify_output_sensitive_projection_and_chunked_seek() {
    // Structural algorithmic verification (no fragile wall-clock thresholds):
    // 1. Fixed RowAxis has 0 B logical index regardless of N = 1_000_000.
    let fixed_1m = RowAxis::fixed(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    assert_eq!(fixed_1m.logical_index_bytes(), 0);
    assert_eq!(
        fixed_1m.locate(SubPx(500_000 * 24 * u64::from(SUBPX_PER_PX) + 7)),
        Some((500_000, SubPx(7)))
    );

    // 2. Chunked256 RowAxis at 1M rows uses <= 4.1 MiB (4 bytes/row + block Fenwick directory).
    let chunked_1m = RowAxis::chunked_uniform(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    assert!(
        chunked_1m.logical_index_bytes() <= 4_100_000,
        "Chunked256 index too large: {} bytes",
        chunked_1m.logical_index_bytes()
    );

    // 3. Projection output size is O(V) (independent of N = 1_000 vs N = 1_000_000).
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
        source: SourceId(1),
        data_rev: 1,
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
        pinned_resident_ranks: &[],
        sticky_groups: &[],
        resize_handle_half_width_subpx: 4 * SUBPX_PER_PX,
    };
    let input_large = ProjectionInput {
        rows: &chunked_1m,
        ..input_small
    };
    let req_small = compute_frame_requirements(&input_small, 0).unwrap();
    let req_large = compute_frame_requirements(&input_large, 0).unwrap();
    assert_eq!(
        req_small, req_large,
        "projection requirements must be O(V), independent of N"
    );

    let mut bufs = FrameBuffers::with_requirements(req_large);
    let snap = project_into(&input_large, &mut bufs).unwrap();
    assert!(
        snap.rows.len() <= 40,
        "projected rows should match viewport + overscan"
    );
    assert!(
        snap.cols.len() <= 20,
        "projected cols should match viewport + overscan"
    );
}
