use super::{AnchorViewport, GridEngine};
use crate::{
    AnchorMode, ColId, DataSource, GridError, HorizontalAnchorMode, PinnedRowSpec, PlanError,
    RowAxis, SubPx, VerticalBand, ViewRank, Viewport,
};

impl GridEngine {
    pub(super) fn drag_edge(
        &self,
        input: &crate::Input<'_>,
        inset: i64,
    ) -> Option<(ViewRank, u32)> {
        let (x, y) = match *input {
            crate::Input::PointerMove {
                x_subpx, y_subpx, ..
            }
            | crate::Input::PointerUp {
                x_subpx, y_subpx, ..
            } => (x_subpx, y_subpx),
            crate::Input::AnimationTick { .. } => {
                let crate::GestureFsm::BoxSelecting {
                    last_x_subpx,
                    last_y_subpx,
                    ..
                } = self.interaction.gesture
                else {
                    return None;
                };
                (last_x_subpx, last_y_subpx)
            }
            _ => return None,
        };
        let (top, bottom) = self.view.vertical.clip(VerticalBand::Body);
        let start = i64::from(top).saturating_add(inset);
        // Empty hits inside the unobscured viewport are authoritative.
        if (0..i64::from(self.viewport().width_subpx)).contains(&x)
            && (start..i64::from(bottom)).contains(&y)
        {
            return None;
        }
        if start >= i64::from(bottom) {
            return None;
        }
        let y = y.clamp(start, i64::from(bottom) - 1) - i64::from(top);
        let vp = self.viewport();
        let axis = self.row_axis();
        let offset = vp
            .scroll_y
            .0
            .saturating_add(y as u64)
            .min(axis.total_extent().0.checked_sub(1)?);
        let (body, _) = axis.locate(SubPx(offset))?;
        Some((
            self.prepared()?.body_to_visual(ViewRank(body))?,
            self.solved_columns().drag_column(vp, x)?,
        ))
    }

    /// Updates viewport parameters, re-solving column widths if the width changed.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), GridError> {
        self.update_viewport(viewport, None)
    }

    /// Validates the lease before changing geometry, including on a no-op update.
    pub fn set_viewport_with_source(
        &mut self,
        source: &dyn DataSource,
        viewport: Viewport,
    ) -> Result<(), GridError> {
        self.validate_scroll_source(source)?;
        self.update_viewport(viewport, Some(source))
    }

    fn update_viewport(
        &mut self,
        viewport: Viewport,
        source: Option<&dyn DataSource>,
    ) -> Result<(), GridError> {
        if viewport == self.view.viewport {
            if source.is_some() {
                self.capture_anchor(source);
            }
            return Ok(());
        }
        let explicit_scroll_x = viewport.scroll_x != self.view.viewport.scroll_x;
        let explicit_scroll_y = viewport.scroll_y != self.view.viewport.scroll_y;
        // Scroll, DPI and vertical geometry cannot change the solved columns or
        // cancel a preview. Keep this per-frame path allocation-free.
        if viewport.width_subpx == self.view.viewport.width_subpx
            && viewport.direction == self.view.viewport.direction
        {
            self.view.update_viewport(viewport)?;
            self.view.vertical = self
                .view
                .vertical_layout(viewport.height_subpx, self.dataset.pinned_extents());
            self.clamp_scroll();
            self.frame_id = self.frame_id.saturating_add(1);
        } else {
            let mut next = self.view.clone();
            let mutation = next.update_viewport(viewport)?;
            self.commit_layout(
                next,
                mutation,
                super::LayoutOptions {
                    source,
                    explicit_y: explicit_scroll_y,
                    ..super::LayoutOptions::default()
                },
            )?;
        }
        if explicit_scroll_y || explicit_scroll_x {
            self.cancel_saved_scroll();
        }
        if explicit_scroll_y {
            self.dataset.clear_pending_height_anchor();
        }
        self.capture_anchor(source);
        Ok(())
    }

    fn validate_scroll_source(&self, source: &dyn DataSource) -> Result<(), PlanError> {
        self.prepared()
            .ok_or(PlanError::DirtyView)?
            .validate_lease(source)
    }

    fn capture_anchor(&mut self, source: Option<&dyn DataSource>) {
        self.dataset.capture_scroll_anchor(
            self.anchor_viewport(),
            self.view.viewport.scroll_y,
            source,
        );
    }

    /// Resolve the current anchor to a durable identity while the prepared lease is valid.
    pub fn capture_scroll_anchor_with_source(
        &mut self,
        source: &dyn DataSource,
    ) -> Result<(), PlanError> {
        self.validate_scroll_source(source)?;
        self.capture_anchor(Some(source));
        Ok(())
    }

    fn apply_scroll(
        &mut self,
        x: SubPx,
        y: SubPx,
        mode: Option<AnchorMode>,
        source: Option<&dyn DataSource>,
    ) {
        self.cancel_saved_scroll();
        let previous = self.view.viewport;
        if let Some(mode) = mode {
            self.anchor_mode = mode;
        }
        self.view.viewport.scroll_x = x;
        self.view.viewport.scroll_y = y;
        self.clamp_scroll();
        if mode.is_some() || self.view.viewport.scroll_y != previous.scroll_y {
            self.dataset.clear_pending_height_anchor();
        }
        let changed = previous != self.view.viewport;
        if changed {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        if changed || mode.is_some() || source.is_some() {
            self.capture_anchor(source);
        }
    }

    fn scroll_delta(&mut self, dx: i64, dy: i64, source: Option<&dyn DataSource>) {
        let vp = self.view.viewport;
        self.apply_scroll(
            SubPx(vp.scroll_x.0.saturating_add_signed(dx)),
            SubPx(vp.scroll_y.0.saturating_add_signed(dy)),
            None,
            source,
        );
    }

    /// Scroll by signed deltas, clamping to content bounds.
    pub fn scroll_by(&mut self, horizontal_subpx: i64, vertical_subpx: i64) {
        self.scroll_delta(horizontal_subpx, vertical_subpx, None);
    }

    pub fn scroll_by_with_source(
        &mut self,
        source: &dyn DataSource,
        horizontal_subpx: i64,
        vertical_subpx: i64,
    ) -> Result<(), PlanError> {
        self.validate_scroll_source(source)?;
        self.scroll_delta(horizontal_subpx, vertical_subpx, Some(source));
        Ok(())
    }

    /// Jump to an explicit position under the given anchoring policy.
    pub fn scroll_to(&mut self, scroll_x: SubPx, scroll_y: SubPx, mode: AnchorMode) {
        self.apply_scroll(scroll_x, scroll_y, Some(mode), None);
    }

    pub fn scroll_to_with_source(
        &mut self,
        source: &dyn DataSource,
        scroll_x: SubPx,
        scroll_y: SubPx,
        mode: AnchorMode,
    ) -> Result<(), PlanError> {
        self.validate_scroll_source(source)?;
        self.apply_scroll(scroll_x, scroll_y, Some(mode), Some(source));
        Ok(())
    }

    fn navigation_viewport(&self, height: u32, max_sticky_depth: u8) -> AnchorViewport {
        AnchorViewport {
            body_height: self
                .view
                .vertical_layout(height, self.dataset.pinned_extents())
                .body_height(),
            max_sticky_depth,
        }
    }

    /// Align a visual body row point below sticky ancestors. Height includes headers
    /// and pinned bands. Intra-row offsets are capped at the last subpixel.
    pub fn scroll_offset_for_rank(
        &self,
        rank: ViewRank,
        intra: SubPx,
        viewport_height_subpx: u32,
        max_sticky_depth: u8,
    ) -> Option<SubPx> {
        let view = self.prepared()?;
        self.navigation_viewport(viewport_height_subpx, max_sticky_depth)
            .offset_for_rank(view, self.row_axis(), view.visual_to_body(rank)?, intra)
    }

    /// Minimal scroll to show the entire row, counting a fully visible sticky copy.
    /// Oversized rows align at the leading edge. Height includes headers and pins.
    pub fn reveal_row_scroll_offset(
        &self,
        rank: ViewRank,
        current_scroll_y: SubPx,
        viewport_height_subpx: u32,
        max_sticky_depth: u8,
    ) -> Option<SubPx> {
        let view = self.prepared()?;
        self.navigation_viewport(viewport_height_subpx, max_sticky_depth)
            .reveal_rank(
                view,
                self.row_axis(),
                view.visual_to_body(rank)?,
                current_scroll_y,
            )
    }

    /// Minimal center-pane scroll in logical leading-edge coordinates (also in RTL).
    pub fn reveal_column_scroll_offset(
        &self,
        col_id: ColId,
        current_scroll_x: SubPx,
        viewport_width_subpx: u32,
    ) -> Option<SubPx> {
        self.view
            .reveal_column_scroll_offset(col_id, current_scroll_x, viewport_width_subpx)
    }

    /// Move by a body page measured from the row's leading edge. A nonzero page
    /// advances at least one row when possible, even for very tall rows.
    pub fn page_row(
        &self,
        from_rank: ViewRank,
        viewport_body_subpx: u64,
        forward: bool,
    ) -> Option<ViewRank> {
        let view = self.prepared()?;
        let rank = view.visual_to_body(from_rank)?.0;
        let axis = self.row_axis();
        let start = axis.prefix(rank)?.0;
        let y = if forward {
            start.saturating_add(viewport_body_subpx)
        } else {
            start.saturating_sub(viewport_body_subpx)
        };
        let last = axis.len() - 1;
        let target = axis.locate(SubPx(y)).map_or(last, |(row, _)| row);
        let target = if forward && viewport_body_subpx > 0 {
            target.max(rank + 1).min(last)
        } else {
            target
        };
        view.body_to_visual(ViewRank(target))
    }

    fn jump_to_row(
        &mut self,
        source: Option<&dyn DataSource>,
        rank: ViewRank,
        intra: SubPx,
    ) -> bool {
        let vp = self.view.viewport;
        let Some(y) = self.scroll_offset_for_rank(rank, intra, vp.height_subpx, vp.sticky_depth())
        else {
            return false;
        };
        self.apply_scroll(vp.scroll_x, y, Some(AnchorMode::Anchor), source);
        true
    }

    /// Switch to identity anchoring and align a body row. Returns false for non-body ranks.
    pub fn scroll_to_row(&mut self, rank: ViewRank, intra: SubPx) -> bool {
        self.jump_to_row(None, rank, intra)
    }

    pub fn scroll_to_row_with_source(
        &mut self,
        source: &dyn DataSource,
        rank: ViewRank,
        intra: SubPx,
    ) -> Result<bool, PlanError> {
        self.validate_scroll_source(source)?;
        Ok(self.jump_to_row(Some(source), rank, intra))
    }

    pub fn horizontal_anchor_mode(&self) -> HorizontalAnchorMode {
        self.view.horizontal_anchor_mode
    }

    pub fn set_horizontal_anchor_mode(&mut self, mode: HorizontalAnchorMode) {
        self.view.horizontal_anchor_mode = mode;
    }

    #[must_use]
    pub fn with_horizontal_anchor_mode(mut self, mode: HorizontalAnchorMode) -> Self {
        self.set_horizontal_anchor_mode(mode);
        self
    }

    /// Configured pins, including changes awaiting the next successful prepare.
    pub fn pinned_row_specs(&self, band: VerticalBand) -> &[PinnedRowSpec] {
        self.pins.specs(band)
    }

    /// Committed row geometry. Headers have no row axis.
    pub fn row_axis_for_band(&self, band: VerticalBand) -> Option<&RowAxis> {
        match band {
            VerticalBand::Header => None,
            VerticalBand::PinnedTop => self.dataset.pinned_axes()[0],
            VerticalBand::Body => Some(self.row_axis()),
            VerticalBand::PinnedBottom => self.dataset.pinned_axes()[1],
        }
    }

    pub fn row_height_at(&self, rank: ViewRank) -> Option<u32> {
        let view = self.prepared()?;
        let band = view.row_band(rank)?;
        let start = match band {
            VerticalBand::Header => return None,
            VerticalBand::PinnedTop => 0,
            VerticalBand::Body => view.body_start(),
            VerticalBand::PinnedBottom => view.body_start() + view.body_count(),
        };
        self.row_axis_for_band(band)?.height_at(rank.0 - start)
    }
}

impl GridEngine {
    pub(super) fn ensure_cell_visible(&mut self, rank: ViewRank, visual_col: u32) -> bool {
        let vp = self.viewport();
        let cols = self.solved_columns();
        if self.prepared().is_none_or(|v| rank.0 >= v.row_count()) {
            return false;
        }
        let Some(index) = cols.visual_to_display(visual_col as usize, vp.direction) else {
            return false;
        };
        let x = self
            .reveal_column_scroll_offset(cols.cols[index].col_id, vp.scroll_x, vp.width_subpx)
            .unwrap_or(vp.scroll_x);
        let y = self
            .reveal_row_scroll_offset(rank, vp.scroll_y, vp.height_subpx, vp.sticky_depth())
            .unwrap_or(vp.scroll_y);
        if (x, y) == (vp.scroll_x, vp.scroll_y) {
            return false;
        }
        self.apply_scroll(x, y, None, None);
        true
    }
}
