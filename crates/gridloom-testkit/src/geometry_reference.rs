//! A small, exhaustive reference renderer. Inputs are raw subpixel lengths in logical order,
//! not solved axes, compiled headers, or rectangles taken from the system under test.

use core::ops::Range;

use gridloom_core::{
    BorderEdges, CellRange, ColId, FrameToken, GridViewSnapshot, GroupSpan, HeaderKind, HitTarget,
    LayoutDirection, PhysicalRect, PinZone, ResizeEdge, ResizeHandleRect, RowIdentityMode,
    SelectionFragment, VerticalBand, ViewRank,
};

#[derive(Clone, Copy, Debug)]
pub struct RawColumn {
    pub id: ColId,
    pub pin: PinZone,
    pub width: u32,
    pub resizable: bool,
}

#[derive(Clone, Debug)]
pub struct RawHeader {
    pub kind: HeaderKind,
    pub columns: Range<usize>,
    pub levels: Range<u16>,
}

#[derive(Clone, Copy, Debug)]
pub struct GeometryInput<'a> {
    pub size: (u32, u32),
    pub header_row_height: u32,
    pub header_depth: u16,
    pub columns: &'a [RawColumn],
    pub headers: &'a [RawHeader],
    /// Row heights for top, body, and bottom, in visual row order.
    pub rows: [&'a [u32]; 3],
    /// Group spans in body coordinates; includes the group's own header.
    pub groups: &'a [GroupSpan],
    pub max_sticky_depth: u16,
    pub handle_half_width: i64,
    pub scroll: (u64, u64),
    pub direction: LayoutDirection,
    pub scale: f64,
}

type Span = (i64, i64);
type Pixels = (i32, i32);
const PINS: [PinZone; 3] = [PinZone::Left, PinZone::Center, PinZone::Right];
const BANDS: [VerticalBand; 3] = [
    VerticalBand::PinnedTop,
    VerticalBand::Body,
    VerticalBand::PinnedBottom,
];

fn clamp(span: Span, clip: Span) -> Span {
    (span.0.clamp(clip.0, clip.1), span.1.clamp(clip.0, clip.1))
}

fn pixel_rect(x: Pixels, y: Pixels) -> PhysicalRect {
    PhysicalRect {
        x0: x.0,
        x1: x.1,
        y0: y.0,
        y1: y.1,
    }
}

fn total(widths: &[u32]) -> i64 {
    widths.iter().map(|&width| i64::from(width)).sum()
}

#[derive(Clone, Copy, Debug)]
struct Interval {
    band: usize,
    logical: Span,
    pixels: Pixels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PaintedHeader {
    kind: HeaderKind,
    pin: PinZone,
    levels: (u16, u16),
    rect: PhysicalRect,
    label_x: i64,
}

#[derive(Debug)]
pub struct GeometryReference<'a> {
    raw: GeometryInput<'a>,
    panes: [Span; 3],
    bands: [Span; 4],
    cols: Vec<Interval>,
    visual: Vec<usize>,
    rows: Vec<Interval>,
    headers: Vec<PaintedHeader>,
    handles: Vec<ResizeHandleRect>,
    sticky: Vec<(GroupSpan, Pixels)>,
}

impl<'a> GeometryReference<'a> {
    pub fn new(raw: GeometryInput<'a>) -> Self {
        let (width, height) = (i64::from(raw.size.0), i64::from(raw.size.1));
        let mut order = PINS.map(|pin| {
            (0..raw.columns.len())
                .filter(|&index| raw.columns[index].pin == pin)
                .collect::<Vec<_>>()
        });
        if raw.direction == LayoutDirection::Rtl {
            order[1].reverse();
        }
        let widths = order.each_ref().map(|indices| {
            indices
                .iter()
                .map(|&index| i64::from(raw.columns[index].width))
                .sum::<i64>()
        });
        let left = width.min(widths[0]);
        let right = (width - widths[2]).max(left);
        let header = (i64::from(raw.header_row_height) * i64::from(raw.header_depth)).min(height);
        let top = (header + total(raw.rows[0])).min(height);
        let bottom = (height - total(raw.rows[2])).max(top);
        let panes = [(0, left), (left, right), (right, width)];
        let bands = [(0, header), (header, top), (top, bottom), (bottom, height)];
        let mut expected = Self {
            raw,
            panes,
            bands,
            cols: Vec::new(),
            visual: Vec::new(),
            rows: Vec::new(),
            headers: Vec::new(),
            handles: Vec::new(),
            sticky: Vec::new(),
        };
        let max_x = (widths[1] - (right - left)).max(0);
        let scroll_x = raw.scroll.0.min(max_x as u64) as i64;
        let middle = if raw.direction == LayoutDirection::Ltr {
            left - scroll_x
        } else {
            right - widths[1] + scroll_x
        };
        let mut columns = vec![expected.interval(0, (0, 0), (0, 0)); raw.columns.len()];
        for (pane, (indices, mut cursor)) in order
            .into_iter()
            .zip([0, middle, width - widths[2]])
            .enumerate()
        {
            for index in indices {
                let end = cursor + i64::from(raw.columns[index].width);
                columns[index] = expected.interval(pane, (cursor, end), panes[pane]);
                expected.visual.push(index);
                cursor = end;
            }
        }
        expected.cols = columns;
        let scroll_y = raw
            .scroll
            .1
            .min((total(raw.rows[1]) - (bottom - top)).max(0) as u64) as i64;
        for (strip, (heights, mut cursor)) in raw
            .rows
            .into_iter()
            .zip([header, top - scroll_y, height - total(raw.rows[2])])
            .enumerate()
        {
            for &row_height in heights {
                let end = cursor + i64::from(row_height);
                expected
                    .rows
                    .push(expected.interval(strip, (cursor, end), bands[strip + 1]));
                cursor = end;
            }
        }
        expected.build_headers();
        expected.build_handles();
        expected.build_sticky(scroll_y);
        expected
    }

    fn snap(&self, edge: i64) -> i32 {
        (edge as f64 * self.raw.scale / 64.0).round() as i32
    }

    fn pixels(&self, span: Span) -> Pixels {
        (self.snap(span.0), self.snap(span.1))
    }

    fn interval(&self, band: usize, logical: Span, clip: Span) -> Interval {
        Interval {
            band,
            logical,
            pixels: self.pixels(clamp(logical, clip)),
        }
    }

    fn cover(intervals: impl Iterator<Item = Interval>) -> Option<Span> {
        intervals
            .map(|interval| interval.logical)
            .reduce(|first, next| (first.0.min(next.0), first.1.max(next.1)))
    }

    fn build_headers(&mut self) {
        for header in self.raw.headers {
            let y = clamp(
                (
                    i64::from(header.levels.start) * i64::from(self.raw.header_row_height),
                    i64::from(header.levels.end) * i64::from(self.raw.header_row_height),
                ),
                self.bands[0],
            );
            for (pane, pin) in PINS.into_iter().enumerate() {
                let Some(logical) = Self::cover(
                    self.cols[header.columns.clone()]
                        .iter()
                        .copied()
                        .filter(|col| col.band == pane),
                ) else {
                    continue;
                };
                let x = clamp(logical, self.panes[pane]);
                let rect = pixel_rect(self.pixels(x), self.pixels(y));
                if !rect.is_empty() {
                    let label_x =
                        if pin == PinZone::Center && matches!(header.kind, HeaderKind::Group(_)) {
                            if self.raw.direction == LayoutDirection::Rtl {
                                x.1
                            } else {
                                x.0
                            }
                        } else {
                            logical.0
                        };
                    self.headers.push(PaintedHeader {
                        kind: header.kind,
                        pin,
                        levels: (header.levels.start, header.levels.end - header.levels.start),
                        rect,
                        label_x,
                    });
                }
            }
        }
    }

    fn build_handles(&mut self) {
        if self.raw.handle_half_width == 0 {
            return;
        }
        let y = self.pixels(self.bands[0]);
        for (pane, pin) in PINS.into_iter().enumerate() {
            let clip = self.panes[pane];
            let edge = if pin == PinZone::Right
                || (pin == PinZone::Center && self.raw.direction == LayoutDirection::Rtl)
            {
                ResizeEdge::Left
            } else {
                ResizeEdge::Right
            };
            let candidates: Vec<_> = self
                .cols
                .iter()
                .zip(self.raw.columns)
                .filter_map(|(col, raw)| {
                    let divider = if edge == ResizeEdge::Left {
                        col.logical.0
                    } else {
                        col.logical.1
                    };
                    (col.band == pane
                        && raw.resizable
                        && col.pixels.0 < col.pixels.1
                        && (clip.0..=clip.1).contains(&divider))
                    .then(|| {
                        let half = self.raw.handle_half_width;
                        (
                            raw.id,
                            self.snap(divider),
                            self.pixels(clamp((divider - half, divider + half), clip)),
                        )
                    })
                })
                .collect();
            let xs = self.pixels(clip);
            for x in xs.0..xs.1 {
                let winner = candidates
                    .iter()
                    .filter(|(_, _, halo)| (halo.0..halo.1).contains(&x))
                    .min_by_key(|(_, divider, _)| {
                        let tie = if edge == ResizeEdge::Left {
                            *divider
                        } else {
                            -*divider
                        };
                        ((2 * x + 1 - 2 * divider).abs(), tie)
                    });
                if let Some(&(col_id, _, _)) = winner {
                    if let Some(previous) = self
                        .handles
                        .last_mut()
                        .filter(|handle| handle.col_id == col_id && handle.phys_rect.x1 == x)
                    {
                        previous.phys_rect.x1 += 1;
                    } else if y.0 < y.1 {
                        self.handles.push(ResizeHandleRect {
                            col_id,
                            pin,
                            edge,
                            phys_rect: pixel_rect((x, x + 1), y),
                        });
                    }
                }
            }
        }
    }

    fn build_sticky(&mut self, scroll_y: i64) {
        let body = self.bands[2];
        let mut parent = 0..self.raw.rows[1].len();
        let mut cursor = body.0;
        for depth in 0..self.raw.max_sticky_depth {
            if cursor >= body.1 {
                break;
            }
            let Some(group) = self.raw.groups.iter().find(|group| {
                let start = group.start_rank.0 as usize;
                let end = group.end_rank.0 as usize;
                let heights = self.raw.rows[1];
                group.depth == depth
                    && parent.start <= start
                    && end <= parent.end
                    && (total(&heights[..start])..total(&heights[..end]))
                        .contains(&(cursor - body.0 + scroll_y))
            }) else {
                break;
            };
            parent = group.start_rank.0 as usize..group.end_rank.0 as usize;
            let ideal_end = cursor + i64::from(self.raw.rows[1][parent.start]);
            let end = ideal_end
                .min(body.0 + total(&self.raw.rows[1][..parent.end]) - scroll_y)
                .min(body.1);
            let pixels = self.pixels((cursor, end));
            if pixels.0 < pixels.1 {
                self.sticky.push((*group, pixels));
            }
            if end < ideal_end {
                break;
            }
            cursor = end;
        }
    }

    fn selections(&self, range: CellRange) -> Vec<SelectionFragment> {
        let mut fragments = Vec::new();
        let cols = &self.visual[range.col_start as usize..range.col_end as usize];
        let rows = &self.rows[range.row_start as usize..range.row_end as usize];
        for (strip, band) in BANDS.into_iter().enumerate() {
            let Some(y) = Self::cover(rows.iter().copied().filter(|row| row.band == strip)) else {
                continue;
            };
            let clip_y = clamp(y, self.bands[strip + 1]);
            for (pane, pin) in PINS.into_iter().enumerate() {
                let Some(x) = Self::cover(
                    cols.iter()
                        .map(|&index| self.cols[index])
                        .filter(|col| col.band == pane),
                ) else {
                    continue;
                };
                let clip_x = clamp(x, self.panes[pane]);
                let phys_rect = pixel_rect(self.pixels(clip_x), self.pixels(clip_y));
                if phys_rect.is_empty() {
                    continue;
                }
                let mut borders = BorderEdges::NONE;
                for (visible, edge) in [
                    (
                        clip_y.0 == rows[0].logical.0 && rows[0].band == strip,
                        BorderEdges::TOP,
                    ),
                    (
                        clip_y.1 == rows[rows.len() - 1].logical.1
                            && rows[rows.len() - 1].band == strip,
                        BorderEdges::BOTTOM,
                    ),
                    (
                        clip_x.0 == self.cols[cols[0]].logical.0 && self.cols[cols[0]].band == pane,
                        BorderEdges::LEFT,
                    ),
                    (
                        clip_x.1 == self.cols[cols[cols.len() - 1]].logical.1
                            && self.cols[cols[cols.len() - 1]].band == pane,
                        BorderEdges::RIGHT,
                    ),
                ] {
                    if visible {
                        borders = borders.union(edge);
                    }
                }
                fragments.push(SelectionFragment {
                    range_index: 0,
                    active: true,
                    band,
                    pin,
                    phys_rect,
                    borders,
                });
            }
        }
        fragments
    }

    fn hit(&self, token: FrameToken, x: i32, y: i32) -> HitTarget {
        let contains = |(start, end), point| (start..end).contains(&point);
        if !contains((0, self.snap(i64::from(self.raw.size.0))), x) {
            return HitTarget::Empty;
        }
        if let Some(handle) = self
            .handles
            .iter()
            .find(|handle| handle.phys_rect.contains(x, y))
        {
            return HitTarget::ResizeHandle {
                token,
                col_id: handle.col_id,
                pin: handle.pin,
                edge: handle.edge,
            };
        }
        if let Some(header) = self
            .headers
            .iter()
            .find(|header| header.rect.contains(x, y))
        {
            return HitTarget::Header {
                token,
                kind: header.kind,
                pin: header.pin,
                depth: header.levels.0,
            };
        }
        if let Some((group, _)) = self.sticky.iter().find(|(_, pixels)| contains(*pixels, y)) {
            return HitTarget::StickyGroup {
                token,
                group_id: group.id,
                rank: ViewRank(self.raw.rows[0].len() as u64 + group.start_rank.0),
                depth: group.depth,
            };
        }
        let row = self
            .rows
            .iter()
            .enumerate()
            .find(|(_, row)| contains(row.pixels, y));
        let col = self
            .cols
            .iter()
            .enumerate()
            .find(|(_, col)| contains(col.pixels, x));
        match (row, col) {
            (Some((rank, row)), Some((display, col))) => HitTarget::BodyCell {
                token,
                identity_mode: RowIdentityMode::Unresolved,
                pin: PINS[col.band],
                band: BANDS[row.band],
                rank: ViewRank(rank as u64),
                key: None,
                source_ordinal: None,
                display_col: display as u32,
                visual_col: self
                    .visual
                    .iter()
                    .position(|&index| index == display)
                    .unwrap() as u32,
                col_id: self.raw.columns[display].id,
            },
            _ => HitTarget::Empty,
        }
    }

    /// Compares published rectangles and every pixel (including the outer half-open edges).
    #[track_caller]
    pub fn assert_matches(&self, frame: &GridViewSnapshot<'_>, selection: CellRange) {
        assert_eq!(frame.direction, self.raw.direction);
        let height = self.snap(i64::from(self.raw.size.1));
        assert_eq!(
            frame.pane_clips,
            self.panes
                .map(|pane| pixel_rect(self.pixels(pane), (0, height)))
        );
        assert_eq!(
            [
                frame.header_clip_y,
                frame.pinned_top_clip_y,
                frame.body_clip_y,
                frame.pinned_bottom_clip_y
            ],
            self.bands.map(|band| self.pixels(band))
        );
        assert_eq!(frame.handles, self.handles);
        assert_eq!(frame.selections, self.selections(selection));
        let mut headers: Vec<_> = frame
            .headers
            .iter()
            .map(|header| PaintedHeader {
                kind: header.kind,
                pin: header.pin,
                levels: (header.depth, header.row_span),
                rect: header.phys_rect,
                label_x: header.sticky_label_x_subpx,
            })
            .collect();
        let mut expected = self.headers.clone();
        for fragments in [&mut headers, &mut expected] {
            fragments.sort_unstable_by_key(|header| (header.rect.y0, header.rect.x0));
        }
        assert_eq!(headers, expected);
        let sticky: Vec<_> = self
            .sticky
            .iter()
            .map(|(group, span)| (group.id, group.depth, *span))
            .collect();
        assert!(
            frame
                .sticky
                .iter()
                .map(|group| (group.group_id, group.depth, (group.phys_y0, group.phys_y1)))
                .eq(sticky)
        );
        assert_eq!(
            frame.phys_sticky_inset,
            self.sticky
                .last()
                .map_or(0, |(_, (_, end))| end - frame.body_clip_y.0)
        );
        for y in -1..=height {
            for x in -1..=self.snap(i64::from(self.raw.size.0)) {
                assert_eq!(
                    gridloom_core::hit_test(frame, x, y),
                    self.hit(frame.token, x, y),
                    "{x},{y} at {:?} {}x",
                    self.raw.direction,
                    self.raw.scale
                );
            }
        }
    }
}
