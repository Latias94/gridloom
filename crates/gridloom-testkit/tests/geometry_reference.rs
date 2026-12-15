use gridloom_core::{
    CellRange, ColId, ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, FieldId, FrameBuffers,
    FrameToken, GroupId, GroupSpan, GroupSpanIndex, HeaderId, HeaderKind, LayoutDirection, PinZone,
    ProjectionInput, RowAxis, ScaleQ16, SubPx, VerticalLayout, ViewRank, Viewport, WidthPolicy,
    compile_headers, compute_frame_requirements, project_into_with_view_and_selections,
    solve_column_widths,
};
use gridloom_testkit::geometry_reference::{
    GeometryInput, GeometryReference, RawColumn, RawHeader,
};
use gridloom_testkit::oracle::DPI_SCALES;

fn raw_column(id: u32, pin: PinZone, width: u32) -> RawColumn {
    RawColumn {
        id: ColId(id),
        pin,
        width,
        resizable: true,
    }
}

#[test]
fn pixels_match_independent_reference_in_both_directions_and_every_dpi() {
    let columns = [
        raw_column(1, PinZone::Left, 153),
        raw_column(2, PinZone::Center, 211),
        raw_column(3, PinZone::Center, 64),
        raw_column(4, PinZone::Center, 281),
        raw_column(5, PinZone::Center, 133),
        raw_column(6, PinZone::Right, 64),
        raw_column(7, PinZone::Right, 109),
    ];
    let defs = columns.map(|col| ColumnDef {
        id: col.id,
        field: FieldId(col.id.0),
        width: WidthPolicy::Fixed(col.width),
        min_subpx: 1,
        max_subpx: 1_000,
        pin: col.pin,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    });
    let leaves = columns.map(|col| (col.id, col.pin));
    let headers = compile_headers(
        &leaves,
        &[ColumnGroup {
            id: HeaderId(1),
            children: columns[..4]
                .iter()
                .map(|col| ColumnGroupChild::Leaf(col.id))
                .collect(),
        }],
    )
    .unwrap();
    assert!(
        headers.rows[1]
            .iter()
            .any(|header| matches!(header.kind, HeaderKind::Placeholder(_)))
    );
    let mut raw_headers = vec![RawHeader {
        kind: HeaderKind::Group(HeaderId(1)),
        columns: 0..4,
        levels: 0..1,
    }];
    raw_headers.extend(columns.iter().enumerate().map(|(index, col)| RawHeader {
        kind: HeaderKind::Leaf(col.id),
        columns: index..index + 1,
        levels: u16::from(index < 4)..2,
    }));
    let heights = [
        &[103_u32, 72][..],
        &[209, 130, 145, 192, 104, 305, 91, 457, 118][..],
        &[119, 89][..],
    ];
    let [top, body, bottom] =
        heights.map(|heights| RowAxis::chunked_from_heights(heights).unwrap());
    let spans = [
        GroupSpan {
            id: GroupId(1),
            depth: 0,
            start_rank: ViewRank(0),
            end_rank: ViewRank(5),
        },
        GroupSpan {
            id: GroupId(2),
            depth: 1,
            start_rank: ViewRank(1),
            end_rank: ViewRank(4),
        },
        GroupSpan {
            id: GroupId(3),
            depth: 0,
            start_rank: ViewRank(5),
            end_rank: ViewRank(9),
        },
    ];
    let groups = GroupSpanIndex::new(vec![vec![spans[0], spans[2]], vec![spans[1]]]).unwrap();
    let mut buffers = FrameBuffers::default();
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        for scale in DPI_SCALES {
            for (width, height, scroll_x, scroll_y) in [
                (841, 800, 82, 362),
                (950, 802, 0, 719),
                (841, 505, 111, 0),
                (841, 250, 111, 0),
            ] {
                let solved = solve_column_widths(&defs, u64::from(width), 0, &[]).unwrap();
                let input = ProjectionInput {
                    token: FrameToken::default(),
                    rows: &body,
                    columns: &solved,
                    headers: Some(&headers),
                    viewport: Viewport {
                        width_subpx: width,
                        height_subpx: height,
                        header_row_height_subpx: 91,
                        direction,
                        scroll_x: SubPx(scroll_x),
                        scroll_y: SubPx(scroll_y),
                        scale: ScaleQ16::try_from_f32(scale).unwrap(),
                        overscan_rows: 1,
                        overscan_cols: 1,
                        max_sticky_depth: 2,
                    },
                    vertical_layout: VerticalLayout::new(
                        height,
                        182,
                        top.total_extent().0,
                        bottom.total_extent().0,
                    ),
                    pinned_top_axis: Some(&top),
                    pinned_bottom_axis: Some(&bottom),
                    pinned_resident_ranks: &[],
                    interaction_residents: &[],
                    group_spans: Some(&groups),
                    resize_handle_half_width_subpx: 207,
                };
                let range = if scroll_x == 0 {
                    CellRange::from_corners(0, 0, 12, 6)
                } else {
                    CellRange::from_corners(0, 0, 11, 3)
                };
                buffers.ensure_capacity(compute_frame_requirements(&input, 1).unwrap());
                let frame = project_into_with_view_and_selections(
                    &input,
                    None,
                    &[],
                    Some(range),
                    &mut buffers,
                )
                .unwrap();
                let reference = GeometryReference::new(GeometryInput {
                    size: (width, height),
                    header_row_height: 91,
                    header_depth: 2,
                    columns: &columns,
                    headers: &raw_headers,
                    rows: heights,
                    groups: &spans,
                    max_sticky_depth: 2,
                    handle_half_width: 207,
                    scroll: (scroll_x, scroll_y),
                    direction,
                    scale: f64::from(scale),
                });
                reference.assert_matches(&frame, range);
            }
        }
    }
}

#[test]
fn a_one_pixel_left_edge_handle_at_zero_survives_midpoint_splitting() {
    for pin in [PinZone::Center, PinZone::Right] {
        let cols = [raw_column(1, pin, 64), raw_column(2, pin, 64)];
        let defs = cols.map(|col| ColumnDef {
            id: col.id,
            field: FieldId(0),
            width: WidthPolicy::Fixed(col.width),
            min_subpx: 1,
            max_subpx: 128,
            pin,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        });
        let solved = solve_column_widths(&defs, 128, 0, &[]).unwrap();
        let headers = compile_headers(&cols.map(|col| (col.id, col.pin)), &[]).unwrap();
        let rows = RowAxis::fixed(1, 64).unwrap();
        let input = ProjectionInput {
            token: FrameToken::default(),
            rows: &rows,
            columns: &solved,
            headers: Some(&headers),
            viewport: Viewport {
                width_subpx: 128,
                height_subpx: 128,
                header_row_height_subpx: 64,
                direction: LayoutDirection::Rtl,
                ..Viewport::default()
            },
            vertical_layout: VerticalLayout::new(128, 64, 0, 0),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            pinned_resident_ranks: &[],
            interaction_residents: &[],
            group_spans: None,
            resize_handle_half_width_subpx: 256,
        };
        let mut buffers =
            FrameBuffers::with_requirements(compute_frame_requirements(&input, 0).unwrap());
        let frame = gridloom_core::project_into(&input, &mut buffers).unwrap();
        let id_at_zero = if pin == PinZone::Center {
            ColId(2)
        } else {
            ColId(1)
        };
        assert_eq!(frame.handles.len(), 2);
        assert_eq!(
            gridloom_core::hit_test(&frame, 0, 0),
            gridloom_core::HitTarget::ResizeHandle {
                token: frame.token,
                col_id: id_at_zero,
                pin,
                edge: gridloom_core::ResizeEdge::Left,
            }
        );
        assert_eq!(
            (frame.handles[0].phys_rect.x0, frame.handles[0].phys_rect.x1),
            (0, 1)
        );
    }
}
