//! Slow brute-force reference oracles for verifying `RowAxis` and pixel-exact geometry/hit testing.

use gridloom_core::{GridViewSnapshot, HitTarget, RowAxis, RowIdentityMode, SubPx, VerticalBand};

/// Standard DPI scale matrix required across all visual and geometry gates.
pub const DPI_SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

/// O(N) brute-force linear reference oracle for [`RowAxis`].
#[derive(Clone, Debug)]
pub struct LinearAxisOracle {
    heights: Vec<u32>,
}

impl LinearAxisOracle {
    pub fn new(heights: Vec<u32>) -> Self {
        Self { heights }
    }

    pub fn len(&self) -> u64 {
        self.heights.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }

    pub fn total_extent(&self) -> SubPx {
        SubPx(self.heights.iter().map(|&h| u64::from(h)).sum())
    }

    pub fn min_height(&self) -> u32 {
        self.heights.iter().copied().min().unwrap_or(0)
    }

    pub fn prefix(&self, end: u64) -> Option<SubPx> {
        let end = usize::try_from(end).ok()?;
        if end > self.heights.len() {
            return None;
        }
        Some(SubPx(
            self.heights[..end].iter().map(|&h| u64::from(h)).sum(),
        ))
    }

    pub fn locate(&self, y: SubPx) -> Option<(u64, SubPx)> {
        let mut cursor = 0_u64;
        for (idx, &h) in self.heights.iter().enumerate() {
            let next = cursor + u64::from(h);
            if y.0 < next {
                return Some((idx as u64, SubPx(y.0 - cursor)));
            }
            cursor = next;
        }
        None
    }

    pub fn set_height(&mut self, index: u64, height: u32) -> i128 {
        let idx = usize::try_from(index).expect("oracle index fits usize");
        let slot = self.heights.get_mut(idx).expect("oracle index in bounds");
        let old = *slot;
        *slot = height;
        i128::from(height) - i128::from(old)
    }

    /// Asserts full parity between `axis` and this linear oracle across all rows and boundary offsets.
    pub fn assert_matches(&self, axis: &RowAxis) {
        assert_eq!(axis.len(), self.len(), "axis len mismatch");
        assert_eq!(axis.is_empty(), self.is_empty(), "axis is_empty mismatch");
        assert_eq!(
            axis.total_extent(),
            self.total_extent(),
            "axis total_extent mismatch"
        );
        assert_eq!(
            axis.min_height_subpx(),
            self.min_height(),
            "axis min_height mismatch"
        );
        let mut cursor = 0_u64;
        for (idx, &h) in self.heights.iter().enumerate() {
            let rank = idx as u64;
            assert_eq!(axis.height_at(rank), Some(h));
            assert_eq!(axis.prefix(rank), Some(SubPx(cursor)));
            // Probe leading edge, midpoint, and trailing edge of every row
            let probes = [cursor, cursor + u64::from(h) / 2, cursor + u64::from(h) - 1];
            for y in probes {
                assert_eq!(axis.locate(SubPx(y)), self.locate(SubPx(y)));
            }
            cursor += u64::from(h);
        }
        assert_eq!(axis.prefix(self.len()), Some(SubPx(cursor)));
        assert_eq!(axis.locate(SubPx(cursor)), None);
    }
}

/// Independent linear scan oracle for pixel-exact hit testing.
///
/// Scans already projected rectangles (see `geometry_reference` for independent layout).
pub fn pixel_hit_oracle(snapshot: &GridViewSnapshot<'_>, phys_x: i32, phys_y: i32) -> HitTarget {
    let token = snapshot.token;
    let Some((pane_idx, _)) = snapshot
        .pane_clips
        .iter()
        .enumerate()
        .find(|(_, clip)| clip.contains(phys_x, phys_y))
    else {
        return HitTarget::Empty;
    };

    if phys_y >= snapshot.header_clip_y.0 && phys_y < snapshot.header_clip_y.1 {
        for handle in snapshot.handles {
            if handle.phys_rect.contains(phys_x, phys_y) {
                return HitTarget::ResizeHandle {
                    token,
                    col_id: handle.col_id,
                    pin: handle.pin,
                    edge: handle.edge,
                };
            }
        }
        for header in snapshot.headers {
            if header.phys_rect.contains(phys_x, phys_y) {
                return HitTarget::Header {
                    token,
                    kind: header.kind,
                    pin: header.pin,
                    depth: header.depth,
                };
            }
        }
        return HitTarget::Empty;
    }

    let Some((band, _, rows)) = [
        (
            VerticalBand::PinnedTop,
            snapshot.pinned_top_clip_y,
            snapshot.pinned_top_rows,
        ),
        (
            VerticalBand::PinnedBottom,
            snapshot.pinned_bottom_clip_y,
            snapshot.pinned_bottom_rows,
        ),
        (VerticalBand::Body, snapshot.body_clip_y, snapshot.rows),
    ]
    .into_iter()
    .find(|(_, (start, end), _)| (*start..*end).contains(&phys_y)) else {
        return HitTarget::Empty;
    };

    for sticky in snapshot
        .sticky
        .iter()
        .filter(|_| band == VerticalBand::Body)
    {
        if phys_y >= sticky.phys_y0 && phys_y < sticky.phys_y1 {
            return HitTarget::StickyGroup {
                token,
                group_id: sticky.group_id,
                rank: sticky.rank,
                depth: sticky.depth,
            };
        }
    }

    let pane_cols =
        &snapshot.cols[snapshot.col_splits[pane_idx]..snapshot.col_splits[pane_idx + 1]];
    for row in rows {
        if !row.visible || phys_y < row.phys_y0 || phys_y >= row.phys_y1 {
            continue;
        }
        if let Some(gridloom_core::DisplayKey::Group(group_id)) = row.key {
            return HitTarget::InlineGroup {
                token,
                group_id,
                rank: row.rank,
                depth: row.group_depth,
            };
        }
        for col in pane_cols {
            if !col.visible || phys_x < col.phys_x0 || phys_x >= col.phys_x1 {
                continue;
            }
            return HitTarget::BodyCell {
                token,
                identity_mode: match (band, snapshot.identity_mode) {
                    (
                        VerticalBand::PinnedTop | VerticalBand::PinnedBottom,
                        RowIdentityMode::IdentityFlat,
                    ) => RowIdentityMode::Materialized,
                    (_, mode) => mode,
                },
                pin: col.pin,
                band,
                rank: row.rank,
                key: row.key,
                source_ordinal: row.source_ordinal,
                display_col: col.display_col,
                visual_col: col.visual_col,
                col_id: col.col_id,
            };
        }
    }
    HitTarget::Empty
}

/// Verifies watertightness (zero 1px gaps, zero overlaps, positive area) on a projected snapshot.
pub fn assert_watertight_snapshot(snapshot: &GridViewSnapshot<'_>) {
    // 1. Adjacent visible body rows with consecutive ranks must share exact physical boundaries.
    let visible_rows: Vec<_> = snapshot.rows.iter().filter(|r| r.visible).collect();
    for r in &visible_rows {
        assert!(
            r.phys_y0 < r.phys_y1,
            "visible row must have positive height"
        );
        assert!(r.phys_y0 >= snapshot.body_clip_y.0);
        assert!(r.phys_y1 <= snapshot.body_clip_y.1);
    }
    for pair in visible_rows.windows(2) {
        assert!(
            pair[0].phys_y1 <= pair[1].phys_y0,
            "overlapping visible rows: {:?} vs {:?}",
            pair[0],
            pair[1]
        );
        if pair[0].rank.0 + 1 == pair[1].rank.0 {
            assert_eq!(
                pair[0].phys_y1, pair[1].phys_y0,
                "watertight row seam broken between rank {} and {}",
                pair[0].rank.0, pair[1].rank.0
            );
        }
    }

    // 2. Adjacent visible columns inside every pane must share exact physical boundaries.
    for pane_idx in 0..3 {
        let clip = snapshot.pane_clips[pane_idx];
        let pane_cols =
            &snapshot.cols[snapshot.col_splits[pane_idx]..snapshot.col_splits[pane_idx + 1]];
        let mut visible_cols: Vec<_> = pane_cols.iter().filter(|c| c.visible).collect();
        visible_cols.sort_unstable_by_key(|col| col.visual_col);
        for c in &visible_cols {
            assert!(
                c.phys_x0 < c.phys_x1,
                "visible col must have positive width"
            );
            assert!(c.phys_x0 >= clip.x0);
            assert!(c.phys_x1 <= clip.x1);
        }
        for pair in visible_cols.windows(2) {
            assert!(
                pair[0].phys_x1 <= pair[1].phys_x0,
                "overlapping visible cols in pane {pane_idx}"
            );
            if pair[0].visual_col + 1 == pair[1].visual_col {
                assert_eq!(
                    pair[0].phys_x1, pair[1].phys_x0,
                    "watertight col seam broken in pane {pane_idx} between col {} and {}",
                    pair[0].display_col, pair[1].display_col
                );
            }
        }
    }

    // 3. Pinned pane clips must never overlap horizontally.
    assert!(snapshot.pane_clips[0].x1 <= snapshot.pane_clips[1].x0);
    assert!(snapshot.pane_clips[1].x1 <= snapshot.pane_clips[2].x0);

    // 4. Every published header, sticky, handle, and selection fragment must have positive area.
    for h in snapshot.headers {
        assert!(!h.phys_rect.is_empty(), "empty header fragment emitted");
    }
    for s in snapshot.sticky {
        assert!(s.phys_y0 < s.phys_y1, "empty sticky fragment emitted");
    }
    for r in snapshot.handles {
        assert!(!r.phys_rect.is_empty(), "empty resize handle emitted");
    }
    for sel in snapshot.selections {
        assert!(
            !sel.phys_rect.is_empty(),
            "empty selection fragment emitted"
        );
    }
}
