//! Clock-free input reduction, pointer gestures, and bounded effects.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::{vec, vec::Vec};
use core::ops::{BitOr, BitOrAssign};

use crate::edit::{
    CellPatch, EditPhase, EditSession, HistoryConflict, HistoryDirection, HistoryOwner,
    InFlightWrite, InFlightWriteTable, UndoStack, VersionScope, WriteOriginKind, WriteOutcome,
    validate_partial_commit, validate_receipt,
};
use crate::error::{CapacityError, CapacityKind, GridError};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FieldId, FrameToken, OccurrenceId, PointerId, RecordVersion,
    RequestId, RowId, TxId, ViewRank, VisualOrigin, WriteTarget,
};
use crate::selection::{FocusTarget, SelectionModel};
use crate::source::OwnedValue;
use crate::units::{PinZone, SUBPX_PER_PX};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(1 << 0);
    pub const CTRL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
    pub const META: Self = Self(1 << 3);

    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }

    pub const fn primary(self) -> bool {
        self.contains(Self::CTRL) || self.contains(Self::META)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerButton {
    Primary,
    Secondary,
    Middle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorHint {
    #[default]
    Default,
    ColResize,
    Grab,
    Grabbing,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyCode {
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    Enter,
    Escape,
    Tab,
    F2,
    Space,
    Copy,
    Paste,
    Cut,
    Undo,
    Redo,
    SelectAll,
    Char(char),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WheelUnit {
    SubPx,
    Lines,
    Pages,
}

/// The hit resolved against the current frame, carrying its originating [`FrameToken`]
/// so stale or cross-source hits are rejected before touching reducer state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HitHint {
    #[default]
    Empty,
    ResizeHandle {
        token: FrameToken,
        col_id: ColId,
        pin: PinZone,
        current_width_subpx: u32,
    },
    Header {
        token: FrameToken,
        col_id: ColId,
        pin: PinZone,
        display_col: u32,
    },
    TreeChevron {
        token: FrameToken,
        occurrence: OccurrenceId,
    },
    BodyCell {
        token: FrameToken,
        rank: ViewRank,
        key: DisplayKey,
        row: RowId,
        version: RecordVersion,
        display_col: u32,
        col_id: ColId,
        field: FieldId,
        editable: bool,
    },
}

impl HitHint {
    /// Returns the originating [`FrameToken`] for any non-empty hit.
    pub const fn token(&self) -> Option<FrameToken> {
        match *self {
            Self::Empty => None,
            Self::ResizeHandle { token, .. }
            | Self::Header { token, .. }
            | Self::TreeChevron { token, .. }
            | Self::BodyCell { token, .. } => Some(token),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReduceContext {
    pub token: FrameToken,
    pub col_order_epoch: u64,
    pub row_count: u64,
    pub col_count: u32,
    pub center_x0_subpx: i64,
    pub center_x1_subpx: i64,
    /// Whether the active data source supports atomic revisioned writes for Grid-owned history.
    pub can_write_history: bool,
    pub hit: HitHint,
}

impl Default for ReduceContext {
    fn default() -> Self {
        Self {
            token: FrameToken::default(),
            col_order_epoch: 0,
            row_count: 0,
            col_count: 0,
            center_x0_subpx: 0,
            center_x1_subpx: 0,
            can_write_history: true,
            hit: HitHint::Empty,
        }
    }
}

impl ReduceContext {
    fn cell_position(&self) -> Option<(u64, u32)> {
        match self.hit {
            HitHint::BodyCell {
                rank, display_col, ..
            } if rank.0 < self.row_count && display_col < self.col_count => {
                Some((rank.0, display_col))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input<'a> {
    PointerDown {
        pointer: PointerId,
        x_subpx: i64,
        y_subpx: i64,
        button: PointerButton,
        click_count: u8,
        modifiers: Modifiers,
    },
    PointerMove {
        pointer: PointerId,
        x_subpx: i64,
        y_subpx: i64,
        modifiers: Modifiers,
    },
    PointerUp {
        pointer: PointerId,
        x_subpx: i64,
        y_subpx: i64,
        button: PointerButton,
        modifiers: Modifiers,
    },
    PointerCancel {
        pointer: PointerId,
    },
    Wheel {
        dx_subpx: i64,
        dy_subpx: i64,
        unit: WheelUnit,
        modifiers: Modifiers,
    },
    KeyDown {
        key: KeyCode,
        modifiers: Modifiers,
        ime_composing: bool,
    },
    /// The overlay's current draft, including any in-progress composition.
    TextInput {
        text: &'a str,
        ime_composing: bool,
    },
    ImeComposition {
        active: bool,
    },
    AnimationTick {
        dt_ms: u16,
    },
    ValidationReply {
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
        valid: bool,
    },
    WriteReply {
        tx_id: TxId,
        outcome: WriteOutcome,
    },
    FocusLost,
}

impl Input<'_> {
    fn pointer(&self) -> Option<PointerId> {
        match *self {
            Self::PointerDown { pointer, .. }
            | Self::PointerMove { pointer, .. }
            | Self::PointerUp { pointer, .. }
            | Self::PointerCancel { pointer } => Some(pointer),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DirtyFlags(pub u16);

impl DirtyFlags {
    pub const NONE: Self = Self(0);
    pub const GEOMETRY: Self = Self(1 << 0);
    pub const SELECTION: Self = Self(1 << 1);
    pub const FOCUS: Self = Self(1 << 2);
    pub const EDIT: Self = Self(1 << 3);
    pub const HISTORY: Self = Self(1 << 4);
    pub const VIEW: Self = Self(1 << 5);
    pub const COLUMNS: Self = Self(1 << 6);

    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for DirtyFlags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for DirtyFlags {
    fn bitor_assign(&mut self, other: Self) {
        *self = *self | other;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    NeedsRedraw,
    CapturePointer(PointerId),
    ReleasePointer(PointerId),
    RequestTick(bool),
    CursorChanged(CursorHint),
    ScrollBy {
        dx_subpx: i64,
        dy_subpx: i64,
    },
    /// The owner resolves the original value under a read lease before accepting editor input.
    BeginEditOverlay {
        session_id: EditSessionId,
        origin: VisualOrigin,
        seed_char: Option<char>,
    },
    CloseEditOverlay {
        session_id: EditSessionId,
    },
    RequestValidation {
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
    },
    ApplyWrite {
        tx_id: TxId,
        atomic: bool,
    },
    RequestClipboardCopy {
        max_bytes: usize,
    },
    ColumnResizePreview {
        col: ColId,
        width_subpx: u32,
    },
    ColumnResizeCommit {
        col: ColId,
        width_subpx: u32,
    },
    ColumnResizeCancel {
        col: ColId,
        original_width_subpx: u32,
    },
    ToggleSort {
        col: ColId,
        additive: bool,
    },
    ToggleExpand {
        occurrence: OccurrenceId,
    },
    HostUndoRequest,
    HostRedoRequest,
    HistoryConflict(HistoryConflict),
    InvalidateSourceCache,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectQueue {
    max_capacity: usize,
    items: Vec<Effect>,
}

impl EffectQueue {
    pub const fn new(max_capacity: usize) -> Self {
        Self {
            max_capacity,
            items: Vec::new(),
        }
    }

    pub fn remaining(&self) -> usize {
        self.max_capacity - self.items.len()
    }

    pub fn as_slice(&self) -> &[Effect] {
        &self.items
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn try_push_slice(&mut self, batch: &[Effect]) -> Result<(), CapacityError> {
        let available = self.remaining();
        if batch.len() > available {
            return Err(CapacityError {
                kind: CapacityKind::Effects,
                required: batch.len(),
                available,
            });
        }
        self.items.extend_from_slice(batch);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GestureFsm {
    #[default]
    Idle,
    PressingHeader {
        pointer: PointerId,
        col: ColId,
        display_col: u32,
        start_x_subpx: i64,
        additive: bool,
    },
    ResizingCol {
        pointer: PointerId,
        col: ColId,
        layout_epoch: u64,
        start_x_subpx: i64,
        initial_width_subpx: u32,
        current_width_subpx: u32,
    },
    BoxSelecting {
        pointer: PointerId,
        view_epoch: u64,
        col_order_epoch: u64,
        auto_scroll_x_per_sec: i64,
    },
}

impl GestureFsm {
    fn pointer(self) -> Option<PointerId> {
        match self {
            Self::Idle => None,
            Self::PressingHeader { pointer, .. }
            | Self::ResizingCol { pointer, .. }
            | Self::BoxSelecting { pointer, .. } => Some(pointer),
        }
    }

    fn stage_release(self, staged: &mut StagedEffects) {
        if let Some(pointer) = self.pointer() {
            if matches!(self, Self::BoxSelecting { auto_scroll_x_per_sec, .. } if auto_scroll_x_per_sec != 0)
            {
                staged.push(Effect::RequestTick(false));
            }
            staged.push(Effect::ReleasePointer(pointer));
            staged.push(Effect::CursorChanged(CursorHint::Default));
        }
    }

    fn stage_cancel(self, staged: &mut StagedEffects) -> DirtyFlags {
        let dirty = match self {
            Self::ResizingCol {
                col,
                initial_width_subpx,
                ..
            } => {
                staged.push(Effect::ColumnResizeCancel {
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
}

#[derive(Clone, Debug, PartialEq)]
pub struct InteractionState {
    pub selection: SelectionModel,
    pub gesture: GestureFsm,
    pub edit: Option<EditSession>,
    pub in_flight: InFlightWriteTable,
    history_owner: HistoryOwner,
    undo: Option<UndoStack>,
    last_history_conflict: Option<HistoryConflict>,
    next_session_id: u64,
    next_tx_id: u64,
    next_req_id: u64,
    pub clipboard_max_bytes: usize,
}

impl Default for InteractionState {
    fn default() -> Self {
        Self::new(HistoryOwner::Host, 8 * 1024 * 1024)
    }
}

impl InteractionState {
    pub fn new(history_owner: HistoryOwner, clipboard_max_bytes: usize) -> Self {
        Self {
            selection: SelectionModel::default(),
            gesture: GestureFsm::Idle,
            edit: None,
            in_flight: InFlightWriteTable::default(),
            history_owner,
            undo: match history_owner {
                HistoryOwner::Grid(budget) => Some(UndoStack::new(budget)),
                HistoryOwner::Host | HistoryOwner::Disabled => None,
            },
            last_history_conflict: None,
            next_session_id: 1,
            next_tx_id: 1,
            next_req_id: 1,
            clipboard_max_bytes,
        }
    }

    pub const fn history_owner(&self) -> HistoryOwner {
        self.history_owner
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
    /// Returns [`GridError::InvalidInput`] if an edit session or in-flight write is active.
    pub fn set_history_owner(&mut self, owner: HistoryOwner) -> Result<(), GridError> {
        if self.edit.is_some() || !self.in_flight.is_empty() {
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

    /// Submits a deduplicated batch paste write into the in-flight table and emits `ApplyWrite`.
    ///
    /// Rejects empty batches, mixed sources, duplicate `(SourceId, RowId, FieldId)` targets,
    /// or concurrent forward writes while another write is in flight under `HistoryOwner::Grid`.
    pub fn submit_paste_write(
        &mut self,
        patches: Vec<CellPatch>,
        atomic: bool,
        effects: &mut EffectQueue,
    ) -> Result<TxId, GridError> {
        if patches.is_empty()
            || self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty())
        {
            return Err(GridError::InvalidInput);
        }
        let expected_source = patches[0].target.source;
        let mut seen = BTreeSet::new();
        for patch in &patches {
            if patch.target.source != expected_source {
                return Err(GridError::InvalidInput);
            }
            if !seen.insert((patch.target.row, patch.target.field)) {
                return Err(GridError::DuplicateWriteTarget {
                    row: patch.target.row,
                    field: patch.target.field,
                });
            }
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
            patches,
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
        if let Some(undo) = &mut self.undo {
            undo.clear();
        }
        Ok(dirty)
    }

    /// Stage the complete effect batch before committing any reducer state.
    /// Rejects any non-empty [`HitHint`] whose originating [`FrameToken`] does not match `ctx.token`.
    pub fn reduce(
        &mut self,
        input: Input<'_>,
        ctx: &ReduceContext,
        effects: &mut EffectQueue,
    ) -> Result<DirtyFlags, CapacityError> {
        let captured = self.gesture.pointer();
        if let (Some(captured), Some(pointer)) = (captured, input.pointer())
            && captured != pointer
        {
            return Ok(DirtyFlags::NONE);
        }
        let sanitized_ctx = if ctx.hit.token().is_some_and(|token| token != ctx.token) {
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
            } if captured.is_none() => {
                self.pointer_down(pointer, x_subpx, click_count, modifiers, &mut step)
            }
            Input::PointerMove { x_subpx, .. } => self.pointer_move(x_subpx, &mut step),
            Input::PointerUp {
                button: PointerButton::Primary,
                x_subpx,
                ..
            } => self.pointer_up(x_subpx, &mut step),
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
                    self.key_down(key, modifiers, &mut step)
                }
            }
            Input::TextInput {
                text,
                ime_composing,
            } => self.edit_draft(Some(text), ime_composing, &mut step),
            Input::ImeComposition { active } => self.edit_draft(None, active, &mut step),
            Input::AnimationTick { dt_ms } => self.animation_tick(dt_ms, &mut step),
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
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        match ctx.hit {
            HitHint::ResizeHandle {
                col_id,
                current_width_subpx,
                ..
            } => {
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::NONE,
                    [
                        Effect::CapturePointer(pointer),
                        Effect::CursorChanged(CursorHint::ColResize),
                    ]
                    .into(),
                )?;
                self.gesture = GestureFsm::ResizingCol {
                    pointer,
                    col: col_id,
                    layout_epoch: ctx.token.layout_epoch,
                    start_x_subpx: x_subpx,
                    initial_width_subpx: current_width_subpx,
                    current_width_subpx,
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
                Ok(dirty)
            }
            HitHint::BodyCell {
                key,
                col_id,
                editable,
                ..
            } => {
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
                self.select_cell(row, col, modifiers, ctx);
                self.gesture = GestureFsm::BoxSelecting {
                    pointer,
                    view_epoch: ctx.token.view_epoch,
                    col_order_epoch: ctx.col_order_epoch,
                    auto_scroll_x_per_sec: 0,
                };
                Ok(dirty)
            }
            HitHint::Empty => {
                let dirty = step.commit(&mut self.selection, DirtyFlags::FOCUS, [].into())?;
                self.selection.focus = FocusTarget::None;
                Ok(dirty)
            }
        }
    }

    fn pointer_move(
        &mut self,
        x_subpx: i64,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        match self.gesture {
            GestureFsm::ResizingCol {
                col,
                layout_epoch,
                start_x_subpx,
                initial_width_subpx,
                current_width_subpx,
                ..
            } => {
                if layout_epoch != ctx.token.layout_epoch {
                    return self.cancel(false, step);
                }
                let width = (i128::from(initial_width_subpx) + i128::from(x_subpx)
                    - i128::from(start_x_subpx))
                .clamp(1, i128::from(u32::MAX)) as u32;
                if width == current_width_subpx {
                    return Ok(DirtyFlags::NONE);
                }
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS,
                    [Effect::ColumnResizePreview {
                        col,
                        width_subpx: width,
                    }]
                    .into(),
                )?;
                if let GestureFsm::ResizingCol {
                    current_width_subpx,
                    ..
                } = &mut self.gesture
                {
                    *current_width_subpx = width;
                }
                Ok(dirty)
            }
            GestureFsm::BoxSelecting {
                view_epoch,
                col_order_epoch,
                auto_scroll_x_per_sec,
                ..
            } => {
                if !self.can_extend(view_epoch, col_order_epoch, ctx) {
                    return self.cancel(false, step);
                }
                let speed = auto_scroll_speed(x_subpx, ctx);
                let mut staged = StagedEffects::from([]);
                if (speed == 0) != (auto_scroll_x_per_sec == 0) {
                    staged.push(Effect::RequestTick(speed != 0));
                }
                let position = ctx.cell_position();
                let dirty = step.commit(
                    &mut self.selection,
                    if position.is_some() {
                        DirtyFlags::SELECTION
                    } else {
                        DirtyFlags::NONE
                    },
                    staged,
                )?;
                if let GestureFsm::BoxSelecting {
                    auto_scroll_x_per_sec,
                    ..
                } = &mut self.gesture
                {
                    *auto_scroll_x_per_sec = speed;
                }
                if let Some((row, col)) = position {
                    self.selection
                        .ranges
                        .extend(view_epoch, col_order_epoch, row, col);
                }
                Ok(dirty)
            }
            GestureFsm::Idle | GestureFsm::PressingHeader { .. } => Ok(DirtyFlags::NONE),
        }
    }

    fn pointer_up(
        &mut self,
        x_subpx: i64,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let mut staged = StagedEffects::from([]);
        let mut endpoint = None;
        let dirty = match self.gesture {
            GestureFsm::Idle => return Ok(DirtyFlags::NONE),
            GestureFsm::ResizingCol {
                col,
                layout_epoch,
                current_width_subpx,
                ..
            } => {
                if layout_epoch != ctx.token.layout_epoch {
                    return self.cancel(false, step);
                }
                staged.push(Effect::ColumnResizeCommit {
                    col,
                    width_subpx: current_width_subpx,
                });
                DirtyFlags::GEOMETRY | DirtyFlags::COLUMNS
            }
            GestureFsm::PressingHeader {
                col,
                display_col,
                start_x_subpx,
                additive,
                ..
            } => {
                if start_x_subpx.abs_diff(x_subpx) <= 4 * u64::from(SUBPX_PER_PX)
                    && matches!(ctx.hit, HitHint::Header { col_id, display_col: hit_col, .. } if col_id == col && hit_col == display_col)
                {
                    staged.push(Effect::ToggleSort { col, additive });
                    DirtyFlags::VIEW
                } else {
                    DirtyFlags::NONE
                }
            }
            GestureFsm::BoxSelecting {
                view_epoch,
                col_order_epoch,
                ..
            } => {
                if !self.can_extend(view_epoch, col_order_epoch, ctx) {
                    return self.cancel(false, step);
                }
                endpoint = ctx.cell_position();
                DirtyFlags::SELECTION
            }
        };
        self.gesture.stage_release(&mut staged);
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        self.gesture = GestureFsm::Idle;
        if let Some((row, col)) = endpoint {
            self.selection
                .ranges
                .extend(ctx.token.view_epoch, ctx.col_order_epoch, row, col);
        }
        Ok(dirty)
    }

    fn can_extend(&self, view_epoch: u64, col_order_epoch: u64, ctx: &ReduceContext) -> bool {
        self.selection.ranges.anchor.is_some()
            && self.selection.ranges.view_epoch == view_epoch
            && view_epoch == ctx.token.view_epoch
            && self.selection.ranges.col_order_epoch == col_order_epoch
            && col_order_epoch == ctx.col_order_epoch
    }

    fn cancel(
        &mut self,
        close_edit: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let editor = self.edit.as_ref().filter(|_| close_edit);
        if self.gesture == GestureFsm::Idle && editor.is_none() {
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
        }
        Ok(dirty)
    }

    fn animation_tick(
        &mut self,
        dt_ms: u16,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let GestureFsm::BoxSelecting {
            view_epoch,
            col_order_epoch,
            auto_scroll_x_per_sec,
            ..
        } = self.gesture
        else {
            return Ok(DirtyFlags::NONE);
        };
        if !self.can_extend(view_epoch, col_order_epoch, step.ctx) {
            return self.cancel(false, step);
        }
        if auto_scroll_x_per_sec != 0 && hot_zone_width(step.ctx) == 0 {
            let dirty = step.commit(
                &mut self.selection,
                DirtyFlags::NONE,
                [Effect::RequestTick(false)].into(),
            )?;
            if let GestureFsm::BoxSelecting {
                auto_scroll_x_per_sec,
                ..
            } = &mut self.gesture
            {
                *auto_scroll_x_per_sec = 0;
            }
            return Ok(dirty);
        }
        self.scroll_by(
            auto_scroll_x_per_sec.saturating_mul(i64::from(dt_ms)) / 1_000,
            0,
            step,
        )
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
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        match key {
            KeyCode::Escape => self.cancel(self.gesture == GestureFsm::Idle, step),
            KeyCode::Enter | KeyCode::Tab if self.edit.is_some() => self.request_validation(step),
            KeyCode::Undo | KeyCode::Redo => self.request_history(key == KeyCode::Undo, step),
            KeyCode::Copy => step.commit(
                &mut self.selection,
                DirtyFlags::NONE,
                [Effect::RequestClipboardCopy {
                    max_bytes: self.clipboard_max_bytes,
                }]
                .into(),
            ),
            KeyCode::SelectAll => {
                let dirty = step.commit(&mut self.selection, DirtyFlags::SELECTION, [].into())?;
                self.selection
                    .select_all_matching(step.ctx.token.source, step.ctx.token.view_epoch);
                Ok(dirty)
            }
            KeyCode::Space if self.edit.is_none() => self.activate_focus(step),
            KeyCode::Enter | KeyCode::F2 if self.keyboard_hit_matches_focus(step.ctx) => {
                self.open_edit(None, step)
            }
            KeyCode::Char(character)
                if !character.is_control()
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
                if self.edit.is_none() =>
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
            HitHint::BodyCell { key, col_id, .. } => match self.selection.focus {
                FocusTarget::None => self
                    .lead_cell(ctx)
                    .is_none_or(|lead| Some(lead) == ctx.cell_position()),
                focus => focus == FocusTarget::Cell { key, col: col_id },
            },
            _ => false,
        }
    }

    fn activate_focus(&mut self, step: &mut ReduceStep<'_>) -> Result<DirtyFlags, CapacityError> {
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
                let HitHint::BodyCell {
                    key: hit_key, row, ..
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
                    step.ctx.token.view_epoch,
                );
                Ok(dirty)
            }
            _ => Ok(DirtyFlags::NONE),
        }
    }

    fn select_cell(&mut self, row: u64, col: u32, modifiers: Modifiers, ctx: &ReduceContext) {
        let ranges = &mut self.selection.ranges;
        if !modifiers.contains(Modifiers::SHIFT)
            || !ranges.extend(ctx.token.view_epoch, ctx.col_order_epoch, row, col)
        {
            ranges.begin(
                ctx.token.view_epoch,
                ctx.col_order_epoch,
                row,
                col,
                modifiers.primary(),
            );
        }
    }

    fn lead_cell(&self, ctx: &ReduceContext) -> Option<(u64, u32)> {
        let ranges = &self.selection.ranges;
        let ((anchor_row, anchor_col), current) = ranges.anchor.zip(ranges.current)?;
        if (ranges.view_epoch, ranges.col_order_epoch)
            != (ctx.token.view_epoch, ctx.col_order_epoch)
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
        (row < ctx.row_count && col < ctx.col_count).then_some((row, col))
    }

    fn navigate(
        &mut self,
        key: KeyCode,
        modifiers: Modifiers,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let Some((row, col)) = self.lead_cell(ctx).or_else(|| ctx.cell_position()) else {
            return Ok(DirtyFlags::NONE);
        };
        let last_row = ctx.row_count - 1;
        let last_col = ctx.col_count - 1;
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
            HitHint::BodyCell { key, col_id, .. } if ctx.cell_position() == Some((row, col)) => {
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
        Ok(dirty)
    }

    fn open_edit(
        &mut self,
        seed_char: Option<char>,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let HitHint::BodyCell {
            key: DisplayKey::Data(occurrence),
            row,
            field,
            version,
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
        if self.edit.is_some() || self.gesture != GestureFsm::Idle {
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
        let Some(edit) = &mut self.edit else {
            return Ok(DirtyFlags::NONE);
        };
        if matches!(edit.phase, EditPhase::Committing { .. })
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
        let (Some(edit), Some(next_id)) = (&mut self.edit, self.next_req_id.checked_add(1)) else {
            return Ok(DirtyFlags::NONE);
        };
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        if !edit.is_initialized()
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
        let tx = self.available_tx_id();
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        let Some(edit) = self.edit.as_mut().filter(|edit| {
            edit.matches_validation(session_id, draft_rev, req_id)
                && edit.target.source == step.ctx.token.source
        }) else {
            return Ok(DirtyFlags::NONE);
        };
        let original = edit.original.clone();
        if let (Some((tx_id, next_id)), Some(before)) =
            (tx.filter(|_| valid && !blocked_by_in_flight), original)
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
                patches: vec![CellPatch {
                    target: edit.target,
                    before,
                    after: edit.draft.clone(),
                }],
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
        let version_scope = match self.history_owner {
            HistoryOwner::Grid(budget) => budget.version_scope,
            HistoryOwner::Host | HistoryOwner::Disabled => VersionScope::Row,
        };
        // Pre-validate the backend receipt against the pending InFlightWrite BEFORE
        // closing the overlay, consuming `tx_id`, or touching history (P1-B, P1-F).
        let receipt_valid = match &outcome {
            WriteOutcome::Committed { new_versions } => {
                validate_receipt(&write.patches, new_versions, version_scope).is_some()
            }
            WriteOutcome::Conflict { target, .. } => write.patches.iter().any(|p| {
                p.target.source == target.source
                    && p.target.row == target.row
                    && p.target.field == target.field
            }),
            WriteOutcome::PartialCommit {
                committed,
                failed_target,
                ..
            } => validate_partial_commit(&write.patches, committed, *failed_target, version_scope),
            WriteOutcome::CancelledByBackend => true,
        };
        if !receipt_valid {
            return Ok(DirtyFlags::NONE);
        }

        let session = self
            .edit
            .as_ref()
            .filter(|edit| {
                Some(edit.session_id) == write.session_id
                    && edit.phase == EditPhase::Committing { tx_id }
            })
            .map(|edit| edit.session_id);
        let committed = matches!(outcome, WriteOutcome::Committed { .. });
        let partially_committed = matches!(outcome, WriteOutcome::PartialCommit { .. });
        let atomic_protocol_violation = partially_committed && write.atomic;
        let history_direction = match write.origin_kind {
            WriteOriginKind::Undo => Some(HistoryDirection::Undo),
            WriteOriginKind::Redo => Some(HistoryDirection::Redo),
            WriteOriginKind::Edit | WriteOriginKind::Paste => None,
        };
        let history_conflict = match &outcome {
            WriteOutcome::Conflict {
                target,
                actual_version,
            } => history_direction.map(|direction| HistoryConflict {
                direction,
                tx_id,
                target: *target,
                actual_version: *actual_version,
            }),
            WriteOutcome::PartialCommit {
                failed_target,
                actual_version,
                ..
            } => history_direction
                .or(atomic_protocol_violation.then_some(HistoryDirection::Undo))
                .map(|direction| HistoryConflict {
                    direction,
                    tx_id,
                    target: *failed_target,
                    actual_version: *actual_version,
                }),
            WriteOutcome::Committed { .. } | WriteOutcome::CancelledByBackend => None,
        };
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
        if matches!(self.history_owner, HistoryOwner::Grid(_))
            && (committed || partially_committed || history_direction.is_some())
        {
            dirty |= DirtyFlags::HISTORY;
        }
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        if let Some(write) = self.in_flight.take(tx_id) {
            match outcome {
                WriteOutcome::Committed { new_versions } => {
                    self.last_history_conflict = None;
                    self.record_write(write, &new_versions);
                    if session.is_some() {
                        self.edit = None;
                    }
                }
                WriteOutcome::PartialCommit {
                    committed,
                    actual_version,
                    ..
                } => {
                    if let Some(conflict) = history_conflict {
                        self.last_history_conflict = Some(conflict);
                    }
                    if write.atomic {
                        // Atomic contract violated by backend: invalidate grid history so
                        // diverged state can never rebase or replay stale redo.
                        if let Some(stack) = self.undo.as_mut() {
                            stack.clear();
                        }
                    } else if matches!(
                        write.origin_kind,
                        WriteOriginKind::Edit | WriteOriginKind::Paste
                    ) {
                        // Non-atomic forward write: record the verified committed prefix into
                        // history (which also drops stale Redo!).
                        let prefix_write = InFlightWrite {
                            patches: write.patches[..committed.len()].to_vec(),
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
                WriteOutcome::Conflict { actual_version, .. } => {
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
                WriteOutcome::CancelledByBackend => {
                    if let Some(edit) = self
                        .edit
                        .as_mut()
                        .filter(|edit| session == Some(edit.session_id))
                    {
                        edit.phase = EditPhase::Draft { composing: false };
                    }
                }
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

fn hot_zone_width(ctx: &ReduceContext) -> i64 {
    (ctx.center_x1_subpx.saturating_sub(ctx.center_x0_subpx) / 4)
        .clamp(0, 32 * i64::from(SUBPX_PER_PX))
}

fn auto_scroll_speed(x_subpx: i64, ctx: &ReduceContext) -> i64 {
    let width = hot_zone_width(ctx);
    let left = ctx.center_x0_subpx;
    let right = ctx.center_x1_subpx;
    let speed = 256 * i64::from(SUBPX_PER_PX);
    if (left..left.saturating_add(width)).contains(&x_subpx) {
        -speed
    } else if (right.saturating_sub(width)..right).contains(&x_subpx) {
        speed
    } else {
        0
    }
}

const MAX_STAGED_EFFECTS: usize = 8;

struct StagedEffects {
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
    fn push(&mut self, effect: Effect) {
        debug_assert!(self.len < MAX_STAGED_EFFECTS, "StagedEffects overflow");
        if self.len < MAX_STAGED_EFFECTS {
            self.items[self.len] = effect;
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[Effect] {
        &self.items[..self.len]
    }
}

struct ReduceStep<'a> {
    ctx: &'a ReduceContext,
    effects: &'a mut EffectQueue,
}

impl ReduceStep<'_> {
    fn commit(
        &mut self,
        selection: &mut SelectionModel,
        mut dirty: DirtyFlags,
        mut staged: StagedEffects,
    ) -> Result<DirtyFlags, CapacityError> {
        let view_epoch = self.ctx.token.view_epoch;
        let col_epoch = self.ctx.col_order_epoch;
        let rows_changed = selection.ranges.view_epoch != view_epoch;
        let cols_changed = selection.ranges.col_order_epoch != col_epoch;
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
        selection.on_view_or_columns_changed(view_epoch, col_epoch);
        Ok(dirty)
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use super::*;
    use crate::edit::HistoryBudget;
    use crate::id::SourceId;

    fn base_token() -> FrameToken {
        FrameToken {
            instance_id: 0,
            source: SourceId(1),
            data_rev: 1,
            topology_rev: 0,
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
        }
    }

    fn cell_hit(rank: u64, row: u64, version: u64) -> HitHint {
        HitHint::BodyCell {
            token: base_token(),
            rank: ViewRank(rank),
            key: DisplayKey::Data(OccurrenceId(row)),
            row: RowId(row),
            version: RecordVersion(version),
            display_col: 1,
            col_id: ColId(2),
            field: FieldId(3),
            editable: true,
        }
    }

    #[test]
    fn reduce_is_strongly_atomic_on_effect_capacity_error() {
        let mut state = InteractionState::default();
        let ctx = base_ctx(HitHint::ResizeHandle {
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
        let stale_hit = HitHint::BodyCell {
            token: FrameToken {
                source: SourceId(99),
                ..base_token()
            },
            rank: ViewRank(0),
            key: DisplayKey::Data(OccurrenceId(10)),
            row: RowId(10),
            version: RecordVersion(1),
            display_col: 1,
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
