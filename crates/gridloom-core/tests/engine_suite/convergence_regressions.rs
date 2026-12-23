//! Public-API regression tests for convergence audit findings:
//! - Live resize preview isolation from committed layout & `col_order_epoch` (P1-1, P1-2, P1-6, P2-2)
//! - Decoupled `VersionScope`, full `WriteTarget` OCC verification, source-owned paste batches,
//!   Row-scope pre-version consistency, `AtomicWriteViolated`, and `O(P log K)` rebasing (P1-3..5, P2-7..8, P2-13)
//! - `FollowTail` source switch, source-tagged unbound overrides, `IdentityFlat` anchor retention,
//!   pre-prepare `expand_all`/`collapse_all` + `toggle_expand`, coalesced resize `PointerUp`,
//!   hot-zone tick revalidation, `ArrowRight` -> `focus_hit_hint` -> `Space`/`F2`, and stale `PointerDown` rejection.

use gridloom_core::{
    AnchorMode, BoundedStringSink, CellPatch, CellRange, CellValue, ColId, ColumnDef, ColumnFlags,
    Count, DataSource, DisplayKey, DuplicateTargetPolicy, Effect, EffectQueue, FieldId,
    FocusTarget, FrameBuffers, FrameToken, GridEngine, GridError, HistoryBudget, HistoryOwner,
    HitHint, Input, InteractionState, KeyCode, MAX_RESIDENT_ROWS, Modifiers, OccurrenceId,
    OwnedValue, PinZone, PointerButton, PointerId, Read, RecordVersion, ReduceContext, RowId,
    SUBPX_PER_PX, ScaleQ16, SourceCapabilities, SourceId, SubPx, SubtreeCoverage, TreeNodeMeta,
    TreeTopologySource, TsvDialect, TxId, UndoStack, VersionScope, ViewRank, Viewport, WidthPolicy,
    WriteOutcome, WriteTarget,
};

fn px(n: i64) -> i64 {
    n * i64::from(SUBPX_PER_PX)
}

fn viewport_px(w_px: u32, h_px: u32) -> Viewport {
    Viewport {
        width_subpx: w_px * SUBPX_PER_PX,
        height_subpx: h_px * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    }
}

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

#[derive(Clone)]
struct SimpleFlatSource {
    id: SourceId,
    rev: u64,
    order_rev: Option<u64>,
    rows: Vec<(RowId, RecordVersion, RecordVersion, &'static str)>,
}

impl DataSource for SimpleFlatSource {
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

struct HugeSourceB;

impl DataSource for HugeSourceB {
    fn source_id(&self) -> SourceId {
        SourceId(99)
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::remote_paged()
    }
    fn count(&self) -> Count {
        Count::Exact((MAX_RESIDENT_ROWS as u64) + 5)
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

struct TinyTree {
    nodes: Vec<TreeNodeMeta>,
}

impl TreeTopologySource for TinyTree {
    fn topology_revision(&self) -> u64 {
        1
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(self.nodes.len() as u64)
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.nodes
            .get(slot as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }
    fn root_count(&self) -> Count {
        Count::Exact(1)
    }
    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        if index == 0 {
            Read::Value(self.nodes[0])
        } else {
            Read::Missing
        }
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(u64::from(parent == OccurrenceId(1)))
    }
    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        if parent == OccurrenceId(1) && index == 0 {
            Read::Value(self.nodes[1])
        } else {
            Read::Missing
        }
    }
    fn node(&self, occ: OccurrenceId) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .find(|n| n.occurrence == occ)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }
    fn is_preorder_dense(&self) -> bool {
        true
    }
}

impl DataSource for TinyTree {
    fn source_id(&self) -> SourceId {
        SourceId(53)
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(2)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        Read::Value(RowId(ordinal + 1))
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        Read::Value(RecordVersion(1))
    }
    fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Int(1))
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        Some(self)
    }
}

#[test]
fn convergence_preview_layout_isolation_and_pin_demotion() {
    let mut effects = EffectQueue::new(32);
    let src_a = SimpleFlatSource {
        id: SourceId(30),
        rev: 1,
        order_rev: Some(1),
        rows: vec![
            (RowId(1), RecordVersion(1), RecordVersion(10), "alpha"),
            (RowId(2), RecordVersion(2), RecordVersion(20), "beta"),
        ],
    };
    let src_b = SimpleFlatSource {
        id: SourceId(31),
        rev: 1,
        order_rev: Some(1),
        rows: vec![(RowId(1), RecordVersion(1), RecordVersion(10), "gamma")],
    };

    // P1-1: Preview on a Flex column MUST NOT leak into committed width on viewport resize.
    let flex_cols = vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 1_000 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 1_000 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];
    let mut eng = GridEngine::new(flex_cols, 24 * SUBPX_PER_PX).unwrap();
    eng.set_viewport(viewport_px(800, 200)).unwrap();
    eng.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(eng.solved_columns().cols[0].width_subpx, 700 * SUBPX_PER_PX);
    eng.preview_column_width(ColId(1), 200 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(eng.solved_columns().cols[0].width_subpx, 200 * SUBPX_PER_PX);
    eng.set_viewport(viewport_px(600, 200)).unwrap();
    assert_eq!(eng.manual_width(ColId(1)), None);
    assert_eq!(eng.solved_columns().cols[0].width_subpx, 500 * SUBPX_PER_PX);
    eng.cancel_column_width_preview_for(ColId(1)).unwrap();
    assert_eq!(eng.solved_columns().cols[0].width_subpx, 500 * SUBPX_PER_PX);

    // P1-2 & P1-6: Clearing another column's width during preview compares committed order,
    // and diverging preview order hides visual selections & blocks export/paste until cancelled.
    let demote_cols = vec![
        ColumnDef {
            id: ColId(3),
            field: FieldId(1),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 1_000 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 1_000 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 1_000 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 1,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];
    let mut eng2 = GridEngine::new(demote_cols, 24 * SUBPX_PER_PX).unwrap();
    eng2.set_viewport(viewport_px(800, 200)).unwrap();
    eng2.set_column_width(ColId(2), 650 * SUBPX_PER_PX).unwrap();
    eng2.prepare(&src_a, &mut effects).unwrap();
    let order_ids = |e: &GridEngine| -> Vec<ColId> {
        e.solved_columns().cols.iter().map(|c| c.col_id).collect()
    };
    assert_eq!(order_ids(&eng2), vec![ColId(1), ColId(3), ColId(2)]);
    let ce_before = eng2.col_order_epoch();
    assert!(eng2.begin_selection_range(0, 0, false));
    eng2.preview_column_width(ColId(1), 750 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(order_ids(&eng2), vec![ColId(3), ColId(1), ColId(2)]);

    let req = eng2.frame_requirements().unwrap();
    let mut bufs = FrameBuffers::with_requirements(req);
    let snap = eng2.project_into(&mut bufs).unwrap();
    assert_eq!(snap.selections, []);
    let mut sink = BoundedStringSink::new(1024);
    assert_eq!(
        eng2.export_range_tsv(
            &src_a,
            snap.token,
            CellRange::from_corners(0, 0, 0, 0),
            TsvDialect::Quoted,
            &mut sink,
        ),
        Err(GridError::InvalidInput)
    );
    assert_eq!(
        eng2.plan_paste_patches(
            &src_a,
            snap.token,
            (ViewRank(0), 0),
            &[vec!["x".into()]],
            DuplicateTargetPolicy::RejectConflict,
            gridloom_core::SyntheticRowPastePolicy::Reject,
        ),
        Err(GridError::InvalidInput)
    );

    eng2.clear_column_width(ColId(2)).unwrap();
    assert!(eng2.col_order_epoch() > ce_before);
    assert!(eng2.interaction().selection.ranges.current.is_none());
    eng2.cancel_column_width_preview().unwrap();
    assert_eq!(order_ids(&eng2), vec![ColId(1), ColId(2), ColId(3)]);
    eng2.export_range_tsv(
        &src_a,
        eng2.current_token(),
        CellRange::from_corners(0, 0, 0, 0),
        TsvDialect::Quoted,
        &mut sink,
    )
    .unwrap();
    assert_eq!(sink.as_str(), "1");

    // P2-2: Source switch discards active preview synchronously so deferred cancel cannot restore old scroll_x.
    let mut eng3 = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng3.set_viewport(viewport_px(300, 200)).unwrap();
    eng3.set_column_width(ColId(2), 600 * SUBPX_PER_PX).unwrap();
    eng3.prepare(&src_a, &mut effects).unwrap();
    eng3.scroll_by(px(200), 0);
    assert!(eng3.viewport().scroll_x.0 > 0);
    eng3.preview_column_width(ColId(2), 700 * SUBPX_PER_PX)
        .unwrap();
    effects.clear();
    eng3.prepare(&src_b, &mut effects).unwrap();
    assert_eq!(eng3.viewport().scroll_x, SubPx::ZERO);
    eng3.apply_grid_effect(Effect::ColumnResizeCancel {
        gesture_id: 0,
        col: ColId(2),
        original_width_subpx: 600 * SUBPX_PER_PX,
    })
    .unwrap();
    assert_eq!(eng3.viewport().scroll_x, SubPx::ZERO);
    assert_eq!(
        eng3.solved_columns().cols[1].width_subpx,
        600 * SUBPX_PER_PX
    );
}

#[test]
fn convergence_occ_version_scope_source_ownership_and_linear_rebase() {
    let mut effects = EffectQueue::new(32);
    let src_a = SimpleFlatSource {
        id: SourceId(40),
        rev: 1,
        order_rev: Some(1),
        rows: vec![(RowId(1), RecordVersion(11), RecordVersion(101), "a")],
    };
    let src_b = SimpleFlatSource {
        id: SourceId(41),
        rev: 1,
        order_rev: Some(1),
        rows: vec![(RowId(1), RecordVersion(1), RecordVersion(1), "b")],
    };

    // P1-3: Default HistoryOwner::Host accepts legitimate Field-scoped receipts with distinct versions.
    let mut eng = GridEngine::new(sample_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng.prepare(&src_a, &mut effects).unwrap();
    let patches_a = eng
        .plan_paste_patches(
            &src_a,
            eng.current_token(),
            (ViewRank(0), 0),
            &[vec!["10".into(), "bb".into()]],
            DuplicateTargetPolicy::RejectConflict,
            gridloom_core::SyntheticRowPastePolicy::Reject,
        )
        .unwrap();
    assert_eq!(patches_a.len(), 2);
    effects.clear();
    let tx_host = eng
        .submit_paste_write(patches_a.clone(), true, &mut effects)
        .unwrap();
    effects.clear();
    let dirty = eng
        .reduce(
            Input::WriteReply {
                tx_id: tx_host,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![
                        (RowId(1), FieldId(0), RecordVersion(12)),
                        (RowId(1), FieldId(1), RecordVersion(102)),
                    ],
                },
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(!dirty.is_empty());
    assert!(eng.interaction().in_flight.is_empty());
    assert!(effects.as_slice().contains(&Effect::InvalidateSourceCache));

    // P1-4: Conflict & PartialCommit MUST verify expected_version on failing target.
    effects.clear();
    let tx_occ = eng
        .submit_paste_write(patches_a.clone(), false, &mut effects)
        .unwrap();
    effects.clear();
    let spoof_conflict = eng
        .reduce(
            Input::WriteReply {
                tx_id: tx_occ,
                outcome: WriteOutcome::Conflict {
                    target: WriteTarget {
                        expected_version: RecordVersion(999),
                        ..patches_a[0].target
                    },
                    actual_version: Some(RecordVersion(12)),
                },
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(spoof_conflict.is_empty());
    assert!(eng.interaction().in_flight.get(tx_occ).is_some());
    let spoof_partial = eng
        .reduce(
            Input::WriteReply {
                tx_id: tx_occ,
                outcome: WriteOutcome::PartialCommit {
                    committed: vec![(RowId(1), FieldId(0), RecordVersion(12))],
                    failed_target: WriteTarget {
                        expected_version: RecordVersion(999),
                        ..patches_a[1].target
                    },
                    actual_version: Some(RecordVersion(102)),
                },
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(spoof_partial.is_empty());
    assert!(eng.interaction().in_flight.get(tx_occ).is_some());

    // P1-5: Switching to Source B rejects stale Source A paste batches via GridEngine (and any cloned InteractionState).
    effects.clear();
    eng.prepare(&src_b, &mut effects).unwrap();
    assert_eq!(
        eng.submit_paste_write(patches_a.clone(), true, &mut effects),
        Err(GridError::InvalidInput)
    );
    let mut cloned_interaction = eng.interaction().clone();
    assert_eq!(
        cloned_interaction.submit_paste_write(patches_a, true, &mut effects),
        Err(GridError::InvalidInput)
    );

    // P2-7: Under VersionScope::Row, inconsistent pre-commit versions on the same row are rejected.
    let mut row_stack = UndoStack::new(HistoryBudget {
        max_entries: 16,
        max_bytes: 64 * 1024,
        version_scope: VersionScope::Row,
    });
    assert_eq!(
        row_stack.record_committed(
            TxId(1),
            vec![patch(1, 0, 1, 2, 3), patch(1, 1, 1, 2, 2)],
            &[
                (RowId(1), FieldId(0), RecordVersion(4)),
                (RowId(1), FieldId(1), RecordVersion(4)),
            ],
        ),
        gridloom_core::HistoryRecordOutcome::InvalidReceipt
    );

    // P2-8: Atomic paste receiving PartialCommit emits AtomicWriteViolated (NOT HistoryConflict(Undo)).
    let mut state = InteractionState::new(
        HistoryOwner::Grid(HistoryBudget {
            max_entries: 16,
            max_bytes: 64 * 1024,
            version_scope: VersionScope::Row,
        }),
        4096,
    );
    let ctx = ReduceContext {
        token: FrameToken {
            instance_id: 1,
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
        },
        col_order_epoch: 1,
        row_count: 10,
        col_count: 2,
        center_x0_subpx: 0,
        center_x1_subpx: px(800),
        can_write_history: true,
        hit: HitHint::Empty,
        ..ReduceContext::default()
    };
    let p1 = patch(1, 0, 1, 2, 1);
    let p2 = patch(2, 0, 1, 2, 1);
    effects.clear();
    let tx_atomic = state
        .submit_paste_write(vec![p1, p2.clone()], true, &mut effects)
        .unwrap();
    effects.clear();
    state
        .reduce(
            Input::WriteReply {
                tx_id: tx_atomic,
                outcome: WriteOutcome::PartialCommit {
                    committed: vec![(RowId(1), FieldId(0), RecordVersion(2))],
                    failed_target: p2.target,
                    actual_version: Some(RecordVersion(9)),
                },
            },
            &ctx,
            &mut effects,
        )
        .unwrap();
    assert!(effects.as_slice().contains(&Effect::AtomicWriteViolated {
        tx_id: tx_atomic,
        target: p2.target,
        actual_version: Some(RecordVersion(9)),
    }));
    assert!(
        !effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::HistoryConflict(_)))
    );

    // P2-13: Linear-logarithmic rebase across multi-row stacked batches preserves exact version links.
    let mut big_stack = UndoStack::new(HistoryBudget {
        max_entries: 16,
        max_bytes: 4 * 1024 * 1024,
        version_scope: VersionScope::Row,
    });
    let batch1: Vec<CellPatch> = (1..=256).map(|r| patch(r, 0, 0, 1, 1)).collect();
    let rec1: Vec<_> = (1..=256)
        .map(|r| (RowId(r), FieldId(0), RecordVersion(2)))
        .collect();
    let batch2: Vec<CellPatch> = (1..=256).map(|r| patch(r, 0, 1, 2, 2)).collect();
    let rec2: Vec<_> = (1..=256)
        .map(|r| (RowId(r), FieldId(0), RecordVersion(3)))
        .collect();
    let undo_rec2: Vec<_> = (1..=256)
        .map(|r| (RowId(r), FieldId(0), RecordVersion(4)))
        .collect();
    assert_eq!(
        big_stack.record_committed(TxId(1), batch1, &rec1),
        gridloom_core::HistoryRecordOutcome::Recorded
    );
    assert_eq!(
        big_stack.record_committed(TxId(2), batch2, &rec2),
        gridloom_core::HistoryRecordOutcome::Recorded
    );
    assert!(big_stack.confirm_undo(&undo_rec2));
    let rebased = big_stack.peek_undo_patches().unwrap();
    assert_eq!(rebased.len(), 256);
    assert!(
        rebased
            .iter()
            .all(|p| p.target.expected_version == RecordVersion(4))
    );
}

#[test]
fn convergence_dataset_anchoring_tree_expand_and_gesture_focus() {
    let mut effects = EffectQueue::new(32);
    let row_h = 24 * SUBPX_PER_PX;

    // P2-1: Source switch under AnchorMode::FollowTail reconciles to tail immediately.
    let src_short = SimpleFlatSource {
        id: SourceId(50),
        rev: 1,
        order_rev: Some(1),
        rows: vec![(RowId(1), RecordVersion(1), RecordVersion(1), "a")],
    };
    let src_tall = SimpleFlatSource {
        id: SourceId(51),
        rev: 1,
        order_rev: Some(1),
        rows: (1..=30)
            .map(|i| (RowId(i), RecordVersion(1), RecordVersion(1), "row"))
            .collect(),
    };
    let mut eng = GridEngine::new(sample_cols(), row_h).unwrap();
    eng.set_viewport(viewport_px(500, 120)).unwrap();
    eng.prepare(&src_short, &mut effects).unwrap();
    eng.set_anchor_mode(AnchorMode::FollowTail);
    eng.prepare(&src_tall, &mut effects).unwrap();
    assert_eq!(
        eng.viewport().scroll_y.0,
        (30 * u64::from(row_h)).saturating_sub(120 * u64::from(SUBPX_PER_PX))
    );

    // P2-3: Unbound source-scoped override does NOT leak into a different >MAX_RESIDENT_ROWS source.
    let mut unbound_eng = GridEngine::new(sample_cols(), row_h).unwrap();
    unbound_eng
        .set_row_height_override_with_source(&src_short, OccurrenceId(1), 90 * SUBPX_PER_PX)
        .unwrap();
    unbound_eng.prepare(&HugeSourceB, &mut effects).unwrap();

    // P2-4: IdentityFlat preserves cached RowId anchor across revision drift when rows are prepended.
    let mut id_src = SimpleFlatSource {
        id: SourceId(52),
        rev: 1,
        order_rev: Some(1),
        rows: (1..=30)
            .map(|i| (RowId(i), RecordVersion(1), RecordVersion(1), "r"))
            .collect(),
    };
    let mut anchor_eng = GridEngine::new(sample_cols(), row_h).unwrap();
    anchor_eng.set_viewport(viewport_px(500, 120)).unwrap();
    anchor_eng.prepare(&id_src, &mut effects).unwrap();
    anchor_eng.scroll_to(
        SubPx::ZERO,
        SubPx(10 * u64::from(row_h)),
        AnchorMode::Anchor,
    );
    anchor_eng.prepare(&id_src, &mut effects).unwrap();
    id_src.rev = 2;
    id_src.order_rev = Some(2);
    id_src
        .rows
        .insert(0, (RowId(999), RecordVersion(1), RecordVersion(1), "new"));
    anchor_eng.prepare(&id_src, &mut effects).unwrap();
    assert_eq!(anchor_eng.viewport().scroll_y.0, 11 * u64::from(row_h));

    // P2-5: expand_all / collapse_all followed by toggle_expand before prepare reflects live policy.
    let tree = TinyTree {
        nodes: vec![
            TreeNodeMeta {
                occurrence: OccurrenceId(1),
                row: RowId(1),
                parent: None,
                sibling_rank: 0,
                has_children: true,
                child_coverage: SubtreeCoverage::Complete,
            },
            TreeNodeMeta {
                occurrence: OccurrenceId(2),
                row: RowId(2),
                parent: Some(OccurrenceId(1)),
                sibling_rank: 0,
                has_children: false,
                child_coverage: SubtreeCoverage::Complete,
            },
        ],
    };
    let mut tree_eng = GridEngine::new(sample_cols(), row_h).unwrap();
    tree_eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(tree_eng.prepared().unwrap().row_count(), 1);
    tree_eng.expand_all();
    tree_eng.toggle_expand(OccurrenceId(1));
    tree_eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(tree_eng.prepared().unwrap().row_count(), 1);
    tree_eng.expand_all();
    tree_eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(tree_eng.prepared().unwrap().row_count(), 2);
    tree_eng.collapse_all();
    tree_eng.toggle_expand(OccurrenceId(1));
    tree_eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(tree_eng.prepared().unwrap().row_count(), 2);

    // P2-9, P2-10, P2-11, P2-12: Resize coalesced PointerUp, zero-delta click, auto-scroll tick revalidation,
    // ArrowRight -> focus_hit_hint -> Space, and stale PointerDown no-op.
    let mut ui_eng = GridEngine::new(sample_cols(), row_h).unwrap();
    ui_eng.set_viewport(viewport_px(800, 200)).unwrap();
    ui_eng.prepare(&src_tall, &mut effects).unwrap();
    let req = ui_eng.frame_requirements().unwrap();
    let mut bufs = FrameBuffers::with_requirements(req);
    let token = ui_eng.project_into(&mut bufs).unwrap().token;

    // P2-9a: Coalesced resize PointerDown -> PointerUp at +30px commits initial+30px.
    let handle_hit = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token,
        col_id: ColId(2),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: px(100),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            handle_hit,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: px(130),
                y_subpx: 0,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(effects.as_slice().contains(&Effect::ColumnResizeCommit {
        gesture_id: 1,
        col: ColId(2),
        width_subpx: 130 * SUBPX_PER_PX,
    }));

    // P2-9b: Zero-displacement click on resize handle does NOT emit ColumnResizeCommit.
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(2),
                x_subpx: px(100),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            handle_hit,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerUp {
                pointer: PointerId(2),
                x_subpx: px(100),
                y_subpx: 0,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(
        !effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::ColumnResizeCommit { .. }))
    );

    // P2-10: Auto-scroll tick stops after viewport widens so last_x_subpx leaves right hot zone.
    let cell0_hit = HitHint::Cell {
        band: gridloom_core::VerticalBand::Body,
        token,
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
    ui_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(3),
                x_subpx: px(120),
                y_subpx: px(100),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            cell0_hit,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerMove {
                pointer: PointerId(3),
                x_subpx: px(790),
                y_subpx: px(100),
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(effects.as_slice().contains(&Effect::RequestTick(true)));
    ui_eng.set_viewport(viewport_px(1200, 200)).unwrap();
    effects.clear();
    ui_eng
        .reduce(
            Input::AnimationTick { dt_ms: 16 },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(effects.as_slice().contains(&Effect::RequestTick(false)));
    assert!(
        !effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::ScrollBy { .. }))
    );
    effects.clear();
    ui_eng
        .reduce(
            Input::PointerUp {
                pointer: PointerId(3),
                x_subpx: px(790),
                y_subpx: 0,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();

    // P2-11: ArrowRight loses logical focus -> focus_hit_hint resolves visual lead (0,1) -> Space works!
    let req2 = ui_eng.frame_requirements().unwrap();
    let mut bufs2 = FrameBuffers::with_requirements(req2);
    let fresh_token = ui_eng.project_into(&mut bufs2).unwrap().token;
    let click_hit = HitHint::Cell {
        band: gridloom_core::VerticalBand::Body,
        token: fresh_token,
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
    ui_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(4),
                x_subpx: px(10),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            click_hit,
            &mut effects,
        )
        .unwrap();
    ui_eng
        .reduce(
            Input::PointerUp {
                pointer: PointerId(4),
                x_subpx: px(10),
                y_subpx: 0,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            click_hit,
            &mut effects,
        )
        .unwrap();
    let before_arrow = ui_eng.focus_hit_hint(&src_tall).unwrap();
    ui_eng
        .reduce(
            Input::KeyDown {
                key: KeyCode::ArrowRight,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            before_arrow,
            &mut effects,
        )
        .unwrap();
    assert_eq!(ui_eng.interaction().selection.focus, FocusTarget::None);
    let after_arrow = ui_eng.focus_hit_hint(&src_tall).unwrap();
    assert!(matches!(
        after_arrow,
        HitHint::Cell {
            visual_col: 1,
            col_id: ColId(2),
            ..
        }
    ));
    effects.clear();
    ui_eng
        .reduce(
            Input::KeyDown {
                key: KeyCode::Space,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            after_arrow,
            &mut effects,
        )
        .unwrap();
    assert!(ui_eng.is_row_selected(RowId(1)));
    assert!(matches!(
        ui_eng.interaction().selection.focus,
        FocusTarget::Cell { col: ColId(2), .. }
    ));

    // P2-12: Stale-token PointerDown is rejected as a no-op without clearing existing focus.
    let focused_before = ui_eng.interaction().selection.focus;
    let stale_hit = HitHint::Cell {
        band: gridloom_core::VerticalBand::Body,
        token: FrameToken {
            frame_id: fresh_token.frame_id.wrapping_add(999),
            ..fresh_token
        },
        rank: ViewRank(5),
        key: DisplayKey::Data(OccurrenceId::from_flat_row(RowId(6))),
        row: Some(RowId(6)),
        version: Some(RecordVersion(1)),
        visual_col: 0,
        col_id: ColId(1),
        field: FieldId(0),
        editable: true,
    };
    effects.clear();
    let stale_dirty = ui_eng
        .reduce(
            Input::PointerDown {
                pointer: PointerId(5),
                x_subpx: px(10),
                y_subpx: 0,
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            stale_hit,
            &mut effects,
        )
        .unwrap();
    assert!(stale_dirty.is_empty());
    assert_eq!(effects.as_slice(), []);
    assert_eq!(ui_eng.interaction().selection.focus, focused_before);
}
