//! Clock-free input reduction, pointer gestures, and bounded effects.

mod editing;
mod navigation;
use alloc::string::String;
use alloc::{vec, vec::Vec};
use editing::WriteSettlementLog;

use crate::edit::{
    CellPatch, CommittedPatch, EditPhase, EditSession, HistoryConflict, HistoryDirection,
    HistoryOwner, HistoryRecordOutcome, InFlightWrite, InFlightWriteTable, SettlementOutcome,
    UndoStack, ValidatedPatchBatch, VersionScope, WriteOriginKind, WriteOutcome, WriteSettlement,
};
use crate::error::{CapacityError, GridError};
use crate::gesture::{ReduceStep, StagedEffects};
use crate::id::{
    ColId, DisplayKey, EditSessionId, PointerId, RequestId, SourceId, TxId, VisualOrigin,
    WriteTarget,
};
use crate::selection::{FocusTarget, SelectionModel};
use crate::source::OwnedValue;
use crate::units::{LayoutDirection, SUBPX_PER_PX};

pub use crate::gesture::GestureFsm;
pub use crate::protocol::{
    CursorHint, DirtyFlags, Effect, EffectQueue, HitHint, Input, KeyCode, Modifiers, PointerButton,
    ReduceContext, WheelUnit,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingFocus {
    order: (u64, u64, LayoutDirection),
    row: u64,
    col: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceBinding {
    Standalone,
    UnboundEngine,
    Bound {
        source: SourceId,
        version_scope: Option<VersionScope>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct InteractionState {
    pub selection: SelectionModel,
    pub gesture: GestureFsm,
    pub edit: Option<EditSession>,
    pub in_flight: InFlightWriteTable,
    history_owner: HistoryOwner,
    source_binding: SourceBinding,
    explicit_version_scope: Option<VersionScope>,
    pending_nav_focus: Option<PendingFocus>,
    settlements: WriteSettlementLog,
    undo: Option<UndoStack>,
    last_history_conflict: Option<HistoryConflict>,
    next_session_id: u64,
    next_tx_id: u64,
    next_req_id: u64,
    next_resize_id: u64,
    pub clipboard_max_bytes: usize,
}

impl Default for InteractionState {
    fn default() -> Self {
        Self::new(HistoryOwner::Host, 8 * 1024 * 1024)
    }
}

impl InteractionState {
    pub fn new(history_owner: HistoryOwner, clipboard_max_bytes: usize) -> Self {
        Self::new_with_binding(
            history_owner,
            clipboard_max_bytes,
            SourceBinding::Standalone,
        )
    }

    pub(crate) fn new_for_engine(history_owner: HistoryOwner, clipboard_max_bytes: usize) -> Self {
        Self::new_with_binding(
            history_owner,
            clipboard_max_bytes,
            SourceBinding::UnboundEngine,
        )
    }

    fn new_with_binding(
        history_owner: HistoryOwner,
        clipboard_max_bytes: usize,
        source_binding: SourceBinding,
    ) -> Self {
        Self {
            selection: SelectionModel::default(),
            gesture: GestureFsm::Idle,
            edit: None,
            in_flight: InFlightWriteTable::default(),
            history_owner,
            source_binding,
            explicit_version_scope: None,
            pending_nav_focus: None,
            settlements: WriteSettlementLog::default(),
            undo: match history_owner {
                HistoryOwner::Grid(budget) => Some(UndoStack::new(budget)),
                HistoryOwner::Host | HistoryOwner::Disabled => None,
            },
            last_history_conflict: None,
            next_session_id: 1,
            next_tx_id: 1,
            next_req_id: 1,
            next_resize_id: 1,
            clipboard_max_bytes,
        }
    }

    pub const fn history_owner(&self) -> HistoryOwner {
        self.history_owner
    }

    const fn bound_version_scope(&self) -> Option<VersionScope> {
        match self.source_binding {
            SourceBinding::Bound { version_scope, .. } => version_scope,
            SourceBinding::Standalone | SourceBinding::UnboundEngine => None,
        }
    }

    const fn allows_source(&self, source: SourceId) -> bool {
        match self.source_binding {
            SourceBinding::Standalone => true,
            SourceBinding::UnboundEngine => false,
            SourceBinding::Bound { source: bound, .. } => bound.0 == source.0,
        }
    }

    pub const fn version_scope(&self) -> Option<VersionScope> {
        match self.bound_version_scope() {
            Some(scope) => Some(scope),
            None => self.explicit_version_scope,
        }
    }

    /// Configures an explicit fallback [`VersionScope`] for write receipt validation when
    /// `history_owner` is [`HistoryOwner::Host`] or [`HistoryOwner::Disabled`] and the active
    /// [`DataSource`](crate::source::DataSource) does not declare `version_scope()`.
    ///
    /// Preserved across same-source `prepare()` refreshes; an authoritative scope declared by
    /// the data source always takes precedence over this fallback.
    pub fn set_version_scope(&mut self, scope: Option<VersionScope>) {
        self.explicit_version_scope = scope;
    }

    /// Returns the effective [`VersionScope`] applied to newly submitted writes.
    pub const fn effective_version_scope(&self) -> VersionScope {
        match self.history_owner {
            HistoryOwner::Grid(budget) => budget.version_scope,
            HistoryOwner::Host | HistoryOwner::Disabled => match self.bound_version_scope() {
                Some(scope) => scope,
                None => match self.explicit_version_scope {
                    Some(scope) => scope,
                    None => VersionScope::Field,
                },
            },
        }
    }

    pub(crate) fn bind_source(&mut self, source: SourceId, version_scope: Option<VersionScope>) {
        self.source_binding = SourceBinding::Bound {
            source,
            version_scope,
        };
    }

    pub(crate) const fn next_resize_id(&self) -> u64 {
        self.next_resize_id
    }

    pub(crate) fn advance_resize_id_past(&mut self, gesture_id: u64) {
        if gesture_id != 0 {
            self.next_resize_id = self.next_resize_id.max(gesture_id.saturating_add(1));
        }
    }

    pub(crate) fn sync_resize_gesture_after_unrelated_commit(
        &mut self,
        committed_col: ColId,
        new_layout_epoch: u64,
        active_col_committed_width: Option<u32>,
    ) {
        if let GestureFsm::ResizingCol {
            col,
            layout_epoch,
            initial_width_subpx,
            current_width_subpx,
            previewed,
            ..
        } = &mut self.gesture
            && *col != committed_col
            && let Some(width) = active_col_committed_width
        {
            *layout_epoch = new_layout_epoch;
            if !*previewed {
                *initial_width_subpx = width;
                *current_width_subpx = width;
            }
        }
    }

    pub(crate) const fn has_pending_nav_focus(&self) -> bool {
        self.pending_nav_focus.is_some()
    }

    pub(crate) fn clear_pending_nav_focus(&mut self) {
        self.pending_nav_focus = None;
    }

    /// Preflights effect queue capacity required by [`Self::on_source_changed`] without mutating state.
    pub fn required_source_change_effects(&self) -> usize {
        let mut staged = StagedEffects::from([]);
        let _ = self.gesture.stage_cancel(&mut staged);
        if self.edit.is_some() {
            staged.push(Effect::NeedsRedraw);
        }
        staged.push(Effect::NeedsRedraw);
        staged.as_slice().len()
    }

    /// Reset dataset-scoped state before switching sources, without reusing asynchronous IDs.
    pub fn on_source_changed(
        &mut self,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        let mut staged = StagedEffects::from([]);
        let dirty = self.gesture.stage_cancel(&mut staged)
            | DirtyFlags::SELECTION
            | DirtyFlags::FOCUS
            | DirtyFlags::EDIT
            | DirtyFlags::HISTORY
            | DirtyFlags::VIEW;
        if let Some(edit) = &self.edit {
            staged.push(Effect::CloseEditOverlay {
                session_id: edit.session_id,
            });
        }
        staged.push(Effect::NeedsRedraw);
        effects.try_push_slice(staged.as_slice())?;
        self.selection.on_source_changed();
        self.gesture = GestureFsm::Idle;
        self.edit = None;
        self.in_flight = InFlightWriteTable::default();
        self.settlements = WriteSettlementLog::default();
        self.last_history_conflict = None;
        if matches!(self.source_binding, SourceBinding::Bound { .. }) {
            self.source_binding = SourceBinding::UnboundEngine;
        }
        self.pending_nav_focus = None;
        if let Some(undo) = &mut self.undo {
            undo.clear();
        }
        Ok(dirty)
    }

    /// Stage the complete effect batch before committing any reducer state.
    /// Rejects any non-empty [`HitHint`] whose originating [`FrameToken`](crate::id::FrameToken) does not match `ctx.token`.
    pub fn reduce(
        &mut self,
        input: Input<'_>,
        ctx: &ReduceContext,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        if self.ignores_editor_input(&input) {
            return Ok(DirtyFlags::NONE);
        }
        self.reduce_with_layout_guard(input, ctx, effects, false)
    }

    pub(crate) fn reduce_with_layout_guard(
        &mut self,
        input: Input<'_>,
        ctx: &ReduceContext,
        effects: &mut EffectQueue,
        preview_order_diverged: bool,
    ) -> Result<DirtyFlags, CapacityError> {
        let captured = self.gesture.pointer();
        if let (Some(captured), Some(pointer)) = (captured, input.pointer())
            && captured != pointer
        {
            return Ok(DirtyFlags::NONE);
        }
        let stale_hit = ctx.hit.token().is_some_and(|token| token != ctx.token);
        if stale_hit && matches!(input, Input::PointerDown { .. }) {
            return Ok(DirtyFlags::NONE);
        }
        let sanitized_ctx = if stale_hit {
            ReduceContext {
                hit: HitHint::Empty,
                ..*ctx
            }
        } else {
            *ctx
        };
        let mut step = ReduceStep {
            ctx: &sanitized_ctx,
            effects,
        };
        match input {
            Input::PointerDown {
                pointer,
                x_subpx,
                y_subpx,
                click_count,
                modifiers,
                button: PointerButton::Primary,
                ..
            } if captured.is_none() => self.pointer_down(
                pointer,
                (x_subpx, y_subpx),
                click_count,
                modifiers,
                preview_order_diverged,
                &mut step,
            ),
            Input::PointerMove {
                x_subpx, y_subpx, ..
            } => {
                let source_allowed = self.allows_source(step.ctx.token.source);
                self.gesture.handle_pointer_move(
                    x_subpx,
                    y_subpx,
                    preview_order_diverged,
                    source_allowed,
                    &mut self.selection,
                    &mut step,
                )
            }
            Input::PointerUp {
                button: PointerButton::Primary,
                x_subpx,
                ..
            } => {
                let source_allowed = self.allows_source(step.ctx.token.source);
                self.gesture.handle_pointer_up(
                    x_subpx,
                    preview_order_diverged,
                    source_allowed,
                    &mut self.selection,
                    &mut step,
                )
            }
            Input::PointerCancel { .. } => self.cancel(false, &mut step),
            Input::FocusLost => self.cancel(true, &mut step),
            Input::Wheel {
                dx_subpx,
                dy_subpx,
                unit,
                ..
            } => {
                let scale = match unit {
                    WheelUnit::SubPx => 1,
                    WheelUnit::Lines => LINE_SUBPX,
                    WheelUnit::Pages => PAGE_SUBPX,
                };
                self.scroll_by(
                    dx_subpx.saturating_mul(scale),
                    dy_subpx.saturating_mul(scale),
                    &mut step,
                )
            }
            Input::KeyDown {
                key,
                modifiers,
                ime_composing,
            } => {
                if ime_composing || self.edit.as_ref().is_some_and(EditSession::is_composing) {
                    Ok(DirtyFlags::NONE)
                } else {
                    self.key_down(key, modifiers, preview_order_diverged, &mut step)
                }
            }
            Input::TextInput {
                text,
                ime_composing,
                ..
            } => self.edit_draft(
                Some(OwnedValue::Text(text.into())),
                ime_composing,
                &mut step,
            ),
            Input::SetDraftValue {
                value,
                ime_composing,
                ..
            } => self.edit_draft(Some(value), ime_composing, &mut step),
            Input::ImeComposition { active, .. } => self.edit_draft(None, active, &mut step),
            Input::AnimationTick { dt_ms } => {
                let source_allowed = self.allows_source(step.ctx.token.source);
                self.gesture.handle_animation_tick(
                    dt_ms,
                    preview_order_diverged,
                    source_allowed,
                    &mut self.selection,
                    &mut step,
                )
            }
            Input::ValidationReply {
                session_id,
                draft_rev,
                req_id,
                valid,
            } => self.validation_reply(session_id, draft_rev, req_id, valid, &mut step),
            Input::WriteReply { tx_id, outcome } => self.settle_write(tx_id, outcome, &mut step),
            Input::PointerDown { .. } | Input::PointerUp { .. } => Ok(DirtyFlags::NONE),
        }
    }

    fn pointer_down(
        &mut self,
        pointer: PointerId,
        (x_subpx, y_subpx): (i64, i64),
        click_count: u8,
        modifiers: Modifiers,
        preview_order_diverged: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        match ctx.hit {
            HitHint::ResizeHandle {
                col_id,
                edge,
                current_width_subpx,
                ..
            } => {
                let Some(next_resize_id) = self.next_resize_id.checked_add(1) else {
                    return Ok(DirtyFlags::NONE);
                };
                let gesture_id = self.next_resize_id;
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::NONE,
                    [
                        Effect::CapturePointer(pointer),
                        Effect::CursorChanged(CursorHint::ColResize),
                    ]
                    .into(),
                )?;
                self.next_resize_id = next_resize_id;
                self.gesture = GestureFsm::ResizingCol {
                    gesture_id,
                    pointer,
                    col: col_id,
                    edge,
                    layout_epoch: ctx.token.layout_epoch,
                    start_x_subpx: x_subpx,
                    initial_width_subpx: current_width_subpx,
                    current_width_subpx,
                    previewed: false,
                };
                Ok(dirty)
            }
            HitHint::Header {
                col_id,
                display_col,
                ..
            } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::FOCUS,
                    [
                        Effect::CapturePointer(pointer),
                        Effect::CursorChanged(CursorHint::Grab),
                    ]
                    .into(),
                )?;
                self.selection.focus = FocusTarget::Header(col_id);
                self.pending_nav_focus = None;
                self.gesture = GestureFsm::PressingHeader {
                    source: ctx.token.source,
                    pointer,
                    col: col_id,
                    display_col,
                    start_x_subpx: x_subpx,
                    additive: modifiers.primary() || modifiers.contains(Modifiers::SHIFT),
                };
                Ok(dirty)
            }
            HitHint::TreeChevron { occurrence, .. } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::VIEW | DirtyFlags::FOCUS,
                    [Effect::ToggleExpand {
                        source: ctx.token.source,
                        view_epoch: ctx.token.view_epoch,
                        occurrence,
                    }]
                    .into(),
                )?;
                self.selection.focus = FocusTarget::TreeChevron(occurrence);
                self.pending_nav_focus = None;
                Ok(dirty)
            }
            HitHint::GroupHeader { group_id, .. } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::VIEW | DirtyFlags::FOCUS,
                    [Effect::SetGroupExpanded {
                        source: ctx.token.source,
                        group_id,
                        expanded: !ctx.group_expanded,
                    }]
                    .into(),
                )?;
                self.selection.focus = FocusTarget::Row(DisplayKey::Group(group_id));
                self.pending_nav_focus = None;
                Ok(dirty)
            }
            HitHint::Cell {
                key,
                col_id,
                editable,
                ..
            } => {
                if preview_order_diverged || !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                let Some((row, col)) = ctx.cell_position() else {
                    return Ok(DirtyFlags::NONE);
                };
                if click_count >= 2 && editable && key.is_writable() && self.edit.is_none() {
                    return self.open_edit(None, step);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::FOCUS | DirtyFlags::SELECTION,
                    [
                        Effect::CapturePointer(pointer),
                        Effect::CursorChanged(CursorHint::Grabbing),
                    ]
                    .into(),
                )?;
                self.selection.focus = FocusTarget::Cell { key, col: col_id };
                self.pending_nav_focus = None;
                self.select_cell(row, col, modifiers, ctx);
                self.gesture = GestureFsm::BoxSelecting {
                    source: ctx.token.source,
                    pointer,
                    view_epoch: ctx.token.view_epoch,
                    col_order_epoch: ctx.col_order_epoch,
                    direction: ctx.direction,
                    last_x_subpx: x_subpx,
                    last_y_subpx: y_subpx,
                    auto_scroll_y_per_sec: 0,
                    rem_x_subpx_ms: 0,
                    rem_y_subpx_ms: 0,
                    auto_scroll_x_per_sec: 0,
                };
                Ok(dirty)
            }
            HitHint::Empty => {
                let dirty = step.commit(&mut self.selection, DirtyFlags::FOCUS, [].into())?;
                self.selection.focus = FocusTarget::None;
                self.pending_nav_focus = None;
                Ok(dirty)
            }
        }
    }

    fn cancel(
        &mut self,
        close_edit: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let editor = self.edit.as_ref().filter(|_| close_edit);
        if self.gesture == GestureFsm::Idle && editor.is_none() {
            if close_edit {
                self.pending_nav_focus = None;
            }
            return Ok(DirtyFlags::NONE);
        }
        let mut staged = StagedEffects::from([]);
        let mut dirty = self.gesture.stage_cancel(&mut staged);
        if let Some(edit) = editor {
            staged.push(Effect::CloseEditOverlay {
                session_id: edit.session_id,
            });
            dirty |= DirtyFlags::EDIT;
        }
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        if matches!(self.gesture, GestureFsm::BoxSelecting { .. }) {
            self.selection.ranges.anchor = None;
        }
        self.gesture = GestureFsm::Idle;
        if close_edit {
            self.edit = None;
            self.pending_nav_focus = None;
        }
        Ok(dirty)
    }

    fn scroll_by(
        &mut self,
        horizontal: i64,
        vertical: i64,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if (horizontal, vertical) == (0, 0) {
            return Ok(DirtyFlags::NONE);
        }
        step.commit(
            &mut self.selection,
            DirtyFlags::GEOMETRY,
            [Effect::ScrollBy {
                dx_subpx: horizontal,
                dy_subpx: vertical,
            }]
            .into(),
        )
    }
}

const LINE_SUBPX: i64 = 16 * SUBPX_PER_PX as i64;
const PAGE_SUBPX: i64 = 24 * LINE_SUBPX;

#[cfg(test)]
mod tests;
