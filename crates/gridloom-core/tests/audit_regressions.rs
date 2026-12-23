//! Consolidated public-API regression tests for second-pass adversarial audit findings
//! (OCC multi-field Row-scope rebasing, `PartialCommit` settlement, receipt bijection,
//! forward-write serialization, cross-engine `FrameToken` isolation, per-field OCC versions,
//! `IdentityFlat` height/reorder symmetry, and scoped resize preview cancel).

use gridloom_core::{
    CellPatch, CellValue, ColId, ColumnDef, ColumnFlags, Count, DataSource, DisplayKey,
    DuplicateTargetPolicy, EditPhase, EditSession, EditSessionId, Effect, EffectQueue, ExpandDepth,
    FieldId, FilterExpr, FilterId, FilterOp, FocusTarget, FrameBuffers, FrameToken, GridEngine,
    GridError, HeightMutationStatus, HistoryBudget, HistoryOwner, HitHint, Input, InteractionState,
    KeyCode, MeasureTarget, MeasurementKey, Modifiers, OccurrenceId, OwnedValue, PageKey,
    PageRoute, ParentMatchPolicy, PinZone, PlanError, PointerButton, PointerId, Read,
    RecordVersion, ReduceContext, RequestId, RowId, SUBPX_PER_PX, ScaleQ16, SourceCapabilities,
    SourceId, SubPx, SubtreeCoverage, TreeNodeMeta, TreeTopologySource, TxId, UndoStack,
    VersionScope, ViewRank, Viewport, VisualOrigin, WidthPolicy, WriteOutcome, WriteTarget,
    dedup_batch_patches,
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
    assert_eq!(
        stack.record_committed(
            TxId(1),
            vec![patch(1, 0, 10, 11, 1), patch(1, 1, 20, 21, 1)],
            &[
                (RowId(1), FieldId(0), RecordVersion(2)),
                (RowId(1), FieldId(1), RecordVersion(2)),
            ],
        ),
        gridloom_core::HistoryRecordOutcome::Recorded
    );
    assert_eq!(
        stack.record_committed(
            TxId(2),
            vec![patch(1, 0, 11, 12, 2)],
            &[(RowId(1), FieldId(0), RecordVersion(3))],
        ),
        gridloom_core::HistoryRecordOutcome::Recorded
    );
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
    assert_eq!(
        stack.record_committed(
            TxId(1),
            vec![patch(1, 0, 1, 2, 1), patch(1, 0, 1, 3, 1)],
            &[
                (RowId(1), FieldId(0), RecordVersion(2)),
                (RowId(2), FieldId(0), RecordVersion(2)),
            ],
        ),
        gridloom_core::HistoryRecordOutcome::InvalidReceipt
    );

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
        order_rev: None,
        membership_rev: None,
        topology_rev: 0,
        semantic_rev: 0,
        query_epoch: 1,
        paging_epoch: 1,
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
        hit: HitHint::Cell {
            band: gridloom_core::VerticalBand::Body,
            token,
            rank: ViewRank(0),
            key: DisplayKey::Data(OccurrenceId(10)),
            row: Some(RowId(10)),
            version: Some(RecordVersion(1)),
            visual_col: 1,
            col_id: ColId(2),
            field: FieldId(3),
            editable: true,
        },
        ..ReduceContext::default()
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
        .reduce(
            Input::ImeComposition {
                session_id: sid,
                active: true,
            },
            &ctx,
            &mut effects,
        )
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
        .reduce(
            Input::ImeComposition {
                session_id: sid,
                active: false,
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    state
        .reduce(
            Input::TextInput {
                session_id: sid,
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
            Count::Exact(300_000_000)
        }
        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            assert!(
                ordinal < 2,
                "preparing sparse heights must not scan source rows"
            );
            Read::Value(RowId(ordinal + 1))
        }
        fn locate_row(&self, row: RowId) -> Option<u64> {
            row.0
                .checked_sub(1)
                .filter(|rank| *rank < self.count().known_floor())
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
        HitHint::Cell { version, field, .. } => {
            assert_eq!(field, FieldId(1));
            assert_eq!(version, Some(RecordVersion(101)));
        }
        other => panic!("expected BodyCell, got {other:?}"),
    }
    let paste_grid = vec![vec![Box::from("pasted")]];
    let patches = eng_asc
        .plan_paste_patches(
            &src,
            eng_asc.current_token(),
            (ViewRank(0), 1),
            &paste_grid,
            DuplicateTargetPolicy::RejectConflict,
            gridloom_core::SyntheticRowPastePolicy::Reject,
        )
        .unwrap();
    assert_eq!(patches[0].target.expected_version, RecordVersion(101));

    // Pre-registered measurement for SourceId(99) does NOT leak on first bind of SourceId(7).
    let mut fresh = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    let foreign_key = MeasurementKey {
        source: SourceId(99),
        target: MeasureTarget::Data(OccurrenceId(1)),
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    };
    assert!(fresh.register_measurement_key(foreign_key));
    assert_eq!(
        fresh
            .record_row_measurement(foreign_key, 90 * SUBPX_PER_PX, true)
            .unwrap(),
        Some(HeightMutationStatus::PendingUnlocated)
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
    let paging_epoch = fresh.epochs().paging_epoch;
    for i in 0..16_u64 {
        fresh
            .page_tracker_mut()
            .register(PageKey {
                source: SourceId(7),
                paging_epoch,
                snapshot_rev: 1,
                route: PageRoute::Flat,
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
    assert!(fresh.begin_selection_range(1, 0, false));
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
    assert!(fresh.begin_selection_range(0, 0, false));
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
            gesture_id: 0,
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
            gesture_id: 0,
            col: ColId(1),
            original_width_subpx: 100 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(col1_width(&fresh), 100 * SUBPX_PER_PX);
    assert!(fresh.interaction().selection.ranges.current.is_some());

    // Sparse height overrides on a huge identity view remain bounded through prepare.
    let mut huge_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    huge_eng.prepare(&HugeIdentitySource, &mut effects).unwrap();
    assert_eq!(
        huge_eng.set_row_height_override(OccurrenceId(1), 40 * SUBPX_PER_PX),
        Ok(HeightMutationStatus::PendingUnlocated)
    );
    assert_eq!(huge_eng.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));
    huge_eng.prepare(&HugeIdentitySource, &mut effects).unwrap();
    assert_eq!(huge_eng.row_axis().height_at(0), Some(40 * SUBPX_PER_PX));
    assert_eq!(huge_eng.row_axis().len(), 300_000_000);
    let last = MeasurementKey {
        source: HugeIdentitySource.source_id(),
        target: MeasureTarget::Data(OccurrenceId(300_000_000)),
        ..foreign_key
    };
    assert!(huge_eng.register_measurement_key(last));
    assert_eq!(
        huge_eng
            .record_row_measurement_with_source(&HugeIdentitySource, last, u32::MAX, true)
            .unwrap(),
        Some(HeightMutationStatus::Applied)
    );
    huge_eng.prepare(&HugeIdentitySource, &mut effects).unwrap();
    let last_rank = 299_999_999;
    assert_eq!(huge_eng.row_axis().height_at(last_rank), Some(u32::MAX));
    let start = huge_eng.row_axis().prefix(last_rank).unwrap();
    assert_eq!(
        huge_eng.row_axis().locate(start),
        Some((last_rank, SubPx::ZERO))
    );
    assert!(huge_eng.row_axis().logical_index_bytes() < 1024);
}

struct DeclaredScopeSource {
    id: SourceId,
    rev: u64,
    scope: Option<VersionScope>,
}

impl DataSource for DeclaredScopeSource {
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
        Count::Exact(2)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < 2 {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0
            .checked_sub(1)
            .filter(|rank| *rank < self.count().known_floor())
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        Read::Value(RecordVersion(1))
    }
    fn version_scope(&self) -> Option<VersionScope> {
        self.scope
    }
    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Int(row.0 as i64))
    }
}

struct DeepChainTree {
    len: u32,
}

impl TreeTopologySource for DeepChainTree {
    fn topology_revision(&self) -> u64 {
        1
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(u64::from(self.len))
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        if slot >= self.len {
            return Read::Missing;
        }
        Read::Value(TreeNodeMeta {
            occurrence: OccurrenceId(u64::from(slot) + 1),
            row: RowId(u64::from(slot) + 1),
            parent: slot.checked_sub(1).map(|p| OccurrenceId(u64::from(p) + 1)),
            sibling_rank: 0,
            has_children: slot + 1 < self.len,
            child_coverage: SubtreeCoverage::Complete,
        })
    }
    fn root_count(&self) -> Count {
        Count::Exact(1)
    }
    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        if index == 0 {
            self.occurrence_at(0)
        } else {
            Read::Missing
        }
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(u64::from(parent.0 >= 1 && parent.0 < u64::from(self.len)))
    }
    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        if index == 0 && parent.0 >= 1 && parent.0 < u64::from(self.len) {
            self.occurrence_at(parent.0 as u32)
        } else {
            Read::Missing
        }
    }
    fn node(&self, occ: OccurrenceId) -> Read<TreeNodeMeta> {
        occ.0
            .checked_sub(1)
            .and_then(|s| u32::try_from(s).ok())
            .map_or(Read::Missing, |s| self.occurrence_at(s))
    }
    fn is_preorder_dense(&self) -> bool {
        true
    }
}

impl DataSource for DeepChainTree {
    fn source_id(&self) -> SourceId {
        SourceId(77)
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(u64::from(self.len))
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < u64::from(self.len) {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        Read::Value(RecordVersion(1))
    }
    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Int(row.0 as i64))
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        Some(self)
    }
}

#[test]
fn final_convergence_invariants() {
    let mut effects = EffectQueue::new(32);
    let field_src = DeclaredScopeSource {
        id: SourceId(60),
        rev: 1,
        scope: Some(VersionScope::Field),
    };
    let row_src = DeclaredScopeSource {
        id: SourceId(61),
        rev: 1,
        scope: Some(VersionScope::Row),
    };
    let mut unspec_src = DeclaredScopeSource {
        id: SourceId(62),
        rev: 1,
        scope: None,
    };

    // P0: Grid HistoryBudget::Row MUST be rejected against a Field-versioned DataSource
    // both at prepare() and at set_history_owner().
    let mut grid_row_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_history_owner(HistoryOwner::Grid(HistoryBudget::default()));
    assert_eq!(
        grid_row_eng.prepare(&field_src, &mut effects).err(),
        Some(GridError::InvalidInput)
    );
    let mut host_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    host_eng.prepare(&field_src, &mut effects).unwrap();
    assert_eq!(
        host_eng.set_history_owner(HistoryOwner::Grid(HistoryBudget::default())),
        Err(GridError::InvalidInput)
    );
    host_eng
        .set_history_owner(HistoryOwner::Grid(HistoryBudget {
            version_scope: VersionScope::Field,
            ..HistoryBudget::default()
        }))
        .unwrap();

    // P1-A: Unbound GridEngine rejects submit_paste_write before first prepare(),
    // and even a cloned InteractionState from an unbound engine refuses writes.
    let mut unbound = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_history_owner(HistoryOwner::Grid(HistoryBudget::default()));
    assert_eq!(
        unbound.submit_paste_write(vec![patch(1, 0, 1, 2, 1)], true, &mut effects),
        Err(GridError::InvalidInput)
    );
    assert_eq!(
        unbound.interaction().clone().submit_paste_write(
            vec![patch(1, 0, 1, 2, 1)],
            true,
            &mut effects
        ),
        Err(GridError::InvalidInput)
    );

    // P2-1: Explicit set_version_scope survives same-source prepare() when source returns None,
    // and cannot downgrade an authoritative Row-scoped source.
    let mut scope_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    scope_eng.prepare(&unspec_src, &mut effects).unwrap();
    scope_eng.set_version_scope(Some(VersionScope::Row));
    assert_eq!(
        scope_eng.interaction().effective_version_scope(),
        VersionScope::Row
    );
    unspec_src.rev = 2;
    scope_eng.prepare(&unspec_src, &mut effects).unwrap();
    assert_eq!(
        scope_eng.interaction().effective_version_scope(),
        VersionScope::Row
    );
    scope_eng.set_version_scope(Some(VersionScope::Field));
    scope_eng.prepare(&row_src, &mut effects).unwrap();
    assert_eq!(
        scope_eng.interaction().effective_version_scope(),
        VersionScope::Row
    );

    // P1-B: Diverged preview order refuses writing preview-indexed ranges via BodyCell click or ArrowRight.
    let mut div_cols = sample_cols();
    div_cols.swap(0, 1); // schema: [ColId(2)(Center), ColId(1)(Left)] -> initial display [1, 2]
    let mut div_eng = GridEngine::new(div_cols, 24 * SUBPX_PER_PX).unwrap();
    div_eng
        .set_viewport(Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            ..Viewport::default()
        })
        .unwrap();
    div_eng.prepare(&row_src, &mut effects).unwrap();
    assert_eq!(div_eng.solved_columns().cols[0].col_id, ColId(1));
    div_eng
        .preview_column_width(ColId(1), 750 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(div_eng.solved_columns().cols[0].col_id, ColId(2));
    let req = div_eng.frame_requirements().unwrap();
    let mut bufs = FrameBuffers::with_requirements(req);
    let div_tok = div_eng.project_into(&mut bufs).unwrap().token;
    let body_hit = HitHint::Cell {
        band: gridloom_core::VerticalBand::Body,
        token: div_tok,
        rank: ViewRank(0),
        key: DisplayKey::Data(OccurrenceId::from_flat_row(RowId(1))),
        row: Some(RowId(1)),
        version: Some(RecordVersion(1)),
        visual_col: 0,
        col_id: ColId(2),
        field: FieldId(1),
        editable: true,
    };
    effects.clear();
    assert!(
        div_eng
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(1),
                    x_subpx: 10 * i64::from(SUBPX_PER_PX),
                    y_subpx: 0,
                    button: PointerButton::Primary,
                    click_count: 1,
                    modifiers: Modifiers::NONE,
                },
                body_hit,
                &mut effects,
            )
            .unwrap()
            .is_empty()
    );
    assert!(div_eng.interaction().selection.ranges.current.is_none());
    div_eng.cancel_column_width_preview().unwrap();

    // P2-2 & P2-3 & P2-9: Implicit cancel restores saved_scroll_x; delayed source-A cancel cannot
    // cancel source-B's active preview on same ColId; clamped zero-delta Flex drag preserves Flex.
    let mut scroll_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    scroll_eng
        .set_viewport(Viewport {
            width_subpx: 300 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            ..Viewport::default()
        })
        .unwrap();
    scroll_eng
        .set_column_width(ColId(2), 600 * SUBPX_PER_PX)
        .unwrap();
    scroll_eng.prepare(&row_src, &mut effects).unwrap();
    scroll_eng.scroll_by(200 * i64::from(SUBPX_PER_PX), 0);
    let saved_x = scroll_eng.viewport().scroll_x;
    assert!(saved_x.0 > 0);
    scroll_eng
        .preview_column_width(ColId(2), 100 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(scroll_eng.viewport().scroll_x, SubPx::ZERO);
    scroll_eng.set_column_visible(ColId(1), false).unwrap();
    assert_eq!(scroll_eng.viewport().scroll_x, saved_x);
    scroll_eng.set_column_visible(ColId(1), true).unwrap();
    scroll_eng.clear_column_width(ColId(2)).unwrap();

    // P2-3: Source A drag gesture_id=1 -> switch to B -> start drag gesture_id=2 -> old cancel(1) ignored!
    scroll_eng
        .set_viewport(Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            ..Viewport::default()
        })
        .unwrap();
    let req_a = scroll_eng.frame_requirements().unwrap();
    let mut bufs_a = FrameBuffers::with_requirements(req_a);
    let tok_a = scroll_eng.project_into(&mut bufs_a).unwrap().token;
    let handle_a = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: tok_a,
        col_id: ColId(1),
        pin: PinZone::Left,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    effects.clear();
    scroll_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 100 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            handle_a,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    scroll_eng
        .reduce(
            Input::PointerMove {
                pointer: PointerId(1),
                x_subpx: 140 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        let _ = scroll_eng.apply_grid_effect(eff).unwrap();
    }
    effects.clear();
    scroll_eng.prepare(&unspec_src, &mut effects).unwrap();
    let stale_cancel = effects
        .as_slice()
        .iter()
        .copied()
        .find(|e| matches!(e, Effect::ColumnResizeCancel { .. }))
        .unwrap();
    // Start a NEW drag on source B for the same ColId(1) BEFORE stale_cancel is replayed.
    let req_b = scroll_eng.frame_requirements().unwrap();
    let mut bufs_b = FrameBuffers::with_requirements(req_b);
    let tok_b = scroll_eng.project_into(&mut bufs_b).unwrap().token;
    let handle_b = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: tok_b,
        col_id: ColId(1),
        pin: PinZone::Left,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    effects.clear();
    scroll_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(2),
                x_subpx: 100 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            handle_b,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    scroll_eng
        .reduce(
            Input::PointerMove {
                pointer: PointerId(2),
                x_subpx: 180 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        let _ = scroll_eng.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(
        scroll_eng.solved_columns().cols[0].width_subpx,
        180 * SUBPX_PER_PX
    );
    // Replaying source A's delayed cancel MUST NOT disturb source B's active preview!
    scroll_eng.apply_grid_effect(stale_cancel).unwrap();
    assert_eq!(
        scroll_eng.solved_columns().cols[0].width_subpx,
        180 * SUBPX_PER_PX
    );

    // P2-9: Flex column already at max_subpx=800px dragged to 830px -> clamped width unchanged -> manual_width stays None.
    let mut max_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    max_eng
        .set_viewport(Viewport {
            width_subpx: 1_000 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            ..Viewport::default()
        })
        .unwrap();
    max_eng.prepare(&row_src, &mut effects).unwrap();
    assert_eq!(
        max_eng.solved_columns().cols[1].width_subpx,
        800 * SUBPX_PER_PX
    );
    max_eng
        .apply_grid_effect(Effect::ColumnResizeCommit {
            gesture_id: 1,
            col: ColId(2),
            width_subpx: 830 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(max_eng.manual_width(ColId(2)), None);

    // P2-4: Pre-bind source-scoped overrides for A and B never overwrite each other.
    let mut multi_unbound = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    multi_unbound
        .set_row_height_override_with_source(&row_src, OccurrenceId(1), 90 * SUBPX_PER_PX)
        .unwrap();
    multi_unbound
        .set_row_height_override_with_source(&field_src, OccurrenceId(1), 60 * SUBPX_PER_PX)
        .unwrap();
    multi_unbound.prepare(&row_src, &mut effects).unwrap();
    assert_eq!(
        multi_unbound.row_axis().height_at(0),
        Some(90 * SUBPX_PER_PX)
    );

    // P2-5 & P2-6: Exact u32 depth toggle at depth 70_000 AND unmaterialized ParentMatchPolicy toggle.
    let deep = DeepChainTree { len: 70_005 };
    let mut deep_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::Levels(70_000));
    deep_eng.prepare(&deep, &mut effects).unwrap();
    assert_eq!(deep_eng.prepared().unwrap().row_count(), 70_001);
    deep_eng.toggle_expand(OccurrenceId(70_001));
    deep_eng.prepare(&deep, &mut effects).unwrap();
    assert_eq!(deep_eng.prepared().unwrap().row_count(), 70_002);

    let tiny = DeepChainTree { len: 2 };
    let mut policy_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    policy_eng.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::Equals(gridloom_core::TypedValueKey::Int(1)),
        },
    )));
    policy_eng.prepare(&tiny, &mut effects).unwrap();
    assert_eq!(policy_eng.prepared().unwrap().row_count(), 1);
    policy_eng.set_parent_match_policy(ParentMatchPolicy::IncludeSubtree);
    policy_eng.expand_all();
    policy_eng.toggle_expand(OccurrenceId(1));
    policy_eng.prepare(&tiny, &mut effects).unwrap();
    assert_eq!(policy_eng.prepared().unwrap().row_count(), 1);

    // P2-7 & P2-8: Explicit empty-space click prevents focus_hit_hint resurrection;
    // PointerDown in hot zone without PointerMove does NOT auto-scroll on AnimationTick.
    let mut focus_eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    focus_eng
        .set_viewport(Viewport {
            width_subpx: 800 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            scale: ScaleQ16::ONE,
            ..Viewport::default()
        })
        .unwrap();
    focus_eng.prepare(&row_src, &mut effects).unwrap();
    let req_f = focus_eng.frame_requirements().unwrap();
    let mut bufs_f = FrameBuffers::with_requirements(req_f);
    let tok_f = focus_eng.project_into(&mut bufs_f).unwrap().token;
    let hit_f = HitHint::Cell {
        band: gridloom_core::VerticalBand::Body,
        token: tok_f,
        rank: ViewRank(0),
        key: DisplayKey::Data(OccurrenceId::from_flat_row(RowId(1))),
        row: Some(RowId(1)),
        version: Some(RecordVersion(1)),
        visual_col: 0,
        col_id: ColId(1),
        field: FieldId(0),
        editable: true,
    };
    effects.clear();
    focus_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 790 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            hit_f,
            &mut effects,
        )
        .unwrap();
    // P2-8: AnimationTick before any PointerMove MUST NOT auto-scroll!
    effects.clear();
    let tick_dirty = focus_eng
        .reduce(
            Input::AnimationTick { dt_ms: 16 },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(tick_dirty.is_empty());
    assert_eq!(effects.as_slice(), []);
    focus_eng
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: 790 * i64::from(SUBPX_PER_PX),
                y_subpx: 0,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            hit_f,
            &mut effects,
        )
        .unwrap();
    // Explicit click on empty space clears focus without pending_nav_focus.
    focus_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(2),
                x_subpx: 0,
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert_eq!(focus_eng.interaction().selection.focus, FocusTarget::None);
    assert_eq!(focus_eng.focus_hit_hint(&row_src).unwrap(), HitHint::Empty);
}
