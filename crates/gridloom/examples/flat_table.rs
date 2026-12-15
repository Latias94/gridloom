//! Read-only table projection, sorting, filtering, and hit-testing over a Rust slice.

use gridloom::prelude::*;

struct ServiceRow {
    id: u64,
    name: &'static str,
    region: &'static str,
    latency_ms: i64,
}

fn main() -> Result<(), GridError> {
    let rows = [
        ServiceRow {
            id: 101,
            name: "api-gateway",
            region: "us-east",
            latency_ms: 18,
        },
        ServiceRow {
            id: 102,
            name: "auth-edge",
            region: "eu-west",
            latency_ms: 42,
        },
        ServiceRow {
            id: 103,
            name: "billing-core",
            region: "us-east",
            latency_ms: 9,
        },
        ServiceRow {
            id: 104,
            name: "search-index",
            region: "ap-east",
            latency_ms: 27,
        },
    ];

    // Zero-copy read-only lease with O(log N) stable RowId lookup.
    let source = SliceSource::new(SourceId(1), 1, &rows, |row, field| match field.0 {
        0 => CellValue::Text(row.name),
        1 => CellValue::Text(row.region),
        _ => CellValue::Int(row.latency_ms),
    })
    .with_row_id_indexed(|row, _| RowId(row.id));

    let columns = vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(160 * SUBPX_PER_PX),
            min_subpx: 80 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 100 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(3),
            field: FieldId(2),
            width: WidthPolicy::Fixed(110 * SUBPX_PER_PX),
            min_subpx: 80 * SUBPX_PER_PX,
            max_subpx: 300 * SUBPX_PER_PX,
            pin: PinZone::Right,
            visible: true,
            pin_priority: 5,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];

    let mut table = TableView::new(columns, 28 * SUBPX_PER_PX)?;
    table.set_viewport(Viewport {
        width_subpx: 480 * SUBPX_PER_PX,
        height_subpx: 220 * SUBPX_PER_PX,
        header_row_height_subpx: 32 * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    })?;

    // Sort by latency ascending and filter to services under 40 ms.
    table.toggle_sort(ColId(3), false);
    table.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(2),
            op: FilterOp::NumberRange {
                min: None,
                max: Some(NumericBound::Int(40)),
            },
        },
    )));
    table.prepare(&source)?;

    // Pre-allocate caller-owned buffers once; steady-state project_into + hit_test allocate 0 bytes.
    let mut buffers = FrameBuffers::with_requirements(table.frame_requirements()?);
    let snapshot = table.project_into(&mut buffers)?;

    println!(
        "Projected {} visible rows across {} columns (token frame_id={}):",
        snapshot.rows.len(),
        snapshot.cols.len(),
        snapshot.token.frame_id
    );
    for band in snapshot.rows {
        let row_id = table
            .prepared()
            .and_then(|p| p.row_info(band.rank, Some(&source)))
            .and_then(|info| info.row)
            .expect("resident row");
        println!(
            "  rank={} y={}..{} service={:?} region={:?} latency_ms={:?}",
            band.rank.0,
            band.local_y0,
            band.local_y1,
            source.cell(row_id, FieldId(0)).value(),
            source.cell(row_id, FieldId(1)).value(),
            source.cell(row_id, FieldId(2)).value(),
        );
    }

    let hit = table.hit_test(&snapshot, 20, 42);
    let resolved = table.resolve_hit(&source, hit)?;
    println!("Hit at (20, 42) -> {resolved:?}");
    Ok(())
}
