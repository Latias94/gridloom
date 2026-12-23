use super::{
    CapacityError, DirtyFlags, DisplayKey, EditCommitAdvance, Effect, FocusTarget, GestureFsm,
    HitHint, InteractionState, KeyCode, LayoutDirection, Modifiers, PAGE_SUBPX, PendingFocus,
    ReduceContext, ReduceStep, StagedEffects, TabNavigationPolicy,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Advance {
    Down,
    Up,
    NextCell,
    PrevCell,
}

#[derive(Clone, Copy)]
pub(super) enum Destination {
    Cell(u64, u32),
    Exit { forward: bool },
}

impl Advance {
    pub(super) fn destination(
        self,
        (row, col): (u64, u32),
        ctx: &ReduceContext,
        policy: TabNavigationPolicy,
    ) -> Option<Destination> {
        let last_row = ctx.row_count.checked_sub(1)?;
        let last_col = ctx.col_count.checked_sub(1)?;
        let (row, col) = (row.min(last_row), col.min(last_col));
        Some(match self {
            Self::Down => Destination::Cell((row + 1).min(last_row), col),
            Self::Up => Destination::Cell(row.saturating_sub(1), col),
            Self::NextCell if col < last_col => Destination::Cell(row, col + 1),
            Self::NextCell if row < last_row => Destination::Cell(row + 1, 0),
            Self::PrevCell if col > 0 => Destination::Cell(row, col - 1),
            Self::PrevCell if row > 0 => Destination::Cell(row - 1, last_col),
            _ if policy == TabNavigationPolicy::ExitAtBoundary => Destination::Exit {
                forward: self == Self::NextCell,
            },
            _ => Destination::Cell(row, col),
        })
    }
}

impl Destination {
    pub(super) fn stage(self, ctx: &ReduceContext, staged: &mut StagedEffects) -> DirtyFlags {
        match self {
            Self::Exit { forward } => {
                staged.push(Effect::FocusBoundaryExited { forward });
                DirtyFlags::FOCUS
            }
            Self::Cell(row, col) => {
                staged.push(Effect::EnsureCellVisible {
                    source: ctx.token.source,
                    view_epoch: ctx.token.view_epoch,
                    col_order_epoch: ctx.col_order_epoch,
                    rank: crate::ViewRank(row),
                    visual_col: col,
                });
                DirtyFlags::SELECTION | DirtyFlags::FOCUS
            }
        }
    }
}

impl InteractionState {
    fn escape(&mut self, step: &mut ReduceStep<'_>) -> Result<DirtyFlags, CapacityError> {
        if self.gesture != GestureFsm::Idle {
            return self.cancel(false, step);
        }
        if self.edit.is_some() {
            return self.cancel(true, step);
        }
        if !self.selection.has_multiple_selection() {
            return Ok(DirtyFlags::NONE);
        }
        let dirty = step.commit(&mut self.selection, DirtyFlags::SELECTION, [].into())?;
        self.selection.clear_preserving_focus();
        Ok(dirty)
    }

    pub(super) fn key_down(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        preview_order_diverged: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        match key {
            KeyCode::Escape => self.escape(step),
            KeyCode::Enter | KeyCode::Tab if self.edit.is_some() => {
                let advance = (self.edit_commit_advance == EditCommitAdvance::Spreadsheet)
                    .then_some(
                        match (key == KeyCode::Tab, modifiers.contains(Modifiers::SHIFT)) {
                            (false, false) => Advance::Down,
                            (false, true) => Advance::Up,
                            (true, false) => Advance::NextCell,
                            (true, true) => Advance::PrevCell,
                        },
                    );
                self.request_validation(advance, step)
            }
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
                self.open_edit(None, None, step)
            }
            KeyCode::Char(character)
                if !preview_order_diverged
                    && !character.is_control()
                    && !modifiers.primary()
                    && !modifiers.contains(Modifiers::ALT)
                    && self.keyboard_hit_matches_focus(step.ctx) =>
            {
                self.open_edit(Some(character), None, step)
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
        let shift = modifiers.contains(Modifiers::SHIFT);
        if !shift
            && matches!(key, KeyCode::ArrowLeft | KeyCode::ArrowRight)
            && let Some(tree) = ctx.tree_nav.filter(|tree| tree.on_tree_column)
        {
            let descend = (key == KeyCode::ArrowRight) == (ctx.direction == LayoutDirection::Ltr);
            if tree.has_children && tree.expanded != descend {
                return step.commit(
                    &mut self.selection,
                    DirtyFlags::VIEW,
                    [Effect::SetExpanded {
                        source: ctx.token.source,
                        occurrence: tree.occurrence,
                        expanded: descend,
                    }]
                    .into(),
                );
            }
            let rank = if descend {
                tree.first_child_rank.filter(|_| tree.expanded)
            } else {
                tree.parent_rank
            };
            if let Some(rank) = rank.filter(|r| r.0 < ctx.row_count) {
                return self.move_focus(
                    Destination::Cell(rank.0, col),
                    (row, col),
                    Modifiers::NONE,
                    step,
                );
            }
        }
        if key == KeyCode::Tab {
            let advance = if shift {
                Advance::PrevCell
            } else {
                Advance::NextCell
            };
            let Some(target) = advance.destination((row, col), ctx, self.tab_navigation_policy)
            else {
                return Ok(DirtyFlags::NONE);
            };
            return self.move_focus(target, (row, col), Modifiers::NONE, step);
        }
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
            KeyCode::ArrowRight => (row, (col + 1).min(last_col)),
            _ => return Ok(DirtyFlags::NONE),
        };
        self.move_focus(
            Destination::Cell(row, col),
            (start_row, start_col),
            modifiers,
            step,
        )
    }

    fn move_focus(
        &mut self,
        target: Destination,
        start: (u64, u32),
        modifiers: Modifiers,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let mut staged = StagedEffects::from([]);
        let flags = target.stage(step.ctx, &mut staged);
        let dirty = step.commit(&mut self.selection, flags, staged)?;
        self.apply_destination(target, start, modifiers, step.ctx);
        Ok(dirty)
    }

    pub(super) fn apply_destination(
        &mut self,
        target: Destination,
        (start_row, start_col): (u64, u32),
        modifiers: Modifiers,
        ctx: &ReduceContext,
    ) {
        let Destination::Cell(row, col) = target else {
            return;
        };
        let focus = match ctx.hit {
            HitHint::Cell { key, col_id, .. } if ctx.cell_position() == Some((row, col)) => {
                FocusTarget::Cell { key, col: col_id }
            }
            _ => FocusTarget::None,
        };
        self.selection.focus = focus;
        self.pending_nav_focus = (focus == FocusTarget::None).then_some(PendingFocus {
            order: ctx.visual_order(),
            row,
            col,
        });
        if modifiers.contains(Modifiers::SHIFT) {
            let order = ctx.visual_order();
            let ranges = &mut self.selection.ranges;
            if !ranges.extend(order, row, col) {
                ranges.begin(order, start_row, start_col, modifiers.primary());
                ranges.extend(order, row, col);
            }
        } else {
            self.select_cell(row, col, modifiers, ctx);
        }
    }
}
