//! Capture-first pointer gesture FSM, drag auto-scrolling, and bounded atomic effect staging.

use crate::error::CapacityError;
use crate::id::{ColId, PointerId, SourceId};
use crate::protocol::{CursorHint, DirtyFlags, Effect, EffectQueue, HitHint, ReduceContext};
use crate::selection::SelectionModel;
use crate::units::{LayoutDirection, ResizeEdge, SUBPX_PER_PX};

const MAX_STAGED_EFFECTS: usize = 12;

/// Fixed-capacity stack staging buffer ensuring atomic effect commits without heap allocation.
pub(crate) struct StagedEffects {
    items: [Effect; MAX_STAGED_EFFECTS],
    len: usize,
}

impl<const COUNT: usize> From<[Effect; COUNT]> for StagedEffects {
    fn from(effects: [Effect; COUNT]) -> Self {
        const {
            assert!(COUNT <= MAX_STAGED_EFFECTS);
        }
        let mut items = [Effect::NeedsRedraw; MAX_STAGED_EFFECTS];
        items[..COUNT].copy_from_slice(&effects);
        Self { items, len: COUNT }
    }
}

impl StagedEffects {
    pub(crate) fn push(&mut self, effect: Effect) {
        debug_assert!(self.len < MAX_STAGED_EFFECTS, "StagedEffects overflow");
        if self.len < MAX_STAGED_EFFECTS {
            self.items[self.len] = effect;
            self.len += 1;
        }
    }

    pub(crate) fn as_slice(&self) -> &[Effect] {
        &self.items[..self.len]
    }
}

/// Atomic commit boundary for one input reduction step.
///
/// Preflights the entire effect slice into [`EffectQueue`] before touching selection epoch state.
pub(crate) struct ReduceStep<'a> {
    pub(crate) ctx: &'a ReduceContext,
    pub(crate) effects: &'a mut EffectQueue,
}

impl ReduceStep<'_> {
    /// Host-only hints must not reconcile selection epochs or schedule a redraw.
    pub(crate) fn commit_hint(&mut self, hint: Effect) -> Result<DirtyFlags, CapacityError> {
        self.effects.try_push_slice(&[hint])?;
        Ok(DirtyFlags::NONE)
    }

    pub(crate) fn commit(
        &mut self,
        selection: &mut SelectionModel,
        mut dirty: DirtyFlags,
        mut staged: StagedEffects,
    ) -> Result<DirtyFlags, CapacityError> {
        let view_epoch = self.ctx.token.view_epoch;
        let col_epoch = self.ctx.col_order_epoch;
        let rows_changed = selection.ranges.view_epoch != view_epoch;
        let cols_changed = selection.ranges.col_order_epoch != col_epoch
            || selection.ranges.direction != self.ctx.direction;
        if (rows_changed && !selection.visual_rows.is_empty())
            || (cols_changed && !selection.visual_cols.is_empty())
            || ((rows_changed || cols_changed)
                && (selection.ranges.current.is_some() || !selection.ranges.stack.is_empty()))
        {
            dirty |= DirtyFlags::SELECTION;
        }
        if !dirty.is_empty() {
            staged.push(Effect::NeedsRedraw);
        }
        self.effects.try_push_slice(staged.as_slice())?;
        selection.on_view_or_columns_changed(view_epoch, col_epoch, self.ctx.direction);
        Ok(dirty)
    }
}

/// Capture-first pointer interaction state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GestureFsm {
    #[default]
    Idle,
    PressingHeader {
        source: SourceId,
        pointer: PointerId,
        col: ColId,
        display_col: u32,
        start_x_subpx: i64,
        additive: bool,
    },
    ResizingCol {
        gesture_id: u64,
        pointer: PointerId,
        col: ColId,
        edge: ResizeEdge,
        layout_epoch: u64,
        start_x_subpx: i64,
        initial_width_subpx: u32,
        current_width_subpx: u32,
        previewed: bool,
    },
    BoxSelecting {
        press_cell: (u64, u32),
        source: SourceId,
        pointer: PointerId,
        view_epoch: u64,
        col_order_epoch: u64,
        direction: LayoutDirection,
        start_x_subpx: i64,
        start_y_subpx: i64,
        dragging: bool,
        last_x_subpx: i64,
        last_y_subpx: i64,
        auto_scroll_y_per_sec: i64,
        rem_x_subpx_ms: i64,
        rem_y_subpx_ms: i64,
        auto_scroll_x_per_sec: i64,
    },
}

impl GestureFsm {
    pub(crate) fn pointer(self) -> Option<PointerId> {
        match self {
            Self::Idle => None,
            Self::PressingHeader { pointer, .. }
            | Self::ResizingCol { pointer, .. }
            | Self::BoxSelecting { pointer, .. } => Some(pointer),
        }
    }

    pub(crate) fn stage_release(self, staged: &mut StagedEffects) {
        if let Some(pointer) = self.pointer() {
            if matches!(self, Self::BoxSelecting { auto_scroll_x_per_sec,auto_scroll_y_per_sec, .. } if auto_scroll_x_per_sec != 0 || auto_scroll_y_per_sec!=0)
            {
                staged.push(Effect::RequestTick(false));
            }
            staged.push(Effect::ReleasePointer(pointer));
            staged.push(Effect::CursorChanged(CursorHint::Default));
        }
    }

    pub(crate) fn stage_cancel(self, staged: &mut StagedEffects) -> DirtyFlags {
        let dirty = match self {
            Self::ResizingCol {
                gesture_id,
                col,
                initial_width_subpx,
                ..
            } => {
                staged.push(Effect::ColumnResizeCancel {
                    gesture_id,
                    col,
                    original_width_subpx: initial_width_subpx,
                });
                DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS
            }
            Self::BoxSelecting { .. } => DirtyFlags::SELECTION,
            Self::Idle | Self::PressingHeader { .. } => DirtyFlags::NONE,
        };
        self.stage_release(staged);
        dirty
    }

    pub(crate) fn can_extend_selection(
        selection: &SelectionModel,
        source: SourceId,
        order: (u64, u64, LayoutDirection),
        ctx: &ReduceContext,
    ) -> bool {
        source == ctx.token.source
            && selection.ranges.anchor.is_some()
            && (
                selection.ranges.view_epoch,
                selection.ranges.col_order_epoch,
                selection.ranges.direction,
            ) == order
            && order == ctx.visual_order()
    }

    /// Cancels this active gesture atomically (clearing box-selection anchor when applicable).
    pub(crate) fn cancel_gesture(
        &mut self,
        selection: &mut SelectionModel,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if *self == Self::Idle {
            return Ok(DirtyFlags::NONE);
        }
        let mut staged = StagedEffects::from([]);
        let dirty = self.stage_cancel(&mut staged);
        let dirty = step.commit(selection, dirty, staged)?;
        if matches!(*self, Self::BoxSelecting { .. }) {
            selection.ranges.anchor = None;
        }
        *self = Self::Idle;
        Ok(dirty)
    }

    /// Advances active column-resize or box-selection drag on `PointerMove`.
    pub(crate) fn handle_pointer_move(
        &mut self,
        x_subpx: i64,
        y_subpx: i64,
        preview_order_diverged: bool,
        source_allowed: bool,
        selection: &mut SelectionModel,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        match *self {
            Self::ResizingCol {
                gesture_id,
                col,
                edge,
                layout_epoch,
                start_x_subpx,
                initial_width_subpx,
                current_width_subpx,
                previewed,
                ..
            } => {
                if layout_epoch != ctx.token.layout_epoch {
                    return self.cancel_gesture(selection, step);
                }
                if !previewed && start_x_subpx.abs_diff(x_subpx) <= RESIZE_SLOP {
                    return Ok(DirtyFlags::NONE);
                }
                let width = resized_width_subpx(initial_width_subpx, edge, start_x_subpx, x_subpx);
                if width == current_width_subpx {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    selection,
                    DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS,
                    [Effect::ColumnResizePreview {
                        gesture_id,
                        col,
                        width_subpx: width,
                    }]
                    .into(),
                )?;
                if let Self::ResizingCol {
                    current_width_subpx,
                    previewed,
                    ..
                } = self
                {
                    *current_width_subpx = width;
                    *previewed = true;
                }
                Ok(dirty)
            }
            Self::BoxSelecting {
                press_cell,
                source,
                view_epoch,
                col_order_epoch,
                direction,
                start_x_subpx,
                start_y_subpx,
                dragging,
                auto_scroll_x_per_sec,
                auto_scroll_y_per_sec,
                ..
            } => {
                if !source_allowed || source != ctx.token.source {
                    return Ok(DirtyFlags::NONE);
                }
                if preview_order_diverged
                    || !Self::can_extend_selection(
                        selection,
                        source,
                        (view_epoch, col_order_epoch, direction),
                        ctx,
                    )
                {
                    return self.cancel_gesture(selection, step);
                }
                let position = ctx.drag_position();
                if !dragging
                    && start_x_subpx.abs_diff(x_subpx) <= 4 * u64::from(SUBPX_PER_PX)
                    && start_y_subpx.abs_diff(y_subpx) <= 4 * u64::from(SUBPX_PER_PX)
                    && (position.is_none() || position == Some(press_cell))
                {
                    return Ok(DirtyFlags::NONE);
                }
                let speed = auto_scroll_speed(x_subpx, y_subpx, ctx);
                let mut staged = StagedEffects::from([]);
                if (speed == (0, 0)) != ((auto_scroll_x_per_sec, auto_scroll_y_per_sec) == (0, 0)) {
                    staged.push(Effect::RequestTick(speed != (0, 0)));
                }
                let dirty = step.commit(
                    selection,
                    if position.is_some() {
                        DirtyFlags::SELECTION
                    } else {
                        DirtyFlags::NONE
                    },
                    staged,
                )?;
                if let Self::BoxSelecting {
                    dragging,
                    last_x_subpx,
                    last_y_subpx,
                    rem_x_subpx_ms,
                    rem_y_subpx_ms,
                    auto_scroll_x_per_sec,
                    auto_scroll_y_per_sec,
                    ..
                } = self
                {
                    *dragging = true;
                    if speed.0 == 0 {
                        *rem_x_subpx_ms = 0;
                    }
                    if speed.1 == 0 {
                        *rem_y_subpx_ms = 0;
                    }
                    *last_x_subpx = x_subpx;
                    *last_y_subpx = y_subpx;
                    *auto_scroll_x_per_sec = speed.0;
                    *auto_scroll_y_per_sec = speed.1;
                }
                if let Some((row, col)) = position {
                    selection.ranges.extend(ctx.visual_order(), row, col);
                }
                Ok(dirty)
            }
            Self::Idle | Self::PressingHeader { .. } => Ok(DirtyFlags::NONE),
        }
    }

    /// Commits or finalizes the active pointer gesture on primary `PointerUp`.
    pub(crate) fn handle_pointer_up(
        &mut self,
        x_subpx: i64,
        preview_order_diverged: bool,
        source_allowed: bool,
        selection: &mut SelectionModel,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let mut staged = StagedEffects::from([]);
        let mut endpoint = None;
        let dirty = match *self {
            Self::Idle => return Ok(DirtyFlags::NONE),
            Self::ResizingCol {
                gesture_id,
                col,
                edge,
                layout_epoch,
                start_x_subpx,
                initial_width_subpx,
                previewed,
                ..
            } => {
                if layout_epoch != ctx.token.layout_epoch {
                    return self.cancel_gesture(selection, step);
                }
                let final_width =
                    resized_width_subpx(initial_width_subpx, edge, start_x_subpx, x_subpx);
                if !previewed && start_x_subpx.abs_diff(x_subpx) <= RESIZE_SLOP {
                    DirtyFlags::NONE
                } else if final_width != initial_width_subpx {
                    staged.push(Effect::ColumnResizeCommit {
                        gesture_id,
                        col,
                        width_subpx: final_width,
                    });
                    DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS
                } else if previewed {
                    staged.push(Effect::ColumnResizeCancel {
                        gesture_id,
                        col,
                        original_width_subpx: initial_width_subpx,
                    });
                    DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS
                } else {
                    DirtyFlags::NONE
                }
            }
            Self::PressingHeader {
                source,
                col,
                display_col,
                start_x_subpx,
                additive,
                ..
            } => {
                if source_allowed
                    && source == ctx.token.source
                    && start_x_subpx.abs_diff(x_subpx) <= 4 * u64::from(SUBPX_PER_PX)
                    && matches!(ctx.hit, HitHint::Header { col_id, display_col: hit_col, .. } if col_id == col && hit_col == display_col)
                {
                    staged.push(Effect::ToggleSort {
                        source: ctx.token.source,
                        col,
                        additive,
                    });
                    DirtyFlags::VIEW
                } else {
                    DirtyFlags::NONE
                }
            }
            Self::BoxSelecting {
                source,
                view_epoch,
                col_order_epoch,
                direction,
                ..
            } => {
                if !source_allowed || source != ctx.token.source {
                    return Ok(DirtyFlags::NONE);
                }
                if preview_order_diverged
                    || !Self::can_extend_selection(
                        selection,
                        source,
                        (view_epoch, col_order_epoch, direction),
                        ctx,
                    )
                {
                    return self.cancel_gesture(selection, step);
                }
                endpoint = ctx.drag_position();
                DirtyFlags::SELECTION
            }
        };
        self.stage_release(&mut staged);
        let dirty = step.commit(selection, dirty, staged)?;
        *self = Self::Idle;
        if let Some((row, col)) = endpoint {
            selection.ranges.extend(ctx.visual_order(), row, col);
        }
        Ok(dirty)
    }

    /// Drives two-axis drag auto-scrolling on `AnimationTick`, revalidating the current hot zone
    /// only when auto-scrolling has already been activated by pointer movement.
    pub(crate) fn handle_animation_tick(
        &mut self,
        dt_ms: u16,
        preview_order_diverged: bool,
        source_allowed: bool,
        selection: &mut SelectionModel,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let Self::BoxSelecting {
            source,
            view_epoch,
            col_order_epoch,
            direction,
            last_x_subpx,
            last_y_subpx,
            rem_x_subpx_ms,
            rem_y_subpx_ms,
            auto_scroll_x_per_sec,
            auto_scroll_y_per_sec,
            ..
        } = *self
        else {
            return Ok(DirtyFlags::NONE);
        };
        if !source_allowed || source != step.ctx.token.source {
            return Ok(DirtyFlags::NONE);
        }
        if preview_order_diverged
            || !Self::can_extend_selection(
                selection,
                source,
                (view_epoch, col_order_epoch, direction),
                step.ctx,
            )
        {
            return self.cancel_gesture(selection, step);
        }
        if (auto_scroll_x_per_sec, auto_scroll_y_per_sec) == (0, 0) {
            return Ok(DirtyFlags::NONE);
        }
        let (vx, vy) = auto_scroll_speed(last_x_subpx, last_y_subpx, step.ctx);
        let mut staged = StagedEffects::from([]);
        let mut dirty = DirtyFlags::NONE;
        let integrate = |speed: i64, remainder: i64| {
            if speed == 0 {
                return (0, 0);
            }
            let total = i128::from(remainder) + i128::from(speed) * i128::from(dt_ms);
            let delta = (total / 1000).clamp(i128::from(i64::MIN), i128::from(i64::MAX));
            (delta as i64, (total % 1000) as i64)
        };
        let (horizontal, next_x) = integrate(vx, rem_x_subpx_ms);
        let (vertical, next_y) = integrate(vy, rem_y_subpx_ms);
        let position = if (vx, vy) == (0, 0) {
            staged.push(Effect::RequestTick(false));
            None
        } else {
            if horizontal != 0 || vertical != 0 {
                staged.push(Effect::ScrollBy {
                    dx_subpx: horizontal,
                    dy_subpx: vertical,
                });
                dirty |= DirtyFlags::GEOMETRY;
            }
            step.ctx.drag_position().filter(|&(row, col)| {
                step.ctx.hit != HitHint::Empty
                    || selection.ranges.anchor.is_some_and(|(r, c)| {
                        selection.ranges.current
                            != Some(crate::CellRange::from_corners(r, c, row, col))
                    })
            })
        };
        if position.is_some() {
            dirty |= DirtyFlags::SELECTION;
        }
        let dirty = step.commit(selection, dirty, staged)?;
        if let Self::BoxSelecting {
            auto_scroll_x_per_sec,
            auto_scroll_y_per_sec,
            rem_x_subpx_ms,
            rem_y_subpx_ms,
            ..
        } = self
        {
            *rem_x_subpx_ms = next_x;
            *rem_y_subpx_ms = next_y;
            *auto_scroll_x_per_sec = vx;
            *auto_scroll_y_per_sec = vy;
        }
        if let Some((row, col)) = position {
            selection.ranges.extend(step.ctx.visual_order(), row, col);
        }
        Ok(dirty)
    }
}

const RESIZE_SLOP: u64 = 2 * SUBPX_PER_PX as u64;

fn resized_width_subpx(
    initial_width_subpx: u32,
    edge: ResizeEdge,
    start_x_subpx: i64,
    x_subpx: i64,
) -> u32 {
    let delta = i128::from(x_subpx) - i128::from(start_x_subpx);
    let delta = if edge == ResizeEdge::Left {
        -delta
    } else {
        delta
    };
    (i128::from(initial_width_subpx) + delta).clamp(1, i128::from(u32::MAX)) as u32
}

fn auto_scroll_speed(x: i64, y: i64, ctx: &ReduceContext) -> (i64, i64) {
    let config = ctx.drag_scroll_config;
    let speed = config.max_speed_subpx_per_sec.max(0);
    let edge_speed = |pos: i64, start: i64, end: i64| {
        if speed == 0 || config.edge_zone_subpx <= 0 || start >= end {
            return 0;
        }
        if pos < start {
            return -speed;
        }
        if pos >= end {
            return speed;
        }
        let zone = ((start.abs_diff(end) / 4) as i64).min(config.edge_zone_subpx);
        let (sign, penetration) = if pos < start + zone {
            (-1, start + zone - pos)
        } else if pos >= end - zone {
            (1, pos - (end - zone) + 1)
        } else {
            return 0;
        };
        // Positive penetration implies a nonzero zone, even for tiny panes.
        let min = (i128::from(speed) * 15 / 100).max(1);
        let ramp = (i128::from(speed) - min) * i128::from(penetration) / i128::from(zone);
        sign * (min + ramp) as i64
    };
    let x = edge_speed(x, ctx.center_x0_subpx, ctx.center_x1_subpx);
    let (top, bottom) = ctx.vertical_layout.clip(crate::VerticalBand::Body);
    let start = i64::from(top).saturating_add(ctx.sticky_inset_subpx.max(0));
    let y = edge_speed(y, start, i64::from(bottom));
    (
        if ctx.direction == LayoutDirection::Rtl {
            -x
        } else {
            x
        },
        y,
    )
}
