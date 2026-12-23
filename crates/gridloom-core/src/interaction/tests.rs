use crate::{FieldId, RecordVersion, RowId};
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
        .reduce(
            Input::ImeComposition {
                session_id: sid,
                active: true,
            },
            &ctx,
            &mut effects,
        )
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
                session_id,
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
                session_id,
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
    let mut grid_state = InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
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
    assert_eq!(
        stack.record_committed(
            TxId(1),
            vec![make_patch(1, "A", "B")],
            &[(RowId(10), FieldId(3), RecordVersion(2))],
        ),
        HistoryRecordOutcome::Recorded
    );
    assert_eq!(
        stack.record_committed(
            TxId(2),
            vec![make_patch(2, "B", "C")],
            &[(RowId(10), FieldId(3), RecordVersion(3))],
        ),
        HistoryRecordOutcome::Recorded
    );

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
    assert_eq!(
        state.undo.as_mut().unwrap().record_committed(
            TxId(1),
            vec![CellPatch {
                target,
                before: OwnedValue::Int(1),
                after: OwnedValue::Int(2),
            }],
            &[(RowId(10), FieldId(3), RecordVersion(2))],
        ),
        HistoryRecordOutcome::Recorded
    );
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
