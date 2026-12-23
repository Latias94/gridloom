use gridloom_core::*;

const H: u32 = 640;
const W: u32 = 6400;
const WIDTH: u32 = W * 4;
const HEIGHT: u32 = H * 5;
fn y(n: u64) -> SubPx {
    SubPx(n * u64::from(H))
}
fn x(n: u64) -> SubPx {
    SubPx(n * u64::from(W))
}

struct Rows {
    ids: Vec<RowId>,
    revision: u64,
}
impl Rows {
    fn new() -> Self {
        Self {
            ids: (100..148).map(RowId).collect(),
            revision: 1,
        }
    }
}
impl DataSource for Rows {
    fn source_id(&self) -> SourceId {
        SourceId(4)
    }
    fn revision(&self) -> u64 {
        self.revision
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(self.ids.len() as u64)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        self.ids
            .get(ordinal as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.ids.iter().position(|&r| r == row).map(|i| i as u64)
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.locate_row(row)
            .map_or(Read::Missing, |_| Read::Value(RecordVersion(1)))
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        let Some(i) = self.locate_row(row) else {
            return Read::Missing;
        };
        Read::Value(CellValue::UInt(match field.0 {
            0 => i / 12,
            1 => i / 6,
            _ => row.0,
        }))
    }
}
fn grid() -> GridEngine {
    let columns = (0..8)
        .map(|id| ColumnDef {
            id: ColId(id),
            field: FieldId(id),
            width: WidthPolicy::Fixed(W),
            min_subpx: 1,
            max_subpx: 4 * W,
            pin: match id {
                0 => PinZone::Left,
                7 => PinZone::Right,
                _ => PinZone::Center,
            },
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        })
        .collect();
    let mut g = GridEngine::new(columns, H)
        .unwrap()
        .with_pin_demotion_policy(PinDemotionPolicy::Never)
        .unwrap();
    g.set_viewport(Viewport {
        width_subpx: WIDTH,
        height_subpx: HEIGHT,
        ..Viewport::default()
    })
    .unwrap();
    g
}
fn prepare(g: &mut GridEngine, data: &Rows) {
    g.prepare(data, &mut EffectQueue::new(16)).unwrap();
}
fn grouped(depth: u8) -> GridEngine {
    let mut g = grid();
    g.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
    g.set_viewport(Viewport {
        max_sticky_depth: depth,
        ..g.viewport()
    })
    .unwrap();
    prepare(&mut g, &Rows::new());
    g
}
fn project<'a>(g: &GridEngine, buffers: &'a mut FrameBuffers) -> GridViewSnapshot<'a> {
    buffers.ensure_capacity(g.frame_requirements().unwrap());
    g.project_into(buffers).unwrap()
}

#[test]
fn sticky_merge_is_sorted_unique_with_residents_and_overscan() {
    let mut buffers = FrameBuffers::default();
    for depth in 0..=2 {
        let mut g = grouped(depth);
        for (start, overscan) in [(0, 0), (1, 0), (4, 0), (4, 4)] {
            g.set_viewport(Viewport {
                scroll_y: y(start),
                overscan_rows: overscan,
                ..g.viewport()
            })
            .unwrap();
            let s = project(&g, &mut buffers);
            assert_eq!(s.sticky.len(), usize::from(depth));
            let first = start.saturating_sub(u64::from(overscan));
            let expected: Vec<_> = (0..start + 5 + u64::from(overscan))
                .filter(|&r| r < u64::from(depth) || r >= first)
                .collect();
            assert_eq!(
                s.display_rows().map(|(b, _)| b.rank.0).collect::<Vec<_>>(),
                expected
            );
            for (row, sticky) in s.display_rows() {
                assert_eq!(sticky, row.rank.0 < u64::from(depth));
                if sticky {
                    let layer = s.sticky[row.rank.0 as usize];
                    assert!(row.visible);
                    assert_eq!(row.key, Some(DisplayKey::Group(layer.group_id)));
                    assert_eq!(row.group_depth, layer.depth);
                    assert_eq!(
                        (row.local_y0, row.local_y1, row.phys_y0, row.phys_y1),
                        (layer.local_y0, layer.local_y1, layer.phys_y0, layer.phys_y1)
                    );
                } else {
                    assert!(s.rows.contains(&row));
                }
            }
            assert_eq!(s.unoccluded_body_clip_y(), (10 * i32::from(depth), 50));
            assert_eq!(s.content_point_subpx(0, -1).1, y(start + u64::from(depth)));
            assert_eq!(s.content_point_subpx(0, 1920).1, y(start + 3));
        }
        let key = g.prepared().unwrap().display_key_at(ViewRank(0)).unwrap();
        g.set_resident_keys([key]);
        g.set_viewport(Viewport {
            scroll_y: y(9),
            overscan_rows: 0,
            ..g.viewport()
        })
        .unwrap();
        let s = project(&g, &mut buffers);
        let rows: Vec<_> = s.display_rows().collect();
        assert!(rows[0].0.pinned_resident);
        assert_eq!(rows[0].1, depth > 0);
        assert!(rows.windows(2).all(|pair| pair[0].0.rank < pair[1].0.rank));
        assert_eq!(rows.len(), 6 + usize::from(depth == 2));
    }
}

#[test]
fn sticky_jumps_and_minimal_reveal_handle_push_off_and_header_targets() {
    // Each outer group occupies 15 bands. Inner headers are at ranks 1 and 8.
    let mut g = grouped(2);
    for (rank, depth, offset) in [
        (0, 2, 0),
        (1, 2, 0),
        (4, 0, 4),
        (4, 1, 3),
        (4, 2, 2),
        (8, 2, 7),
        (9, 2, 7),
        (15, 1, 15),
        (15, 2, 15),
        (16, 2, 15),
    ] {
        assert_eq!(
            g.scroll_offset_for_rank(ViewRank(rank), SubPx::ZERO, HEIGHT, depth),
            Some(y(offset))
        );
    }
    assert_eq!(
        g.scroll_offset_for_rank(ViewRank(4), SubPx(7), HEIGHT, 2),
        Some(SubPx(y(2).0 + 7))
    );
    assert_eq!(
        g.scroll_offset_for_rank(ViewRank(59), SubPx(u64::MAX), HEIGHT, 2),
        Some(y(55))
    );
    assert_eq!(
        g.scroll_offset_for_rank(ViewRank(60), SubPx::ZERO, HEIGHT, 2),
        None
    );
    assert!(!g.scroll_to_row(ViewRank(60), SubPx::ZERO));
    let mut buffers = FrameBuffers::default();
    for (depth, outgoing, target, aligned) in [(1, 0, 15, 14), (2, 1, 8, 6)] {
        let pushed = SubPx(y(aligned).0 + u64::from(H) / 2);
        g.set_viewport(Viewport {
            scroll_y: pushed,
            max_sticky_depth: depth,
            ..g.viewport()
        })
        .unwrap();
        let s = project(&g, &mut buffers);
        let layer = s.sticky.last().unwrap();
        assert_eq!(layer.rank, ViewRank(outgoing));
        assert_eq!(layer.phys_y1 - layer.phys_y0, 5);
        let (band, _) = s
            .display_rows()
            .find(|(b, _)| b.rank == layer.rank)
            .unwrap();
        assert_eq!(band.clip_y0, i64::from(depth - 1) * i64::from(H));
        assert_eq!(
            g.reveal_row_scroll_offset(ViewRank(outgoing), pushed, HEIGHT, depth),
            Some(y(aligned))
        );
        assert_eq!(
            g.reveal_row_scroll_offset(ViewRank(target), pushed, HEIGHT, depth),
            Some(pushed)
        );
        assert!(g.scroll_to_row(ViewRank(target), SubPx::ZERO));
        let s = project(&g, &mut buffers);
        assert_eq!(s.sticky[usize::from(depth - 1)].rank, ViewRank(target));
        assert_eq!(s.scroll.1, y(aligned + 1));
    }
    for (rank, current, depth, expected) in [
        (4, 4, 1, 3),
        (4, 4, 2, 2),
        (4, 2, 2, 2),
        (0, 3, 2, 3),
        (1, 5, 2, 5),
        (7, 1, 2, 3),
        (59, 100, 2, 55),
    ] {
        assert_eq!(
            g.reveal_row_scroll_offset(ViewRank(rank), y(current), HEIGHT, depth),
            Some(y(expected))
        );
    }
    g.set_viewport(Viewport {
        height_subpx: H,
        scroll_y: SubPx::ZERO,
        ..g.viewport()
    })
    .unwrap();
    assert_eq!(project(&g, &mut buffers).unoccluded_body_clip_y(), (10, 10));
}

#[test]
fn identity_flat_lease_captures_survive_insert_and_reorder() {
    for action in 0..6 {
        let mut data = Rows::new();
        let mut g = grid();
        prepare(&mut g, &data);
        assert!(g.prepared().unwrap().is_identity_flat());
        let scroll = SubPx(y(8).0 + 17);
        match action {
            0 => g
                .scroll_to_with_source(&data, x(1), scroll, AnchorMode::Anchor)
                .unwrap(),
            1 => {
                g.scroll_to(x(1), scroll, AnchorMode::Anchor);
                g.capture_scroll_anchor_with_source(&data).unwrap();
            }
            2 => g
                .scroll_by_with_source(&data, i64::from(W), scroll.0 as i64)
                .unwrap(),
            3 => g
                .set_viewport_with_source(
                    &data,
                    Viewport {
                        scroll_y: scroll,
                        ..g.viewport()
                    },
                )
                .unwrap(),
            4 => assert!(
                g.scroll_to_row_with_source(&data, ViewRank(8), SubPx(17))
                    .unwrap()
            ),
            _ => {
                g.scroll_to(x(1), scroll, AnchorMode::Anchor);
                g.set_viewport_with_source(&data, g.viewport()).unwrap();
            }
        }
        data.ids.insert(0, RowId(900));
        data.ids.swap(9, 26);
        data.revision += 1;
        prepare(&mut g, &data);
        assert_eq!(
            g.viewport().scroll_y,
            SubPx(y(26).0 + 17),
            "action {action}"
        );
        assert_eq!(data.ids[26], RowId(108));
    }
}

#[test]
fn stale_scroll_leases_leave_frame_and_anchor_unchanged() {
    let mut data = Rows::new();
    let mut g = grid();
    assert_eq!(
        g.capture_scroll_anchor_with_source(&data),
        Err(PlanError::DirtyView)
    );
    prepare(&mut g, &data);
    g.scroll_to_with_source(&data, x(1), y(3), AnchorMode::Anchor)
        .unwrap();
    let before = (g.viewport(), g.current_token(), g.anchor_mode());
    data.revision += 1;
    data.ids.swap(3, 14);
    assert_eq!(
        g.capture_scroll_anchor_with_source(&data),
        Err(PlanError::StaleFrameToken)
    );
    assert!(
        g.scroll_to_with_source(&data, x(2), y(10), AnchorMode::FollowTail)
            .is_err()
    );
    assert!(g.scroll_by_with_source(&data, -30, -30).is_err());
    assert!(
        g.scroll_to_row_with_source(&data, ViewRank(7), y(0))
            .is_err()
    );
    assert!(
        g.set_viewport_with_source(&data, Viewport::default())
            .is_err()
    );
    assert_eq!(before, (g.viewport(), g.current_token(), g.anchor_mode()));
    prepare(&mut g, &data);
    assert_eq!(g.viewport().scroll_y, y(14));
}

#[test]
fn center_anchor_tracks_width_visibility_pin_and_order_in_both_directions() {
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let mut g = grid().with_direction(direction);
        assert_eq!(g.horizontal_anchor_mode(), HorizontalAnchorMode::ClampOnly);
        let offset = |n| SubPx(x(n).0 + 43);
        g.scroll_to(offset(2), y(0), AnchorMode::Anchor);
        g.set_column_width(ColId(1), 2 * W).unwrap();
        assert_eq!(g.viewport().scroll_x, offset(2));
        g.clear_column_width(ColId(1)).unwrap();
        let mut g = g.with_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
        let check = |g: &GridEngine, n| {
            assert_eq!(g.viewport().scroll_x, offset(n));
            let mut buffers = FrameBuffers::default();
            let s = project(g, &mut buffers);
            let leading = s.columns_in_pane(PinZone::Center)[0];
            assert_eq!(leading.col_id, ColId(3));
            assert_eq!(
                if direction == LayoutDirection::Ltr {
                    s.center_clip_subpx().0 - leading.local_x0
                } else {
                    leading.local_x1 - s.center_clip_subpx().1
                },
                43
            );
        };
        g.set_column_width(ColId(1), 2 * W).unwrap();
        check(&g, 3);
        g.clear_column_width(ColId(1)).unwrap();
        check(&g, 2);
        g.set_column_visible(ColId(1), false).unwrap();
        check(&g, 1);
        g.set_column_visible(ColId(1), true).unwrap();
        check(&g, 2);
        g.set_column_pin(ColId(2), PinZone::Left).unwrap();
        check(&g, 1);
        g.set_column_pin(ColId(2), PinZone::Center).unwrap();
        check(&g, 2);
        g.reorder_column(ColId(1), 5).unwrap();
        check(&g, 1);
        g.move_column_relative(ColId(1), ColId(3), direction == LayoutDirection::Ltr)
            .unwrap();
        check(&g, 2);
        g.reorder_column(ColId(3), 6).unwrap();
        assert_eq!(g.viewport().scroll_x, x(4));
        g.set_horizontal_anchor_mode(HorizontalAnchorMode::ClampOnly);
        assert_eq!(g.horizontal_anchor_mode(), HorizontalAnchorMode::ClampOnly);
    }
}

#[test]
fn pane_geometry_and_visual_lookup_round_trip_half_open_intervals() {
    let mut g = grid();
    prepare(&mut g, &Rows::new());
    let mut buffers = FrameBuffers::default();
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let rtl = direction == LayoutDirection::Rtl;
        g.set_viewport(Viewport {
            direction,
            scroll_x: x(1),
            scroll_y: y(1),
            header_row_height_subpx: H,
            ..g.viewport()
        })
        .unwrap();
        let s = project(&g, &mut buffers);
        let cols = g.solved_columns();
        assert_eq!(
            s.pane_clips_subpx,
            [(0, 6400), (6400, 19200), (19200, 25600)]
        );
        assert_eq!(cols.center_clip_subpx(WIDTH), s.center_clip_subpx());
        assert_eq!(cols.center_clip_subpx(W / 2), (3200, 3200));
        let expected = if rtl {
            vec![0, 3, 2, 7]
        } else {
            vec![0, 2, 3, 7]
        };
        let ids = |c: &ColBand| c.col_id.0;
        assert_eq!(
            s.columns_in_visual_order().map(ids).collect::<Vec<_>>(),
            expected
        );
        assert!(
            s.columns_in_visual_order()
                .rev()
                .map(ids)
                .eq(expected.into_iter().rev())
        );
        let mut both = s.columns_in_visual_order();
        assert_eq!(both.next().unwrap().pin, PinZone::Left);
        assert_eq!(both.next_back().unwrap().pin, PinZone::Right);
        assert_eq!(both.len(), 2);
        assert_eq!(s.column_by_visual_index(1), None);
        for band in s.cols {
            assert_eq!(s.column_by_visual_index(band.visual_col), Some(band));
            let i = band.display_col as usize;
            assert_eq!(
                cols.local_span_subpx(i..i + 1, WIDTH, s.scroll.0, direction),
                Some((band.local_x0, band.local_x1))
            );
            for local in [band.local_x0, band.local_x1 - 1] {
                let (gx, gy) = s.content_point_subpx(local, H.into());
                assert_eq!(gy, y(1));
                let ranges = cols.overlapping_cols(gx, SubPx(gx.0 + 1), direction);
                let v = band.visual_col as usize;
                assert_eq!(ranges[band.pin as usize], v..v + 1);
            }
        }
        assert_eq!(s.content_point_subpx(7, 0).0, SubPx(7));
        assert_eq!(
            s.content_point_subpx(6400, 0).0,
            SubPx(if rtl { 25599 } else { 12800 })
        );
        assert_eq!(s.content_point_subpx(19217, 0).0, SubPx(44817));
        assert_eq!(cols.local_span_subpx(0..2, WIDTH, x(1), direction), None);
        assert_eq!(cols.local_span_subpx(2..2, WIDTH, x(1), direction), None);
        assert_eq!(cols.local_span_subpx(7..9, WIDTH, x(1), direction), None);
        assert_eq!(
            cols.overlapping_cols(x(0), x(3), direction),
            [0..1, if rtl { 5..7 } else { 1..3 }, 0..0]
        );
        assert_eq!(
            cols.overlapping_cols(x(2), x(2), direction),
            [0..0, 0..0, 0..0]
        );
        assert_eq!(
            cols.overlapping_cols(x(0), SubPx(u64::MAX), direction),
            [0..1, 1..7, 7..8]
        );
        for (id, scroll, expected) in [(0, 1, 1), (7, 20, 4), (1, 2, 0), (3, 1, 1), (5, 1, 3)] {
            assert_eq!(
                g.reveal_column_scroll_offset(ColId(id), x(scroll), WIDTH),
                Some(x(expected))
            );
        }
    }
    g.set_column_visible(ColId(1), false).unwrap();
    assert_eq!(g.reveal_column_scroll_offset(ColId(1), x(1), WIDTH), None);
    assert_eq!(g.reveal_column_scroll_offset(ColId(99), x(1), WIDTH), None);
}

#[test]
fn external_headers_track_spanning_leaves_clips_and_overscan_without_header_height() {
    let mut g = grid();
    let group = ColumnGroup {
        id: HeaderId(10),
        children: vec![
            ColumnGroupChild::Leaf(ColId(0)),
            ColumnGroupChild::Group(ColumnGroup {
                id: HeaderId(11),
                children: (1..7).map(|i| ColumnGroupChild::Leaf(ColId(i))).collect(),
            }),
            ColumnGroupChild::Leaf(ColId(7)),
        ],
    };
    g.set_header_groups(vec![group]).unwrap();
    let mut buffers = FrameBuffers::default();
    let mut out = Vec::with_capacity(64);
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        g.set_viewport(Viewport {
            direction,
            scroll_x: x(2),
            overscan_cols: 1,
            header_row_height_subpx: 0,
            ..g.viewport()
        })
        .unwrap();
        assert_eq!(project(&g, &mut buffers).headers, []);
        let rows = g.project_logical_headers(false);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].len(), 3);
        for (cell, (pin, start, end)) in rows[0].iter().zip([
            (PinZone::Left, 0, 1),
            (PinZone::Center, 1, 7),
            (PinZone::Right, 7, 8),
        ]) {
            assert_eq!(cell.kind, HeaderKind::Group(HeaderId(10)));
            assert_eq!((cell.pin, cell.col_start, cell.col_end), (pin, start, end));
            assert!(cell.visible);
        }
        assert_eq!(rows[1][0].row_span, 2);
        assert_eq!(rows[2][0].kind, HeaderKind::Placeholder(ColId(0)));
        assert_eq!(rows[2][0].row_span, 0);
        assert_eq!(rows[2].len(), 4);
        let center = rows[1][1];
        assert_eq!(center.kind, HeaderKind::Group(HeaderId(11)));
        assert_eq!((center.clip_x0, center.clip_x1), (6400, 19200));
        assert_eq!(
            center.sticky_label_x_subpx,
            if direction == LayoutDirection::Rtl {
                19200
            } else {
                6400
            }
        );
        let overscan = g.project_logical_headers(true);
        assert_eq!(overscan[2].len(), 6);
        assert!(!overscan[2][1].visible && !overscan[2][4].visible);
        assert_eq!(overscan[2][2..4], rows[2][1..3]);
        assert!(
            overscan[2][1..5]
                .windows(2)
                .all(|pair| pair[0].local_x1 == pair[1].local_x0)
        );
        for include in [true, false] {
            g.project_logical_headers_into(include, &mut out);
            assert_eq!(out.capacity(), 64);
            assert!(
                out.iter()
                    .eq(if include { &overscan } else { &rows }.iter().flatten())
            );
        }
        g.set_viewport(Viewport {
            header_row_height_subpx: H,
            ..g.viewport()
        })
        .unwrap();
        let s = project(&g, &mut buffers);
        for f in s.headers {
            let cell = rows[f.depth as usize]
                .iter()
                .find(|c| c.pin == f.pin && c.kind == f.kind)
                .unwrap();
            assert_eq!((f.col_start, f.col_end), (cell.col_start, cell.col_end));
            assert_eq!(
                (f.local_rect.x0, f.local_rect.x1),
                (cell.local_x0, cell.local_x1)
            );
            assert_eq!(f.sticky_label_x_subpx, cell.sticky_label_x_subpx);
        }
    }
    g.set_viewport(Viewport {
        width_subpx: W / 2,
        header_row_height_subpx: 0,
        ..g.viewport()
    })
    .unwrap();
    let clipped = g.project_logical_headers(false);
    assert_eq!(clipped[0].len(), 2);
    assert!(clipped[0][0].visible);
    assert_eq!(clipped[0][1].pin, PinZone::Right);
    assert!(!clipped[0][1].visible);
    assert_eq!(clipped[0][1].clip_x0, clipped[0][1].clip_x1);
}

#[test]
fn pinned_axes_visual_heights_and_variable_page_steps() {
    let data = Rows::new();
    let mut g = grid();
    let top = [PinnedRowSpec::Summary(SummaryId(3))];
    let bottom = [PinnedRowSpec::Summary(SummaryId(4))];
    g.set_pinned_top_rows(top);
    g.set_pinned_bottom_rows(bottom);
    assert_eq!(g.pinned_row_specs(VerticalBand::PinnedTop), top);
    assert_eq!(g.pinned_row_specs(VerticalBand::PinnedBottom), bottom);
    assert_eq!(g.pinned_row_specs(VerticalBand::Body), []);
    assert!(g.row_axis_for_band(VerticalBand::Header).is_none());
    prepare(&mut g, &data);
    g.set_row_height_override(MeasureTarget::Summary(SummaryId(3)), H / 2)
        .unwrap();
    g.set_row_height_override(MeasureTarget::Summary(SummaryId(4)), H + H / 2)
        .unwrap();
    g.set_row_height_override_with_source(&data, OccurrenceId(101), 2 * H)
        .unwrap();
    for (rank, band, index, height) in [
        (0, VerticalBand::PinnedTop, 0, H / 2),
        (1, VerticalBand::Body, 0, H),
        (2, VerticalBand::Body, 1, H * 2),
        (49, VerticalBand::PinnedBottom, 0, H + H / 2),
    ] {
        assert_eq!(g.row_height_at(ViewRank(rank)), Some(height));
        assert_eq!(
            g.row_axis_for_band(band).unwrap().height_at(index),
            Some(height)
        );
    }
    assert_eq!(g.row_height_at(ViewRank(50)), None);
    for rank in [0, 49, 50] {
        assert_eq!(
            g.scroll_offset_for_rank(ViewRank(rank), y(0), HEIGHT, 0),
            None
        );
        assert_eq!(
            g.reveal_row_scroll_offset(ViewRank(rank), y(0), HEIGHT, 0),
            None
        );
        assert_eq!(g.page_row(ViewRank(rank), y(3).0, true), None);
        assert!(
            !g.scroll_to_row_with_source(&data, ViewRank(rank), y(0))
                .unwrap()
        );
    }
    let axis = g.row_axis();
    assert_eq!(axis.overlapping_rows(y(1), y(3)), 1..2);
    assert_eq!(axis.overlapping_rows(SubPx(639), SubPx(1921)), 0..3);
    assert_eq!(axis.overlapping_rows(y(48), SubPx(u64::MAX)), 47..48);
    assert!(axis.overlapping_rows(y(1), y(1)).is_empty());
    assert!(axis.overlapping_rows(y(4), y(1)).is_empty());
    assert!(axis.overlapping_rows(y(49), SubPx(u64::MAX)).is_empty());
    for (rank, step, forward, expected) in [
        (1, y(3).0, true, 3),
        (3, y(3).0, false, 1),
        (2, 1, true, 3),
        (2, 0, true, 2),
        (2, u64::MAX, false, 1),
        (2, u64::MAX, true, 48),
    ] {
        assert_eq!(
            g.page_row(ViewRank(rank), step, forward),
            Some(ViewRank(expected))
        );
    }
    assert_eq!(
        g.reveal_row_scroll_offset(ViewRank(3), y(0), HEIGHT, 0),
        Some(y(1))
    );
    assert!(g.scroll_to_row(ViewRank(48), y(0)));
    assert_eq!(g.viewport().scroll_y, y(46));
    let mut buffers = FrameBuffers::default();
    let s = project(&g, &mut buffers);
    assert_eq!(s.content_point_subpx(0, 321).1, SubPx(y(46).0 + 1));
}

#[test]
fn selection_identity_survives_pane_splits_and_culled_ranges() {
    let mut g = grid();
    prepare(&mut g, &Rows::new());
    for (i, row) in [1, 20, 2, 3].into_iter().enumerate() {
        assert!(g.begin_selection_range(row, 0, i != 0));
        assert!(g.extend_selection_range(row, 7));
    }
    let mut buffers = FrameBuffers::default();
    let s = project(&g, &mut buffers);
    assert_eq!(s.selections.len(), 9);
    for (chunk, index) in s.selections.as_chunks::<3>().0.iter().zip([0, 2, 3]) {
        for (fragment, pin) in chunk
            .iter()
            .zip([PinZone::Left, PinZone::Center, PinZone::Right])
        {
            assert_eq!(fragment.pin, pin);
            assert_eq!(fragment.range_index, index);
            assert_eq!(fragment.active, index == 3);
        }
    }
}
#[test]
fn lease_upgrades_a_pending_gap_after_deferred_identity_heights() {
    let mut data = Rows::new();
    let mut g = grid();
    prepare(&mut g, &data);
    g.scroll_to(x(0), SubPx(y(8).0 + 13), AnchorMode::Anchor);
    g.set_row_height_override(OccurrenceId(101), 2 * H).unwrap();
    g.set_default_row_height(H + 10).unwrap();
    g.capture_scroll_anchor_with_source(&data).unwrap();
    data.ids.swap(8, 20);
    data.revision += 1;
    prepare(&mut g, &data);
    assert_eq!(
        g.viewport().scroll_y.0,
        g.row_axis().prefix(20).unwrap().0 + 13
    );
}

#[test]
fn unequal_group_heights_align_each_slot_relative_to_the_pinned_body() {
    let mut g = grouped(2);
    let data = Rows::new();
    g.set_pinned_top_rows([PinnedRowSpec::Summary(SummaryId(1))]);
    g.set_pinned_bottom_rows([PinnedRowSpec::Summary(SummaryId(2))]);
    g.set_viewport(Viewport {
        height_subpx: 10 * H,
        header_row_height_subpx: H,
        ..g.viewport()
    })
    .unwrap();
    prepare(&mut g, &data);
    for (rank, height) in [(1, 2 * H), (2, H / 2), (9, H + 9)] {
        let Some(DisplayKey::Group(id)) = g.prepared().unwrap().display_key_at(ViewRank(rank))
        else {
            panic!("expected a group")
        };
        g.set_row_height_override(MeasureTarget::Group(id), height)
            .unwrap();
    }
    let mut buffers = FrameBuffers::default();
    for rank in [1, 2, 6, 9, 10, 16, 17, 18] {
        assert!(g.scroll_to_row(ViewRank(rank), SubPx::ZERO));
        let s = project(&g, &mut buffers);
        let (row, sticky) = s
            .display_rows()
            .find(|(r, _)| r.rank == ViewRank(rank))
            .unwrap();
        let expected = if sticky {
            s.sticky
                .iter()
                .find(|layer| layer.rank == row.rank)
                .unwrap()
                .clip_y0
        } else {
            s.body_clip_y_subpx.0 + s.sticky_inset_subpx
        };
        assert_eq!(row.local_y0, expected);
        assert_eq!(
            g.reveal_row_scroll_offset(row.rank, s.scroll.1, 10 * H, 2),
            Some(s.scroll.1)
        );
    }
}
