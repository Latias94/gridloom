//! Clock-free input reduction, pointer gestures, and bounded effects.

use alloc::string::String;
use alloc::{vec, vec::Vec};

use crate::edit::{
    CellPatch, EditPhase, EditSession, HistoryConflict, HistoryDirection, HistoryOwner,
    InFlightWrite, InFlightWriteTable, UndoStack, ValidatedPatchBatch, VerifiedSettlement,
    VersionScope, WriteOriginKind, WriteOutcome,
};
use crate::error::{CapacityError, GridError};
use crate::gesture::{ReduceStep, StagedEffects};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FieldId, PointerId, RecordVersion, RequestId, RowId,
    SourceId, TxId, VisualOrigin, WriteTarget,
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
    pending_nav_focus: bool,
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
            pending_nav_focus: false,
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
        self.pending_nav_focus
    }

    pub(crate) fn clear_pending_nav_focus(&mut self) {
        self.pending_nav_focus = false;
    }

    pub fn undo(&self) -> Option<&UndoStack> {
        self.undo.as_ref()
    }

    pub const fn last_history_conflict(&self) -> Option<HistoryConflict> {
        self.last_history_conflict
    }

    pub fn clear_history_conflict(&mut self) {
        self.last_history_conflict = None;
    }

    /// Changes [`HistoryOwner`] without resetting monotonic transaction/session IDs.
    ///
    /// Returns [`GridError::InvalidInput`] if an edit session or in-flight write is active,
    /// or if [`HistoryOwner::Grid`] specifies a [`VersionScope`] conflicting with the bound
    /// data source's declared `version_scope()`.
    pub fn set_history_owner(&mut self, owner: HistoryOwner) -> Result<(), GridError> {
        if self.edit.is_some() || !self.in_flight.is_empty() {
            return Err(GridError::InvalidInput);
        }
        if let (HistoryOwner::Grid(budget), Some(src_scope)) = (owner, self.bound_version_scope())
            && budget.version_scope != src_scope
        {
            return Err(GridError::InvalidInput);
        }
        self.history_owner = owner;
        self.undo = match owner {
            HistoryOwner::Grid(budget) => Some(UndoStack::new(budget)),
            HistoryOwner::Host | HistoryOwner::Disabled => None,
        };
        self.last_history_conflict = None;
        Ok(())
    }

    /// Submits a validated batch paste write into the in-flight table and emits `ApplyWrite`.
    ///
    /// Rejects empty batches, mixed sources, duplicate `(SourceId, RowId, FieldId)` targets,
    /// unbound engine submissions, cross-source batches, or concurrent forward writes while
    /// another write is in flight under `HistoryOwner::Grid`.
    pub fn submit_paste_write(
        &mut self,
        patches: Vec<CellPatch>,
        atomic: bool,
        effects: &mut EffectQueue,
    ) -> Result<TxId, GridError> {
        if self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty())
        {
            return Err(GridError::InvalidInput);
        }
        let scope = self.effective_version_scope();
        let batch = ValidatedPatchBatch::try_new_for_scope(patches, scope)?;
        if !self.allows_source(batch.source()) {
            return Err(GridError::InvalidInput);
        }
        let Some((tx_id, next_id)) = self.available_tx_id() else {
            return Err(GridError::IdExhausted);
        };
        effects.try_push_slice(&[Effect::ApplyWrite { tx_id, atomic }, Effect::NeedsRedraw])?;
        self.next_tx_id = next_id;
        let inserted = self.in_flight.insert(InFlightWrite {
            tx_id,
            session_id: None,
            origin_kind: WriteOriginKind::Paste,
            atomic,
            version_scope: scope,
            patches: batch.into_patches(),
        });
        debug_assert!(inserted);
        Ok(tx_id)
    }

    /// Supply the original value for a newly opened overlay using the version from the same read lease.
    ///
    /// Transitions the session out of [`EditPhase::AwaitingOriginal`] into [`EditPhase::Draft`]
    /// while preserving any IME composition state that began during asynchronous initialization.
    pub fn initialize_edit(
        &mut self,
        session_id: EditSessionId,
        target: WriteTarget,
        original: OwnedValue,
    ) -> bool {
        if !self.allows_source(target.source) {
            return false;
        }
        let Some(edit) = &mut self.edit else {
            return false;
        };
        let EditPhase::AwaitingOriginal { composing } = edit.phase else {
            return false;
        };
        if edit.session_id != session_id || edit.target != target {
            return false;
        }
        if edit.draft_rev == 0 && edit.seed_char.is_none() {
            edit.draft = original.clone();
        }
        edit.original = Some(original);
        edit.phase = EditPhase::Draft { composing };
        true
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
        self.last_history_conflict = None;
        if matches!(self.source_binding, SourceBinding::Bound { .. }) {
            self.source_binding = SourceBinding::UnboundEngine;
        }
        self.pending_nav_focus = false;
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
                click_count,
                modifiers,
                button: PointerButton::Primary,
                ..
            } if captured.is_none() => self.pointer_down(
                pointer,
                x_subpx,
                click_count,
                modifiers,
                preview_order_diverged,
                &mut step,
            ),
            Input::PointerMove { x_subpx, .. } => {
                let source_allowed = self.allows_source(step.ctx.token.source);
                self.gesture.handle_pointer_move(
                    x_subpx,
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
            } => self.edit_draft(Some(text), ime_composing, &mut step),
            Input::ImeComposition { active } => self.edit_draft(None, active, &mut step),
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
        x_subpx: i64,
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
                self.pending_nav_focus = false;
                self.gesture = GestureFsm::PressingHeader {
                    pointer,
                    col: col_id,
                    display_col,
                    start_x_subpx: x_subpx,
                    additive: modifiers.primary() || modifiers.contains(Modifiers::SHIFT),
                };
                Ok(dirty)
            }
            HitHint::TreeChevron { occurrence, .. } => {
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::VIEW | DirtyFlags::FOCUS,
                    [Effect::ToggleExpand { occurrence }].into(),
                )?;
                self.selection.focus = FocusTarget::TreeChevron(occurrence);
                self.pending_nav_focus = false;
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
                        group_id,
                        expanded: !ctx.group_expanded,
                    }]
                    .into(),
                )?;
                self.selection.focus = FocusTarget::Row(DisplayKey::Group(group_id));
                self.pending_nav_focus = false;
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
                self.pending_nav_focus = false;
                self.select_cell(row, col, modifiers, ctx);
                self.gesture = GestureFsm::BoxSelecting {
                    source: ctx.token.source,
                    pointer,
                    view_epoch: ctx.token.view_epoch,
                    col_order_epoch: ctx.col_order_epoch,
                    direction: ctx.direction,
                    last_x_subpx: x_subpx,
                    auto_scroll_x_per_sec: 0,
                };
                Ok(dirty)
            }
            HitHint::Empty => {
                let dirty = step.commit(&mut self.selection, DirtyFlags::FOCUS, [].into())?;
                self.selection.focus = FocusTarget::None;
                self.pending_nav_focus = false;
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
                self.pending_nav_focus = false;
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
            self.pending_nav_focus = false;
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

    fn key_down(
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
            KeyCode::Copy
                if !preview_order_diverged
                    && !matches!(self.gesture, GestureFsm::ResizingCol { .. }) =>
            {
                step.commit(
                    &mut self.selection,
                    DirtyFlags::NONE,
                    [Effect::RequestClipboardCopy {
                        max_bytes: self.clipboard_max_bytes,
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
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Tab
                if !preview_order_diverged && self.edit.is_none() =>
            {
                self.navigate(key, modifiers, step)
            }
            KeyCode::PageUp if self.edit.is_none() => self.scroll_by(0, -PAGE_SUBPX, step),
            KeyCode::PageDown if self.edit.is_none() => self.scroll_by(0, PAGE_SUBPX, step),
            _ => Ok(DirtyFlags::NONE),
        }
    }

    fn keyboard_hit_matches_focus(&self, ctx: &ReduceContext) -> bool {
        match ctx.hit {
            HitHint::Cell { key, col_id, .. } => match self.selection.focus {
                FocusTarget::None => {
                    self.pending_nav_focus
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
                self.pending_nav_focus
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
                group_id,
                expanded: !step.ctx.group_expanded,
            }]
            .into(),
        )?;
        self.selection.focus = FocusTarget::Row(key);
        self.pending_nav_focus = false;
        Ok(dirty)
    }

    fn activate_focus(&mut self, step: &mut ReduceStep<'_>) -> Result<DirtyFlags, CapacityError> {
        if matches!(step.ctx.hit, HitHint::GroupHeader { .. }) {
            return self.activate_group(step);
        }
        match self.selection.focus {
            FocusTarget::Header(col) => step.commit(
                &mut self.selection,
                DirtyFlags::VIEW,
                [Effect::ToggleSort {
                    col,
                    additive: false,
                }]
                .into(),
            ),
            FocusTarget::TreeChevron(occurrence) => step.commit(
                &mut self.selection,
                DirtyFlags::VIEW,
                [Effect::ToggleExpand { occurrence }].into(),
            ),
            FocusTarget::Row(key) | FocusTarget::Cell { key, .. } if key.is_writable() => {
                if !self.allows_source(step.ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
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
            FocusTarget::None if self.pending_nav_focus => {
                if !self.allows_source(step.ctx.token.source) {
                    return Ok(DirtyFlags::NONE);
                }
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
                self.pending_nav_focus = false;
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

    fn select_cell(&mut self, row: u64, col: u32, modifiers: Modifiers, ctx: &ReduceContext) {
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
        let Some((start_row, start_col)) = ctx
            .cell_position()
            .filter(|_| !self.pending_nav_focus && !modifiers.contains(Modifiers::SHIFT))
            .or_else(|| self.lead_cell(ctx))
            .or_else(|| ctx.cell_position())
            .or(match ctx.hit {
                HitHint::GroupHeader { rank, .. }
                    if rank.0 < ctx.row_count && ctx.col_count > 0 =>
                {
                    Some((rank.0, 0))
                }
                _ => None,
            })
        else {
            return Ok(DirtyFlags::NONE);
        };
        let last_row = ctx.row_count - 1;
        let last_col = ctx.col_count - 1;
        let (row, col) = (start_row, start_col);
        let backwards_tab = key == KeyCode::Tab && modifiers.contains(Modifiers::SHIFT);
        let (row, col) = match key {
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
            [].into(),
        )?;
        self.selection.focus = focus;
        self.pending_nav_focus = focus == FocusTarget::None;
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

    fn open_edit(
        &mut self,
        seed_char: Option<char>,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let HitHint::Cell {
            key: DisplayKey::Data(occurrence),
            row: Some(row),
            field,
            version: Some(version),
            col_id,
            editable: true,
            ..
        } = ctx.hit
        else {
            return Ok(DirtyFlags::NONE);
        };
        let (Some((rank, col)), Some(next_id)) =
            (ctx.cell_position(), self.next_session_id.checked_add(1))
        else {
            return Ok(DirtyFlags::NONE);
        };
        if !self.allows_source(ctx.token.source)
            || self.edit.is_some()
            || self.gesture != GestureFsm::Idle
        {
            return Ok(DirtyFlags::NONE);
        }
        let session_id = EditSessionId(self.next_session_id);
        let origin = VisualOrigin {
            occurrence,
            col: col_id,
        };
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::EDIT | DirtyFlags::FOCUS | DirtyFlags::SELECTION,
            [Effect::BeginEditOverlay {
                session_id,
                origin,
                seed_char,
            }]
            .into(),
        )?;
        self.next_session_id = next_id;
        self.selection.focus = FocusTarget::Cell {
            key: DisplayKey::Data(occurrence),
            col: col_id,
        };
        self.pending_nav_focus = false;
        self.select_cell(rank, col, Modifiers::NONE, ctx);
        self.edit = Some(EditSession {
            session_id,
            origin,
            target: WriteTarget {
                source: ctx.token.source,
                row,
                field,
                expected_version: version,
            },
            original: None,
            draft: seed_char.map_or(OwnedValue::Null, |character| {
                OwnedValue::Text(String::from(character).into_boxed_str())
            }),
            seed_char,
            draft_rev: 0,
            phase: EditPhase::AwaitingOriginal { composing: false },
        });
        Ok(dirty)
    }

    fn edit_draft(
        &mut self,
        text: Option<&str>,
        composing: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let Some(edit) = &mut self.edit else {
            return Ok(DirtyFlags::NONE);
        };
        if edit.target.source != step.ctx.token.source
            || matches!(edit.phase, EditPhase::Committing { .. })
            || (text.is_none() && edit.is_composing() == composing)
        {
            return Ok(DirtyFlags::NONE);
        }
        let dirty = step.commit(&mut self.selection, DirtyFlags::EDIT, [].into())?;
        if let Some(text) = text {
            edit.update_draft(OwnedValue::Text(text.into()));
        }
        edit.set_composing(composing);
        Ok(dirty)
    }

    fn request_validation(
        &mut self,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let allows_source = self.allows_source(step.ctx.token.source);
        let (Some(edit), Some(next_id)) = (&mut self.edit, self.next_req_id.checked_add(1)) else {
            return Ok(DirtyFlags::NONE);
        };
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        if !allows_source
            || !edit.is_initialized()
            || edit.phase != (EditPhase::Draft { composing: false })
            || edit.target.source != step.ctx.token.source
            || blocked_by_in_flight
        {
            return Ok(DirtyFlags::NONE);
        }
        let req_id = RequestId(self.next_req_id);
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::EDIT,
            [Effect::RequestValidation {
                session_id: edit.session_id,
                draft_rev: edit.draft_rev,
                req_id,
            }]
            .into(),
        )?;
        self.next_req_id = next_id;
        let transitioned = edit.begin_validation(req_id);
        debug_assert!(transitioned);
        Ok(dirty)
    }

    fn validation_reply(
        &mut self,
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
        valid: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let tx = self.available_tx_id();
        let version_scope = self.effective_version_scope();
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        let Some(edit) = self.edit.as_mut().filter(|edit| {
            edit.matches_validation(session_id, draft_rev, req_id)
                && edit.target.source == step.ctx.token.source
        }) else {
            return Ok(DirtyFlags::NONE);
        };
        let patch = edit.try_build_patch();
        if let (Some((tx_id, next_id)), Some(patch)) =
            (tx.filter(|_| valid && !blocked_by_in_flight), patch)
        {
            let dirty = step.commit(
                &mut self.selection,
                DirtyFlags::EDIT,
                [Effect::ApplyWrite {
                    tx_id,
                    atomic: true,
                }]
                .into(),
            )?;
            self.next_tx_id = next_id;
            let inserted = self.in_flight.insert(InFlightWrite {
                tx_id,
                session_id: Some(session_id),
                origin_kind: WriteOriginKind::Edit,
                atomic: true,
                version_scope,
                patches: vec![patch],
            });
            debug_assert!(inserted);
            edit.phase = EditPhase::Committing { tx_id };
            Ok(dirty)
        } else {
            let dirty = step.commit(&mut self.selection, DirtyFlags::EDIT, [].into())?;
            edit.phase = EditPhase::Draft { composing: false };
            Ok(dirty)
        }
    }

    fn available_tx_id(&self) -> Option<(TxId, u64)> {
        let mut candidate = self.next_tx_id;
        loop {
            let next = candidate.checked_add(1)?;
            let tx_id = TxId(candidate);
            if self.in_flight.get(tx_id).is_none() {
                return Some((tx_id, next));
            }
            candidate = next;
        }
    }

    fn request_history(
        &mut self,
        undo: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        match self.history_owner {
            HistoryOwner::Host => step.commit(
                &mut self.selection,
                DirtyFlags::HISTORY,
                [if undo {
                    Effect::HostUndoRequest
                } else {
                    Effect::HostRedoRequest
                }]
                .into(),
            ),
            HistoryOwner::Disabled => Ok(DirtyFlags::NONE),
            HistoryOwner::Grid(budget) => {
                if !step.ctx.can_write_history || !self.in_flight.is_empty() {
                    return Ok(DirtyFlags::NONE);
                }
                let (Some(stack), Some((tx_id, next_id))) = (&self.undo, self.available_tx_id())
                else {
                    return Ok(DirtyFlags::NONE);
                };
                if stack.budget() != budget {
                    return Ok(DirtyFlags::NONE);
                }
                let patches = if undo {
                    stack.peek_undo_patches()
                } else {
                    stack.peek_redo_patches()
                };
                let Some(patches) = patches.filter(|patches| {
                    patches
                        .iter()
                        .all(|patch| patch.target.source == step.ctx.token.source)
                }) else {
                    return Ok(DirtyFlags::NONE);
                };
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::HISTORY,
                    [Effect::ApplyWrite {
                        tx_id,
                        atomic: true,
                    }]
                    .into(),
                )?;
                self.next_tx_id = next_id;
                let inserted = self.in_flight.insert(InFlightWrite {
                    tx_id,
                    session_id: None,
                    atomic: true,
                    version_scope: budget.version_scope,
                    patches,
                    origin_kind: if undo {
                        WriteOriginKind::Undo
                    } else {
                        WriteOriginKind::Redo
                    },
                });
                debug_assert!(inserted);
                Ok(dirty)
            }
        }
    }

    fn settle_write(
        &mut self,
        tx_id: TxId,
        outcome: WriteOutcome,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let Some(write) = self.in_flight.get(tx_id) else {
            return Ok(DirtyFlags::NONE);
        };
        let Some(write_source) = write.patches.first().map(|p| p.target.source) else {
            return Ok(DirtyFlags::NONE);
        };
        if write_source != step.ctx.token.source || !self.allows_source(write_source) {
            return Ok(DirtyFlags::NONE);
        }
        // Single verification gate: rejects spoofed/misrouted receipts BEFORE mutating state.
        let Some(verified) = write.verify_outcome(&outcome) else {
            return Ok(DirtyFlags::NONE);
        };

        let session = self
            .edit
            .as_ref()
            .filter(|edit| {
                Some(edit.session_id) == write.session_id
                    && edit.phase == EditPhase::Committing { tx_id }
            })
            .map(|edit| edit.session_id);
        let history_direction = match write.origin_kind {
            WriteOriginKind::Undo => Some(HistoryDirection::Undo),
            WriteOriginKind::Redo => Some(HistoryDirection::Redo),
            WriteOriginKind::Edit | WriteOriginKind::Paste => None,
        };
        let (history_conflict, atomic_violation_effect) = match verified {
            VerifiedSettlement::Conflict {
                target,
                actual_version,
            } => (
                history_direction.map(|direction| HistoryConflict {
                    direction,
                    tx_id,
                    target,
                    actual_version,
                }),
                None,
            ),
            VerifiedSettlement::PartialCommit {
                failed_target,
                actual_version,
                atomic_violation,
                ..
            } => {
                if let Some(direction) = history_direction {
                    (
                        Some(HistoryConflict {
                            direction,
                            tx_id,
                            target: failed_target,
                            actual_version,
                        }),
                        None,
                    )
                } else if atomic_violation {
                    (
                        None,
                        Some(Effect::AtomicWriteViolated {
                            tx_id,
                            target: failed_target,
                            actual_version,
                        }),
                    )
                } else {
                    (None, None)
                }
            }
            VerifiedSettlement::Committed | VerifiedSettlement::CancelledByBackend => (None, None),
        };
        let committed = matches!(verified, VerifiedSettlement::Committed);
        let partially_committed = matches!(verified, VerifiedSettlement::PartialCommit { .. });

        let mut dirty = DirtyFlags::NONE;
        let mut staged = StagedEffects::from([]);
        if let Some(session_id) = session {
            dirty |= DirtyFlags::EDIT;
            if committed {
                staged.push(Effect::CloseEditOverlay { session_id });
            }
        }
        if committed || partially_committed {
            dirty |= DirtyFlags::VIEW;
            staged.push(Effect::InvalidateSourceCache);
        }
        if let Some(conflict) = history_conflict {
            staged.push(Effect::HistoryConflict(conflict));
        }
        if let Some(violation) = atomic_violation_effect {
            staged.push(violation);
        }
        if matches!(self.history_owner, HistoryOwner::Grid(_))
            && (committed || partially_committed || history_direction.is_some())
        {
            dirty |= DirtyFlags::HISTORY;
        }
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        if let Some(write) = self.in_flight.take(tx_id) {
            match (verified, outcome) {
                (VerifiedSettlement::Committed, WriteOutcome::Committed { new_versions }) => {
                    self.last_history_conflict = None;
                    self.record_write(write, &new_versions);
                    if session.is_some() {
                        self.edit = None;
                    }
                }
                (
                    VerifiedSettlement::PartialCommit {
                        committed_len,
                        actual_version,
                        atomic_violation,
                        ..
                    },
                    WriteOutcome::PartialCommit { committed, .. },
                ) => {
                    if let Some(conflict) = history_conflict {
                        self.last_history_conflict = Some(conflict);
                    }
                    if atomic_violation {
                        if let Some(stack) = self.undo.as_mut() {
                            stack.clear();
                        }
                    } else if matches!(
                        write.origin_kind,
                        WriteOriginKind::Edit | WriteOriginKind::Paste
                    ) {
                        let prefix_write = InFlightWrite {
                            patches: write.patches[..committed_len].to_vec(),
                            ..write
                        };
                        self.record_write(prefix_write, &committed);
                    }
                    if let Some(edit) = self
                        .edit
                        .as_mut()
                        .filter(|edit| session == Some(edit.session_id))
                    {
                        edit.phase = EditPhase::Conflict { actual_version };
                    }
                }
                (VerifiedSettlement::Conflict { actual_version, .. }, _) => {
                    if let Some(conflict) = history_conflict {
                        self.last_history_conflict = Some(conflict);
                    }
                    if let Some(edit) = self
                        .edit
                        .as_mut()
                        .filter(|edit| session == Some(edit.session_id))
                    {
                        edit.phase = EditPhase::Conflict { actual_version };
                    }
                }
                (VerifiedSettlement::CancelledByBackend, _) => {
                    if let Some(edit) = self
                        .edit
                        .as_mut()
                        .filter(|edit| session == Some(edit.session_id))
                    {
                        edit.phase = EditPhase::Draft { composing: false };
                    }
                }
                _ => unreachable!("verified settlement always matches outcome variant"),
            }
        }
        Ok(dirty)
    }

    fn record_write(
        &mut self,
        write: InFlightWrite,
        new_versions: &[(RowId, FieldId, RecordVersion)],
    ) {
        let HistoryOwner::Grid(budget) = self.history_owner else {
            return;
        };
        if self
            .undo
            .as_ref()
            .is_some_and(|stack| stack.budget() != budget)
        {
            self.undo = None;
        }
        let stack = self.undo.get_or_insert_with(|| UndoStack::new(budget));
        match write.origin_kind {
            WriteOriginKind::Edit | WriteOriginKind::Paste => {
                let _ = stack.record_committed(write.tx_id, write.patches, new_versions);
            }
            WriteOriginKind::Undo => {
                let _ = stack.confirm_undo(new_versions);
            }
            WriteOriginKind::Redo => {
                let _ = stack.confirm_redo(new_versions);
            }
        }
    }
}

const LINE_SUBPX: i64 = 16 * SUBPX_PER_PX as i64;
const PAGE_SUBPX: i64 = 24 * LINE_SUBPX;

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use super::*;
    use crate::edit::HistoryBudget;
    use crate::error::CapacityKind;
    use crate::id::{ColId, FrameToken, OccurrenceId, ViewRank};
    use crate::units::PinZone;

    fn base_token() -> FrameToken {
        FrameToken {
            instance_id: 0,
            source: SourceId(1),
            data_rev: 1,
            order_rev: None,
            membership_rev: None,
            topology_rev: 0,
            semantic_rev: 0,
            query_epoch: 1,
            paging_epoch: 1,
            view_epoch: 1,
            layout_epoch: 1,
            frame_id: 1,
        }
    }

    fn base_ctx(hit: HitHint) -> ReduceContext {
        ReduceContext {
            token: base_token(),
            col_order_epoch: 1,
            row_count: 100,
            col_count: 10,
            center_x0_subpx: 100 * i64::from(SUBPX_PER_PX),
            center_x1_subpx: 500 * i64::from(SUBPX_PER_PX),
            can_write_history: true,
            hit,
            ..ReduceContext::default()
        }
    }

    fn cell_hit(rank: u64, row: u64, version: u64) -> HitHint {
        HitHint::Cell {
            band: crate::VerticalBand::Body,
            token: base_token(),
            rank: ViewRank(rank),
            key: DisplayKey::Data(OccurrenceId(row)),
            row: Some(RowId(row)),
            version: Some(RecordVersion(version)),
            visual_col: 1,
            col_id: ColId(2),
            field: FieldId(3),
            editable: true,
        }
    }

    #[test]
    fn reduce_is_strongly_atomic_on_effect_capacity_error() {
        let mut state = InteractionState::default();
        let ctx = base_ctx(HitHint::ResizeHandle {
            edge: crate::ResizeEdge::Right,
            token: base_token(),
            col_id: ColId(4),
            pin: PinZone::Center,
            current_width_subpx: 100 * SUBPX_PER_PX,
        });
        let snapshot_before = state.clone();
        // ResizeHandle PointerDown stages 2 effects (CapturePointer, CursorChanged).
        let mut tiny_queue = EffectQueue::new(1);
        let err = state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 500,
                    y_subpx: 10,
                    button: PointerButton::Primary,
                    click_count: 1,
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut tiny_queue,
            )
            .unwrap_err();
        assert_eq!(err.kind, CapacityKind::Effects);
        assert_eq!(state, snapshot_before);
        assert_eq!(tiny_queue.as_slice(), []);
    }

    #[test]
    fn ime_composing_suspends_grid_shortcuts() {
        let mut state = InteractionState::default();
        let ctx = base_ctx(cell_hit(0, 10, 1));
        let mut effects = EffectQueue::new(16);

        // Open edit via double-click
        state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 200 * i64::from(SUBPX_PER_PX),
                    y_subpx: 20 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 2,
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert!(state.edit.is_some());
        let sid = state.edit.as_ref().unwrap().session_id;
        let target = state.edit.as_ref().unwrap().target;
        // P1-03: must initialize original before validation/IME editing
        assert_eq!(
            state.edit.as_ref().unwrap().phase,
            EditPhase::AwaitingOriginal { composing: false }
        );
        assert!(state.initialize_edit(sid, target, OwnedValue::Text(Box::from("init"))));
        effects.clear();

        // Enter composition mode
        state
            .reduce(Input::ImeComposition { active: true }, &ctx, &mut effects)
            .unwrap();
        assert!(state.edit.as_ref().unwrap().is_composing());
        effects.clear();

        // Enter / Escape / ArrowDown / Undo must all be ignored while composing
        for key in [
            KeyCode::Enter,
            KeyCode::Escape,
            KeyCode::ArrowDown,
            KeyCode::Undo,
        ] {
            let dirty = state
                .reduce(
                    Input::KeyDown {
                        key,
                        modifiers: Modifiers::NONE,
                        ime_composing: false,
                    },
                    &ctx,
                    &mut effects,
                )
                .unwrap();
            assert_eq!(dirty, DirtyFlags::NONE);
            assert_eq!(effects.as_slice(), []);
            assert!(state.edit.is_some());
        }
    }

    #[test]
    fn stale_validation_reply_is_dropped_and_late_write_settles_after_close() {
        let mut state = InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
        let ctx = base_ctx(cell_hit(0, 10, 1));
        let mut effects = EffectQueue::new(16);

        state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 200 * i64::from(SUBPX_PER_PX),
                    y_subpx: 20 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 2,
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let session_id = state.edit.as_ref().unwrap().session_id;
        let target = state.edit.as_ref().unwrap().target;
        assert!(state.initialize_edit(session_id, target, OwnedValue::Text(Box::from("old"))));
        effects.clear();

        state
            .reduce(
                Input::TextInput {
                    text: "draft1",
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Enter,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let first_req = match state.edit.as_ref().unwrap().phase {
            EditPhase::Validating { req_id } => req_id,
            other => panic!("expected Validating, got {other:?}"),
        };
        let first_draft_rev = state.edit.as_ref().unwrap().draft_rev;
        effects.clear();

        // User edits again -> rev advances, first_req becomes stale
        state
            .reduce(
                Input::TextInput {
                    text: "draft2",
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        effects.clear();

        // Stale ValidationReply for first_req must be ignored
        let dirty = state
            .reduce(
                Input::ValidationReply {
                    session_id,
                    draft_rev: first_draft_rev,
                    req_id: first_req,
                    valid: true,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert_eq!(dirty, DirtyFlags::NONE);
        assert!(state.in_flight.is_empty());

        // Submit draft2 -> validate -> commit -> close overlay early via FocusLost -> late WriteReply still settles!
        state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Enter,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let second_req = match state.edit.as_ref().unwrap().phase {
            EditPhase::Validating { req_id } => req_id,
            other => panic!("expected Validating, got {other:?}"),
        };
        let second_draft_rev = state.edit.as_ref().unwrap().draft_rev;
        effects.clear();
        state
            .reduce(
                Input::ValidationReply {
                    session_id,
                    draft_rev: second_draft_rev,
                    req_id: second_req,
                    valid: true,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let tx_id = match state.edit.as_ref().unwrap().phase {
            EditPhase::Committing { tx_id } => tx_id,
            other => panic!("expected Committing, got {other:?}"),
        };
        effects.clear();

        // Editor closes before backend replies
        state.reduce(Input::FocusLost, &ctx, &mut effects).unwrap();
        assert!(state.edit.is_none());
        assert_eq!(state.in_flight.len(), 1);
        effects.clear();

        // Late WriteReply settles cleanly and records into Grid UndoStack
        state
            .reduce(
                Input::WriteReply {
                    tx_id,
                    outcome: WriteOutcome::Committed {
                        new_versions: vec![(RowId(10), FieldId(3), RecordVersion(2))],
                    },
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert!(state.in_flight.is_empty());
        assert!(effects.as_slice().contains(&Effect::InvalidateSourceCache));
        let undo_patches = state.undo.as_ref().unwrap().peek_undo_patches().unwrap();
        assert_eq!(undo_patches[0].target.expected_version, RecordVersion(2));
        assert_eq!(undo_patches[0].after, OwnedValue::Text(Box::from("old")));
    }

    #[test]
    fn host_history_delegates_and_grid_history_rebases_sequential_same_cell_undo() {
        let mut host_state = InteractionState::default();
        let ctx = base_ctx(HitHint::Empty);
        let mut effects = EffectQueue::new(8);
        host_state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert!(effects.as_slice().contains(&Effect::HostUndoRequest));

        // Grid-owned sequential same-cell edits -> two undos -> two redos
        let mut grid_state =
            InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
        let stack = grid_state.undo.as_mut().unwrap();
        let make_patch = |ver: u64, before: &str, after: &str| CellPatch {
            target: WriteTarget {
                source: SourceId(1),
                row: RowId(10),
                field: FieldId(3),
                expected_version: RecordVersion(ver),
            },
            before: OwnedValue::Text(Box::from(before)),
            after: OwnedValue::Text(Box::from(after)),
        };
        assert!(stack.record_committed(
            TxId(1),
            vec![make_patch(1, "A", "B")],
            &[(RowId(10), FieldId(3), RecordVersion(2))],
        ));
        assert!(stack.record_committed(
            TxId(2),
            vec![make_patch(2, "B", "C")],
            &[(RowId(10), FieldId(3), RecordVersion(3))],
        ));

        // Undo #1: C -> B (expected v3 -> backend returns v4)
        effects.clear();
        grid_state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let tx_u1 = effects
            .as_slice()
            .iter()
            .find_map(|e| match *e {
                Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            grid_state.in_flight.get(tx_u1).unwrap().patches[0]
                .target
                .expected_version,
            RecordVersion(3)
        );
        grid_state
            .reduce(
                Input::WriteReply {
                    tx_id: tx_u1,
                    outcome: WriteOutcome::Committed {
                        new_versions: vec![(RowId(10), FieldId(3), RecordVersion(4))],
                    },
                },
                &ctx,
                &mut effects,
            )
            .unwrap();

        // Undo #2: B -> A must have rebased expected_version to v4!
        effects.clear();
        grid_state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let tx_u2 = effects
            .as_slice()
            .iter()
            .find_map(|e| match *e {
                Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            grid_state.in_flight.get(tx_u2).unwrap().patches[0]
                .target
                .expected_version,
            RecordVersion(4)
        );
    }

    #[test]
    fn capture_first_isolates_other_pointers_and_escape_rolls_back_resize() {
        let mut state = InteractionState::default();
        let initial_width = 120 * SUBPX_PER_PX;
        let ctx = base_ctx(HitHint::ResizeHandle {
            edge: crate::ResizeEdge::Right,
            token: base_token(),
            col_id: ColId(7),
            pin: PinZone::Center,
            current_width_subpx: initial_width,
        });
        let mut effects = EffectQueue::new(16);

        state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 200 * i64::from(SUBPX_PER_PX),
                    y_subpx: 10 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 1,
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert!(
            effects
                .as_slice()
                .contains(&Effect::CapturePointer(PointerId(1)))
        );
        effects.clear();

        // Pointer 2 must be ignored while Pointer 1 holds capture
        let dirty = state
            .reduce(
                Input::PointerMove {
                    pointer: PointerId(2),
                    x_subpx: 300 * i64::from(SUBPX_PER_PX),
                    y_subpx: 10 * i64::from(SUBPX_PER_PX),
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert_eq!(dirty, DirtyFlags::NONE);
        assert_eq!(effects.as_slice(), []);

        // Pointer 1 moves +30px -> preview
        state
            .reduce(
                Input::PointerMove {
                    pointer: PointerId(1),
                    x_subpx: 230 * i64::from(SUBPX_PER_PX),
                    y_subpx: 10 * i64::from(SUBPX_PER_PX),
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert!(effects.as_slice().contains(&Effect::ColumnResizePreview {
            gesture_id: 1,
            col: ColId(7),
            width_subpx: 150 * SUBPX_PER_PX,
        }));
        effects.clear();

        // Escape cancels resize back to baseline and releases pointer 1
        state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Escape,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert_eq!(state.gesture, GestureFsm::Idle);
        assert!(effects.as_slice().contains(&Effect::ColumnResizeCancel {
            gesture_id: 1,
            col: ColId(7),
            original_width_subpx: initial_width,
        }));
        assert!(
            effects
                .as_slice()
                .contains(&Effect::ReleasePointer(PointerId(1)))
        );
    }

    #[test]
    fn stale_cross_source_hit_hint_is_rejected_and_uninitialized_edit_cannot_commit() {
        let mut state = InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
        let stale_hit = HitHint::Cell {
            band: crate::VerticalBand::Body,
            token: FrameToken {
                source: SourceId(99),
                ..base_token()
            },
            rank: ViewRank(0),
            key: DisplayKey::Data(OccurrenceId(10)),
            row: Some(RowId(10)),
            version: Some(RecordVersion(1)),
            visual_col: 1,
            col_id: ColId(2),
            field: FieldId(3),
            editable: true,
        };
        let mut effects = EffectQueue::new(16);
        // P0-04: cross-source HitHint MUST NOT open edit on SourceId(1)!
        state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 200 * i64::from(SUBPX_PER_PX),
                    y_subpx: 20 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 2,
                    modifiers: Modifiers::NONE,
                },
                &base_ctx(stale_hit),
                &mut effects,
            )
            .unwrap();
        assert!(state.edit.is_none());

        // P1-03: valid double-click opens in AwaitingOriginal; Enter MUST NOT trigger validation before initialize_edit!
        let ctx = base_ctx(cell_hit(0, 10, 1));
        effects.clear();
        state
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 200 * i64::from(SUBPX_PER_PX),
                    y_subpx: 20 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 2,
                    modifiers: Modifiers::NONE,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert_eq!(
            state.edit.as_ref().unwrap().phase,
            EditPhase::AwaitingOriginal { composing: false }
        );
        effects.clear();
        let dirty = state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Enter,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        assert_eq!(dirty, DirtyFlags::NONE);
        assert_eq!(effects.as_slice(), []);
    }

    #[test]
    fn history_conflict_emits_effect_and_preserves_stack_top() {
        let mut state = InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
        let ctx = base_ctx(HitHint::Empty);
        let mut effects = EffectQueue::new(16);
        let target = WriteTarget {
            source: SourceId(1),
            row: RowId(10),
            field: FieldId(3),
            expected_version: RecordVersion(1),
        };
        assert!(state.undo.as_mut().unwrap().record_committed(
            TxId(1),
            vec![CellPatch {
                target,
                before: OwnedValue::Int(1),
                after: OwnedValue::Int(2),
            }],
            &[(RowId(10), FieldId(3), RecordVersion(2))],
        ));
        state
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let tx_id = effects
            .as_slice()
            .iter()
            .find_map(|e| match *e {
                Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                _ => None,
            })
            .unwrap();
        effects.clear();
        let conflict_target = WriteTarget {
            expected_version: RecordVersion(2),
            ..target
        };
        state
            .reduce(
                Input::WriteReply {
                    tx_id,
                    outcome: WriteOutcome::Conflict {
                        target: conflict_target,
                        actual_version: Some(RecordVersion(9)),
                    },
                },
                &ctx,
                &mut effects,
            )
            .unwrap();
        let expected_conflict = HistoryConflict {
            direction: HistoryDirection::Undo,
            tx_id,
            target: conflict_target,
            actual_version: Some(RecordVersion(9)),
        };
        assert_eq!(state.last_history_conflict(), Some(expected_conflict));
        assert!(
            effects
                .as_slice()
                .contains(&Effect::HistoryConflict(expected_conflict))
        );
        assert_eq!(state.undo().unwrap().undo_len(), 1);
    }
}
