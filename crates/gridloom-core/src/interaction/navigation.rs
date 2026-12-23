use super::{
    CapacityError, DirtyFlags, DisplayKey, Effect, FocusTarget, GestureFsm, HitHint,
    InteractionState, KeyCode, LayoutDirection, Modifiers, PAGE_SUBPX, PendingFocus, ReduceContext,
    ReduceStep,
};
impl InteractionState {
    pub(super) fn key_down(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        preview_order_diverged: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        match key {
            KeyCode::Escape => self.cancel(self.gesture == GestureFsm::Idle, step),
            KeyCode::Enter | KeyCode::Tab if self.edit.is_some() => self.request_validation(step),
            KeyCode::Undo | KeyCode::Redo => self.request_history(key == KeyCode::Undo, step),
            KeyCode::Copy | KeyCode::Paste | KeyCode::Cut
                if self.edit.is_none()
                    && self.allows_source(step.ctx.token.source)
                    && !preview_order_diverged
                    && !matches!(self.gesture, GestureFsm::ResizingCol { .. }) =>
            {
                step.commit(
                    &mut self.selection,
                    DirtyFlags::NONE,
                    [match key {
                        KeyCode::Paste => Effect::RequestClipboardPaste,
                        KeyCode::Cut => Effect::RequestClipboardCut,
                        _ => Effect::RequestClipboardCopy {
                            max_bytes: self.clipboard_max_bytes,
                        },
                    }]
                    .into(),
                )
            }
            KeyCode::SelectAll
                if !preview_order_diverged && self.allows_source(step.ctx.token.source) =>
            {
                let dirty = step.commit(&mut self.selection, DirtyFlags::SELECTION, [].into())?;
                self.selection
                    .select_all_matching(step.ctx.token.source, step.ctx.token.query_epoch);
                Ok(dirty)
            }
            KeyCode::Space if !preview_order_diverged && self.edit.is_none() => {
                self.activate_focus(step)
            }
            KeyCode::Enter
                if !preview_order_diverged
                    && matches!(step.ctx.hit, HitHint::GroupHeader { .. }) =>
            {
                self.activate_group(step)
            }
            KeyCode::Enter | KeyCode::F2
                if !preview_order_diverged && self.keyboard_hit_matches_focus(step.ctx) =>
            {
                self.open_edit(None, step)
            }
            KeyCode::Char(character)
                if !preview_order_diverged
                    && !character.is_control()
                    && !modifiers.primary()
                    && !modifiers.contains(Modifiers::ALT)
                    && self.keyboard_hit_matches_focus(step.ctx) =>
            {
                self.open_edit(Some(character), step)
            }
            KeyCode::ArrowUp
            | KeyCode::ArrowDown
            | KeyCode::ArrowLeft
            | KeyCode::ArrowRight
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Tab
                if !preview_order_diverged && self.edit.is_none() =>
            {
                self.navigate(key, modifiers, step)
            }
            _ => Ok(DirtyFlags::NONE),
        }
    }

    fn keyboard_hit_matches_focus(&self, ctx: &ReduceContext) -> bool {
        match ctx.hit {
            HitHint::Cell { key, col_id, .. } => match self.selection.focus {
                FocusTarget::None => {
                    self.has_pending_nav_focus()
                        && self.lead_cell(ctx).is_some()
                        && self.lead_cell(ctx) == ctx.cell_position()
                }
                focus => focus == FocusTarget::Cell { key, col: col_id },
            },
            _ => false,
        }
    }

    fn activate_group(&mut self, step: &mut ReduceStep<'_>) -> Result<DirtyFlags, CapacityError> {
        let HitHint::GroupHeader { group_id, rank, .. } = step.ctx.hit else {
            return Ok(DirtyFlags::NONE);
        };
        let key = DisplayKey::Group(group_id);
        let focused = match self.selection.focus {
            FocusTarget::Row(focused) | FocusTarget::Cell { key: focused, .. } => focused == key,
            FocusTarget::None => {
                self.has_pending_nav_focus()
                    && self
                        .lead_cell(step.ctx)
                        .is_some_and(|(row, _)| row == rank.0)
            }
            _ => false,
        };
        if !focused || !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::VIEW | DirtyFlags::FOCUS,
            [Effect::SetGroupExpanded {
                source: step.ctx.token.source,
                group_id,
                expanded: !step.ctx.group_expanded,
            }]
            .into(),
        )?;
        self.selection.focus = FocusTarget::Row(key);
        self.pending_nav_focus = None;
        Ok(dirty)
    }

    pub(crate) fn extend_navigation_range(
        &mut self,
        order: (u64, u64, LayoutDirection),
        row: u64,
        col: u32,
    ) -> bool {
        if !self.selection.ranges.extend(order, row, col) {
            return false;
        }
        if self.pending_nav_focus.is_some() {
            self.pending_nav_focus = Some(PendingFocus { order, row, col });
        }
        true
    }

    fn activate_focus(&mut self, step: &mut ReduceStep<'_>) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        if matches!(step.ctx.hit, HitHint::GroupHeader { .. }) {
            return self.activate_group(step);
        }
        match self.selection.focus {
            FocusTarget::Header(col) => step.commit(
                &mut self.selection,
                DirtyFlags::VIEW,
                [Effect::ToggleSort {
                    source: step.ctx.token.source,
                    col,
                    additive: false,
                }]
                .into(),
            ),
            FocusTarget::TreeChevron(occurrence) => step.commit(
                &mut self.selection,
                DirtyFlags::VIEW,
                [Effect::ToggleExpand {
                    source: step.ctx.token.source,
                    view_epoch: step.ctx.token.view_epoch,
                    occurrence,
                }]
                .into(),
            ),
            FocusTarget::Row(key) | FocusTarget::Cell { key, .. } if key.is_writable() => {
                let HitHint::Cell {
                    key: hit_key,
                    row: Some(row),
                    ..
                } = step.ctx.hit
                else {
                    return Ok(DirtyFlags::NONE);
                };
                if hit_key != key {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(&mut self.selection, DirtyFlags::SELECTION, [].into())?;
                self.selection.toggle_row_selection(
                    row,
                    step.ctx.token.source,
                    step.ctx.token.query_epoch,
                    step.ctx.hit_direct_match,
                );
                Ok(dirty)
            }
            FocusTarget::None if self.has_pending_nav_focus() => {
                let HitHint::Cell {
                    key,
                    row: Some(row),
                    col_id,
                    ..
                } = step.ctx.hit
                else {
                    return Ok(DirtyFlags::NONE);
                };
                if !key.is_writable()
                    || self.lead_cell(step.ctx).is_none()
                    || self.lead_cell(step.ctx) != step.ctx.cell_position()
                {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::SELECTION | DirtyFlags::FOCUS,
                    [].into(),
                )?;
                self.selection.focus = FocusTarget::Cell { key, col: col_id };
                self.pending_nav_focus = None;
                self.selection.toggle_row_selection(
                    row,
                    step.ctx.token.source,
                    step.ctx.token.query_epoch,
                    step.ctx.hit_direct_match,
                );
                Ok(dirty)
            }
            _ => Ok(DirtyFlags::NONE),
        }
    }

    pub(super) fn select_cell(
        &mut self,
        row: u64,
        col: u32,
        modifiers: Modifiers,
        ctx: &ReduceContext,
    ) {
        let ranges = &mut self.selection.ranges;
        if !modifiers.contains(Modifiers::SHIFT) || !ranges.extend(ctx.visual_order(), row, col) {
            ranges.begin(ctx.visual_order(), row, col, modifiers.primary());
        }
    }

    pub(crate) fn visual_lead_cell(
        &self,
        order: (u64, u64, LayoutDirection),
        row_count: u64,
        col_count: u32,
    ) -> Option<(u64, u32)> {
        if let Some(pending) = self.pending_nav_focus {
            return (pending.order == order && pending.row < row_count && pending.col < col_count)
                .then_some((pending.row, pending.col));
        }
        let ranges = &self.selection.ranges;
        let ((anchor_row, anchor_col), current) = ranges.anchor.zip(ranges.current)?;
        if (ranges.view_epoch, ranges.col_order_epoch, ranges.direction) != order
            || current.is_empty()
        {
            return None;
        }
        let row = if anchor_row == current.row_start {
            current.row_end - 1
        } else {
            current.row_start
        };
        let col = if anchor_col == current.col_start {
            current.col_end - 1
        } else {
            current.col_start
        };
        (row < row_count && col < col_count).then_some((row, col))
    }

    fn lead_cell(&self, ctx: &ReduceContext) -> Option<(u64, u32)> {
        self.visual_lead_cell(ctx.visual_order(), ctx.row_count, ctx.col_count)
    }

    pub(crate) fn navigation_start(
        &self,
        ctx: &ReduceContext,
        modifiers: Modifiers,
    ) -> Option<(u64, u32)> {
        let lead = self.lead_cell(ctx);
        if (self.has_pending_nav_focus() || modifiers.contains(Modifiers::SHIFT)) && lead.is_some()
        {
            return lead;
        }
        ctx.navigation_target
            .map(|(rank, col)| (rank.0, col))
            .filter(|&(row, col)| row < ctx.row_count && col < ctx.col_count)
            .or_else(|| ctx.cell_position())
            .or(lead)
            .or(match ctx.hit {
                HitHint::GroupHeader { rank, .. }
                    if rank.0 < ctx.row_count && ctx.col_count > 0 =>
                {
                    Some((rank.0, 0))
                }
                _ => None,
            })
    }

    fn navigate(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        if !self.allows_source(ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let Some((start_row, start_col)) = self.navigation_start(ctx, modifiers) else {
            if matches!(key, KeyCode::PageUp | KeyCode::PageDown) {
                let page = match ctx.vertical_layout.body_height() {
                    0 => PAGE_SUBPX,
                    n => n as i64,
                };
                return self.scroll_by(0, if key == KeyCode::PageUp { -page } else { page }, step);
            }
            return Ok(DirtyFlags::NONE);
        };
        let last_row = ctx.row_count - 1;
        let last_col = ctx.col_count - 1;
        let (row, col) = (start_row, start_col);
        let backwards_tab = key == KeyCode::Tab && modifiers.contains(Modifiers::SHIFT);
        let (row, col) = match key {
            KeyCode::PageUp => (
                ctx.page_target
                    .map_or_else(|| row.saturating_sub(1), |r| r.0.min(last_row)),
                col,
            ),
            KeyCode::PageDown => (
                ctx.page_target
                    .map_or_else(|| (row + 1).min(last_row), |r| r.0.min(last_row)),
                col,
            ),
            KeyCode::ArrowUp => (row.saturating_sub(1), col),
            KeyCode::ArrowDown => ((row + 1).min(last_row), col),
            KeyCode::ArrowLeft => (row, col.saturating_sub(1)),
            KeyCode::Home => (if modifiers.primary() { 0 } else { row }, 0),
            KeyCode::End => (if modifiers.primary() { last_row } else { row }, last_col),
            KeyCode::Tab if backwards_tab && col == 0 && row > 0 => (row - 1, last_col),
            KeyCode::Tab if backwards_tab => (row, col.saturating_sub(1)),
            KeyCode::Tab if col == last_col && row < last_row => (row + 1, 0),
            KeyCode::ArrowRight | KeyCode::Tab => (row, (col + 1).min(last_col)),
            _ => return Ok(DirtyFlags::NONE),
        };
        let focus = match ctx.hit {
            HitHint::Cell { key, col_id, .. } if ctx.cell_position() == Some((row, col)) => {
                FocusTarget::Cell { key, col: col_id }
            }
            _ => FocusTarget::None,
        };
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::SELECTION | DirtyFlags::FOCUS,
            [Effect::EnsureCellVisible {
                source: ctx.token.source,
                view_epoch: ctx.token.view_epoch,
                col_order_epoch: ctx.col_order_epoch,
                rank: crate::ViewRank(row),
                visual_col: col,
            }]
            .into(),
        )?;
        self.selection.focus = focus;
        self.pending_nav_focus = (focus == FocusTarget::None).then_some(PendingFocus {
            order: ctx.visual_order(),
            row,
            col,
        });
        if key != KeyCode::Tab && modifiers.contains(Modifiers::SHIFT) {
            let order = ctx.visual_order();
            let ranges = &mut self.selection.ranges;
            if !ranges.extend(order, row, col) {
                ranges.begin(order, start_row, start_col, modifiers.primary());
                ranges.extend(order, row, col);
            }
        } else {
            self.select_cell(
                row,
                col,
                if key == KeyCode::Tab {
                    Modifiers::NONE
                } else {
                    modifiers
                },
                ctx,
            );
        }
        Ok(dirty)
    }
}
