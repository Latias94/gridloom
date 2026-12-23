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
use crate::{ClickOutsideEditPolicy, GridAction, GridMove, InteractionConfig, default_key_action};

pub use crate::gesture::GestureFsm;
pub use crate::protocol::{
    CursorHint, DirtyFlags, Effect, EffectQueue, HitHint, Input, KeyCode, Modifiers, PointerButton,
    ReduceContext, WheelUnit,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingFocus {
    post_commit: bool,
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

enum EditClick {
    Proceed,
    Inside,
    Block,
    Validate,
    Close(EditSessionId),
}
fn draft_changed(original: &OwnedValue, draft: &OwnedValue) -> bool {
    match (original, draft) {
        (OwnedValue::Float(a), OwnedValue::Float(b)) => a.to_bits() != b.to_bits(),
        _ => original != draft,
    }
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
    last_cursor: CursorHint,
    config: InteractionConfig,
    post_commit_move: Option<GridMove>,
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
            last_cursor: CursorHint::Default,
            config: InteractionConfig::default(),
            post_commit_move: None,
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

    pub const fn interaction_config(&self) -> InteractionConfig {
        self.config
    }

    pub fn set_interaction_config(&mut self, config: InteractionConfig) {
        self.config = config;
    }

    #[must_use]
    pub fn with_interaction_config(mut self, config: InteractionConfig) -> Self {
        self.set_interaction_config(config);
        self
    }

    pub(crate) fn take_gesture(&mut self) -> GestureFsm {
        self.last_cursor = CursorHint::Default;
        core::mem::take(&mut self.gesture)
    }

    /// Page geometry is resolved against the current layout at write settlement.
    pub(crate) fn pending_page_move(&self) -> Option<bool> {
        match self.post_commit_move? {
            GridMove::PageUp => Some(false),
            GridMove::PageDown => Some(true),
            _ => None,
        }
    }
    pub(crate) fn pending_post_commit(&self) -> bool {
        self.pending_nav_focus.is_some_and(|p| p.post_commit)
    }

    fn close_edit(&mut self) {
        self.edit = None;
        self.post_commit_move = None;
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
        self.source_change_batch().1.as_slice().len()
    }

    fn source_change_batch(&self) -> (DirtyFlags, StagedEffects) {
        let mut staged = StagedEffects::from([]);
        if self.gesture == GestureFsm::Idle && self.last_cursor != CursorHint::Default {
            staged.push(Effect::CursorChanged(CursorHint::Default));
        }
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
        (dirty, staged)
    }

    /// Reset dataset-scoped state before switching sources, without reusing asynchronous IDs.
    pub fn on_source_changed(
        &mut self,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        let (dirty, staged) = self.source_change_batch();
        effects.try_push_slice(staged.as_slice())?;
        self.selection.on_source_changed();
        self.take_gesture();
        self.close_edit();
        self.in_flight = InFlightWriteTable::default();
        self.settlements.clear();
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

    /// Translate once, before the engine looks up geometry for the resulting action.
    pub(crate) fn translate_key_down(&self, input: &mut Input<'_>, ctx: &ReduceContext) {
        let Input::KeyDown {
            key,
            modifiers,
            ime_composing: false,
        } = *input
        else {
            return;
        };
        if self.edit.as_ref().is_some_and(EditSession::is_composing) {
            return;
        }
        let editing = self.edit.is_some();
        if !editing
            && key == KeyCode::Enter
            && matches!(ctx.hit, HitHint::GroupHeader { token, .. } if token == ctx.token)
        {
            *input = Input::Action(GridAction::ActivateFocus);
        } else if let Some(action) =
            default_key_action(key, modifiers, editing, self.config.edit_commit_advance)
        {
            *input = Input::Action(action);
        }
    }

    /// Stage the complete effect batch before committing any reducer state.
    /// Rejects any non-empty [`HitHint`] whose originating [`FrameToken`](crate::id::FrameToken) does not match `ctx.token`.
    pub fn reduce(
        &mut self,
        mut input: Input<'_>,
        ctx: &ReduceContext,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        if self.ignores_editor_input(&input) {
            return Ok(DirtyFlags::NONE);
        }
        self.translate_key_down(&mut input, ctx);
        let mut ctx = *ctx;
        // Standalone callers can use the original selection while its visual order is valid.
        let r = &self.selection.ranges;
        if ctx.edit_origin.is_none()
            && (r.view_epoch, r.col_order_epoch, r.direction) == ctx.visual_order()
        {
            ctx.edit_origin = r.anchor.map(|(row, col)| (crate::ViewRank(row), col));
        }
        ctx.edit_origin = ctx
            .edit_origin
            .filter(|(rank, col)| rank.0 < ctx.row_count && *col < ctx.col_count);
        self.reduce_with_layout_guard(input, &ctx, effects, false)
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
        let result = match input {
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
            Input::PointerDown {
                button: PointerButton::Secondary,
                x_subpx,
                y_subpx,
                ..
            } if captured.is_none() => {
                self.context_menu(x_subpx, y_subpx, preview_order_diverged, &mut step)
            }
            Input::PointerMove { .. } if captured.is_none() => {
                let desired = match step.ctx.hit {
                    HitHint::ResizeHandle { .. } => CursorHint::ColResize,
                    _ => CursorHint::Default,
                };
                if desired != self.last_cursor {
                    step.commit_hint(Effect::CursorChanged(desired))?;
                    self.last_cursor = desired;
                }
                Ok(DirtyFlags::NONE)
            }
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
                modifiers,
            } => {
                let scale = match unit {
                    WheelUnit::SubPx => 1,
                    WheelUnit::Lines => i64::from(ctx.wheel_line_subpx.max(1)),
                    WheelUnit::Pages => match ctx.vertical_layout.body_height() {
                        0 => PAGE_SUBPX,
                        height => height as i64,
                    },
                };
                let dy = dy_subpx.saturating_mul(scale);
                if modifiers.contains(Modifiers::SHIFT) && dx_subpx == 0 && dy_subpx != 0 {
                    self.scroll_by(dy, 0, &mut step)
                } else {
                    self.scroll_by(dx_subpx.saturating_mul(scale), dy, &mut step)
                }
            }
            Input::Action(action) => self.apply_action(action, preview_order_diverged, &mut step),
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
            // Unbound or IME-owned keys were left untranslated.
            Input::KeyDown { .. } | Input::PointerDown { .. } | Input::PointerUp { .. } => {
                Ok(DirtyFlags::NONE)
            }
        }?;
        if captured.is_some() && self.gesture == GestureFsm::Idle {
            self.last_cursor = CursorHint::Default;
        }
        Ok(result)
    }

    fn edit_click(&self, ctx: &ReduceContext) -> EditClick {
        let Some(edit) = &self.edit else {
            return EditClick::Proceed;
        };
        if edit.target.source != ctx.token.source {
            return EditClick::Block;
        }
        if let HitHint::Cell {
            key: DisplayKey::Data(occ),
            col_id,
            ..
        } = ctx.hit
            && occ == edit.origin.occurrence
            && col_id == edit.origin.col
        {
            return EditClick::Inside;
        }
        if matches!(
            edit.phase,
            EditPhase::Validating { .. } | EditPhase::Committing { .. }
        ) {
            return EditClick::Block;
        }
        if self.config.click_outside_edit == ClickOutsideEditPolicy::Commit {
            if edit.is_composing() {
                return EditClick::Block;
            }
            if edit
                .original
                .as_ref()
                .is_some_and(|original| draft_changed(original, &edit.draft))
            {
                return EditClick::Validate;
            }
        }
        EditClick::Close(edit.session_id)
    }

    fn menu_selection(&self, ctx: &ReduceContext) -> Option<(FocusTarget, u64, u32)> {
        let HitHint::Cell {
            key, row, col_id, ..
        } = ctx.hit
        else {
            return None;
        };
        let (rank, col) = ctx.cell_position()?;
        let selection = &self.selection;
        let ranges = &selection.ranges;
        let in_range = (ranges.view_epoch, ranges.col_order_epoch, ranges.direction)
            == ctx.visual_order()
            && ranges
                .current
                .iter()
                .chain(&ranges.stack)
                .any(|r| r.contains(rank, col));
        if in_range
            || (ranges.view_epoch == ctx.token.view_epoch && selection.visual_rows.contains(rank))
            || ((ranges.col_order_epoch, ranges.direction) == (ctx.col_order_epoch, ctx.direction)
                && selection.visual_cols.contains(u64::from(col)))
            || row.is_some_and(|id| {
                selection.is_row_selected(
                    id,
                    ctx.token.source,
                    ctx.token.query_epoch,
                    ctx.hit_direct_match,
                )
            })
            || matches!(key, DisplayKey::Data(occ) if selection.selected_occurrences.contains(&occ))
        {
            return None;
        }
        Some((FocusTarget::Cell { key, col: col_id }, rank, col))
    }

    fn context_menu(
        &mut self,
        x_subpx: i64,
        y_subpx: i64,
        diverged: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        if ctx.hit != HitHint::Empty && !self.allows_source(ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let menu = Effect::RequestContextMenu { x_subpx, y_subpx };
        let click = self.edit_click(ctx);
        if matches!(click, EditClick::Inside) {
            return step.commit_hint(menu);
        }
        if matches!(ctx.hit, HitHint::Cell { .. }) && (diverged || ctx.cell_position().is_none()) {
            return Ok(DirtyFlags::NONE);
        }
        let mut dirty = DirtyFlags::NONE;
        let mut staged = StagedEffects::from([]);
        match click {
            EditClick::Block => return Ok(DirtyFlags::NONE),
            EditClick::Validate => return self.request_validation(None, step),
            EditClick::Close(session_id) => {
                dirty |= DirtyFlags::EDIT;
                staged.push(Effect::CloseEditOverlay { session_id });
            }
            _ => {}
        }
        let target = self.menu_selection(ctx);
        if target.is_some() {
            dirty |= DirtyFlags::FOCUS | DirtyFlags::SELECTION;
        }
        if dirty.is_empty() {
            return step.commit_hint(menu);
        }
        staged.push(menu);
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        if matches!(click, EditClick::Close(_)) {
            self.close_edit();
        }
        if let Some((focus, rank, col)) = target {
            self.selection.clear_preserving_focus();
            self.selection.focus = focus;
            self.pending_nav_focus = None;
            self.select_cell(rank, col, Modifiers::NONE, ctx);
        }
        Ok(dirty)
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
        if matches!(ctx.hit, HitHint::Cell { .. })
            && (preview_order_diverged || ctx.cell_position().is_none())
        {
            return Ok(DirtyFlags::NONE);
        }
        let closing = match self.edit_click(ctx) {
            EditClick::Block => return Ok(DirtyFlags::NONE),
            EditClick::Validate => return self.request_validation(None, step),
            EditClick::Close(id) => Some(id),
            EditClick::Proceed | EditClick::Inside => None,
        };
        if click_count >= 2
            && let HitHint::Cell {
                key: DisplayKey::Data(_),
                row: Some(_),
                version: Some(_),
                editable: true,
                ..
            } = ctx.hit
            && (self.edit.is_none() || closing.is_some())
        {
            return self.open_edit(None, closing, step);
        }
        let mut staged = StagedEffects::from([]);
        let mut dirty = DirtyFlags::NONE;
        if let Some(session_id) = closing {
            staged.push(Effect::CloseEditOverlay { session_id });
            dirty |= DirtyFlags::EDIT;
        }
        let reset_cursor = self.last_cursor != CursorHint::Default
            && matches!(ctx.hit, HitHint::Cell { .. } | HitHint::Header { .. });
        let result = match ctx.hit {
            HitHint::ResizeHandle {
                col_id,
                edge,
                current_width_subpx,
                ..
            } => {
                if click_count >= 2 {
                    staged.push(Effect::AutoFitColumn { col: col_id });
                    step.commit(&mut self.selection, dirty, staged)
                } else {
                    let Some(next_resize_id) = self.next_resize_id.checked_add(1) else {
                        return Ok(DirtyFlags::NONE);
                    };
                    let gesture_id = self.next_resize_id;
                    staged.push(Effect::CapturePointer(pointer));
                    staged.push(Effect::CursorChanged(CursorHint::ColResize));
                    let dirty = step.commit(&mut self.selection, dirty, staged)?;
                    self.last_cursor = CursorHint::ColResize;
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
            }
            HitHint::Header {
                col_id,
                display_col,
                ..
            } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                staged.push(Effect::CapturePointer(pointer));
                if reset_cursor {
                    staged.push(Effect::CursorChanged(CursorHint::Default));
                }
                let dirty = step.commit(&mut self.selection, dirty | DirtyFlags::FOCUS, staged)?;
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
                staged.push(Effect::ToggleExpand {
                    source: ctx.token.source,
                    view_epoch: ctx.token.view_epoch,
                    occurrence,
                });
                let dirty = step.commit(
                    &mut self.selection,
                    dirty | DirtyFlags::VIEW | DirtyFlags::FOCUS,
                    staged,
                )?;
                self.selection.focus = FocusTarget::TreeChevron(occurrence);
                self.pending_nav_focus = None;
                Ok(dirty)
            }
            HitHint::GroupHeader { group_id, .. } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                staged.push(Effect::SetGroupExpanded {
                    source: ctx.token.source,
                    group_id,
                    expanded: !ctx.group_expanded,
                });
                let dirty = step.commit(
                    &mut self.selection,
                    dirty | DirtyFlags::VIEW | DirtyFlags::FOCUS,
                    staged,
                )?;
                self.selection.focus = FocusTarget::Row(DisplayKey::Group(group_id));
                self.pending_nav_focus = None;
                Ok(dirty)
            }
            HitHint::Cell { key, col_id, .. } => {
                if !self.allows_source(ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
                let Some((row, col)) = ctx.cell_position() else {
                    return Ok(DirtyFlags::NONE);
                };
                staged.push(Effect::CapturePointer(pointer));
                if reset_cursor {
                    staged.push(Effect::CursorChanged(CursorHint::Default));
                }
                let dirty = step.commit(
                    &mut self.selection,
                    dirty | DirtyFlags::FOCUS | DirtyFlags::SELECTION,
                    staged,
                )?;
                self.selection.focus = FocusTarget::Cell { key, col: col_id };
                self.pending_nav_focus = None;
                self.select_cell(row, col, modifiers, ctx);
                self.gesture = GestureFsm::BoxSelecting {
                    press_cell: (row, col),
                    source: ctx.token.source,
                    pointer,
                    view_epoch: ctx.token.view_epoch,
                    col_order_epoch: ctx.col_order_epoch,
                    direction: ctx.direction,
                    start_x_subpx: x_subpx,
                    start_y_subpx: y_subpx,
                    dragging: false,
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
                let dirty = step.commit(&mut self.selection, dirty | DirtyFlags::FOCUS, staged)?;
                self.selection.focus = FocusTarget::None;
                self.pending_nav_focus = None;
                Ok(dirty)
            }
        }?;
        if closing.is_some() {
            self.close_edit();
        }
        if reset_cursor {
            self.last_cursor = CursorHint::Default;
        }
        Ok(result)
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
            self.close_edit();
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
