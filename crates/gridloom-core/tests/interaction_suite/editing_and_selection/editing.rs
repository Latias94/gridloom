use super::*;

fn open(g: &mut GridEngine, data: &Rows) -> EditSession {
    let hint = hit(g, data, 30, 30);
    g.reduce(down(2), hint, &mut EffectQueue::new(8)).unwrap();
    g.interaction().active_edit().unwrap().clone()
}

fn patch(row: u64) -> CellPatch {
    CellPatch {
        target: WriteTarget {
            source: SOURCE,
            row: RowId(row),
            field: FieldId(0),
            expected_version: RecordVersion(row + 9),
        },
        before: OwnedValue::UInt(0),
        after: OwnedValue::Int(42),
    }
}

fn version(row: u64) -> (RowId, FieldId, RecordVersion) {
    (RowId(row), FieldId(0), RecordVersion(row + 10))
}

fn committed(tx_id: TxId) -> Input<'static> {
    Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![version(1)],
        },
    }
}

fn submit(g: &mut GridEngine, patches: Vec<CellPatch>, atomic: bool) -> TxId {
    g.submit_paste_write(patches, atomic, &mut EffectQueue::new(2))
        .unwrap()
}

fn capacity_retry(g: &mut GridEngine, input: Input<'_>, needed: usize) -> Vec<Effect> {
    let state = g.interaction().clone();
    let token = g.current_token();
    let mut q = EffectQueue::new(needed);
    q.try_push_slice(&[Effect::RequestClipboardCut]).unwrap();
    let original = q.clone();
    let err = g.reduce(input.clone(), HitHint::Empty, &mut q).unwrap_err();
    assert_eq!(err.required, needed);
    assert_eq!(q, original);
    assert_eq!(g.interaction(), &state);
    assert_eq!(g.current_token(), token);
    q.clear();
    g.reduce(input, HitHint::Empty, &mut q).unwrap();
    q.as_slice().to_vec()
}

#[test]
fn incompatible_column_mutations_are_atomic() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_column_width(ColId(0), 90 * PX).unwrap();
    g.begin_selection_range(0, 0, false);
    open(&mut g, &data);
    let before = format!("{g:?}");
    for change in 0..5 {
        let mut cols = g.columns().to_vec();
        match change {
            0 => {
                cols.remove(0);
            }
            1 => cols[0].visible = false,
            2 => cols[0].field = FieldId(4),
            3 => cols[0].flags = ColumnFlags::NONE,
            _ => {}
        }
        let result = if change == 4 {
            g.set_column_visible(ColId(0), false)
        } else {
            g.set_columns(cols)
        };
        assert_eq!(result, Err(GridError::ActiveEditConflict));
        assert_eq!(format!("{g:?}"), before);
    }
    g.set_column_visible(ColId(1), false).unwrap();
    assert!(g.interaction().active_edit().is_some());
}

#[test]
fn editor_session_fence_and_typed_commit() {
    let data = Rows::default();
    let mut g = grid(&data);
    let stale = open(&mut g, &data).session_id;
    dispatch(&mut g, key(KeyCode::Escape));
    let events = || {
        [
            Input::TextInput {
                session_id: stale,
                text: "old",
                ime_composing: true,
            },
            Input::ImeComposition {
                session_id: stale,
                active: true,
            },
            Input::SetDraftValue {
                session_id: stale,
                value: OwnedValue::Bool(true),
                ime_composing: false,
            },
        ]
    };
    for input in events() {
        assert_eq!(dispatch(&mut g, input), []);
    }
    let edit = open(&mut g, &data);
    let session_id = edit.session_id;
    assert_ne!(session_id, stale);
    for input in events() {
        assert_eq!(
            g.reduce(input, HitHint::Empty, &mut EffectQueue::new(0)),
            Ok(DirtyFlags::NONE)
        );
        assert_eq!(g.interaction().active_edit(), Some(&edit));
    }
    dispatch(
        &mut g,
        Input::TextInput {
            session_id,
            text: "4",
            ime_composing: false,
        },
    );
    assert_eq!(
        g.interaction().active_edit().unwrap().draft,
        OwnedValue::Text("4".into())
    );
    dispatch(
        &mut g,
        Input::SetDraftValue {
            session_id,
            value: OwnedValue::Int(42),
            ime_composing: true,
        },
    );
    assert_eq!(
        g.interaction().active_edit().unwrap().phase,
        EditPhase::AwaitingOriginal { composing: true }
    );
    assert!(g.initialize_edit(session_id, edit.target, OwnedValue::UInt(0)));
    assert_eq!(dispatch(&mut g, key(KeyCode::Enter)), []);
    dispatch(
        &mut g,
        Input::ImeComposition {
            session_id,
            active: false,
        },
    );
    let Effect::RequestValidation {
        draft_rev, req_id, ..
    } = dispatch(&mut g, key(KeyCode::Enter))[0]
    else {
        panic!()
    };
    let Effect::ApplyWrite { tx_id, .. } = dispatch(
        &mut g,
        Input::ValidationReply {
            session_id,
            draft_rev,
            req_id,
            valid: true,
        },
    )[0] else {
        panic!()
    };
    assert_eq!(
        g.interaction().in_flight.get(tx_id).unwrap().patches,
        [patch(1)]
    );
    let effects = capacity_retry(&mut g, committed(tx_id), 4);
    assert!(effects.contains(&Effect::CloseEditOverlay { session_id }));
    assert!(effects.contains(&Effect::WriteSettled { tx_id }));
    assert!(g.interaction().active_edit().is_none());
    let settled = g.take_write_settlement(tx_id).unwrap();
    assert_eq!(settled.session_id, Some(session_id));
    assert_eq!(settled.origin_kind, WriteOriginKind::Edit);
    assert_eq!(settled.committed[0].patch, patch(1));
}

#[test]
fn typed_paste_validates_before_conversion_and_skips_only_rejected_cells() {
    let mut data = Rows::default();
    let g = grid(&data);
    let token = g.current_token();
    let cells = vec![vec!["42".into(), "skip".into(), "-7".into()]];
    let plan =
        |data: &Rows, convert: &mut dyn FnMut(ColId, FieldId, &str) -> Option<OwnedValue>| {
            g.plan_paste_patches_with(
                data,
                token,
                (ViewRank(0), 0),
                &cells,
                DuplicateTargetPolicy::RejectConflict,
                SyntheticRowPastePolicy::Reject,
                convert,
            )
        };
    let mut seen = vec![];
    let patches = plan(&data, &mut |col, field, raw| {
        seen.push((col, field));
        raw.parse().ok().map(OwnedValue::Int)
    })
    .unwrap();
    assert_eq!(
        seen,
        [
            (ColId(0), FieldId(0)),
            (ColId(1), FieldId(1)),
            (ColId(2), FieldId(2))
        ]
    );
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0], patch(1));
    assert_eq!(patches[1].target.field, FieldId(2));
    assert_eq!(patches[1].after, OwnedValue::Int(-7));
    data.rev += 1;
    assert!(plan(&data, &mut |_, _, _| panic!()).is_err());
}

#[test]
fn verified_receipts_preserve_patch_order_and_atomic_violation_details() {
    let mut g = grid(&Rows::default());
    let target = patch(2).target;
    let tx_id = submit(&mut g, vec![patch(1), patch(2)], true);
    assert_eq!(dispatch(&mut g, committed(tx_id)), []);
    assert!(g.take_write_settlement(tx_id).is_none());
    let reply = Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![version(2), version(1)],
        },
    };
    assert!(capacity_retry(&mut g, reply.clone(), 3).contains(&Effect::WriteSettled { tx_id }));
    assert_eq!(dispatch(&mut g, reply), []);
    let s = g.take_write_settlement(tx_id).unwrap();
    assert_eq!(s.source, SOURCE);
    assert!(s.atomic);
    assert_eq!(s.version_scope, VersionScope::Field);
    assert_eq!(s.origin_kind, WriteOriginKind::Paste);
    assert_eq!(s.outcome, SettlementOutcome::Committed);
    assert_eq!(
        s.committed,
        [1, 2].map(|i| CommittedPatch {
            patch: patch(i),
            new_version: version(i).2
        })
    );
    for atomic in [true, false] {
        let tx_id = submit(&mut g, vec![patch(1), patch(2)], atomic);
        let reply = Input::WriteReply {
            tx_id,
            outcome: WriteOutcome::PartialCommit {
                committed: vec![version(1)],
                failed_target: target,
                actual_version: None,
            },
        };
        let effects = capacity_retry(&mut g, reply, if atomic { 4 } else { 3 });
        assert!(effects.contains(&Effect::WriteSettled { tx_id }));
        assert_eq!(
            effects.contains(&Effect::AtomicWriteViolated {
                tx_id,
                target,
                actual_version: None
            }),
            atomic
        );
        let s = g.take_write_settlement(tx_id).unwrap();
        assert_eq!(
            s.outcome,
            SettlementOutcome::PartialCommit {
                failed_target: target,
                actual_version: None,
                atomic_violation: atomic
            }
        );
        assert_eq!(
            s.committed,
            [CommittedPatch {
                patch: patch(1),
                new_version: version(1).2
            }]
        );
    }
    let actual_version = Some(RecordVersion(99));
    for (outcome, expected) in [
        (
            WriteOutcome::Conflict {
                target,
                actual_version,
            },
            SettlementOutcome::Conflict {
                target,
                actual_version,
            },
        ),
        (
            WriteOutcome::CancelledByBackend,
            SettlementOutcome::CancelledByBackend,
        ),
    ] {
        let tx_id = submit(&mut g, vec![patch(2)], true);
        assert_eq!(
            capacity_retry(&mut g, Input::WriteReply { tx_id, outcome }, 1),
            [Effect::WriteSettled { tx_id }]
        );
        let s = g.take_write_settlement(tx_id).unwrap();
        assert_eq!(s.committed, []);
        assert_eq!(s.outcome, expected);
    }
}

#[test]
fn settlement_fifo_eviction_drain_and_source_switch() {
    let mut data = Rows::default();
    let mut g = grid(&data);
    let mut ids = vec![];
    for _ in 0..257 {
        let tx = submit(&mut g, vec![patch(1)], true);
        dispatch(&mut g, committed(tx));
        ids.push(tx);
    }
    assert!(g.take_write_settlement(ids[0]).is_none());
    assert_eq!(
        g.take_write_settlement(ids[7]).unwrap().tx_id,
        ids.remove(7)
    );
    let drained = g.drain_write_settlements();
    assert_eq!(
        drained.iter().map(|s| s.tx_id).collect::<Vec<_>>(),
        ids[1..]
    );
    assert_eq!(g.drain_write_settlements(), []);
    let tx = submit(&mut g, vec![patch(1)], true);
    dispatch(&mut g, committed(tx));
    data.id = SourceId(18);
    prepare(&mut g, &data);
    assert_eq!(g.drain_write_settlements(), []);
}

#[test]
fn over_budget_barrier_clears_both_stacks_and_is_retryable() {
    let budget = HistoryBudget {
        max_bytes: 512,
        ..HistoryBudget::default()
    };
    let large = CellPatch {
        after: OwnedValue::Text("w".repeat(1024).into()),
        ..patch(1)
    };
    let mut stack = UndoStack::new(budget);
    for i in 1..=2 {
        assert_eq!(
            stack.record_committed(TxId(i), vec![patch(i)], &[version(i)]),
            HistoryRecordOutcome::Recorded
        );
    }
    assert!(stack.confirm_undo(&[(RowId(2), FieldId(0), RecordVersion(13))]));
    let before = stack.clone();
    assert_eq!(
        stack.record_committed(TxId(3), vec![patch(1)], &[]),
        HistoryRecordOutcome::InvalidReceipt
    );
    assert_eq!(stack, before);
    assert_eq!(
        stack.record_committed(TxId(3), vec![large.clone()], &[version(1)]),
        HistoryRecordOutcome::SkippedOverBudget
    );
    assert_eq!(stack, UndoStack::new(budget));
    for disabled in [
        HistoryBudget {
            max_entries: 0,
            ..budget
        },
        HistoryBudget {
            max_bytes: 0,
            ..budget
        },
    ] {
        assert_eq!(
            UndoStack::new(disabled).record_committed(TxId(4), vec![patch(1)], &[version(1)]),
            HistoryRecordOutcome::Disabled
        );
    }
    let mut g = grid(&Rows::default()).with_history_owner(HistoryOwner::Grid(budget));
    let first = submit(&mut g, vec![patch(1)], true);
    dispatch(&mut g, committed(first));
    assert_eq!(g.interaction().undo().unwrap().undo_len(), 1);
    let tx_id = submit(&mut g, vec![large], true);
    let effects = capacity_retry(&mut g, committed(tx_id), 4);
    assert!(effects.contains(&Effect::HistoryBarrier { tx_id }));
    assert_eq!(g.interaction().undo().unwrap().undo_len(), 0);
    assert_eq!(dispatch(&mut g, key(KeyCode::Undo)), []);
}
