//! Pure normalized input, hit-hint, dirty-flag, and bounded effect protocol types.
//!
//! Kept strictly free of reducer state so both `gesture` and `interaction` depend
//! downward on a single acyclic value-type layer.

use crate::{OwnedValue, SourceId};
use alloc::vec::Vec;
use core::ops::{BitOr, BitOrAssign};

use crate::edit::{HistoryConflict, WriteOutcome};
use crate::error::{CapacityError, CapacityKind};
use crate::geometry::VerticalLayout;
use crate::id::{
    ColId, DisplayKey, EditSessionId, FieldId, FrameToken, GroupId, OccurrenceId, PointerId,
    RecordVersion, RequestId, RowId, TxId, ViewRank, VisualOrigin, WriteTarget,
};
use crate::units::{LayoutDirection, PinZone, ResizeEdge, VerticalBand};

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
        edge: ResizeEdge,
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
    GroupHeader {
        token: FrameToken,
        group_id: GroupId,
        rank: ViewRank,
        depth: u16,
        sticky: bool,
    },
    Cell {
        token: FrameToken,
        band: VerticalBand,
        rank: ViewRank,
        key: DisplayKey,
        row: Option<RowId>,
        version: Option<RecordVersion>,
        visual_col: u32,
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
            | Self::GroupHeader { token, .. }
            | Self::Cell { token, .. } => Some(token),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragScrollConfig {
    /// Maximum hot zone on each edge, capped at one quarter of the available span.
    pub edge_zone_subpx: i64,
    pub max_speed_subpx_per_sec: i64,
}

impl Default for DragScrollConfig {
    fn default() -> Self {
        Self {
            edge_zone_subpx: 32 * i64::from(crate::SUBPX_PER_PX),
            max_speed_subpx_per_sec: 256 * i64::from(crate::SUBPX_PER_PX),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClickOutsideEditPolicy {
    /// Validate changed drafts and keep focus until the result arrives.
    #[default]
    Commit,
    /// Discard the draft and process the click in the same step.
    Cancel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TabNavigationPolicy {
    #[default]
    Clamp,
    /// Ask the host to transfer focus when Tab would leave the grid.
    ExitAtBoundary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditCommitAdvance {
    #[default]
    None,
    /// Enter moves vertically and Tab wraps across rows after a verified commit.
    Spreadsheet,
}

/// Interaction behavior shared by [`InteractionState`](crate::InteractionState) and [`GridEngine`](crate::GridEngine).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InteractionConfig {
    pub drag_scroll: DragScrollConfig,
    pub click_outside_edit: ClickOutsideEditPolicy,
    pub tab_boundary: TabNavigationPolicy,
    /// Default advance for Enter and Tab via [`Input::KeyDown`].
    /// [`GridAction::CommitEdit`] specifies its own advance.
    pub edit_commit_advance: EditCommitAdvance,
}

/// Directional focus and selection movement for navigation and post-edit advance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GridMove {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    RowStart,
    RowEnd,
    GridStart,
    GridEnd,
    /// Step forward in visual order, wrapping rows subject to [`TabNavigationPolicy`].
    NextCell,
    /// Step backward in visual order, wrapping rows subject to [`TabNavigationPolicy`].
    PrevCell,
}

/// A semantic grid command independent of physical keybindings.
///
/// Hosts with custom keymaps can dispatch [`Input::Action`] directly.
/// [`Input::KeyDown`] uses [`default_key_action`] for desktop shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GridAction {
    /// Move focus, extend the active range, or add a new range.
    Move {
        direction: GridMove,
        extend: bool,
        additive: bool,
        /// On `TREE_PRIMARY`, let Left and Right navigate the tree before crossing columns.
        tree_aware: bool,
    },
    /// Begin editing the focused cell with an optional initial character.
    BeginEdit {
        seed_char: Option<char>,
    },
    /// Validate the draft and advance only after a verified commit.
    CommitEdit {
        advance: Option<GridMove>,
    },
    /// Unwind one layer in order of gesture, edit, then multi-selection.
    CancelOrClearSelection,
    /// Close the active editor without requesting a commit.
    CancelEdit,
    /// Clear selection while preserving focus.
    ClearSelection,
    /// Toggle the focused group, tree chevron, sort header, or row selection.
    ActivateFocus,
    /// Set the desired expansion of the focused tree node or group header.
    SetFocusedExpanded(bool),
    /// Select all rows matching the committed query.
    SelectAll,
    Copy,
    Paste,
    Cut,
    Undo,
    Redo,
}

/// Translate a desktop keystroke into a semantic [`GridAction`].
///
/// Hosts can wrap, filter, or replace this mapping and dispatch [`Input::Action`].
/// The reducer handles IME suppression and Enter on a focused group header.
pub const fn default_key_action(
    key: KeyCode,
    modifiers: Modifiers,
    editing: bool,
    edit_commit_advance: EditCommitAdvance,
) -> Option<GridAction> {
    let shift = modifiers.contains(Modifiers::SHIFT);
    let primary = modifiers.primary();
    Some(match key {
        KeyCode::Escape => GridAction::CancelOrClearSelection,
        KeyCode::Undo => GridAction::Undo,
        KeyCode::Redo => GridAction::Redo,
        KeyCode::Enter | KeyCode::Tab if editing => {
            let advance = match edit_commit_advance {
                EditCommitAdvance::None => None,
                EditCommitAdvance::Spreadsheet => {
                    Some(match (matches!(key, KeyCode::Tab), shift) {
                        (false, false) => GridMove::Down,
                        (false, true) => GridMove::Up,
                        (true, false) => GridMove::NextCell,
                        (true, true) => GridMove::PrevCell,
                    })
                }
            };
            GridAction::CommitEdit { advance }
        }
        _ if editing => return None,
        KeyCode::Copy => GridAction::Copy,
        KeyCode::Paste => GridAction::Paste,
        KeyCode::Cut => GridAction::Cut,
        KeyCode::SelectAll => GridAction::SelectAll,
        KeyCode::Space => GridAction::ActivateFocus,
        KeyCode::Enter | KeyCode::F2 => GridAction::BeginEdit { seed_char: None },
        KeyCode::Char(c) => {
            // Unicode Cc (C0, DEL and C1). char::is_control is not const on Rust 1.88.
            let control = matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}');
            if control || primary || modifiers.contains(Modifiers::ALT) {
                return None;
            }
            GridAction::BeginEdit { seed_char: Some(c) }
        }
        _ => {
            let direction = match key {
                KeyCode::ArrowUp => GridMove::Up,
                KeyCode::ArrowDown => GridMove::Down,
                KeyCode::ArrowLeft => GridMove::Left,
                KeyCode::ArrowRight => GridMove::Right,
                KeyCode::PageUp => GridMove::PageUp,
                KeyCode::PageDown => GridMove::PageDown,
                KeyCode::Home if primary => GridMove::GridStart,
                KeyCode::End if primary => GridMove::GridEnd,
                KeyCode::Home => GridMove::RowStart,
                KeyCode::End => GridMove::RowEnd,
                KeyCode::Tab if shift => GridMove::PrevCell,
                KeyCode::Tab => GridMove::NextCell,
                _ => return None,
            };
            GridAction::Move {
                direction,
                extend: shift && !matches!(key, KeyCode::Tab),
                additive: primary && !matches!(key, KeyCode::Tab),
                tree_aware: !shift && matches!(key, KeyCode::ArrowLeft | KeyCode::ArrowRight),
            }
        }
    })
}

/// Visible occurrence links for the current keyboard destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeNavContext {
    pub occurrence: OccurrenceId,
    pub expanded: bool,
    pub has_children: bool,
    pub parent_rank: Option<ViewRank>,
    pub first_child_rank: Option<ViewRank>,
    pub on_tree_column: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReduceContext {
    /// Clamped body endpoint for a captured drag with no hit.
    pub drag_edge: Option<(ViewRank, u32)>,
    /// Live location of the active edit origin. Engine callers resolve it by identity.
    pub edit_origin: Option<(ViewRank, u32)>,
    pub tree_nav: Option<TreeNavContext>,
    /// Logical distance of a wheel line. The engine supplies the default row height.
    pub wheel_line_subpx: u32,
    pub drag_scroll_config: DragScrollConfig,
    pub sticky_inset_subpx: i64,
    /// Exact destination supplied by the engine for a page move or post-edit page advance.
    pub page_target: Option<ViewRank>,
    pub navigation_target: Option<(ViewRank, u32)>,
    pub token: FrameToken,
    pub col_order_epoch: u64,
    pub direction: LayoutDirection,
    pub vertical_layout: VerticalLayout,
    pub band: VerticalBand,
    pub group_expanded: bool,
    pub row_count: u64,
    pub col_count: u32,
    pub center_x0_subpx: i64,
    pub center_x1_subpx: i64,
    /// Whether the active data source supports atomic revisioned writes for Grid-owned history.
    pub can_write_history: bool,
    /// Whether the hit row belongs to the committed direct-match selection domain.
    pub hit_direct_match: bool,
    pub hit: HitHint,
}

impl Default for ReduceContext {
    fn default() -> Self {
        Self {
            token: FrameToken::default(),
            drag_edge: None,
            edit_origin: None,
            tree_nav: None,
            wheel_line_subpx: 16 * crate::SUBPX_PER_PX,
            drag_scroll_config: DragScrollConfig::default(),
            sticky_inset_subpx: 0,
            page_target: None,
            navigation_target: None,
            col_order_epoch: 0,
            direction: LayoutDirection::Ltr,
            vertical_layout: VerticalLayout::default(),
            band: VerticalBand::Body,
            group_expanded: true,
            row_count: 0,
            col_count: 0,
            center_x0_subpx: 0,
            center_x1_subpx: 0,
            can_write_history: true,
            hit_direct_match: false,
            hit: HitHint::Empty,
        }
    }
}

impl ReduceContext {
    pub(crate) fn visual_order(&self) -> (u64, u64, LayoutDirection) {
        (self.token.view_epoch, self.col_order_epoch, self.direction)
    }

    pub(crate) fn drag_position(&self) -> Option<(u64, u32)> {
        if self.hit == HitHint::Empty {
            self.drag_edge
                .filter(|(r, c)| r.0 < self.row_count && *c < self.col_count)
                .map(|(r, c)| (r.0, c))
        } else {
            self.cell_position()
        }
    }
    pub(crate) fn cell_position(&self) -> Option<(u64, u32)> {
        match self.hit {
            HitHint::Cell {
                rank,
                visual_col,
                band,
                ..
            } if band == self.band
                && band != VerticalBand::Header
                && rank.0 < self.row_count
                && visual_col < self.col_count =>
            {
                Some((rank.0, visual_col))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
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
    /// Dispatch a host command directly, bypassing desktop shortcut translation.
    Action(GridAction),
    KeyDown {
        key: KeyCode,
        modifiers: Modifiers,
        ime_composing: bool,
    },
    /// The overlay's current draft, including any in-progress composition.
    TextInput {
        session_id: EditSessionId,
        text: &'a str,
        ime_composing: bool,
    },
    SetDraftValue {
        session_id: EditSessionId,
        value: OwnedValue,
        ime_composing: bool,
    },
    ImeComposition {
        session_id: EditSessionId,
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
    /// Measure and fit this column after a double-click on its resize handle.
    AutoFitColumn {
        col: ColId,
    },
    /// Transfer focus to the next or previous control outside the grid.
    FocusBoundaryExited {
        forward: bool,
    },
    /// Open a menu at viewport-local coordinates for the resulting selection.
    RequestContextMenu {
        x_subpx: i64,
        y_subpx: i64,
    },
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
    RequestClipboardCut,
    RequestClipboardPaste,
    WriteSettled {
        tx_id: TxId,
    },
    HistoryBarrier {
        tx_id: TxId,
    },
    EnsureCellVisible {
        source: SourceId,
        view_epoch: u64,
        col_order_epoch: u64,
        rank: ViewRank,
        visual_col: u32,
    },
    SetExpanded {
        source: SourceId,
        view_epoch: u64,
        occurrence: OccurrenceId,
        expanded: bool,
    },
    ToggleSort {
        source: SourceId,
        col: ColId,
        additive: bool,
    },
    ToggleExpand {
        source: SourceId,
        view_epoch: u64,
        occurrence: OccurrenceId,
    },
    SetGroupExpanded {
        source: SourceId,
        group_id: GroupId,
        expanded: bool,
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

/// Destination for an effect produced by the interaction reducer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectOwner {
    /// Route to [`GridEngine::apply_grid_effect`](crate::GridEngine::apply_grid_effect).
    Engine,
    /// Handle in the adapter, editor, or backend.
    Host,
}
impl Effect {
    /// Classifies routing independently of token freshness or whether the effect changes state.
    pub const fn owner(self) -> EffectOwner {
        match self {
            Self::ColumnResizePreview { .. }
            | Self::ColumnResizeCommit { .. }
            | Self::ColumnResizeCancel { .. }
            | Self::EnsureCellVisible { .. }
            | Self::SetExpanded { .. }
            | Self::ToggleSort { .. }
            | Self::ToggleExpand { .. }
            | Self::SetGroupExpanded { .. } => EffectOwner::Engine,
            Self::NeedsRedraw
            | Self::CapturePointer(..)
            | Self::ReleasePointer(..)
            | Self::RequestTick(..)
            | Self::CursorChanged(..)
            | Self::AutoFitColumn { .. }
            | Self::FocusBoundaryExited { .. }
            | Self::RequestContextMenu { .. }
            | Self::ScrollBy { .. }
            | Self::BeginEditOverlay { .. }
            | Self::CloseEditOverlay { .. }
            | Self::RequestValidation { .. }
            | Self::ApplyWrite { .. }
            | Self::RequestClipboardCopy { .. }
            | Self::RequestClipboardCut
            | Self::RequestClipboardPaste
            | Self::WriteSettled { .. }
            | Self::HistoryBarrier { .. }
            | Self::HostUndoRequest
            | Self::HostRedoRequest
            | Self::HistoryConflict(..)
            | Self::AtomicWriteViolated { .. }
            | Self::InvalidateSourceCache => EffectOwner::Host,
        }
    }
    /// Whether this effect should be routed to the engine.
    pub const fn is_engine_effect(self) -> bool {
        matches!(self.owner(), EffectOwner::Engine)
    }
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

    pub const fn capacity(&self) -> usize {
        self.max_capacity
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn remaining(&self) -> usize {
        self.max_capacity - self.items.len()
    }

    pub fn as_slice(&self) -> &[Effect] {
        &self.items
    }

    /// Drains all queued effects in FIFO order while retaining internal buffer capacity.
    pub fn drain(&mut self) -> alloc::vec::Drain<'_, Effect> {
        self.items.drain(..)
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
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
