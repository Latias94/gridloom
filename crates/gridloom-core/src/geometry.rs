//! Three-pane pinned geometry, watertight DPI snapping, zero-alloc `project_into`, and `hit_test`.

use alloc::vec::Vec;
use core::{mem::size_of, ops::Range};

use crate::axis::RowAxis;
use crate::column::{CompiledHeaders, HeaderKind, HeaderSpan, SolvedColumns};
use crate::error::{CapacityError, CapacityKind, GridError, OverflowError, PlanError};
use crate::id::{ColId, DisplayKey, FrameToken, RecordVersion, RowId, ViewRank};
use crate::pipeline::PreparedView;
use crate::selection::CellRange;
use crate::source::DataSource;
use crate::units::{
    BorderEdges, LocalRect, PhysicalRect, PinZone, SUBPX_PER_PX, ScaleQ16, SubPx, VerticalBand,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Viewport {
    pub width_subpx: u32,
    pub height_subpx: u32,
    pub header_row_height_subpx: u32,
    pub pinned_top_height_subpx: u32,
    pub pinned_bottom_height_subpx: u32,
    pub scroll_x: SubPx,
    pub scroll_y: SubPx,
    pub scale: ScaleQ16,
    pub overscan_rows: u16,
    pub overscan_cols: u16,
    pub max_sticky_depth: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowBand {
    pub rank: ViewRank,
    pub key: Option<DisplayKey>,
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
    pub key: DisplayKey,
    pub depth: u16,
    pub local_y0: i64,
    pub local_y1: i64,
    pub phys_y0: i32,
    pub phys_y1: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionFragment {
    pub pin: PinZone,
    pub band: VerticalBand,
    pub phys_rect: PhysicalRect,
    pub borders: BorderEdges,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeHandleRect {
    pub col_id: ColId,
    pub pin: PinZone,
    pub phys_rect: PhysicalRect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameRequirements {
    pub rows: usize,
    pub cols: usize,
    pub headers: usize,
    pub sticky: usize,
    pub selections: usize,
    pub handles: usize,
}

#[derive(Debug, Default)]
pub struct FrameBuffers {
    pub rows: Vec<RowBand>,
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
        reserve_to(&mut self.cols, req.cols);
        reserve_to(&mut self.headers, req.headers);
        reserve_to(&mut self.sticky, req.sticky);
        reserve_to(&mut self.selections, req.selections);
        reserve_to(&mut self.handles, req.handles);
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.cols.clear();
        self.headers.clear();
        self.sticky.clear();
        self.selections.clear();
        self.handles.clear();
    }

    fn check_capacity(&self, req: FrameRequirements) -> Result<(), CapacityError> {
        for (kind, required, available) in [
            (CapacityKind::Rows, req.rows, self.rows.capacity()),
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
/// materialized [`DisplayKey`]s, or come from a low-level projection without a [`PreparedView`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RowIdentityMode {
    /// Low-level projection without a verified [`PreparedView`]; ordinal fallback is forbidden.
    #[default]
    Unresolved,
    IdentityFlat,
    Materialized,
}

#[derive(Clone, Copy, Debug)]
pub struct GridViewSnapshot<'b> {
    pub rows: &'b [RowBand],
    pub cols: &'b [ColBand],
    pub headers: &'b [HeaderFragment],
    pub sticky: &'b [StickyGroupFragment],
    pub selections: &'b [SelectionFragment],
    pub handles: &'b [ResizeHandleRect],
    /// Boundaries of the three pane slices in `cols`.
    pub col_splits: [usize; 4],
    pub pane_clips: [PhysicalRect; 3],
    pub header_clip_y: (i32, i32),
    pub body_clip_y: (i32, i32),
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
    /// Optional compiled header rows. `None` gives the header band zero height.
    pub headers: Option<&'a CompiledHeaders>,
    pub viewport: Viewport,
    pub pinned_resident_ranks: &'a [ViewRank],
    /// Candidates for sticky overlay, with zero-based depth and global subtree bounds.
    pub sticky_groups: &'a [(DisplayKey, u16, u64, u64)],
    pub resize_handle_half_width_subpx: u32,
}

#[derive(Clone, Copy)]
struct Span {
    start: i64,
    end: i64,
}

impl Span {
    fn clipped(self, clip: Self) -> Self {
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

    fn snapped_rect(self, y: Self, scale: ScaleQ16) -> PhysicalRect {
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

struct Pane {
    pin: PinZone,
    origin: u64,
    clip: Span,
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
        overscan: u16,
    ) -> Self {
        let pane_edges = &edges[columns.start..=columns.end];
        let window_end = origin.saturating_add((clip.end - clip.start) as u64);
        let count = columns.len();
        let first = columns.start + pane_edges[1..].partition_point(|&edge| edge <= origin);
        let end = columns.start + pane_edges[..count].partition_point(|&edge| edge < window_end);
        let (visible, projected) = if window_end > origin && first < end {
            let overscan = usize::from(overscan);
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
            visible,
            projected,
        }
    }

    fn local_x(&self, edge: u64) -> i64 {
        local_offset(edge, self.origin, self.clip.start)
    }
}

struct Projection<'a> {
    input: ProjectionInput<'a>,
    panes: [Pane; 3],
    header: Span,
    body: Span,
    row_range: Range<u64>,
    scroll: (SubPx, SubPx),
}

impl<'a> Projection<'a> {
    fn new(input: &ProjectionInput<'a>) -> Result<Self, OverflowError> {
        let vp = input.viewport;
        let width = u64::from(vp.width_subpx);
        let height = u64::from(vp.height_subpx);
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

        let left_clip = left_end.min(width);
        let right_clip = width.saturating_sub(columns.right_width.0).max(left_clip);
        let center_window = right_clip - left_clip;
        let scroll_x = vp
            .scroll_x
            .0
            .min(columns.center_width.0.saturating_sub(center_window));
        let center_origin = left_end
            .checked_add(scroll_x)
            .ok_or(OverflowError::TotalExtentOverflow)?;
        let right_origin = total_width - (width - right_clip);
        let panes = [
            Pane::new(
                PinZone::Left,
                0,
                Span {
                    start: 0,
                    end: left_clip as i64,
                },
                &columns.edges,
                0..columns.left_count,
                vp.overscan_cols,
            ),
            Pane::new(
                PinZone::Center,
                center_origin,
                Span {
                    start: left_clip as i64,
                    end: right_clip as i64,
                },
                &columns.edges,
                columns.left_count..columns.center_end,
                vp.overscan_cols,
            ),
            Pane::new(
                PinZone::Right,
                right_origin,
                Span {
                    start: right_clip as i64,
                    end: width as i64,
                },
                &columns.edges,
                columns.center_end..count,
                vp.overscan_cols,
            ),
        ];

        let depth = input.headers.map_or(0, |headers| u64::from(headers.depth));
        let header_end = (depth * u64::from(vp.header_row_height_subpx)).min(height);
        let body_start = (header_end + u64::from(vp.pinned_top_height_subpx)).min(height);
        let body_end = height
            .saturating_sub(u64::from(vp.pinned_bottom_height_subpx))
            .max(body_start);
        let body_height = body_end - body_start;
        let scroll_y = vp
            .scroll_y
            .0
            .min(input.rows.total_extent().0.saturating_sub(body_height));
        let row_range = row_window(input.rows, scroll_y, body_height, vp.overscan_rows);
        Ok(Self {
            input: *input,
            panes,
            header: Span {
                start: 0,
                end: header_end as i64,
            },
            body: Span {
                start: body_start as i64,
                end: body_end as i64,
            },
            row_range,
            scroll: (SubPx(scroll_x), SubPx(scroll_y)),
        })
    }

    fn resident_ranks(&self) -> impl Iterator<Item = ViewRank> + '_ {
        let ranks = self.input.pinned_resident_ranks;
        ranks
            .iter()
            .copied()
            .enumerate()
            .filter_map(move |(index, rank)| {
                (rank.0 < self.input.rows.len()
                    && !self.row_range.contains(&rank.0)
                    && !ranks[..index].contains(&rank))
                .then_some(rank)
            })
    }

    fn row_band(&self, rank: ViewRank, start: u64, end: u64, pinned_resident: bool) -> RowBand {
        let local = Span {
            start: self.local_y(start),
            end: self.local_y(end),
        };
        let clip = local.clipped(self.body);
        let (phys_y0, phys_y1) = clip.snapped(self.input.viewport.scale);
        let key = self
            .input
            .sticky_groups
            .iter()
            .find_map(|&(key, _, group_start, _)| (group_start == start).then_some(key));
        RowBand {
            rank,
            key,
            local_y0: local.start,
            local_y1: local.end,
            clip_y0: clip.start,
            clip_y1: clip.end,
            phys_y0,
            phys_y1,
            visible: phys_y0 < phys_y1,
            pinned_resident,
        }
    }

    fn resident_band(&self, rank: ViewRank) -> RowBand {
        let start = self
            .input
            .rows
            .prefix(rank.0)
            .expect("resident rank is in bounds")
            .0;
        let end = self
            .input
            .rows
            .prefix(rank.0 + 1)
            .expect("resident rank is in bounds")
            .0;
        self.row_band(rank, start, end, true)
    }

    fn local_y(&self, edge: u64) -> i64 {
        local_offset(edge, self.scroll.1.0, self.body.start)
    }

    fn emit_rows(&self, rows: &mut Vec<RowBand>) {
        // Keep forced resident rows in rank order too, so clipped ends are monotone for hit testing.
        for rank in self
            .resident_ranks()
            .filter(|rank| rank.0 < self.row_range.start)
        {
            rows.push(self.resident_band(rank));
        }
        rows.sort_unstable_by_key(|band| band.rank);
        let axis = self.input.rows;
        let mut start = axis
            .prefix(self.row_range.start)
            .expect("window starts within the axis")
            .0;
        for rank in self.row_range.clone().map(ViewRank) {
            let height = u64::from(axis.height_at(rank.0).expect("window rank is in bounds"));
            let end = start
                .checked_add(height)
                .expect("row end is within the axis extent");
            rows.push(self.row_band(
                rank,
                start,
                end,
                self.input.pinned_resident_ranks.contains(&rank),
            ));
            start = end;
        }
        let tail = rows.len();
        for rank in self
            .resident_ranks()
            .filter(|rank| rank.0 >= self.row_range.end)
        {
            rows.push(self.resident_band(rank));
        }
        rows[tail..].sort_unstable_by_key(|band| band.rank);
    }

    fn col_band(&self, pane: &Pane, index: usize) -> ColBand {
        let columns = self.input.columns;
        let column = columns.cols[index];
        let local = Span {
            start: pane.local_x(columns.edges[index]),
            end: pane.local_x(columns.edges[index + 1]),
        };
        let clip = local.clipped(pane.clip);
        let (phys_x0, phys_x1) = clip.snapped(self.input.viewport.scale);
        ColBand {
            display_col: column.display_index,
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
        if span.pin != pane.pin || span.row_span == 0 {
            return None;
        }
        let edges = &self.input.columns.edges;
        let x = Span {
            start: pane.local_x(*edges.get(span.col_start as usize)?),
            end: pane.local_x(*edges.get(span.col_end as usize)?),
        };
        let row_height = i64::from(self.input.viewport.header_row_height_subpx);
        let y = Span {
            start: i64::from(span.depth) * row_height,
            end: (i64::from(span.depth) + i64::from(span.row_span)) * row_height,
        };
        let clip_x = x.clipped(pane.clip);
        let clip_y = y.clipped(self.header);
        let phys_rect = clip_x.snapped_rect(clip_y, self.input.viewport.scale);
        if phys_rect.is_empty() {
            return None;
        }
        let sticky_label_x_subpx =
            if span.pin == PinZone::Center && matches!(span.kind, HeaderKind::Group(_)) {
                clip_x.start
            } else {
                x.start
            };
        Some(HeaderFragment {
            kind: span.kind,
            pin: span.pin,
            depth: span.depth,
            row_span: span.row_span,
            local_rect: x.rect(y),
            clip_rect: clip_x.rect(clip_y),
            phys_rect,
            sticky_label_x_subpx,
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
                let is_resizable_handle = move |index: usize| -> Option<ColBand> {
                    if !cols_meta[index].resizable {
                        return None;
                    }
                    let col = self.col_band(pane, index);
                    (col.visible && col.local_x1 <= pane.clip.end).then_some(col)
                };
                pane.visible.clone().filter_map(move |index| {
                    let col = is_resizable_handle(index)?;
                    let scale = self.input.viewport.scale;
                    let raw = Span {
                        start: col.local_x1 - half,
                        end: col.local_x1 + half,
                    }
                    .clipped(pane.clip);
                    let (mut x0, mut x1) = raw.snapped(scale);
                    let div_px = scale.snap_subpx_to_device_px(col.local_x1);
                    // Split overlapping adjacent handles in snapped device pixels so visible
                    // 1px narrow columns at pane edges are never erased by subpixel rounding (P2-F).
                    if let Some(prev) = (pane.visible.start..index)
                        .rev()
                        .find_map(is_resizable_handle)
                    {
                        let prev_div_px = scale.snap_subpx_to_device_px(prev.local_x1);
                        let prev_raw_x1 = scale
                            .snap_subpx_to_device_px((prev.local_x1 + half).min(pane.clip.end));
                        if prev_raw_x1 > x0 {
                            let split = prev_div_px + (div_px - prev_div_px) / 2;
                            x0 = x0.max(split);
                        }
                    }
                    if let Some(next) =
                        ((index + 1)..pane.visible.end).find_map(is_resizable_handle)
                    {
                        let next_div_px = scale.snap_subpx_to_device_px(next.local_x1);
                        let next_raw_x0 = scale
                            .snap_subpx_to_device_px((next.local_x1 - half).max(pane.clip.start));
                        if x1 > next_raw_x0 {
                            let split = div_px + (next_div_px - div_px) / 2;
                            x1 = x1.min(split);
                        }
                    }
                    let (y0, y1) = self.header.snapped(scale);
                    let phys_rect = PhysicalRect { x0, y0, x1, y1 };
                    (!phys_rect.is_empty()).then_some(ResizeHandleRect {
                        col_id: col.col_id,
                        pin: pane.pin,
                        phys_rect,
                    })
                })
            })
    }

    fn sticky_fragments(&self) -> impl Iterator<Item = StickyGroupFragment> + '_ {
        let mut slot = self.body.start;
        let mut enclosing = 0..self.input.rows.total_extent().0;
        let viewport = self.input.viewport;
        let enabled = !self.input.sticky_groups.is_empty()
            && viewport
                .scale
                .snap_subpx_to_device_px(i64::from(viewport.width_subpx))
                > 0;
        (0..u16::from(viewport.max_sticky_depth) * u16::from(enabled)).filter_map(move |depth| {
            if slot >= self.body.end {
                return None;
            }
            let at_slot = self
                .scroll
                .1
                .0
                .saturating_add((slot - self.body.start) as u64);
            let &(key, _, start, end) = self
                .input
                .sticky_groups
                .iter()
                .filter(|&&(_, group_depth, start, end)| {
                    group_depth == depth
                        && start >= enclosing.start
                        && end <= enclosing.end
                        && start < end
                        && start <= at_slot
                        && end > self.scroll.1.0
                })
                .max_by_key(|group| group.2)?;
            let (rank, intra) = self.input.rows.locate(SubPx(start))?;
            if intra != SubPx::ZERO {
                return None;
            }
            let height = i64::from(self.input.rows.height_at(rank)?);
            enclosing = start..end;
            let local_y1 = (slot + height).min(self.local_y(end));
            let local_y0 = local_y1 - height;
            let clip = Span {
                start: local_y0,
                end: local_y1,
            }
            .clipped(Span {
                start: slot,
                end: self.body.end,
            });
            slot = clip.end;
            let (phys_y0, phys_y1) = clip.snapped(self.input.viewport.scale);
            (phys_y0 < phys_y1).then_some(StickyGroupFragment {
                key,
                depth,
                local_y0,
                local_y1,
                phys_y0,
                phys_y1,
            })
        })
    }

    fn requirements(&self, selection_count: usize) -> Result<FrameRequirements, OverflowError> {
        let rows = usize::try_from(self.row_range.end - self.row_range.start)
            .ok()
            .and_then(|n| n.checked_add(self.resident_ranks().count()))
            .ok_or(OverflowError::ViewportOverflow)?;
        let req = FrameRequirements {
            rows,
            cols: self.panes.iter().map(|pane| pane.projected.len()).sum(),
            headers: self.header_fragments().count(),
            sticky: self.sticky_fragments().count(),
            selections: selection_count
                .checked_mul(3)
                .ok_or(OverflowError::ViewportOverflow)?,
            handles: self.resize_handles().count(),
        };
        for (len, bytes) in [
            (req.rows, size_of::<RowBand>()),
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

fn row_window(axis: &RowAxis, scroll: u64, height: u64, overscan: u16) -> Range<u64> {
    let end = scroll.saturating_add(height).min(axis.total_extent().0);
    if scroll >= end {
        return 0..0;
    }
    let first = axis
        .locate(SubPx(scroll))
        .expect("scroll intersects the axis")
        .0;
    let last = axis
        .locate(SubPx(end - 1))
        .expect("end intersects the axis")
        .0;
    let overscan = u64::from(overscan);
    first.saturating_sub(overscan)..(last + 1).saturating_add(overscan).min(axis.len())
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

/// Zero-allocation projection that also populates materialized row [`DisplayKey`]s
/// from an optional [`PreparedView`] and emits watertight [`SelectionFragment`]s
/// split across pinned panes without double-stroking pane seams.
///
/// Accepting the selection stack and optional active range separately avoids any
/// temporary heap allocation on the hot path.
///
/// On [`CapacityError`], all caller buffers remain untouched.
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
            || vt.topology_rev != input.token.topology_rev
            || vt.view_epoch != input.token.view_epoch
            || view.row_count() != input.rows.len()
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
    projection.emit_rows(&mut buffers.rows);
    if let Some(view) = prepared {
        for band in &mut buffers.rows {
            if band.key.is_none() {
                band.key = view.materialized_display_key_at(band.rank);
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
    emit_selection_fragments(
        &buffers.rows,
        &buffers.cols,
        col_splits,
        selection_stack,
        active_selection,
        &mut buffers.selections,
    );
    let viewport_y = Span {
        start: 0,
        end: i64::from(input.viewport.height_subpx),
    };
    let scale = input.viewport.scale;
    Ok(GridViewSnapshot {
        rows: &buffers.rows,
        cols: &buffers.cols,
        headers: &buffers.headers,
        sticky: &buffers.sticky,
        selections: &buffers.selections,
        handles: &buffers.handles,
        col_splits,
        pane_clips: projection
            .panes
            .map(|pane| pane.clip.snapped_rect(viewport_y, scale)),
        header_clip_y: projection.header.snapped(scale),
        body_clip_y: projection.body.snapped(scale),
        scroll: projection.scroll,
        content_size: (input.columns.total_width, input.rows.total_extent()),
        token: input.token,
        identity_mode,
    })
}

fn emit_selection_fragments(
    rows: &[RowBand],
    cols: &[ColBand],
    col_splits: [usize; 4],
    stack: &[CellRange],
    active: Option<CellRange>,
    out: &mut Vec<SelectionFragment>,
) {
    if (stack.is_empty() && active.is_none()) || rows.is_empty() || cols.is_empty() {
        return;
    }
    let panes = [PinZone::Left, PinZone::Center, PinZone::Right];
    for range in stack.iter().copied().chain(active) {
        if range.is_empty() {
            continue;
        }
        let row_start_idx = rows.partition_point(|r| r.rank.0 < range.row_start);
        let row_end_idx = rows.partition_point(|r| r.rank.0 < range.row_end);
        let mut vis_row_first: Option<&RowBand> = None;
        let mut vis_row_last: Option<&RowBand> = None;
        for row in &rows[row_start_idx..row_end_idx] {
            if row.visible {
                if vis_row_first.is_none() {
                    vis_row_first = Some(row);
                }
                vis_row_last = Some(row);
            }
        }
        let (Some(first_row), Some(last_row)) = (vis_row_first, vis_row_last) else {
            continue;
        };
        let top_px = first_row.phys_y0;
        let bottom_px = last_row.phys_y1;
        if top_px >= bottom_px {
            continue;
        }
        let has_start_row = rows
            .get(row_start_idx)
            .is_some_and(|r| r.rank.0 == range.row_start);
        let top_edge = first_row.clip_y0 == first_row.local_y0
            && (first_row.rank.0 == range.row_start
                || (has_start_row
                    && rows[row_start_idx..row_end_idx]
                        .iter()
                        .take_while(|r| r.rank.0 < first_row.rank.0)
                        .all(|r| !r.visible && r.clip_y0 == r.local_y0 && r.phys_y0 == top_px)));
        let has_end_row =
            row_end_idx > row_start_idx && rows[row_end_idx - 1].rank.0 + 1 == range.row_end;
        let bottom_edge = last_row.clip_y1 == last_row.local_y1
            && (last_row.rank.0 + 1 == range.row_end
                || (has_end_row
                    && rows[row_start_idx..row_end_idx]
                        .iter()
                        .rev()
                        .take_while(|r| r.rank.0 > last_row.rank.0)
                        .all(|r| !r.visible && r.clip_y1 == r.local_y1 && r.phys_y1 == bottom_px)));

        for (pane_idx, pin) in panes.into_iter().enumerate() {
            let pane_cols = &cols[col_splits[pane_idx]..col_splits[pane_idx + 1]];
            if pane_cols.is_empty() {
                continue;
            }
            let c_start = pane_cols.partition_point(|c| c.display_col < range.col_start);
            let c_end = pane_cols.partition_point(|c| c.display_col < range.col_end);
            let mut vis_col_first: Option<&ColBand> = None;
            let mut vis_col_last: Option<&ColBand> = None;
            for col in &pane_cols[c_start..c_end] {
                if col.visible {
                    if vis_col_first.is_none() {
                        vis_col_first = Some(col);
                    }
                    vis_col_last = Some(col);
                }
            }
            let (Some(first_col), Some(last_col)) = (vis_col_first, vis_col_last) else {
                continue;
            };
            let left_px = first_col.phys_x0;
            let right_px = last_col.phys_x1;
            if left_px >= right_px {
                continue;
            }
            let mut borders = BorderEdges::NONE;
            if top_edge {
                borders = borders.union(BorderEdges::TOP);
            }
            if bottom_edge {
                borders = borders.union(BorderEdges::BOTTOM);
            }
            let left_edge = first_col.clip_x0 == first_col.local_x0
                && (first_col.display_col == range.col_start
                    || (pane_cols
                        .get(c_start)
                        .is_some_and(|c| c.display_col == range.col_start)
                        && pane_cols[c_start..c_end]
                            .iter()
                            .take_while(|c| c.display_col < first_col.display_col)
                            .all(|c| {
                                !c.visible && c.clip_x0 == c.local_x0 && c.phys_x0 == left_px
                            })));
            let right_edge = last_col.clip_x1 == last_col.local_x1
                && (last_col.display_col + 1 == range.col_end
                    || (c_end > c_start
                        && pane_cols[c_end - 1].display_col + 1 == range.col_end
                        && pane_cols[c_start..c_end]
                            .iter()
                            .rev()
                            .take_while(|c| c.display_col > last_col.display_col)
                            .all(|c| {
                                !c.visible && c.clip_x1 == c.local_x1 && c.phys_x1 == right_px
                            })));
            if left_edge {
                borders = borders.union(BorderEdges::LEFT);
            }
            if right_edge {
                borders = borders.union(BorderEdges::RIGHT);
            }
            out.push(SelectionFragment {
                pin,
                band: VerticalBand::Body,
                phys_rect: PhysicalRect {
                    x0: left_px,
                    y0: top_px,
                    x1: right_px,
                    y1: bottom_px,
                },
                borders,
            });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    Empty,
    ResizeHandle {
        token: FrameToken,
        col_id: ColId,
        pin: PinZone,
    },
    Header {
        token: FrameToken,
        kind: HeaderKind,
        pin: PinZone,
        depth: u16,
    },
    StickyGroup {
        token: FrameToken,
        key: DisplayKey,
        depth: u16,
    },
    BodyCell {
        token: FrameToken,
        identity_mode: RowIdentityMode,
        pin: PinZone,
        rank: ViewRank,
        key: Option<DisplayKey>,
        display_col: u32,
        col_id: ColId,
    },
}

/// Hit-tests the same half-open device-pixel rectangles published for painting.
pub fn hit_test(snapshot: &GridViewSnapshot<'_>, phys_x: i32, phys_y: i32) -> HitTarget {
    let token = snapshot.token;
    let pane = snapshot
        .pane_clips
        .partition_point(|clip| clip.x1 <= phys_x);
    if !snapshot
        .pane_clips
        .get(pane)
        .is_some_and(|clip| clip.contains(phys_x, phys_y))
    {
        return HitTarget::Empty;
    }
    if phys_y >= snapshot.header_clip_y.0 && phys_y < snapshot.header_clip_y.1 {
        if let Some(handle) = snapshot
            .handles
            .iter()
            .find(|handle| handle.phys_rect.contains(phys_x, phys_y))
        {
            return HitTarget::ResizeHandle {
                token,
                col_id: handle.col_id,
                pin: handle.pin,
            };
        }
        if let Some(header) = snapshot
            .headers
            .iter()
            .find(|header| header.phys_rect.contains(phys_x, phys_y))
        {
            return HitTarget::Header {
                token,
                kind: header.kind,
                pin: header.pin,
                depth: header.depth,
            };
        }
    }
    if phys_y < snapshot.body_clip_y.0 || phys_y >= snapshot.body_clip_y.1 {
        return HitTarget::Empty;
    }
    if let Some(sticky) = snapshot
        .sticky
        .iter()
        .find(|sticky| phys_y >= sticky.phys_y0 && phys_y < sticky.phys_y1)
    {
        return HitTarget::StickyGroup {
            token,
            key: sticky.key,
            depth: sticky.depth,
        };
    }
    let split_start = snapshot.col_splits[pane];
    let split_end = snapshot.col_splits[pane + 1];
    let Some(cols) = snapshot.cols.get(split_start..split_end) else {
        return HitTarget::Empty;
    };
    let row = snapshot
        .rows
        .get(snapshot.rows.partition_point(|row| row.phys_y1 <= phys_y));
    let col = cols.get(cols.partition_point(|col| col.phys_x1 <= phys_x));
    if let (Some(row), Some(col)) = (row, col)
        && row.visible
        && phys_y >= row.phys_y0
        && col.visible
        && phys_x >= col.phys_x0
    {
        return HitTarget::BodyCell {
            token,
            identity_mode: snapshot.identity_mode,
            pin: col.pin,
            rank: row.rank,
            key: row.key,
            display_col: col.display_col,
            col_id: col.col_id,
        };
    }
    HitTarget::Empty
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedHit {
    pub token: FrameToken,
    pub rank: ViewRank,
    pub col_id: ColId,
    pub row_id: RowId,
    pub version: RecordVersion,
}

/// Resolves a body hit against a current short read lease. A keyless hit uses
/// source ordinals only for a flat view in source order. Transformed views must
/// supply a display key before resolving the hit.
pub fn resolve_hit(
    source: &dyn DataSource,
    hit: HitTarget,
    current_token: FrameToken,
) -> Result<Option<ResolvedHit>, PlanError> {
    let HitTarget::BodyCell {
        token,
        identity_mode,
        rank,
        col_id,
        key,
        ..
    } = hit
    else {
        return Ok(None);
    };
    if token != current_token {
        return Err(PlanError::StaleFrameToken);
    }
    let actual = source.source_id();
    if actual != token.source {
        return Err(PlanError::SourceMismatch {
            expected: token.source,
            actual,
        });
    }
    let topo_rev = source
        .topology()
        .map_or(0, crate::source::TreeTopologySource::topology_revision);
    if source.revision() != token.data_rev || topo_rev != token.topology_rev {
        return Err(PlanError::StaleFrameToken);
    }
    let row = match key {
        Some(DisplayKey::Data(occurrence)) => match source.topology() {
            Some(topology) => topology.node(occurrence).value().map(|node| node.row),
            None => Some(RowId(occurrence.0)),
        },
        None if identity_mode == RowIdentityMode::IdentityFlat && source.topology().is_none() => {
            source.row_at(rank.0).value()
        }
        Some(DisplayKey::Group(_) | DisplayKey::Gap { .. }) | None => None,
    };
    Ok(row.and_then(|row_id| {
        let version = source.record_version(row_id).value()?;
        Some(ResolvedHit {
            token,
            rank,
            col_id,
            row_id,
            version,
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column::{
        ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, WidthPolicy, compile_headers,
        solve_column_widths,
    };
    use crate::id::{FieldId, GroupId, HeaderId, OccurrenceId, RouteId, SourceId};
    use crate::source::{
        CellValue, Count, Read, SourceCapabilities, SubtreeCoverage, TreeNodeMeta,
        TreeTopologySource,
    };

    const TOKEN: FrameToken = FrameToken {
        instance_id: 0,
        source: SourceId(7),
        data_rev: 12,
        topology_rev: 0,
        view_epoch: 3,
        layout_epoch: 5,
        frame_id: 9,
    };
    const HEIGHTS: [u32; 8] = [190, 181, 1, 209, 267, 245, 307, 65];
    const OUTER: DisplayKey = DisplayKey::Group(GroupId(88));
    const INNER: DisplayKey = DisplayKey::Group(GroupId(89));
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
                    pinned_top_height_subpx: 45,
                    pinned_bottom_height_subpx: 51,
                    scroll_x: SubPx(90),
                    scroll_y: SubPx(286),
                    scale,
                    overscan_rows: 1,
                    overscan_cols: 1,
                    max_sticky_depth: 2,
                },
                pinned_resident_ranks: &[
                    ViewRank(7),
                    ViewRank(0),
                    ViewRank(7),
                    ViewRank(9),
                    ViewRank(2),
                ],
                sticky_groups: &[(INNER, 1, 190, 581), (OUTER, 0, 0, 1093)],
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
            (66, Right, (1069, 1100)),
        ] {
            if contains(x, edges) && contains(y, (0, 186)) {
                return HitTarget::ResizeHandle {
                    token,
                    col_id: ColId(id),
                    pin,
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
        for (key, depth, edges) in [(OUTER, 0, (231, 421)), (INNER, 1, (421, 526))] {
            if contains(y, edges) {
                return HitTarget::StickyGroup { token, key, depth };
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
                        let key = [OUTER, INNER].get(rank).copied();
                        return HitTarget::BodyCell {
                            token,
                            identity_mode: RowIdentityMode::Unresolved,
                            pin,
                            rank: ViewRank(rank as u64),
                            key,
                            display_col: display_col as u32,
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
        assert_eq!(view.sticky[0].key, OUTER);
        input.viewport.max_sticky_depth = 2;
        input.viewport.scroll_y = SubPx(530);
        input.sticky_groups = &[(OUTER, 0, 0, 581), (INNER, 1, 190, 581)];
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(view.sticky, []);
        input.viewport.scroll_y = SubPx(499);
        let view = project_into(&input, &mut buffers).unwrap();
        assert_eq!(
            view.sticky,
            &[StickyGroupFragment {
                key: OUTER,
                depth: 0,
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
            ViewRank(u64::MAX - 1),
            ViewRank(scroll),
            ViewRank(0),
            ViewRank(0),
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
            pinned_resident_ranks: &residents,
            sticky_groups: &[],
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
                rank: ViewRank(scroll + 31),
                key: None,
                display_col: 0,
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
            pinned_resident_ranks: &[ViewRank(0)],
            sticky_groups: &[],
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
        fn root_at(&self, index: u32) -> Read<TreeNodeMeta> {
            self.occurrence_at(index)
        }
        fn child_count(&self, _: OccurrenceId) -> Count {
            Count::Exact(0)
        }
        fn child_at(&self, _: OccurrenceId, _: u32) -> Read<TreeNodeMeta> {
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
            rank: ViewRank(rank),
            key,
            display_col: 0,
            col_id: ColId(5),
        };
        let expected = ResolvedHit {
            token: TOKEN,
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
            resolve_hit(&lease, body_hit(Some(OUTER), 0), TOKEN),
            Ok(None)
        );
        let gap = DisplayKey::Gap {
            source: TOKEN.source,
            query_epoch: 0,
            route: RouteId(1),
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
            rank: ViewRank(rank),
            key,
            display_col: 0,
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
            rank: ViewRank(0),
            key: None,
            display_col: 0,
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
            pinned_top_height_subpx: 0,
            pinned_bottom_height_subpx: 0,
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
            pinned_resident_ranks: &[],
            sticky_groups: &[],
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
