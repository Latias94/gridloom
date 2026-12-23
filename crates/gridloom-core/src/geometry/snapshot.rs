use super::{
    ColBand, DisplayKey, GridViewSnapshot, HeaderKind, LayoutDirection, PinZone, RowBand,
    StickyGroupFragment, SubPx,
};
use core::slice;

/// A pane-split header in logical subpixels. Columns use display indices.
/// Placeholders reserve the lower levels of a spanning leaf and have zero row span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogicalHeaderCell {
    pub kind: HeaderKind,
    pub pin: PinZone,
    pub depth: u16,
    pub col_start: u32,
    pub col_end: u32,
    pub row_span: u16,
    pub local_x0: i64,
    pub local_x1: i64,
    pub clip_x0: i64,
    pub clip_x1: i64,
    pub sticky_label_x_subpx: i64,
    /// Whether the horizontal span intersects its pane, independent of header height.
    pub visible: bool,
}

/// Sorted merge of projected body rows and their sticky replacements.
#[derive(Clone, Debug)]
pub struct DisplayRowsIter<'a> {
    rows: &'a [RowBand],
    sticky: &'a [StickyGroupFragment],
}

impl Iterator for DisplayRowsIter<'_> {
    type Item = (RowBand, bool);
    fn next(&mut self) -> Option<Self::Item> {
        let row = self.rows.first();
        if let Some((s, rest)) = self.sticky.split_first()
            && row.is_none_or(|r| s.rank <= r.rank)
        {
            self.sticky = rest;
            let replaced = row.filter(|r| r.rank == s.rank);
            if replaced.is_some() {
                self.rows = &self.rows[1..];
            }
            return Some((
                RowBand {
                    rank: s.rank,
                    key: Some(DisplayKey::Group(s.group_id)),
                    group_depth: s.depth,
                    source_ordinal: None,
                    local_y0: s.local_y0,
                    local_y1: s.local_y1,
                    clip_y0: s.clip_y0,
                    clip_y1: s.clip_y1,
                    phys_y0: s.phys_y0,
                    phys_y1: s.phys_y1,
                    visible: true,
                    pinned_resident: replaced.is_some_and(|r| r.pinned_resident),
                },
                true,
            ));
        }
        let (band, rest) = self.rows.split_first()?;
        self.rows = rest;
        Some((*band, false))
    }
}

/// Physical left-to-right traversal, including overscan columns.
#[derive(Clone, Debug)]
pub struct VisualColsIter<'a> {
    left: slice::Iter<'a, ColBand>,
    center: slice::Iter<'a, ColBand>,
    right: slice::Iter<'a, ColBand>,
    rtl: bool,
}
impl<'a> Iterator for VisualColsIter<'a> {
    type Item = &'a ColBand;
    fn next(&mut self) -> Option<Self::Item> {
        self.left
            .next()
            .or_else(|| {
                if self.rtl {
                    self.center.next_back()
                } else {
                    self.center.next()
                }
            })
            .or_else(|| self.right.next())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.left.len() + self.center.len() + self.right.len();
        (n, Some(n))
    }
}
impl ExactSizeIterator for VisualColsIter<'_> {}
impl DoubleEndedIterator for VisualColsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.right
            .next_back()
            .or_else(|| {
                if self.rtl {
                    self.center.next()
                } else {
                    self.center.next_back()
                }
            })
            .or_else(|| self.left.next_back())
    }
}

impl GridViewSnapshot<'_> {
    /// Body rows in rank order, with each sticky row emitted exactly once.
    pub fn display_rows(&self) -> DisplayRowsIter<'_> {
        DisplayRowsIter {
            rows: self.rows,
            sticky: self.sticky,
        }
    }

    pub fn center_clip_subpx(&self) -> (i64, i64) {
        self.pane_clips_subpx[1]
    }

    pub fn unoccluded_body_clip_y(&self) -> (i32, i32) {
        let (start, end) = self.body_clip_y;
        (start.saturating_add(self.phys_sticky_inset).min(end), end)
    }

    pub fn columns_in_pane(&self, pin: PinZone) -> &[ColBand] {
        let i = pin as usize;
        &self.cols[self.col_splits[i]..self.col_splits[i + 1]]
    }

    pub fn columns_in_visual_order(&self) -> VisualColsIter<'_> {
        VisualColsIter {
            left: self.columns_in_pane(PinZone::Left).iter(),
            center: self.columns_in_pane(PinZone::Center).iter(),
            right: self.columns_in_pane(PinZone::Right).iter(),
            rtl: self.direction == LayoutDirection::Rtl,
        }
    }

    /// Finds a global visual index among the projected columns, including overscan.
    pub fn column_by_visual_index(&self, visual_col: u32) -> Option<&ColBand> {
        [PinZone::Left, PinZone::Center, PinZone::Right]
            .into_iter()
            .find_map(|pin| {
                let cols = self.columns_in_pane(pin);
                let offset = cols.first()?.visual_col.abs_diff(visual_col);
                cols.get(offset as usize)
                    .filter(|c| c.visual_col == visual_col)
            })
    }

    /// Maps a viewport-local point to the logical column axis and scrolling body axis.
    /// A point under a sticky layer maps to the first exposed subpixel. In RTL the
    /// rightmost center subpixel maps to the first subpixel of the scroll window.
    pub fn content_point_subpx(&self, local_x: i64, local_y: i64) -> (SubPx, SubPx) {
        let (left, right) = self.center_clip_subpx();
        let width = self.pane_clips_subpx[2].1;
        let x = local_x.clamp(0, width);
        let left_w = self.pane_clips_subpx[0].1.max(0) as u64;
        let right_w = (width - self.pane_clips_subpx[2].0).max(0) as u64;
        let center_w = self
            .content_size
            .0
            .0
            .saturating_sub(left_w)
            .saturating_sub(right_w);
        let center_end = left_w.saturating_add(center_w);
        let global_x = if x < left {
            x as u64
        } else if x >= right {
            center_end.saturating_add(((x - right) as u64).min(right_w))
        } else {
            let offset = if self.direction == LayoutDirection::Rtl {
                right - 1 - x
            } else {
                x - left
            };
            self.scroll
                .0
                .0
                .saturating_add((left + offset) as u64)
                .min(center_end)
        };
        let (top, bottom) = self.body_clip_y_subpx;
        let y = local_y.clamp(top + self.sticky_inset_subpx, bottom) - top;
        (
            SubPx(global_x).min(self.content_size.0),
            SubPx(self.scroll.1.0.saturating_add(y as u64)).min(self.content_size.1),
        )
    }
}
