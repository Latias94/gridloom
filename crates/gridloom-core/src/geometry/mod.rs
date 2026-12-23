//! Three-pane pinned geometry, watertight DPI snapping, zero-alloc `project_into`, and `hit_test`.

use alloc::vec::Vec;

use crate::axis::RowAxis;
use crate::column::{CompiledHeaders, HeaderKind, SolvedColumns};
use crate::error::{CapacityError, CapacityKind};
use crate::group::GroupSpanIndex;
use crate::id::{ColId, DisplayKey, FrameToken, GroupId, ViewRank};
use crate::units::{
    BorderEdges, LayoutDirection, LocalRect, PhysicalRect, PinZone, ResizeEdge, ScaleQ16, SubPx,
    VerticalBand,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Viewport {
    pub width_subpx: u32,
    pub height_subpx: u32,
    pub header_row_height_subpx: u32,
    pub direction: LayoutDirection,
    pub scroll_x: SubPx,
    pub scroll_y: SubPx,
    pub scale: ScaleQ16,
    pub overscan_rows: u16,
    pub overscan_cols: u16,
    pub max_sticky_depth: u8,
}

/// Committed logical band boundaries in viewport-local subpixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VerticalLayout {
    edges: [u32; 5],
}

impl VerticalLayout {
    pub fn new(height: u32, header: u64, top: u64, bottom: u64) -> Self {
        let header_end = header.min(u64::from(height)) as u32;
        let top_end = header_end + top.min(u64::from(height - header_end)) as u32;
        let bottom_start = height - bottom.min(u64::from(height - top_end)) as u32;
        Self {
            edges: [0, header_end, top_end, bottom_start, height],
        }
    }

    pub fn clip(self, band: VerticalBand) -> (u32, u32) {
        let index = match band {
            VerticalBand::Header => 0,
            VerticalBand::PinnedTop => 1,
            VerticalBand::Body => 2,
            VerticalBand::PinnedBottom => 3,
        };
        (self.edges[index], self.edges[index + 1])
    }

    pub(crate) fn with_pinned_extents(self, top: u64, bottom: u64) -> Self {
        Self::new(self.edges[4], u64::from(self.edges[1]), top, bottom)
    }

    pub(crate) fn body_height(self) -> u64 {
        u64::from(self.edges[3] - self.edges[2])
    }
}

impl Viewport {
    pub(crate) fn sticky_depth(self) -> u8 {
        if self
            .scale
            .snap_subpx_to_device_px(i64::from(self.width_subpx))
            > 0
        {
            self.max_sticky_depth
        } else {
            0
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowBand {
    pub rank: ViewRank,
    pub key: Option<DisplayKey>,
    pub group_depth: u16,
    pub source_ordinal: Option<u64>,
    pub local_y0: i64,
    pub local_y1: i64,
    pub clip_y0: i64,
    pub clip_y1: i64,
    pub phys_y0: i32,
    pub phys_y1: i32,
    pub visible: bool,
    pub pinned_resident: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColBand {
    pub display_col: u32,
    pub visual_col: u32,
    pub col_id: ColId,
    pub pin: PinZone,
    pub local_x0: i64,
    pub local_x1: i64,
    pub clip_x0: i64,
    pub clip_x1: i64,
    pub phys_x0: i32,
    pub phys_x1: i32,
    pub visible: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderFragment {
    /// Half-open display column interval of the original, pane-split span.
    pub col_start: u32,
    pub col_end: u32,
    pub kind: HeaderKind,
    pub pin: PinZone,
    pub depth: u16,
    pub row_span: u16,
    pub local_rect: LocalRect,
    pub clip_rect: LocalRect,
    pub phys_rect: PhysicalRect,
    pub sticky_label_x_subpx: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StickyGroupFragment {
    pub clip_y0: i64,
    pub clip_y1: i64,
    pub group_id: GroupId,
    pub rank: ViewRank,
    pub depth: u16,
    pub local_y0: i64,
    pub local_y1: i64,
    pub phys_y0: i32,
    pub phys_y1: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionFragment {
    /// Index in the selection stack, or its length for the active range.
    pub range_index: usize,
    pub active: bool,
    pub pin: PinZone,
    pub band: VerticalBand,
    pub phys_rect: PhysicalRect,
    pub borders: BorderEdges,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeHandleRect {
    pub col_id: ColId,
    pub pin: PinZone,
    pub edge: ResizeEdge,
    pub phys_rect: PhysicalRect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameRequirements {
    pub rows: usize,
    pub pinned_top_rows: usize,
    pub pinned_bottom_rows: usize,
    pub cols: usize,
    pub headers: usize,
    pub sticky: usize,
    pub selections: usize,
    pub handles: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameBuffers {
    pub rows: Vec<RowBand>,
    pub pinned_top_rows: Vec<RowBand>,
    pub pinned_bottom_rows: Vec<RowBand>,
    pub cols: Vec<ColBand>,
    pub headers: Vec<HeaderFragment>,
    pub sticky: Vec<StickyGroupFragment>,
    pub selections: Vec<SelectionFragment>,
    pub handles: Vec<ResizeHandleRect>,
}

impl FrameBuffers {
    pub fn with_requirements(req: FrameRequirements) -> Self {
        let mut buffers = Self::default();
        buffers.ensure_capacity(req);
        buffers
    }

    pub fn ensure_capacity(&mut self, req: FrameRequirements) {
        reserve_to(&mut self.rows, req.rows);
        reserve_to(&mut self.pinned_top_rows, req.pinned_top_rows);
        reserve_to(&mut self.pinned_bottom_rows, req.pinned_bottom_rows);
        reserve_to(&mut self.cols, req.cols);
        reserve_to(&mut self.headers, req.headers);
        reserve_to(&mut self.sticky, req.sticky);
        reserve_to(&mut self.selections, req.selections);
        reserve_to(&mut self.handles, req.handles);
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.pinned_top_rows.clear();
        self.pinned_bottom_rows.clear();
        self.cols.clear();
        self.headers.clear();
        self.sticky.clear();
        self.selections.clear();
        self.handles.clear();
    }

    fn check_capacity(&self, req: FrameRequirements) -> Result<(), CapacityError> {
        for (kind, required, available) in [
            (CapacityKind::Rows, req.rows, self.rows.capacity()),
            (
                CapacityKind::PinnedTopRows,
                req.pinned_top_rows,
                self.pinned_top_rows.capacity(),
            ),
            (
                CapacityKind::PinnedBottomRows,
                req.pinned_bottom_rows,
                self.pinned_bottom_rows.capacity(),
            ),
            (CapacityKind::Cols, req.cols, self.cols.capacity()),
            (CapacityKind::Headers, req.headers, self.headers.capacity()),
            (CapacityKind::Sticky, req.sticky, self.sticky.capacity()),
            (
                CapacityKind::Selections,
                req.selections,
                self.selections.capacity(),
            ),
            (
                CapacityKind::HitRegions,
                req.handles,
                self.handles.capacity(),
            ),
        ] {
            if required > available {
                return Err(CapacityError {
                    kind,
                    required,
                    available,
                });
            }
        }
        Ok(())
    }
}

fn reserve_to<T>(buffer: &mut Vec<T>, capacity: usize) {
    if buffer.capacity() < capacity {
        buffer.reserve_exact(capacity - buffer.len());
    }
}

/// Encodes whether rows in a snapshot use zero-copy identity-flat ordinals,
/// materialized [`DisplayKey`]s, or come from a low-level projection without a
/// [`PreparedView`](crate::pipeline::PreparedView).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RowIdentityMode {
    /// Low-level projection without a verified [`PreparedView`](crate::PreparedView); ordinal fallback is forbidden.
    #[default]
    Unresolved,
    IdentityFlat,
    Materialized,
}

#[derive(Clone, Copy, Debug)]
pub struct GridViewSnapshot<'b> {
    pub scale: ScaleQ16,
    pub rows: &'b [RowBand],
    pub pinned_top_rows: &'b [RowBand],
    pub pinned_bottom_rows: &'b [RowBand],
    pub cols: &'b [ColBand],
    pub headers: &'b [HeaderFragment],
    pub sticky: &'b [StickyGroupFragment],
    pub sticky_inset_subpx: i64,
    pub phys_sticky_inset: i32,
    pub selections: &'b [SelectionFragment],
    pub handles: &'b [ResizeHandleRect],
    /// Boundaries of the three pane slices in `cols`.
    pub col_splits: [usize; 4],
    pub pane_clips: [PhysicalRect; 3],
    /// Logical viewport-local clips in left, center, right order.
    pub pane_clips_subpx: [(i64, i64); 3],
    pub body_clip_y_subpx: (i64, i64),
    pub header_clip_y: (i32, i32),
    pub pinned_top_clip_y: (i32, i32),
    pub body_clip_y: (i32, i32),
    pub pinned_bottom_clip_y: (i32, i32),
    pub direction: LayoutDirection,
    pub scroll: (SubPx, SubPx),
    pub content_size: (SubPx, SubPx),
    pub token: FrameToken,
    pub identity_mode: RowIdentityMode,
}

#[derive(Clone, Copy, Debug)]
pub struct ProjectionInput<'a> {
    pub token: FrameToken,
    pub rows: &'a RowAxis,
    pub columns: &'a SolvedColumns,
    /// Optional compiled header rows; `vertical_layout` independently defines the clip.
    pub headers: Option<&'a CompiledHeaders>,
    pub viewport: Viewport,
    pub vertical_layout: VerticalLayout,
    pub pinned_top_axis: Option<&'a RowAxis>,
    pub pinned_bottom_axis: Option<&'a RowAxis>,
    /// Sorted body ranks, not visual ranks. Adjacent duplicates are ignored.
    pub pinned_resident_ranks: &'a [ViewRank],
    /// A second sorted run for the engine's focused and edited body rows.
    pub interaction_residents: &'a [ViewRank],
    pub group_spans: Option<&'a GroupSpanIndex>,
    pub resize_handle_half_width_subpx: u32,
}

mod hit;
mod projection;
mod selection;
mod snapshot;
pub(crate) use projection::logical_headers;
pub use snapshot::{DisplayRowsIter, LogicalHeaderCell, VisualColsIter};

pub use hit::{
    HitTarget, ResolvedHit, TreeDisclosureMetrics, hit_test, resolve_hit, resolve_hit_for_field,
    tree_disclosure_rect,
};
pub use projection::{
    compute_frame_requirements, project_into, project_into_with_view_and_selections,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::{
        ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, WidthPolicy, compile_headers,
        solve_column_widths,
    };
    use crate::group::GroupSpan;
    use crate::id::{FieldId, HeaderId, OccurrenceId, PageRoute, SourceId};
    use crate::source::{
        CellValue, Count, Read, SourceCapabilities, SubtreeCoverage, TreeNodeMeta,
        TreeTopologySource,
    };
    use crate::{
        CellRange, DataSource, GridError, OverflowError, PlanError, RecordVersion, RowId,
        SUBPX_PER_PX,
    };
    use alloc::vec;

    const TOKEN: FrameToken = FrameToken {
        instance_id: 0,
        source: SourceId(7),
        data_rev: 12,
        order_rev: None,
        membership_rev: None,
        topology_rev: 0,
        semantic_rev: 0,
        query_epoch: 1,
        paging_epoch: 1,
        view_epoch: 3,
        layout_epoch: 5,
        frame_id: 9,
    };
    const HEIGHTS: [u32; 8] = [190, 181, 1, 209, 267, 245, 307, 65];
    const OUTER: GroupId = GroupId(88);
    const INNER: GroupId = GroupId(89);
    const GROUP: HeaderKind = HeaderKind::Group(HeaderId(10));

    fn fixed_column(id: u32, pin: PinZone, width: u32) -> ColumnDef {
        ColumnDef {
            id: ColId(id),
            field: FieldId(id),
            width: WidthPolicy::Fixed(width),
            min_subpx: 1,
            max_subpx: width,
            pin,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        }
    }

    struct Fixture {
        rows: RowAxis,
        columns: SolvedColumns,
        headers: CompiledHeaders,
        groups: GroupSpanIndex,
    }

    fn fixture_groups(end: u64) -> GroupSpanIndex {
        GroupSpanIndex::new(vec![
            vec![GroupSpan {
                id: GroupId(88),
                depth: 0,
                start_rank: ViewRank(0),
                end_rank: ViewRank(end),
            }],
            vec![GroupSpan {
                id: GroupId(89),
                depth: 1,
                start_rank: ViewRank(1),
                end_rank: ViewRank(4),
            }],
        ])
        .unwrap()
    }

    impl Fixture {
        fn new() -> Self {
            let rows = RowAxis::chunked_from_heights(&HEIGHTS).unwrap();
            let defs = [
                fixed_column(11, PinZone::Left, 170),
                fixed_column(22, PinZone::Center, 260),
                fixed_column(33, PinZone::Center, 1),
                fixed_column(44, PinZone::Center, 301),
                fixed_column(55, PinZone::Center, 443),
                fixed_column(66, PinZone::Right, 156),
            ];
            let columns = solve_column_widths(&defs, 1100, 0, &[]).unwrap();
            let leaves = defs.map(|def| (def.id, def.pin));
            let group = ColumnGroup {
                id: HeaderId(10),
                children: [11, 22, 33]
                    .into_iter()
                    .map(|id| ColumnGroupChild::Leaf(ColId(id)))
                    .collect(),
            };
            let headers = compile_headers(&leaves, &[group]).unwrap();
            Self {
                rows,
                columns,
                headers,
                groups: fixture_groups(6),
            }
        }

        fn input(&self, scale: ScaleQ16) -> ProjectionInput<'_> {
            ProjectionInput {
                token: TOKEN,
                rows: &self.rows,
                columns: &self.columns,
                headers: Some(&self.headers),
                viewport: Viewport {
                    width_subpx: 1100,
                    height_subpx: 1050,
                    header_row_height_subpx: 93,
                    direction: LayoutDirection::Ltr,
                    scroll_x: SubPx(90),
                    scroll_y: SubPx(286),
                    scale,
                    overscan_rows: 1,
                    overscan_cols: 1,
                    max_sticky_depth: 2,
                },
                vertical_layout: VerticalLayout::new(1050, 186, 45, 51),
                pinned_top_axis: None,
                pinned_bottom_axis: None,
                interaction_residents: &[],
                pinned_resident_ranks: &[
                    ViewRank(0),
                    ViewRank(2),
                    ViewRank(7),
                    ViewRank(7),
                    ViewRank(9),
                ],
                group_spans: Some(&self.groups),
                resize_handle_half_width_subpx: 31,
            }
        }
    }

    // Independent rounding oracle for integer multiples of one quarter of a device pixel per px.
    fn snap(edge: i32, quarter_scale: i32) -> i32 {
        (edge * quarter_scale + 128) / 256
    }

    fn pixel_oracle(quarter_scale: i32, x: i32, y: i32) -> HitTarget {
        use PinZone::{Center, Left, Right};
        let contains = |pixel, (start, end)| {
            (snap(start, quarter_scale)..snap(end, quarter_scale)).contains(&pixel)
        };
        let token = TOKEN;
        if !contains(x, (0, 1100)) {
            return HitTarget::Empty;
        }
        for (id, pin, edges) in [
            (11, Left, (139, 170)),
            (22, Center, (309, 371)),
            (44, Center, (611, 673)),
            (66, Right, (944, 975)),
        ] {
            if contains(x, edges) && contains(y, (0, 186)) {
                return HitTarget::ResizeHandle {
                    token,
                    col_id: ColId(id),
                    pin,
                    edge: if pin == Right {
                        ResizeEdge::Left
                    } else {
                        ResizeEdge::Right
                    },
                };
            }
        }
        for (kind, pin, depth, x_span, y_span) in [
            (GROUP, Left, 0, (0, 170), (0, 93)),
            (GROUP, Center, 0, (170, 341), (0, 93)),
            (HeaderKind::Leaf(ColId(44)), Center, 0, (341, 642), (0, 186)),
            (HeaderKind::Leaf(ColId(55)), Center, 0, (642, 944), (0, 186)),
            (HeaderKind::Leaf(ColId(66)), Right, 0, (944, 1100), (0, 186)),
            (HeaderKind::Leaf(ColId(11)), Left, 1, (0, 170), (93, 186)),
            (
                HeaderKind::Leaf(ColId(22)),
                Center,
                1,
                (170, 340),
                (93, 186),
            ),
            (
                HeaderKind::Leaf(ColId(33)),
                Center,
                1,
                (340, 341),
                (93, 186),
            ),
        ] {
            if contains(x, x_span) && contains(y, y_span) {
                return HitTarget::Header {
                    token,
                    kind,
                    pin,
                    depth,
                };
            }
        }
        for (group_id, depth, edges) in [(OUTER, 0, (231, 421)), (INNER, 1, (421, 526))] {
            if contains(y, edges) {
                return HitTarget::StickyGroup {
                    token,
                    group_id,
                    rank: ViewRank(u64::from(depth)),
                    depth,
                };
            }
        }

        let mut row_start = 231 - 286;
        for (rank, height) in HEIGHTS.into_iter().enumerate() {
            let row_end = row_start + height as i32;
            if contains(y, (row_start.clamp(231, 999), row_end.clamp(231, 999))) {
                for (display_col, (id, pin, edges)) in [
                    (11, Left, (0, 170)),
                    (22, Center, (170, 340)),
                    (33, Center, (340, 341)),
                    (44, Center, (341, 642)),
                    (55, Center, (642, 944)),
                    (66, Right, (944, 1100)),
                ]
                .into_iter()
                .enumerate()
                {
                    if contains(x, edges) {
                        let key = None;
                        return HitTarget::BodyCell {
                            token,
                            identity_mode: RowIdentityMode::Unresolved,
                            pin,
                            band: VerticalBand::Body,
                            rank: ViewRank(rank as u64),
                            key,
                            source_ordinal: None,
                            display_col: display_col as u32,
                            visual_col: display_col as u32,
                            col_id: ColId(id),
                        };
                    }
                }
            }
            row_start = row_end;
        }
        HitTarget::Empty
    }

    #[test]
    fn snapped_panes_are_watertight_and_match_every_pixel_of_the_oracle() {
        let fixture = Fixture::new();
        let mut buffers = FrameBuffers::default();
        for quarter in 4..=8 {
            let input = fixture.input(ScaleQ16((quarter as u32) << 14));
            let req = compute_frame_requirements(&input, 0).unwrap();
            buffers.ensure_capacity(req);
            let view = project_into(&input, &mut buffers).unwrap();
            assert_eq!(req.rows, view.rows.len());
            assert_eq!(req.cols, view.cols.len());
            assert_eq!(req.headers, view.headers.len());
            assert_eq!(req.sticky, view.sticky.len());
            assert_eq!(req.handles, view.handles.len());
            assert_eq!(view.col_splits, [0, 1, 5, 6]);
            assert_eq!(view.pane_clips[0].x1, view.pane_clips[1].x0);
            assert_eq!(view.pane_clips[1].x1, view.pane_clips[2].x0);
            assert_eq!((view.cols[1].local_x0, view.cols[1].clip_x0), (80, 170));
            assert!(!view.cols[2].visible);
            assert!(!view.rows[2].visible);
            assert!(view.rows[2].pinned_resident);
            assert_eq!(view.rows.len(), HEIGHTS.len());
            assert_eq!(view.rows[7].rank, ViewRank(7));
            assert!(!view.rows[7].visible);
            assert!(view.rows[7].pinned_resident);
            for pair in view.cols.windows(2) {
                assert_eq!(pair[0].phys_x1, pair[1].phys_x0);
            }
            for pair in view.rows.windows(2) {
                assert_eq!(pair[0].phys_y1, pair[1].phys_y0);
            }
            let header = view
                .headers
                .iter()
                .find(|fragment| fragment.kind == GROUP && fragment.pin == PinZone::Center)
                .unwrap();
            assert_eq!(
                (
                    header.local_rect.x0,
                    header.clip_rect.x0,
                    header.sticky_label_x_subpx
                ),
                (80, 170, 170)
            );
            assert_eq!(
                (view.sticky[1].local_y0, view.sticky[1].local_y1),
                (345, 526)
            );
            assert!(
                view.headers
                    .iter()
                    .all(|fragment| !fragment.phys_rect.is_empty())
            );
            assert!(
                view.handles
                    .iter()
                    .all(|fragment| !fragment.phys_rect.is_empty())
            );
            for y in -1..=snap(1050, quarter) {
                for x in -1..=snap(1100, quarter) {
                    assert_eq!(
                        hit_test(&view, x, y),
                        pixel_oracle(quarter, x, y),
                        "pixel ({x}, {y}) at scale {quarter}/4"
                    );
                }
            }
        }
    }

    #[test]
    fn sticky_depth_cap_and_subtree_end_push_groups_out() {
        let fixture = Fixture::new();
        let mut input = fixture.input(ScaleQ16::ONE);
        let req = compute_frame_requirements(&input, 0).unwrap();
        let mut buffers = FrameBuffers::with_requirements(req);
        input.viewport.max_sticky_depth = 1;
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(view.sticky.len(), 1);
        assert_eq!(view.sticky[0].group_id, OUTER);
        input.viewport.max_sticky_depth = 2;
        input.viewport.scroll_y = SubPx(530);
        let groups = fixture_groups(4);
        input.group_spans = Some(&groups);
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(view.sticky, []);
        input.viewport.scroll_y = SubPx(499);
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(
            view.sticky,
            &[StickyGroupFragment {
                group_id: OUTER,
                rank: ViewRank(0),
                depth: 0,
                clip_y0: 231,
                clip_y1: 313,
                local_y0: 123,
                local_y1: 313,
                phys_y0: 4,
                phys_y1: 5
            }]
        );
    }

    #[test]
    fn capacity_failure_preserves_buffers_even_at_the_last_check() {
        let fixture = Fixture::new();
        let input = fixture.input(ScaleQ16::ONE);
        let required = compute_frame_requirements(&input, 1).unwrap();
        let mut buffers = FrameBuffers::with_requirements(FrameRequirements {
            handles: 0,
            ..required
        });
        project_into(
            &ProjectionInput {
                resize_handle_half_width_subpx: 0,
                ..input
            },
            &mut buffers,
        )
        .unwrap();
        buffers.selections.push(SelectionFragment {
            range_index: 0,
            active: true,
            pin: PinZone::Center,
            band: VerticalBand::Body,
            phys_rect: PhysicalRect {
                x0: 3,
                y0: 4,
                x1: 5,
                y1: 6,
            },
            borders: BorderEdges::ALL,
        });
        let before = (
            buffers.rows.clone(),
            buffers.cols.clone(),
            buffers.headers.clone(),
            buffers.sticky.clone(),
            buffers.selections.clone(),
            buffers.handles.clone(),
        );
        assert_eq!(
            project_into(&input, &mut buffers).unwrap_err(),
            GridError::Capacity(CapacityError {
                kind: CapacityKind::HitRegions,
                required: required.handles,
                available: 0
            })
        );
        assert_eq!(
            (
                buffers.rows.clone(),
                buffers.cols.clone(),
                buffers.headers.clone(),
                buffers.sticky.clone(),
                buffers.selections.clone(),
                buffers.handles.clone()
            ),
            before
        );
        buffers.ensure_capacity(required);
        let pointers = (
            buffers.rows.as_ptr(),
            buffers.cols.as_ptr(),
            buffers.headers.as_ptr(),
            buffers.sticky.as_ptr(),
            buffers.handles.as_ptr(),
        );
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(view.handles.len(), required.handles);
        assert_eq!(
            (
                view.rows.as_ptr(),
                view.cols.as_ptr(),
                view.headers.as_ptr(),
                view.sticky.as_ptr(),
                view.handles.as_ptr()
            ),
            pointers
        );
    }

    #[test]
    fn huge_scroll_keeps_local_geometry_and_deduplicates_resident_ranks() {
        let axis = RowAxis::fixed(u64::MAX, 1).unwrap();
        let columns =
            solve_column_widths(&[fixed_column(5, PinZone::Center, 128)], 128, 0, &[]).unwrap();
        let scroll = u64::MAX - 500;
        let residents = [
            ViewRank(0),
            ViewRank(0),
            ViewRank(scroll),
            ViewRank(u64::MAX - 1),
            ViewRank(u64::MAX),
        ];
        let input = ProjectionInput {
            token: TOKEN,
            rows: &axis,
            columns: &columns,
            headers: None,
            viewport: Viewport {
                width_subpx: 128,
                height_subpx: 128,
                scroll_y: SubPx(scroll),
                overscan_rows: 1,
                ..Viewport::default()
            },
            vertical_layout: VerticalLayout::new(128, 0, 0, 0),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            interaction_residents: &[],
            pinned_resident_ranks: &residents,
            group_spans: None,
            resize_handle_half_width_subpx: 0,
        };
        let req = compute_frame_requirements(&input, 0).unwrap();
        assert_eq!(req.rows, 132);
        let mut buffers = FrameBuffers::with_requirements(req);
        let view = project_into(&input, &mut buffers).unwrap();
        let first = view.rows.first().unwrap();
        assert_eq!(
            (
                first.rank,
                first.local_y0,
                first.pinned_resident,
                first.visible
            ),
            (ViewRank(0), i64::MIN, true, false)
        );
        let last = view.rows.last().unwrap();
        assert_eq!(
            (last.rank, last.local_y1, last.pinned_resident, last.visible),
            (ViewRank(u64::MAX - 1), 500, true, false)
        );
        assert!(view.rows[2].pinned_resident);
        assert_eq!(
            hit_test(&view, 0, 0),
            HitTarget::BodyCell {
                token: TOKEN,
                identity_mode: RowIdentityMode::Unresolved,
                pin: PinZone::Center,
                band: VerticalBand::Body,
                rank: ViewRank(scroll + 31),
                key: None,
                source_ordinal: None,
                display_col: 0,
                visual_col: 0,
                col_id: ColId(5)
            }
        );
        assert_eq!(hit_test(&view, 1, 2), HitTarget::Empty);
    }

    #[test]
    fn rejects_unrepresentable_frame_dimensions_and_accepts_empty_frames() {
        let axis = RowAxis::fixed(0, 64).unwrap();
        let columns = solve_column_widths(&[], 0, 0, &[]).unwrap();
        let mut input = ProjectionInput {
            token: TOKEN,
            rows: &axis,
            columns: &columns,
            headers: None,
            viewport: Viewport::default(),
            vertical_layout: VerticalLayout::default(),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            interaction_residents: &[],
            pinned_resident_ranks: &[ViewRank(0)],
            group_spans: None,
            resize_handle_half_width_subpx: 20,
        };
        assert_eq!(
            compute_frame_requirements(&input, 0).unwrap(),
            FrameRequirements::default()
        );
        let mut buffers = FrameBuffers::default();
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(hit_test(&view, 0, 0), HitTarget::Empty);
        assert_eq!(
            compute_frame_requirements(&input, usize::MAX),
            Err(OverflowError::ViewportOverflow)
        );
        input.viewport.scale = ScaleQ16(0);
        assert_eq!(
            compute_frame_requirements(&input, 0),
            Err(OverflowError::ScaleFactorInvalid)
        );
        input.viewport.scale = ScaleQ16(u32::MAX);
        input.viewport.width_subpx = u32::MAX;
        assert_eq!(
            compute_frame_requirements(&input, 0),
            Err(OverflowError::ViewportOverflow)
        );
    }

    struct Lease {
        source: SourceId,
        revision: u64,
        tree: bool,
    }

    impl DataSource for Lease {
        fn source_id(&self) -> SourceId {
            self.source
        }
        fn revision(&self) -> u64 {
            self.revision
        }
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::local_complete()
        }
        fn count(&self) -> Count {
            Count::Exact(1)
        }
        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            if ordinal == 0 {
                Read::Value(RowId(42))
            } else {
                Read::Missing
            }
        }
        fn record_version(&self, row: RowId) -> Read<RecordVersion> {
            if row == RowId(42) {
                Read::Value(RecordVersion(45))
            } else {
                Read::Failed(1)
            }
        }
        fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
            Read::Value(CellValue::Null)
        }
        fn topology(&self) -> Option<&dyn TreeTopologySource> {
            self.tree.then_some(self)
        }
    }

    impl TreeTopologySource for Lease {
        fn topology_revision(&self) -> u64 {
            1
        }
        fn occurrence_count(&self) -> Count {
            Count::Exact(1)
        }
        fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
            if slot == 0 {
                self.node(OccurrenceId(99))
            } else {
                Read::Missing
            }
        }
        fn root_count(&self) -> Count {
            Count::Exact(1)
        }
        fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
            u32::try_from(index).map_or(Read::Missing, |slot| self.occurrence_at(slot))
        }
        fn child_count(&self, _: OccurrenceId) -> Count {
            Count::Exact(0)
        }
        fn child_at(&self, _: OccurrenceId, _: u64) -> Read<TreeNodeMeta> {
            Read::Missing
        }
        fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
            if occurrence == OccurrenceId(99) {
                Read::Value(TreeNodeMeta {
                    occurrence,
                    row: RowId(42),
                    parent: None,
                    sibling_rank: 0,
                    has_children: false,
                    child_coverage: SubtreeCoverage::Complete,
                })
            } else {
                Read::Missing
            }
        }
    }

    #[test]
    fn resolves_live_keys_and_rejects_stale_tokens_and_non_data_hits() {
        let mut lease = Lease {
            source: TOKEN.source,
            revision: TOKEN.data_rev,
            tree: false,
        };
        let body_hit = |key, rank| HitTarget::BodyCell {
            token: TOKEN,
            identity_mode: RowIdentityMode::IdentityFlat,
            pin: PinZone::Center,
            band: VerticalBand::Body,
            rank: ViewRank(rank),
            key,
            source_ordinal: Some(rank),
            display_col: 0,
            visual_col: 0,
            col_id: ColId(5),
        };
        let expected = ResolvedHit {
            token: TOKEN,
            band: VerticalBand::Body,
            rank: ViewRank(0),
            col_id: ColId(5),
            row_id: RowId(42),
            version: RecordVersion(45),
        };
        assert_eq!(
            resolve_hit(&lease, body_hit(None, 0), TOKEN),
            Ok(Some(expected))
        );
        assert_eq!(resolve_hit(&lease, body_hit(None, 20), TOKEN), Ok(None));
        assert_eq!(
            resolve_hit(
                &lease,
                body_hit(Some(DisplayKey::Data(OccurrenceId(42))), 20),
                TOKEN
            ),
            Ok(Some(ResolvedHit {
                rank: ViewRank(20),
                ..expected
            }))
        );
        assert_eq!(
            resolve_hit(
                &lease,
                body_hit(Some(DisplayKey::Data(OccurrenceId(41))), 0),
                TOKEN
            ),
            Ok(None)
        );
        assert_eq!(
            resolve_hit(&lease, body_hit(Some(DisplayKey::Group(OUTER)), 0), TOKEN),
            Ok(None)
        );
        let gap = DisplayKey::Gap {
            source: TOKEN.source,
            paging_epoch: 0,
            route: PageRoute::TreeRoots,
            ordinal: 0,
        };
        assert_eq!(resolve_hit(&lease, body_hit(Some(gap), 0), TOKEN), Ok(None));
        assert_eq!(resolve_hit(&lease, HitTarget::Empty, TOKEN), Ok(None));
        lease.tree = true;
        let tree_token = FrameToken {
            topology_rev: 1,
            ..TOKEN
        };
        let tree_hit = |key, rank| HitTarget::BodyCell {
            token: tree_token,
            identity_mode: RowIdentityMode::Materialized,
            pin: PinZone::Center,
            band: VerticalBand::Body,
            rank: ViewRank(rank),
            key,
            source_ordinal: None,
            display_col: 0,
            visual_col: 0,
            col_id: ColId(5),
        };
        assert_eq!(
            resolve_hit(
                &lease,
                tree_hit(Some(DisplayKey::Data(OccurrenceId(99))), 0),
                tree_token
            ),
            Ok(Some(ResolvedHit {
                token: tree_token,
                ..expected
            }))
        );
        // P1-35: stale topology_rev (0 vs 1) must be rejected!
        assert_eq!(
            resolve_hit(
                &lease,
                body_hit(Some(DisplayKey::Data(OccurrenceId(99))), 0),
                TOKEN
            ),
            Err(PlanError::StaleFrameToken)
        );
        assert_eq!(resolve_hit(&lease, tree_hit(None, 0), tree_token), Ok(None));
        assert_eq!(
            resolve_hit(
                &lease,
                body_hit(None, 0),
                FrameToken {
                    layout_epoch: 6,
                    ..TOKEN
                }
            ),
            Err(PlanError::StaleFrameToken)
        );
        lease.revision += 1;
        assert_eq!(
            resolve_hit(&lease, body_hit(None, 0), TOKEN),
            Err(PlanError::StaleFrameToken)
        );
        lease.source = SourceId(10);
        assert_eq!(
            resolve_hit(&lease, body_hit(None, 0), TOKEN),
            Err(PlanError::SourceMismatch {
                expected: TOKEN.source,
                actual: lease.source
            })
        );
    }

    #[test]
    fn unresolved_identity_refuses_ordinal_fallback_overscan_zero_borders_and_1px_handle_survives()
    {
        // P1-K: RowIdentityMode::Unresolved (from low-level project_into without PreparedView)
        // must NEVER fall back to source.row_at(rank)!
        let lease = Lease {
            source: TOKEN.source,
            revision: TOKEN.data_rev,
            tree: false,
        };
        let unresolved_hit = HitTarget::BodyCell {
            token: TOKEN,
            identity_mode: RowIdentityMode::Unresolved,
            pin: PinZone::Center,
            band: VerticalBand::Body,
            rank: ViewRank(0),
            key: None,
            source_ordinal: Some(0),
            display_col: 0,
            visual_col: 0,
            col_id: ColId(5),
        };
        assert_eq!(resolve_hit(&lease, unresolved_hit, TOKEN), Ok(None));

        // P2-E & P2-F: 1px narrow column at pane edge survives DPI snapping with a non-empty handle,
        // AND overscan_rows = 0 scrolled inside selection 0..10 does NOT emit false TOP/BOTTOM edges!
        let cols = [
            fixed_column(1, PinZone::Center, 99 * SUBPX_PER_PX),
            fixed_column(2, PinZone::Center, SUBPX_PER_PX),
        ];
        let solved = solve_column_widths(&cols, 100 * u64::from(SUBPX_PER_PX), 0, &[]).unwrap();
        let leaves: Vec<_> = solved
            .cols
            .iter()
            .map(|c| (c.col_id, c.effective_pin))
            .collect();
        let headers = compile_headers(&leaves, &[]).unwrap();
        let axis = RowAxis::fixed(10, 20 * SUBPX_PER_PX).unwrap();
        let viewport = Viewport {
            width_subpx: 100 * SUBPX_PER_PX,
            height_subpx: 80 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            direction: LayoutDirection::Ltr,
            scroll_x: SubPx::ZERO,
            scroll_y: SubPx(40 * u64::from(SUBPX_PER_PX)), // rows 2..5 visible (strictly inside 0..10)
            scale: ScaleQ16::ONE,
            overscan_rows: 0,
            overscan_cols: 0,
            max_sticky_depth: 0,
        };
        let input = ProjectionInput {
            token: TOKEN,
            rows: &axis,
            columns: &solved,
            headers: Some(&headers),
            viewport,
            vertical_layout: VerticalLayout::new(
                viewport.height_subpx,
                u64::from(viewport.header_row_height_subpx),
                0,
                0,
            ),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            interaction_residents: &[],
            pinned_resident_ranks: &[],
            group_spans: None,
            resize_handle_half_width_subpx: 4 * SUBPX_PER_PX,
        };
        let mut buffers = FrameBuffers::default();
        let req = compute_frame_requirements(&input, 1).unwrap();
        buffers.ensure_capacity(req);
        let sel = [CellRange::from_corners(0, 0, 9, 1)];
        let snap =
            project_into_with_view_and_selections(&input, None, &sel, None, &mut buffers).unwrap();
        assert_eq!(snap.identity_mode, RowIdentityMode::Unresolved);
        // P2-F: both col 1 ([95, 99)) and 1px col 2 ([99, 100)) have non-empty disjoint handles!
        assert_eq!(snap.handles.len(), 2);
        assert_eq!(snap.handles[0].col_id, ColId(1));
        assert_eq!(snap.handles[0].phys_rect.x1, 99);
        assert_eq!(snap.handles[1].col_id, ColId(2));
        assert_eq!(
            (snap.handles[1].phys_rect.x0, snap.handles[1].phys_rect.x1),
            (99, 100)
        );
        // P2-E: scrolled inside 0..10 with overscan=0 must NOT have false TOP or BOTTOM edges!
        assert_eq!(snap.selections.len(), 1);
        let b = snap.selections[0].borders;
        assert!(!b.contains(BorderEdges::TOP));
        assert!(!b.contains(BorderEdges::BOTTOM));
        assert!(b.contains(BorderEdges::LEFT));
        assert!(b.contains(BorderEdges::RIGHT));
    }
}
