use alloc::vec::Vec;
use core::{mem::size_of, ops::Range};

use super::selection::project_selection_ranges;
use super::{
    ColBand, FrameBuffers, FrameRequirements, GridViewSnapshot, HeaderFragment, ProjectionInput,
    ResizeHandleRect, RowBand, RowIdentityMode, SelectionFragment, StickyGroupFragment,
    VerticalLayout, Viewport,
};
use super::{CompiledHeaders, LogicalHeaderCell, SolvedColumns};
use crate::axis::RowAxis;
use crate::column::{HeaderKind, HeaderSpan};
use crate::error::{GridError, OverflowError, PlanError};
use crate::group::{GroupSpanIndex, StickyStack, sticky_stack_at};
use crate::id::ViewRank;
use crate::pipeline::PreparedView;
use crate::selection::CellRange;
use crate::units::{
    LayoutDirection, LocalRect, PhysicalRect, PinZone, ResizeEdge, SUBPX_PER_PX, ScaleQ16, SubPx,
    VerticalBand,
};

#[derive(Clone, Copy)]
pub(super) struct Span {
    pub(super) start: i64,
    pub(super) end: i64,
}

impl Span {
    fn band(layout: VerticalLayout, band: VerticalBand) -> Self {
        let (start, end) = layout.clip(band);
        Self {
            start: i64::from(start),
            end: i64::from(end),
        }
    }

    pub(super) fn clipped(self, clip: Self) -> Self {
        Self {
            start: self.start.clamp(clip.start, clip.end),
            end: self.end.clamp(clip.start, clip.end),
        }
    }

    fn snapped(self, scale: ScaleQ16) -> (i32, i32) {
        (
            scale.snap_subpx_to_device_px(self.start),
            scale.snap_subpx_to_device_px(self.end),
        )
    }

    fn rect(self, y: Self) -> LocalRect {
        LocalRect {
            x0: self.start,
            y0: y.start,
            x1: self.end,
            y1: y.end,
        }
    }

    pub(super) fn snapped_rect(self, y: Self, scale: ScaleQ16) -> PhysicalRect {
        let (x0, x1) = self.snapped(scale);
        let (y0, y1) = y.snapped(scale);
        PhysicalRect { x0, y0, x1, y1 }
    }
}

fn local_offset(global: u64, origin: u64, local_origin: i64) -> i64 {
    // A forced resident row can be more than i64::MAX subpixels outside the frame.
    // The saturation preserves which side it clips to, including across huge scroll offsets.
    let offset = i128::from(global) - i128::from(origin) + i128::from(local_origin);
    offset.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

pub(super) struct Pane {
    pub(super) pin: PinZone,
    origin: u64,
    pub(super) clip: Span,
    pub(super) display: Range<usize>,
    reversed: bool,
    visible: Range<usize>,
    projected: Range<usize>,
}

impl Pane {
    fn new(
        pin: PinZone,
        origin: u64,
        clip: Span,
        edges: &[u64],
        columns: Range<usize>,
        viewport: Viewport,
    ) -> Self {
        let pane_edges = &edges[columns.start..=columns.end];
        let window_end = origin.saturating_add((clip.end - clip.start) as u64);
        let count = columns.len();
        let first = columns.start + pane_edges[1..].partition_point(|&edge| edge <= origin);
        let end = columns.start + pane_edges[..count].partition_point(|&edge| edge < window_end);
        let (visible, projected) = if window_end > origin && first < end {
            let overscan = usize::from(viewport.overscan_cols);
            let start = first.saturating_sub(overscan).max(columns.start);
            let stop = end.saturating_add(overscan).min(columns.end);
            (first..end, start..stop)
        } else {
            (first..first, first..first)
        };
        Self {
            pin,
            origin,
            clip,
            display: columns,
            reversed: pin == PinZone::Center && viewport.direction == LayoutDirection::Rtl,
            visible,
            projected,
        }
    }

    pub(super) fn local_span(&self, start: u64, end: u64) -> Span {
        if self.reversed {
            let reflect = |edge| {
                let local =
                    i128::from(self.clip.end) - (i128::from(edge) - i128::from(self.origin));
                local.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
            };
            Span {
                start: reflect(end),
                end: reflect(start),
            }
        } else {
            Span {
                start: local_offset(start, self.origin, self.clip.start),
                end: local_offset(end, self.origin, self.clip.start),
            }
        }
    }

    fn resize_edge(&self) -> ResizeEdge {
        if self.reversed || self.pin == PinZone::Right {
            ResizeEdge::Left
        } else {
            ResizeEdge::Right
        }
    }
}

impl SolvedColumns {
    /// Horizontal center clip after giving the left pane precedence over the right.
    pub fn center_clip_subpx(&self, viewport_width_subpx: u32) -> (i64, i64) {
        let width = u64::from(viewport_width_subpx);
        let left = self.left_width.0.min(width);
        (
            left as i64,
            width.saturating_sub(self.right_width.0).max(left) as i64,
        )
    }

    pub(crate) fn center_window(&self, width: u32) -> u64 {
        let (start, end) = self.center_clip_subpx(width);
        (end - start) as u64
    }

    fn panes(&self, vp: Viewport) -> ([Pane; 3], u64) {
        let (left, right) = self.center_clip_subpx(vp.width_subpx);
        let width = i64::from(vp.width_subpx);
        let scroll = vp
            .scroll_x
            .0
            .min(self.center_width.0.saturating_sub((right - left) as u64));
        let pane = |pin, origin, start, end, range| {
            Pane::new(pin, origin, Span { start, end }, &self.edges, range, vp)
        };
        (
            [
                pane(PinZone::Left, 0, 0, left, 0..self.left_count),
                pane(
                    PinZone::Center,
                    self.left_width.0 + scroll,
                    left,
                    right,
                    self.left_count..self.center_end,
                ),
                pane(
                    PinZone::Right,
                    self.total_width.0 - (width - right) as u64,
                    right,
                    width,
                    self.center_end..self.cols.len(),
                ),
            ],
            scroll,
        )
    }

    /// Closest visible column, including pinned panes and partially clipped edges.
    pub(crate) fn drag_column(&self, vp: Viewport, x: i64) -> Option<u32> {
        self.panes(vp)
            .0
            .into_iter()
            .filter(|p| !p.visible.is_empty())
            .filter_map(|p| {
                let span = p
                    .local_span(self.edges[p.visible.start], self.edges[p.visible.end])
                    .clipped(p.clip);
                let local = x.clamp(span.start, span.end - 1);
                let offset = if p.reversed {
                    p.clip.end - 1 - local
                } else {
                    local - p.clip.start
                };
                let point = p.origin.checked_add(offset as u64)?;
                let display = self.edges[1..].partition_point(|&edge| edge <= point);
                let visual = self.display_to_visual(display, vp.direction)?;
                Some((x.abs_diff(local), visual as u32))
            })
            .min()
            .map(|(_, visual)| visual)
    }

    /// Unclipped local edges of a nonempty display-index range within one pane.
    pub fn local_span_subpx(
        &self,
        col_range: Range<usize>,
        viewport_width_subpx: u32,
        scroll_x: SubPx,
        direction: LayoutDirection,
    ) -> Option<(i64, i64)> {
        if col_range.is_empty() || col_range.end > self.cols.len() {
            return None;
        }
        let (panes, _) = self.panes(Viewport {
            width_subpx: viewport_width_subpx,
            scroll_x,
            direction,
            ..Viewport::default()
        });
        let pane = &panes[self.cols[col_range.start].effective_pin as usize];
        if col_range.end > pane.display.end {
            return None;
        }
        let x = pane.local_span(self.edges[col_range.start], self.edges[col_range.end]);
        Some((x.start, x.end))
    }

    /// Global visual index ranges intersecting a half-open logical content interval,
    /// split by pane. Only the center indices are reflected in RTL.
    pub fn overlapping_cols(
        &self,
        start_subpx: SubPx,
        end_subpx: SubPx,
        direction: LayoutDirection,
    ) -> [Range<usize>; 3] {
        let first = self.edges[1..].partition_point(|&edge| edge <= start_subpx.0);
        let end = self.edges[..self.cols.len()].partition_point(|&edge| edge < end_subpx.0);
        [
            0..self.left_count,
            self.left_count..self.center_end,
            self.center_end..self.cols.len(),
        ]
        .map(|pane| {
            let start = first.max(pane.start);
            let stop = end.min(pane.end);
            if start_subpx >= end_subpx || start >= stop {
                return 0..0;
            }
            let a = self
                .display_to_visual(start, direction)
                .expect("inside pane");
            let b = self
                .display_to_visual(stop - 1, direction)
                .expect("inside pane");
            a.min(b)..a.max(b) + 1
        })
    }
}

impl Pane {
    fn header(&self, span: HeaderSpan, edges: &[u64]) -> Option<LogicalHeaderCell> {
        if span.pin != self.pin {
            return None;
        }
        let x = self.local_span(
            *edges.get(span.col_start as usize)?,
            *edges.get(span.col_end as usize)?,
        );
        let clip = x.clipped(self.clip);
        let sticky_label_x_subpx =
            if span.pin == PinZone::Center && matches!(span.kind, HeaderKind::Group(_)) {
                if self.reversed { clip.end } else { clip.start }
            } else {
                x.start
            };
        Some(LogicalHeaderCell {
            kind: span.kind,
            pin: span.pin,
            depth: span.depth,
            row_span: span.row_span,
            col_start: span.col_start,
            col_end: span.col_end,
            local_x0: x.start,
            local_x1: x.end,
            clip_x0: clip.start,
            clip_x1: clip.end,
            sticky_label_x_subpx,
            visible: clip.start < clip.end,
        })
    }
}

pub(crate) fn logical_headers(
    columns: &SolvedColumns,
    headers: &CompiledHeaders,
    vp: Viewport,
    include_overscan: bool,
    mut emit: impl FnMut(LogicalHeaderCell),
) {
    let (panes, _) = columns.panes(vp);
    for row in &headers.rows {
        for pane in &panes {
            let range = if pane.pin != PinZone::Center {
                &pane.display
            } else if include_overscan {
                &pane.projected
            } else {
                &pane.visible
            };
            if range.is_empty() {
                continue;
            }
            let start = row.partition_point(|s| s.col_end as usize <= range.start);
            let end = row.partition_point(|s| (s.col_start as usize) < range.end);
            let cells = row[start..end]
                .iter()
                .filter_map(|&span| pane.header(span, &columns.edges));
            if pane.reversed {
                cells.rev().for_each(&mut emit);
            } else {
                cells.for_each(&mut emit);
            }
        }
    }
}

pub(super) struct RowStrip<'a> {
    pub(super) axis: Option<&'a RowAxis>,
    pub(super) visual_start: u64,
    pub(super) clip: Span,
    pub(super) band: VerticalBand,
    origin: u64,
    window: Range<u64>,
}

impl RowStrip<'_> {
    pub(super) fn local_span(&self, start: u64, end: u64) -> Span {
        Span {
            start: local_offset(start, self.origin, self.clip.start),
            end: local_offset(end, self.origin, self.clip.start),
        }
    }

    fn emit(&self, rows: &mut Vec<RowBand>, scale: ScaleQ16, residents: impl Iterator<Item = u64>) {
        let Some(axis) = self.axis else { return };
        let mut residents = residents.peekable();
        let mut visible = self.window.clone().peekable();
        let mut previous_edge = None;
        while let Some(rank) = visible
            .peek()
            .copied()
            .into_iter()
            .chain(residents.peek().copied())
            .min()
        {
            visible.next_if_eq(&rank);
            let pinned_resident = residents.next_if_eq(&rank).is_some();
            let start = match previous_edge {
                Some((next, end)) if next == rank => end,
                _ => axis.prefix(rank).expect("rank in axis").0,
            };
            let end = start + u64::from(axis.height_at(rank).expect("rank in axis"));
            previous_edge = Some((rank + 1, end));
            let local = self.local_span(start, end);
            let clip = local.clipped(self.clip);
            let (phys_y0, phys_y1) = clip.snapped(scale);
            rows.push(RowBand {
                rank: ViewRank(self.visual_start + rank),
                key: None,
                group_depth: 0,
                source_ordinal: None,
                local_y0: local.start,
                local_y1: local.end,
                clip_y0: clip.start,
                clip_y1: clip.end,
                phys_y0,
                phys_y1,
                visible: phys_y0 < phys_y1,
                pinned_resident,
            });
        }
    }
}

pub(super) struct Projection<'a> {
    pub(super) input: ProjectionInput<'a>,
    pub(super) panes: [Pane; 3],
    pub(super) strips: [RowStrip<'a>; 3],
    header: Span,
    scroll: (SubPx, SubPx),
    sticky: StickyStack,
}

impl<'a> Projection<'a> {
    fn new(input: &ProjectionInput<'a>) -> Result<Self, OverflowError> {
        let vp = input.viewport;

        validate_viewport(vp)?;

        let columns = input.columns;
        let count = columns.cols.len();
        let left_end = columns.left_width.0;
        let right_start = left_end
            .checked_add(columns.center_width.0)
            .ok_or(OverflowError::TotalExtentOverflow)?;
        let total_width = right_start
            .checked_add(columns.right_width.0)
            .ok_or(OverflowError::TotalExtentOverflow)?;
        if columns.left_count > columns.center_end
            || columns.center_end > count
            || columns.edges.len().checked_sub(1) != Some(count)
            || columns.edges[0] != 0
            || columns.edges[columns.left_count] != left_end
            || columns.edges[columns.center_end] != right_start
            || columns.edges[count] != total_width
            || columns.total_width.0 != total_width
        {
            return Err(OverflowError::ViewportOverflow);
        }

        let (panes, scroll_x) = columns.panes(vp);
        let layout = input.vertical_layout;
        if layout.clip(VerticalBand::PinnedBottom).1 != vp.height_subpx {
            return Err(OverflowError::ViewportOverflow);
        }
        let body_height = layout.body_height();
        let scroll_y = vp
            .scroll_y
            .0
            .min(input.rows.total_extent().0.saturating_sub(body_height));
        let top_len = input.pinned_top_axis.map_or(0, RowAxis::len);
        let bottom_start = top_len
            .checked_add(input.rows.len())
            .ok_or(OverflowError::RowCountLimit)?;
        bottom_start
            .checked_add(input.pinned_bottom_axis.map_or(0, RowAxis::len))
            .ok_or(OverflowError::RowCountLimit)?;
        let strip = |axis: Option<&'a RowAxis>, band, visual_start, origin, overscan| {
            let clip = Span::band(layout, band);
            RowStrip {
                axis,
                band,
                visual_start,
                origin,
                clip,
                window: axis.map_or(0..0, |axis| {
                    row_window(axis, origin, (clip.end - clip.start) as u64, overscan)
                }),
            }
        };
        let (bottom_y0, bottom_y1) = layout.clip(VerticalBand::PinnedBottom);
        let bottom_origin = input.pinned_bottom_axis.map_or(0, |axis| {
            axis.total_extent()
                .0
                .saturating_sub(u64::from(bottom_y1 - bottom_y0))
        });
        let strips = [
            strip(input.pinned_top_axis, VerticalBand::PinnedTop, 0, 0, 0),
            strip(
                Some(input.rows),
                VerticalBand::Body,
                top_len,
                scroll_y,
                vp.overscan_rows,
            ),
            strip(
                input.pinned_bottom_axis,
                VerticalBand::PinnedBottom,
                bottom_start,
                bottom_origin,
                0,
            ),
        ];
        let sticky = sticky_stack_at(
            input.rows,
            input
                .group_spans
                .map_or(&[], GroupSpanIndex::spans_by_depth),
            SubPx(scroll_y),
            body_height,
            vp.sticky_depth(),
        );
        Ok(Self {
            input: *input,
            panes,
            header: Span::band(layout, VerticalBand::Header),
            strips,
            scroll: (SubPx(scroll_x), SubPx(scroll_y)),
            sticky,
        })
    }

    fn resident_ranks(&self) -> impl Iterator<Item = u64> + '_ {
        let mut host = self
            .input
            .pinned_resident_ranks
            .iter()
            .map(|rank| rank.0)
            .peekable();
        let mut interaction = self
            .input
            .interaction_residents
            .iter()
            .map(|rank| rank.0)
            .peekable();
        core::iter::from_fn(move || {
            let rank = host
                .peek()
                .copied()
                .into_iter()
                .chain(interaction.peek().copied())
                .min()?;
            while host.next_if_eq(&rank).is_some() {}
            while interaction.next_if_eq(&rank).is_some() {}
            (rank < self.input.rows.len()).then_some(rank)
        })
    }

    fn col_band(&self, pane: &Pane, index: usize) -> ColBand {
        let columns = self.input.columns;
        let column = columns.cols[index];
        let local = pane.local_span(columns.edges[index], columns.edges[index + 1]);
        let clip = local.clipped(pane.clip);
        let (phys_x0, phys_x1) = clip.snapped(self.input.viewport.scale);
        ColBand {
            display_col: column.display_index,
            visual_col: columns
                .display_to_visual(index, self.input.viewport.direction)
                .expect("projected column") as u32,
            col_id: column.col_id,
            pin: pane.pin,
            local_x0: local.start,
            local_x1: local.end,
            clip_x0: clip.start,
            clip_x1: clip.end,
            phys_x0,
            phys_x1,
            visible: phys_x0 < phys_x1,
        }
    }

    fn header_fragments(&self) -> impl Iterator<Item = HeaderFragment> + '_ {
        self.input
            .headers
            .into_iter()
            .flat_map(|headers| &headers.rows)
            .flat_map(move |spans| {
                self.panes
                    .iter()
                    .filter(|pane| !pane.visible.is_empty())
                    .flat_map(move |pane| {
                        let start = spans
                            .partition_point(|span| span.col_end as usize <= pane.visible.start);
                        spans[start..]
                            .iter()
                            .take_while(move |span| (span.col_start as usize) < pane.visible.end)
                            .filter_map(move |span| self.header_fragment(pane, *span))
                    })
            })
    }

    fn header_fragment(&self, pane: &Pane, span: HeaderSpan) -> Option<HeaderFragment> {
        if span.row_span == 0 || matches!(span.kind, HeaderKind::Placeholder(_)) {
            return None;
        }
        let cell = pane.header(span, &self.input.columns.edges)?;
        let x = Span {
            start: cell.local_x0,
            end: cell.local_x1,
        };
        let row_height = i64::from(self.input.viewport.header_row_height_subpx);
        let y = Span {
            start: i64::from(span.depth) * row_height,
            end: (i64::from(span.depth) + i64::from(span.row_span)) * row_height,
        };
        let clip_x = Span {
            start: cell.clip_x0,
            end: cell.clip_x1,
        };
        let clip_y = y.clipped(self.header);
        let phys_rect = clip_x.snapped_rect(clip_y, self.input.viewport.scale);
        if phys_rect.is_empty() {
            return None;
        }
        Some(HeaderFragment {
            col_start: span.col_start,
            col_end: span.col_end,
            kind: span.kind,
            pin: span.pin,
            depth: span.depth,
            row_span: span.row_span,
            local_rect: x.rect(y),
            clip_rect: clip_x.rect(clip_y),
            phys_rect,
            sticky_label_x_subpx: cell.sticky_label_x_subpx,
        })
    }

    fn resize_handles(&self) -> impl Iterator<Item = ResizeHandleRect> + '_ {
        let half = i64::from(self.input.resize_handle_half_width_subpx);
        let enabled = half != 0
            && self
                .input
                .viewport
                .scale
                .snap_subpx_to_device_px(self.header.end)
                > 0;
        let cols_meta = &self.input.columns.cols;
        self.panes
            .iter()
            .filter(move |_| enabled)
            .flat_map(move |pane| {
                let scale = self.input.viewport.scale;
                let edge = pane.resize_edge();
                let (y0, y1) = self.header.snapped(scale);
                let mut candidates = (0..pane.visible.len())
                    .filter_map(move |offset| {
                        let index = if pane.reversed {
                            pane.visible.end - 1 - offset
                        } else {
                            pane.visible.start + offset
                        };
                        if !cols_meta[index].resizable {
                            return None;
                        }
                        let col = self.col_band(pane, index);
                        let divider = match edge {
                            ResizeEdge::Left => col.local_x0,
                            ResizeEdge::Right => col.local_x1,
                        };
                        if !col.visible || !(pane.clip.start..=pane.clip.end).contains(&divider) {
                            return None;
                        }
                        let (x0, x1) = (Span {
                            start: divider - half,
                            end: divider + half,
                        })
                        .clipped(pane.clip)
                        .snapped(scale);
                        Some((col.col_id, scale.snap_subpx_to_device_px(divider), x0, x1))
                    })
                    .peekable();
                let mut left_split = 0;
                core::iter::from_fn(move || {
                    loop {
                        let (col_id, divider, raw_x0, raw_x1) = candidates.next()?;
                        let x0 = raw_x0.max(left_split);
                        left_split = 0;
                        let mut x1 = raw_x1;
                        if let Some(&(_, next_divider, next_x0, _)) = candidates.peek()
                            && raw_x1 > next_x0
                        {
                            let distance = (next_divider - divider) as u32;
                            let midpoint = match edge {
                                ResizeEdge::Left => distance.div_ceil(2),
                                ResizeEdge::Right => distance / 2,
                            };
                            left_split = divider + midpoint as i32;
                            x1 = x1.min(left_split);
                        }
                        let phys_rect = PhysicalRect { x0, y0, x1, y1 };
                        if !phys_rect.is_empty() {
                            return Some(ResizeHandleRect {
                                col_id,
                                pin: pane.pin,
                                edge,
                                phys_rect,
                            });
                        }
                    }
                })
            })
    }

    fn sticky_fragments(&self) -> impl Iterator<Item = StickyGroupFragment> + '_ {
        let body = &self.strips[1];
        let start = body.clip.start;
        let scale = self.input.viewport.scale;
        self.sticky.layers().iter().filter_map(move |layer| {
            let clip = Span {
                start: start + layer.clip_start_subpx as i64,
                end: start + layer.clip_end_subpx as i64,
            };
            let (phys_y0, phys_y1) = clip.snapped(scale);
            (phys_y0 < phys_y1).then_some(StickyGroupFragment {
                clip_y0: clip.start,
                clip_y1: clip.end,
                group_id: layer.id,
                rank: ViewRank(body.visual_start + layer.rank.0),
                depth: layer.depth,
                local_y0: start + layer.offset_start_subpx,
                local_y1: start + layer.offset_end_subpx,
                phys_y0,
                phys_y1,
            })
        })
    }

    fn requirements(&self, selection_count: usize) -> Result<FrameRequirements, OverflowError> {
        let body = &self.strips[1].window;
        let rows = usize::try_from(body.end - body.start)
            .ok()
            .and_then(|n| {
                n.checked_add(
                    self.resident_ranks()
                        .filter(|rank| !body.contains(rank))
                        .count(),
                )
            })
            .ok_or(OverflowError::ViewportOverflow)?;
        let req = FrameRequirements {
            rows,
            pinned_top_rows: window_len(&self.strips[0].window)?,
            pinned_bottom_rows: window_len(&self.strips[2].window)?,
            cols: self.panes.iter().map(|pane| pane.projected.len()).sum(),
            headers: self.header_fragments().count(),
            sticky: self.sticky_fragments().count(),
            selections: selection_count
                .checked_mul(9)
                .ok_or(OverflowError::ViewportOverflow)?,
            handles: self.resize_handles().count(),
        };
        for (len, bytes) in [
            (req.rows, size_of::<RowBand>()),
            (req.pinned_top_rows, size_of::<RowBand>()),
            (req.pinned_bottom_rows, size_of::<RowBand>()),
            (req.cols, size_of::<ColBand>()),
            (req.headers, size_of::<HeaderFragment>()),
            (req.sticky, size_of::<StickyGroupFragment>()),
            (req.selections, size_of::<SelectionFragment>()),
            (req.handles, size_of::<ResizeHandleRect>()),
        ] {
            if len > isize::MAX as usize / bytes {
                return Err(OverflowError::ViewportOverflow);
            }
        }
        Ok(req)
    }
}

fn window_len(window: &Range<u64>) -> Result<usize, OverflowError> {
    usize::try_from(window.end - window.start).map_err(|_| OverflowError::ViewportOverflow)
}

fn row_window(axis: &RowAxis, scroll: u64, height: u64, overscan: u16) -> Range<u64> {
    let visible = axis.overlapping_rows(SubPx(scroll), SubPx(scroll.saturating_add(height)));
    if visible.is_empty() {
        return visible;
    }
    let overscan = u64::from(overscan);
    visible.start.saturating_sub(overscan)..visible.end.saturating_add(overscan).min(axis.len())
}

fn validate_viewport(vp: Viewport) -> Result<(), OverflowError> {
    if vp.scale.0 == 0 {
        return Err(OverflowError::ScaleFactorInvalid);
    }
    let unit = (1_u64 << 16) * u64::from(SUBPX_PER_PX);
    let scaled = u64::from(vp.width_subpx.max(vp.height_subpx)) * u64::from(vp.scale.0);
    if (scaled + unit / 2) / unit > i32::MAX as u64 {
        return Err(OverflowError::ViewportOverflow);
    }
    Ok(())
}

/// Sizes reusable buffers without allocation. Each logical selection can span
/// three horizontal panes and three selectable vertical bands.
pub fn compute_frame_requirements(
    input: &ProjectionInput<'_>,
    selection_count: usize,
) -> Result<FrameRequirements, OverflowError> {
    Projection::new(input)?.requirements(selection_count)
}

/// Projects geometry into the caller's buffers. A capacity error preserves the
/// existing contents of every buffer.
pub fn project_into<'b>(
    input: &ProjectionInput<'_>,
    buffers: &'b mut FrameBuffers,
) -> Result<GridViewSnapshot<'b>, GridError> {
    project_into_with_view_and_selections(input, None, &[], None, buffers)
}

/// Zero-allocation projection that also populates materialized row [`DisplayKey`](crate::id::DisplayKey)s
/// from an optional [`PreparedView`] and emits watertight [`SelectionFragment`]s
/// split across pinned panes without double-stroking pane seams.
///
/// Accepting the selection stack and optional active range separately avoids any
/// temporary heap allocation on the hot path.
///
/// On [`CapacityError`](crate::CapacityError), all caller buffers remain untouched.
pub fn project_into_with_view_and_selections<'b>(
    input: &ProjectionInput<'_>,
    prepared: Option<&PreparedView>,
    selection_stack: &[CellRange],
    active_selection: Option<CellRange>,
    buffers: &'b mut FrameBuffers,
) -> Result<GridViewSnapshot<'b>, GridError> {
    if let Some(view) = prepared {
        let vt = view.token();
        if vt.instance_id != input.token.instance_id
            || vt.source != input.token.source
            || vt.data_rev != input.token.data_rev
            || vt.order_rev != input.token.order_rev
            || vt.membership_rev != input.token.membership_rev
            || vt.topology_rev != input.token.topology_rev
            || vt.semantic_rev != input.token.semantic_rev
            || vt.query_epoch != input.token.query_epoch
            || vt.paging_epoch != input.token.paging_epoch
            || vt.view_epoch != input.token.view_epoch
            || view.body_count() != input.rows.len()
            || view.pinned_rows(VerticalBand::PinnedTop).len() as u64
                != input.pinned_top_axis.map_or(0, RowAxis::len)
            || view.pinned_rows(VerticalBand::PinnedBottom).len() as u64
                != input.pinned_bottom_axis.map_or(0, RowAxis::len)
        {
            return Err(PlanError::StaleFrameToken.into());
        }
    }
    let identity_mode = match prepared {
        Some(view) if view.is_identity_flat() => RowIdentityMode::IdentityFlat,
        Some(_) => RowIdentityMode::Materialized,
        None => RowIdentityMode::Unresolved,
    };
    let projection = Projection::new(input)?;
    let selection_count = selection_stack
        .len()
        .saturating_add(usize::from(active_selection.is_some()));
    let req = projection.requirements(selection_count)?;
    buffers.check_capacity(req)?;
    buffers.clear();
    let scale = input.viewport.scale;
    for (strip, rows) in projection.strips.iter().zip([
        &mut buffers.pinned_top_rows,
        &mut buffers.rows,
        &mut buffers.pinned_bottom_rows,
    ]) {
        if strip.band == VerticalBand::Body {
            strip.emit(rows, scale, projection.resident_ranks());
        } else {
            strip.emit(rows, scale, core::iter::empty());
        }
        if let Some(view) = prepared {
            for row in rows {
                row.source_ordinal = view.source_ordinal(row.rank);
                if (row.source_ordinal.is_none() || view.is_flat_placeholder_tail(row.rank))
                    && let Some(info) = view.row_info(row.rank, None)
                {
                    row.key = Some(info.key);
                    row.group_depth = info.group_depth;
                }
            }
        }
    }
    let mut col_splits = [0; 4];
    for (pane_index, pane) in projection.panes.iter().enumerate() {
        for index in pane.projected.clone() {
            buffers.cols.push(projection.col_band(pane, index));
        }
        col_splits[pane_index + 1] = buffers.cols.len();
    }
    // Preflight counted these same immutable iterators before any buffer mutation.
    for fragment in projection.header_fragments() {
        buffers.headers.push(fragment);
    }
    for fragment in projection.sticky_fragments() {
        buffers.sticky.push(fragment);
    }
    for handle in projection.resize_handles() {
        buffers.handles.push(handle);
    }
    project_selection_ranges(
        &projection,
        selection_stack,
        active_selection,
        &mut buffers.selections,
    );
    let viewport_y = Span {
        start: 0,
        end: i64::from(input.viewport.height_subpx),
    };
    let sticky_inset_subpx = projection.sticky.sticky_inset_subpx as i64;
    let body = projection.strips[1].clip;
    let body_clip_y = body.snapped(scale);
    Ok(GridViewSnapshot {
        scale,
        rows: &buffers.rows,
        pinned_top_rows: &buffers.pinned_top_rows,
        pinned_bottom_rows: &buffers.pinned_bottom_rows,
        cols: &buffers.cols,
        headers: &buffers.headers,
        sticky: &buffers.sticky,
        sticky_inset_subpx,
        phys_sticky_inset: scale.snap_subpx_to_device_px(body.start + sticky_inset_subpx)
            - body_clip_y.0,
        selections: &buffers.selections,
        handles: &buffers.handles,
        col_splits,
        body_clip_y_subpx: (body.start, body.end),
        pane_clips_subpx: projection
            .panes
            .each_ref()
            .map(|p| (p.clip.start, p.clip.end)),
        pane_clips: projection
            .panes
            .map(|pane| pane.clip.snapped_rect(viewport_y, scale)),
        header_clip_y: projection.header.snapped(scale),
        pinned_top_clip_y: projection.strips[0].clip.snapped(scale),
        body_clip_y,
        pinned_bottom_clip_y: projection.strips[2].clip.snapped(scale),
        direction: input.viewport.direction,
        scroll: projection.scroll,
        content_size: (input.columns.total_width, input.rows.total_extent()),
        token: input.token,
        identity_mode,
    })
}
