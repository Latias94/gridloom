//! Consolidated public-API regression tests for second-pass adversarial audit findings
//! (OCC multi-field Row-scope rebasing, `PartialCommit` settlement, receipt bijection,
//! forward-write serialization, cross-engine `FrameToken` isolation, per-field OCC versions,
//! `IdentityFlat` height/reorder symmetry, and scoped resize preview cancel).

use gridloom_core::{
    CellPatch, CellValue, ColId, ColumnDef, ColumnFlags, Count, DataSource, DisplayKey,
    DuplicateTargetPolicy, EditPhase, EditSession, EditSessionId, Effect, EffectQueue, FieldId,
    FrameBuffers, FrameToken, GridEngine, GridError, HistoryBudget, HistoryOwner, HitHint, Input,
    InteractionState, KeyCode, MAX_RESIDENT_ROWS, MeasurementKey, Modifiers, OccurrenceId,
    OverflowError, OwnedValue, PageKey, PinZone, PlanError, PointerButton, PointerId, Read,
    RecordVersion, ReduceContext, RequestId, RouteId, RowId, SUBPX_PER_PX, SourceCapabilities,
    SourceId, TxId, UndoStack, VersionScope, ViewRank, VisualOrigin, WidthPolicy, WriteOutcome,
    WriteTarget, dedup_batch_patches,
};

fn target(row: u64, field: u32, version: u64) -> WriteTarget {
    WriteTarget {
        source: SourceId(1),
        row: RowId(row),
        field: FieldId(field),
        expected_version: RecordVersion(version),
    }
}

fn patch(row: u64, field: u32, before: i64, after: i64, pre_version: u64) -> CellPatch {
    CellPatch {
        target: target(row, field, pre_version),
        before: OwnedValue::Int(before),
        after: OwnedValue::Int(after),
    }
}

fn sample_cols() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 800 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 80 * SUBPX_PER_PX,
            max_subpx: 800 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ]
}

#[test]
fn row_scope_multi_field_undo_and_redo_rebase_all_fields_in_entry_together() {
    // T1 edits Row1.{F0, F1} (v1 -> v2), T2 edits Row1.F0 (v2 -> v3).
    // Undoing T2 (v3 -> v4) must rebase BOTH F0 and F1 of T1 to v4!
    let mut stack = UndoStack::new(HistoryBudget {
        max_entries: 16,
        max_bytes: 8192,
        version_scope: VersionScope::Row,
    });
    assert!(stack.record_committed(
        TxId(1),
        vec![patch(1, 0, 10, 11, 1), patch(1, 1, 20, 21, 1)],
        &[
            (RowId(1), FieldId(0), RecordVersion(2)),
            (RowId(1), FieldId(1), RecordVersion(2)),
        ],
    ));
    assert!(stack.record_committed(
        TxId(2),
        vec![patch(1, 0, 11, 12, 2)],
        &[(RowId(1), FieldId(0), RecordVersion(3))],
    ));
    assert!(stack.confirm_undo(&[(RowId(1), FieldId(0), RecordVersion(4))]));
    let t1_undo = stack.peek_undo_patches().unwrap();
    assert_eq!(t1_undo.len(), 2);
    assert_eq!(t1_undo[0].target.expected_version, RecordVersion(4));
    assert_eq!(t1_undo[1].target.expected_version, RecordVersion(4));

    assert!(stack.confirm_undo(&[
        (RowId(1), FieldId(0), RecordVersion(5)),
        (RowId(1), FieldId(1), RecordVersion(5)),
    ]));
    assert!(stack.confirm_redo(&[
        (RowId(1), FieldId(0), RecordVersion(6)),
        (RowId(1), FieldId(1), RecordVersion(6)),
    ]));
    let t2_redo = stack.peek_redo_patches().unwrap();
    assert_eq!(t2_redo[0].target.expected_version, RecordVersion(6));
}

#[test]
fn receipt_rejects_duplicate_patch_targets_nan_dedup_is_consistent_and_validation_guards_original()
{
    let mut stack = UndoStack::new(HistoryBudget::default());
    assert!(!stack.record_committed(
        TxId(1),
        vec![patch(1, 0, 1, 2, 1), patch(1, 0, 1, 3, 1)],
        &[
            (RowId(1), FieldId(0), RecordVersion(2)),
            (RowId(2), FieldId(0), RecordVersion(2)),
        ],
    ));

    let nan_a = CellPatch {
        target: target(1, 0, 1),
        before: OwnedValue::Float(f64::NAN),
        after: OwnedValue::Float(f64::NAN),
    };
    let nan_b = CellPatch {
        target: target(1, 0, 1),
        before: OwnedValue::Float(f64::NAN),
        after: OwnedValue::Float(42.0),
    };
    let deduped =
        dedup_batch_patches(vec![nan_a, nan_b], DuplicateTargetPolicy::LastWriteWins).unwrap();
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].after, OwnedValue::Float(42.0));

    let mut sess = EditSession {
        session_id: EditSessionId(1),
        target: target(1, 0, 1),
        origin: VisualOrigin {
            occurrence: OccurrenceId(1),
            col: ColId(1),
        },
        original: None,
        draft: OwnedValue::Text(Box::from("x")),
        seed_char: Some('x'),
        draft_rev: 0,
        phase: EditPhase::AwaitingOriginal { composing: false },
    };
    assert!(!sess.is_initialized());
    assert!(!sess.begin_validation(RequestId(7)));
    assert_eq!(sess.phase, EditPhase::AwaitingOriginal { composing: false });
    sess.set_composing(true);
    assert!(sess.is_composing());
    assert_eq!(sess.phase, EditPhase::AwaitingOriginal { composing: true });
}

#[test]
fn partial_commit_records_prefix_clears_stale_redo_serializes_writes_and_rejects_bad_receipts() {
    let token = FrameToken {
        instance_id: 0,
        source: SourceId(1),
        data_rev: 1,
        topology_rev: 0,
        view_epoch: 1,
        layout_epoch: 1,
        frame_id: 1,
    };
    let ctx = ReduceContext {
        token,
        col_order_epoch: 1,
        row_count: 100,
        col_count: 10,
        center_x0_subpx: 100 * i64::from(SUBPX_PER_PX),
        center_x1_subpx: 500 * i64::from(SUBPX_PER_PX),
        can_write_history: true,
        hit: HitHint::BodyCell {
            token,
            rank: ViewRank(0),
            key: DisplayKey::Data(OccurrenceId(10)),
            row: RowId(10),
            version: RecordVersion(1),
            display_col: 1,
            col_id: ColId(2),
            field: FieldId(3),
            editable: true,
        },
    };
    let mut state = InteractionState::new(HistoryOwner::Grid(HistoryBudget::default()), 4096);
    let mut effects = EffectQueue::new(16);

    // 1. IME compose during AwaitingOriginal survives initialize_edit.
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
    let sid = state.edit.as_ref().unwrap().session_id;
    let edit_target = state.edit.as_ref().unwrap().target;
    effects.clear();
    state
        .reduce(Input::ImeComposition { active: true }, &ctx, &mut effects)
        .unwrap();
    assert!(state.initialize_edit(sid, edit_target, OwnedValue::Text(Box::from("old"))));
    assert_eq!(
        state.edit.as_ref().unwrap().phase,
        EditPhase::Draft { composing: true }
    );
    effects.clear();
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
    assert_eq!(effects.as_slice(), []);

    state
        .reduce(Input::ImeComposition { active: false }, &ctx, &mut effects)
        .unwrap();
    state
        .reduce(
            Input::TextInput {
                text: "new",
                ime_composing: false,
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    effects.clear();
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
    let (draft_rev, req_id) = match effects.as_slice()[0] {
        Effect::RequestValidation {
            draft_rev, req_id, ..
        } => (draft_rev, req_id),
        other => panic!("expected RequestValidation, got {other:?}"),
    };
    effects.clear();
    state
        .reduce(
            Input::ValidationReply {
                session_id: sid,
                draft_rev,
                req_id,
                valid: true,
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    let tx1 = match effects.as_slice()[0] {
        Effect::ApplyWrite { tx_id, .. } => tx_id,
        other => panic!("expected ApplyWrite, got {other:?}"),
    };

    // 2. Concurrent paste write while tx1 is in flight under Grid history is rejected.
    let extra_patch = CellPatch {
        target: WriteTarget {
            source: SourceId(1),
            row: RowId(20),
            field: FieldId(3),
            expected_version: RecordVersion(1),
        },
        before: OwnedValue::Int(1),
        after: OwnedValue::Int(2),
    };
    assert_eq!(
        state.submit_paste_write(vec![extra_patch.clone()], true, &mut effects),
        Err(GridError::InvalidInput)
    );

    // 3. Mismatched receipt for RowId(99) does NOT close overlay or drop tx1.
    effects.clear();
    let spoof_dirty = state
        .reduce(
            Input::WriteReply {
                tx_id: tx1,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![(RowId(99), FieldId(3), RecordVersion(2))],
                },
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    assert!(spoof_dirty.is_empty());
    assert_eq!(effects.as_slice(), []);
    assert!(state.edit.is_some());
    assert!(state.in_flight.get(tx1).is_some());

    // Genuine receipt settles tx1 cleanly.
    state
        .reduce(
            Input::WriteReply {
                tx_id: tx1,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![(RowId(10), FieldId(3), RecordVersion(2))],
                },
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    assert!(state.edit.is_none());
    assert_eq!(state.undo().unwrap().undo_len(), 1);

    // Undo tx1 so redo_len == 1.
    effects.clear();
    state
        .reduce(
            Input::KeyDown {
                key: KeyCode::Undo,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    let undo_tx = match effects.as_slice()[0] {
        Effect::ApplyWrite { tx_id, .. } => tx_id,
        other => panic!("expected ApplyWrite, got {other:?}"),
    };
    state
        .reduce(
            Input::WriteReply {
                tx_id: undo_tx,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![(RowId(10), FieldId(3), RecordVersion(3))],
                },
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    assert_eq!(state.undo().unwrap().redo_len(), 1);

    // 4. Duplicate paste target is rejected at submit_paste_write.
    assert!(matches!(
        state.submit_paste_write(
            vec![extra_patch.clone(), extra_patch.clone()],
            false,
            &mut effects
        ),
        Err(GridError::DuplicateWriteTarget { .. })
    ));

    // 5. Non-atomic paste PartialCommit records committed prefix AND clears stale Redo.
    let second_patch = CellPatch {
        target: WriteTarget {
            source: SourceId(1),
            row: RowId(21),
            field: FieldId(3),
            expected_version: RecordVersion(1),
        },
        before: OwnedValue::Int(10),
        after: OwnedValue::Int(20),
    };
    effects.clear();
    let paste_tx = state
        .submit_paste_write(
            vec![extra_patch.clone(), second_patch.clone()],
            false,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    state
        .reduce(
            Input::WriteReply {
                tx_id: paste_tx,
                outcome: WriteOutcome::PartialCommit {
                    committed: vec![(RowId(20), FieldId(3), RecordVersion(2))],
                    failed_target: second_patch.target,
                    actual_version: Some(RecordVersion(9)),
                },
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    assert_eq!(state.undo().unwrap().undo_len(), 1);
    assert_eq!(state.undo().unwrap().redo_len(), 0);
    let recorded = state.undo().unwrap().peek_undo_patches().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].target.row, RowId(20));
    assert_eq!(recorded[0].target.expected_version, RecordVersion(2));
}

#[test]
fn second_pass_audit_engine_invariants() {
    struct FieldVersionedSource {
        id: SourceId,
        rev: u64,
        order_rev: Option<u64>,
        rows: Vec<(RowId, RecordVersion, RecordVersion, &'static str)>,
    }
    struct HugeIdentitySource;

    impl DataSource for HugeIdentitySource {
        fn source_id(&self) -> SourceId {
            SourceId(88)
        }
        fn revision(&self) -> u64 {
            1
        }
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::remote_paged()
        }
        fn count(&self) -> Count {
            Count::Exact((MAX_RESIDENT_ROWS as u64) + 1)
        }
        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            Read::Value(RowId(ordinal + 1))
        }
        fn record_version(&self, _: RowId) -> Read<RecordVersion> {
            Read::Value(RecordVersion(1))
        }
        fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
            Read::Value(CellValue::Null)
        }
    }

    impl DataSource for FieldVersionedSource {
        fn source_id(&self) -> SourceId {
            self.id
        }
        fn revision(&self) -> u64 {
            self.rev
        }
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::local_complete()
        }
        fn count(&self) -> Count {
            Count::Exact(self.rows.len() as u64)
        }
        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            self.rows
                .get(ordinal as usize)
                .map_or(Read::Missing, |r| Read::Value(r.0))
        }
        fn record_version(&self, row: RowId) -> Read<RecordVersion> {
            self.rows
                .iter()
                .find(|r| r.0 == row)
                .map_or(Read::Missing, |r| Read::Value(r.1))
        }
        fn field_version(&self, row: RowId, field: FieldId) -> Read<RecordVersion> {
            self.rows
                .iter()
                .find(|r| r.0 == row)
                .map_or(Read::Missing, |r| {
                    Read::Value(if field.0 == 0 { r.1 } else { r.2 })
                })
        }
        fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
            self.rows
                .iter()
                .find(|r| r.0 == row)
                .map_or(Read::Missing, |r| {
                    Read::Value(if field.0 == 0 {
                        CellValue::Int(r.0.0 as i64)
                    } else {
                        CellValue::Text(r.3)
                    })
                })
        }
        fn locate_row(&self, row: RowId) -> Option<u64> {
            self.rows.iter().position(|r| r.0 == row).map(|i| i as u64)
        }
        fn order_revision(&self) -> Option<u64> {
            self.order_rev
        }
    }

    let mut src = FieldVersionedSource {
        id: SourceId(7),
        rev: 1,
        order_rev: Some(1),
        rows: vec![
            (RowId(1), RecordVersion(11), RecordVersion(101), "a"),
            (RowId(2), RecordVersion(22), RecordVersion(202), "b"),
            (RowId(3), RecordVersion(33), RecordVersion(303), "c"),
        ],
    };
    let mut effects = EffectQueue::new(16);

    // Two engines on the same source (asc vs desc) have distinct instance_ids and reject each other's snapshots.
    let mut eng_asc = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    let mut eng_desc = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_asc.toggle_sort(ColId(1), false);
    eng_desc.toggle_sort(ColId(1), false);
    eng_desc.toggle_sort(ColId(1), false);
    eng_asc.prepare(&src, &mut effects).unwrap();
    eng_desc.prepare(&src, &mut effects).unwrap();
    let mut bufs = FrameBuffers::with_requirements(eng_asc.frame_requirements().unwrap());
    let asc_snap = eng_asc.project_into(&mut bufs).unwrap();
    assert_eq!(
        eng_desc.hit_hint_for(&src, &asc_snap, 10, 35),
        Err(PlanError::StaleFrameToken)
    );
    let asc_hit = eng_asc.hit_test(&asc_snap, 10, 35);
    assert_eq!(
        eng_desc.resolve_hit(&src, asc_hit),
        Err(PlanError::StaleFrameToken)
    );

    // hit_hint_for and plan_paste_patches read per-field version via field_version.
    let hint_col2 = eng_asc.hit_hint_for(&src, &asc_snap, 150, 35).unwrap();
    match hint_col2 {
        HitHint::BodyCell { version, field, .. } => {
            assert_eq!(field, FieldId(1));
            assert_eq!(version, RecordVersion(101));
        }
        other => panic!("expected BodyCell, got {other:?}"),
    }
    let paste_grid = vec![vec![Box::from("pasted")]];
    let patches = eng_asc
        .plan_paste_patches(
            &src,
            ViewRank(0),
            1,
            &paste_grid,
            DuplicateTargetPolicy::RejectConflict,
        )
        .unwrap();
    assert_eq!(patches[0].target.expected_version, RecordVersion(101));

    // Pre-registered measurement for SourceId(99) does NOT leak on first bind of SourceId(7).
    let mut fresh = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    let foreign_key = MeasurementKey {
        source: SourceId(99),
        occurrence: OccurrenceId(1),
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    };
    assert!(fresh.register_measurement_key(foreign_key));
    assert!(
        fresh
            .record_row_measurement(foreign_key, 90 * SUBPX_PER_PX, true)
            .unwrap()
    );
    fresh.prepare(&src, &mut effects).unwrap();
    assert_eq!(fresh.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));

    // Symmetric set/clear row height override on IdentityFlat using live source lease.
    fresh
        .set_row_height_override_with_source(&src, OccurrenceId(1), 60 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(fresh.row_axis().height_at(0), Some(60 * SUBPX_PER_PX));
    fresh
        .clear_row_height_override_with_source(&src, OccurrenceId(1))
        .unwrap();
    assert_eq!(fresh.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));

    // Revision-only prepare (same view_epoch) invalidates stale page tracker slots.
    let ve = fresh.epochs().view_epoch;
    for i in 0..16_u64 {
        fresh
            .page_tracker_mut()
            .register(PageKey {
                source: SourceId(7),
                query_epoch: ve,
                snapshot_rev: 1,
                route: RouteId(0),
                projection_hash: 0,
                start: i * 100,
                limit: 100,
                request_id: RequestId(i + 1),
            })
            .unwrap();
    }
    src.rev = 2;
    fresh.prepare(&src, &mut effects).unwrap();
    assert_eq!(fresh.epochs().view_epoch, ve);
    assert!(fresh.page_tracker().is_empty());

    // Same-count reorder advances view_epoch & clears stale visual selection.
    let col_epoch = fresh.col_order_epoch();
    fresh
        .interaction_mut()
        .selection
        .ranges
        .begin(ve, col_epoch, 1, 0, false);
    assert!(fresh.interaction().selection.ranges.current.is_some());
    src.rev = 3;
    src.order_rev = Some(2);
    src.rows.remove(0);
    src.rows
        .push((RowId(4), RecordVersion(44), RecordVersion(404), "d"));
    fresh.prepare(&src, &mut effects).unwrap();
    assert!(fresh.epochs().view_epoch > ve);
    assert!(fresh.interaction().selection.ranges.current.is_none());
    assert_eq!(fresh.interaction().selection.ranges.stack.len(), 0);

    // Resize preview causing pin demotion preserves visual selection on cancel,
    // and scoped cancel / invalid clear_column_width never disturb another active preview.
    let ve2 = fresh.epochs().view_epoch;
    let ce2 = fresh.col_order_epoch();
    fresh
        .interaction_mut()
        .selection
        .ranges
        .begin(ve2, ce2, 0, 0, false);
    let col1_width = |e: &GridEngine| {
        e.solved_columns()
            .cols
            .iter()
            .find(|c| c.col_id == ColId(1))
            .unwrap()
            .width_subpx
    };
    fresh
        .preview_column_width(ColId(1), 750 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(col1_width(&fresh), 750 * SUBPX_PER_PX);
    fresh
        .apply_grid_effect(Effect::ColumnResizeCancel {
            col: ColId(2),
            original_width_subpx: 100 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(col1_width(&fresh), 750 * SUBPX_PER_PX);
    assert_eq!(
        fresh.clear_column_width(ColId(999)),
        Err(GridError::InvalidInput)
    );
    assert_eq!(col1_width(&fresh), 750 * SUBPX_PER_PX);
    fresh
        .apply_grid_effect(Effect::ColumnResizeCancel {
            col: ColId(1),
            original_width_subpx: 100 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(col1_width(&fresh), 100 * SUBPX_PER_PX);
    assert!(fresh.interaction().selection.ranges.current.is_some());

    // Height override on >MAX_RESIDENT_ROWS IdentityFlat fails cleanly without polluting store.
    let mut huge_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    huge_eng.prepare(&HugeIdentitySource, &mut effects).unwrap();
    assert_eq!(
        huge_eng.set_row_height_override(OccurrenceId(1), 40 * SUBPX_PER_PX),
        Err(GridError::Overflow(OverflowError::RowCountLimit))
    );
    huge_eng.prepare(&HugeIdentitySource, &mut effects).unwrap();
}
