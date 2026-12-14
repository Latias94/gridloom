//! Pure normalized input, hit-hint, dirty-flag, and bounded effect protocol types.
//!
//! Kept strictly free of reducer state so both `gesture` and `interaction` depend
//! downward on a single acyclic value-type layer.

use alloc::vec::Vec;
use core::ops::{BitOr, BitOrAssign};

use crate::edit::{HistoryConflict, WriteOutcome};
use crate::error::{CapacityError, CapacityKind};
use crate::id::{
    ColId, DisplayKey, EditSessionId, FieldId, FrameToken, OccurrenceId, PointerId, RecordVersion,
    RequestId, RowId, TxId, ViewRank, VisualOrigin, WriteTarget,
};
use crate::units::PinZone;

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
    pub(crate) fn cell_position(&self) -> Option<(u64, u32)> {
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
    pub(crate) fn pointer(&self) -> Option<PointerId> {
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
        gesture_id: u64,
        col: ColId,
        width_subpx: u32,
    },
    ColumnResizeCommit {
        gesture_id: u64,
        col: ColId,
        width_subpx: u32,
    },
    ColumnResizeCancel {
        gesture_id: u64,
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
    /// Surfaced when a backend returns `PartialCommit` for a non-history write that requested `atomic: true`.
    AtomicWriteViolated {
        tx_id: TxId,
        target: WriteTarget,
        actual_version: Option<RecordVersion>,
    },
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
