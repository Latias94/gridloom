#![forbid(unsafe_code)]

use gridloom_core::{
    CellValue, ColId, ColumnDef, ColumnFlags, Count, DataSource, DirtyFlags, DisplayKey, EditPhase,
    Effect, EffectQueue, ExpandDepth, FieldId, FilterExpr, FilterId, FilterOp, FocusTarget,
    FrameBuffers, GridEngine, HitHint, Input, KeyCode, Modifiers, OccurrenceId, OwnedValue,
    PinZone, PointerButton, PointerId, Read, RecordVersion, ReduceContext, RowId, SUBPX_PER_PX,
    ScaleQ16, SourceCapabilities, SourceId, SubPx, SubtreeCoverage, TreeNodeMeta,
    TreeTopologySource, VersionScope, ViewRank, Viewport, WidthPolicy,
};

fn editable_cols() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            pin: PinZone::Center,
            visible: true,
            pin_priority: 10,
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 800 * SUBPX_PER_PX,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::SORTABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 800 * SUBPX_PER_PX,
            flags: ColumnFlags::RESIZABLE | ColumnFlags::SORTABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ]
}

fn viewport_px(w: u32, h: u32) -> Viewport {
    Viewport {
        width_subpx: w * SUBPX_PER_PX,
        height_subpx: h * SUBPX_PER_PX,
        header_row_height_subpx: 28 * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    }
}

struct FlatSource {
    id: SourceId,
    rows: Vec<(RowId, i64, &'static str)>,
}

impl DataSource for FlatSource {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        1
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
            .map_or(Read::Missing, |_| Read::Value(RecordVersion(1)))
    }
    fn version_scope(&self) -> Option<VersionScope> {
        Some(VersionScope::Row)
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        let Some(r) = self.rows.iter().find(|r| r.0 == row) else {
            return Read::Missing;
        };
        match field.0 {
            0 => Read::Value(CellValue::Int(r.1)),
            _ => Read::Value(CellValue::Text(r.2)),
        }
    }
}

struct IdentityThousandSource;

impl DataSource for IdentityThousandSource {
    fn source_id(&self) -> SourceId {
        SourceId(209)
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            locate_by_id: true,
            ..SourceCapabilities::local_complete()
        }
    }
    fn count(&self) -> Count {
        Count::Exact(1_000)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < 1_000 {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0.checked_sub(1).filter(|&ord| ord < 1_000)
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if row.0 >= 1 && row.0 <= 1_000 {
            Read::Value(RecordVersion(1))
        } else {
            Read::Missing
        }
    }
    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::Int(row.0 as i64))
    }
}

#[test]
fn cross_source_edit_draft_box_select_and_host_history_are_isolated() {
    let mut effects = EffectQueue::new(32);
    let src_a = FlatSource {
        id: SourceId(201),
        rows: vec![(RowId(1), 10, "a"), (RowId(2), 20, "b")],
    };
    let src_b = FlatSource {
        id: SourceId(202),
        rows: vec![(RowId(1), 99, "x"), (RowId(2), 88, "y")],
    };

    // P2-1: Unbound default Host-history engine rejects Undo/Redo without emitting HostUndoRequest.
    let mut unbound = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    effects.clear();
    assert_eq!(
        unbound
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                HitHint::Empty,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(effects.as_slice(), []);

    let mut eng_a = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_a.set_viewport(viewport_px(400, 200)).unwrap();
    eng_a.prepare(&src_a, &mut effects).unwrap();

    let mut eng_b = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_b.set_viewport(viewport_px(400, 200)).unwrap();
    eng_b.prepare(&src_b, &mut effects).unwrap();

    // Both engines share identical (view_epoch=1, col_order_epoch=1) after initial prepare!
    assert_eq!(eng_a.epochs().view_epoch, eng_b.epochs().view_epoch);
    assert_eq!(eng_a.col_order_epoch(), eng_b.col_order_epoch());

    let mut bufs_a = FrameBuffers::with_requirements(eng_a.frame_requirements().unwrap());
    let snap_a = eng_a.project_into(&mut bufs_a).unwrap();
    let hit_a0 = eng_a.hit_hint_for(&src_a, &snap_a, 20, 40).unwrap();

    let mut bufs_b = FrameBuffers::with_requirements(eng_b.frame_requirements().unwrap());
    let snap_b = eng_b.project_into(&mut bufs_b).unwrap();
    let other_hit = eng_b.hit_hint_for(&src_b, &snap_b, 140, 60).unwrap();
    let ctx_b = ReduceContext {
        token: snap_b.token,
        col_order_epoch: eng_b.col_order_epoch(),
        row_count: 2,
        col_count: 2,
        center_x0_subpx: 0,
        center_x1_subpx: i64::from(400 * SUBPX_PER_PX),
        can_write_history: true,
        hit: other_hit,
        ..ReduceContext::default()
    };

    // P1-1: Open edit on A, test AwaitingOriginal, Draft, and Validating against cross-source TextInput/IME.
    effects.clear();
    eng_a
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 20 * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 2,
                modifiers: Modifiers::NONE,
            },
            hit_a0,
            &mut effects,
        )
        .unwrap();
    let edit_a = eng_a.interaction().edit.as_ref().unwrap();
    let session_id = edit_a.session_id;
    let target = edit_a.target;

    // (a) AwaitingOriginal rejects cross-source TextInput & IME.
    let mut cloned_awaiting = eng_a.interaction().clone();
    effects.clear();
    assert_eq!(
        cloned_awaiting
            .reduce(
                Input::TextInput {
                    session_id,
                    text: "evil",
                    ime_composing: false,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        cloned_awaiting
            .reduce(
                Input::ImeComposition {
                    session_id,
                    active: true
                },
                &ctx_b,
                &mut effects
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(cloned_awaiting.edit, eng_a.interaction().edit);
    assert_eq!(effects.as_slice(), []);

    // (b) Draft rejects cross-source TextInput, IME, and Host Undo/Redo.
    assert!(eng_a.initialize_edit(session_id, target, OwnedValue::Int(10)));
    let mut cloned_draft = eng_a.interaction().clone();
    effects.clear();
    assert_eq!(
        cloned_draft
            .reduce(
                Input::TextInput {
                    session_id,
                    text: "spoof",
                    ime_composing: false,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        cloned_draft
            .reduce(
                Input::ImeComposition {
                    session_id,
                    active: true
                },
                &ctx_b,
                &mut effects
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        cloned_draft
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(cloned_draft.edit, eng_a.interaction().edit);
    assert_eq!(effects.as_slice(), []);

    // (c) Validating rejects cross-source TextInput & IME.
    effects.clear();
    eng_a
        .reduce(
            Input::TextInput {
                session_id,
                text: "42",
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    eng_a
        .reduce(
            Input::KeyDown {
                key: KeyCode::Enter,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(matches!(
        eng_a.interaction().edit.as_ref().unwrap().phase,
        EditPhase::Validating { .. }
    ));
    let mut cloned_val = eng_a.interaction().clone();
    effects.clear();
    assert_eq!(
        cloned_val
            .reduce(
                Input::TextInput {
                    session_id,
                    text: "overwrite",
                    ime_composing: false,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(cloned_val.edit, eng_a.interaction().edit);
    assert_eq!(effects.as_slice(), []);

    // P1-2: BoxSelecting started on A rejects PointerMove, AnimationTick, and PointerUp carrying B's context
    // even when (pointer, view_epoch, col_order_epoch) all match!
    eng_a
        .reduce(
            Input::KeyDown {
                key: KeyCode::Escape,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    eng_a
        .reduce(
            Input::PointerDown {
                pointer: PointerId(9),
                x_subpx: 20 * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            hit_a0,
            &mut effects,
        )
        .unwrap();
    // Activate auto-scroll hot zone on A first so AnimationTick is armed.
    eng_a
        .reduce(
            Input::PointerMove {
                pointer: PointerId(9),
                x_subpx: 395 * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                modifiers: Modifiers::NONE,
            },
            hit_a0,
            &mut effects,
        )
        .unwrap();
    let range_before = eng_a.interaction().selection.ranges.current;
    let mut cloned_box = eng_a.interaction().clone();
    effects.clear();
    assert_eq!(
        cloned_box
            .reduce(
                Input::PointerMove {
                    pointer: PointerId(9),
                    x_subpx: 140 * i64::from(SUBPX_PER_PX),
                    y_subpx: 60 * i64::from(SUBPX_PER_PX),
                    modifiers: Modifiers::NONE,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        cloned_box
            .reduce(Input::AnimationTick { dt_ms: 16 }, &ctx_b, &mut effects)
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        cloned_box
            .reduce(
                Input::PointerUp {
                    pointer: PointerId(9),
                    x_subpx: 140 * i64::from(SUBPX_PER_PX),
                    y_subpx: 60 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    modifiers: Modifiers::NONE,
                },
                &ctx_b,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(cloned_box.selection.ranges.current, range_before);
    assert_eq!(effects.as_slice(), []);
}

struct SmallTree {
    id: SourceId,
    topo_rev: u64,
    nodes: Vec<(OccurrenceId, RowId, Option<OccurrenceId>, &'static str)>,
}

impl SmallTree {
    fn meta(&self, idx: usize) -> TreeNodeMeta {
        let (occ, row, parent, _) = self.nodes[idx];
        let sibling_rank = self.nodes[..idx].iter().filter(|n| n.2 == parent).count() as u32;
        TreeNodeMeta {
            occurrence: occ,
            row,
            parent,
            sibling_rank,
            has_children: self.nodes.iter().any(|n| n.2 == Some(occ)),
            child_coverage: SubtreeCoverage::Complete,
        }
    }
}

impl TreeTopologySource for SmallTree {
    fn topology_revision(&self) -> u64 {
        self.topo_rev
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(self.nodes.len() as u64)
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.nodes
            .get(slot as usize)
            .map_or(Read::Missing, |_| Read::Value(self.meta(slot as usize)))
    }
    fn root_count(&self) -> Count {
        Count::Exact(self.nodes.iter().filter(|n| n.2.is_none()).count() as u64)
    }
    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.2.is_none())
            .nth(index as usize)
            .map_or(Read::Missing, |(i, _)| Read::Value(self.meta(i)))
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(self.nodes.iter().filter(|n| n.2 == Some(parent)).count() as u64)
    }
    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.2 == Some(parent))
            .nth(index as usize)
            .map_or(Read::Missing, |(i, _)| Read::Value(self.meta(i)))
    }
    fn node(&self, occ: OccurrenceId) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .position(|n| n.0 == occ)
            .map_or(Read::Missing, |i| Read::Value(self.meta(i)))
    }
}

impl DataSource for SmallTree {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }
    fn count(&self) -> Count {
        Count::Exact(self.nodes.len() as u64)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        self.nodes
            .get(ordinal as usize)
            .map_or(Read::Missing, |n| Read::Value(n.1))
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.nodes
            .iter()
            .find(|n| n.1 == row)
            .map_or(Read::Missing, |_| Read::Value(RecordVersion(1)))
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        let Some(n) = self.nodes.iter().find(|n| n.1 == row) else {
            return Read::Missing;
        };
        match field.0 {
            0 => Read::Value(CellValue::Int(row.0 as i64)),
            _ => Read::Value(CellValue::Text(n.3)),
        }
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        Some(self)
    }
}

#[test]
fn tree_filter_before_expand_depth_and_hidden_or_leaf_toggles_stay_scoped() {
    let mut effects = EffectQueue::new(32);
    let occ_r = OccurrenceId(1);
    let occ_p = OccurrenceId(2);
    let occ_c = OccurrenceId(3);
    let tree = SmallTree {
        id: SourceId(205),
        topo_rev: 1,
        nodes: vec![
            (occ_r, RowId(1), None, "root"),
            (occ_p, RowId(2), Some(occ_r), "parent"),
            (occ_c, RowId(3), Some(occ_p), "child"),
        ],
    };

    // P2-4: set_filter BEFORE with_tree_expand_depth must keep toggle_expand inside filter scope,
    // never leaking into base scope after clearing filter.
    let mut eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(1),
            op: FilterOp::ContainsAsciiInsensitive("root".into()),
        },
    )));
    let mut eng = eng.with_tree_expand_depth(ExpandDepth::None);
    eng.toggle_expand(occ_r);
    eng.prepare(&tree, &mut effects).unwrap();
    eng.set_filter(None);
    eng.prepare(&tree, &mut effects).unwrap();
    let base_nodes = eng.prepared().unwrap().tree_nodes();
    assert_eq!(base_nodes.len(), 1);
    assert!(!base_nodes[0].expanded);

    // P2-5(a): Hidden node P with existing `true` override queues toggle instead of flipping eagerly.
    let mut hidden_eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::None);
    hidden_eng.set_expanded(occ_p, true);
    hidden_eng.prepare(&tree, &mut effects).unwrap();
    // Only R is visible (collapsed); P is hidden yet still has base override = true.
    assert_eq!(hidden_eng.prepared().unwrap().tree_nodes().len(), 1);
    assert_eq!(
        hidden_eng.tree_expansion().current_override(occ_p),
        Some(true)
    );
    hidden_eng.toggle_expand(occ_p);
    assert_eq!(
        hidden_eng.tree_expansion().current_override(occ_p),
        Some(true),
        "hidden node toggle must defer to prepare() rather than flipping eagerly"
    );
    hidden_eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(
        hidden_eng.tree_expansion().current_override(occ_p),
        Some(false)
    );

    // P2-5(b): Visible leaf node with stale `true` override (rendered with expanded=false)
    // uses visible `node.expanded == false` on first toggle (-> true) and flips on second (-> false).
    let mut leaf_tree = SmallTree {
        id: SourceId(206),
        topo_rev: 1,
        nodes: vec![
            (occ_r, RowId(1), None, "root"),
            (occ_p, RowId(2), Some(occ_r), "parent"),
        ],
    };
    let mut leaf_eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::All);
    leaf_eng.set_expanded(occ_r, true);
    leaf_eng.prepare(&leaf_tree, &mut effects).unwrap();
    // Remove child so R becomes a visible leaf (node.expanded == false), while stale base override stays true.
    leaf_tree.topo_rev = 2;
    leaf_tree.nodes.pop();
    leaf_eng.prepare(&leaf_tree, &mut effects).unwrap();
    let r_leaf = leaf_eng.prepared().unwrap().tree_nodes()[0];
    assert!(!r_leaf.expanded);
    leaf_eng.toggle_expand(occ_r);
    assert_eq!(
        leaf_eng.tree_expansion().current_override(occ_r),
        Some(true)
    );
    leaf_eng.toggle_expand(occ_r);
    assert_eq!(
        leaf_eng.tree_expansion().current_override(occ_r),
        Some(false)
    );
}

#[test]
fn resize_reverse_cancel_cross_column_commit_and_direct_commit_id_sync() {
    let mut effects = EffectQueue::new(32);
    let src = FlatSource {
        id: SourceId(207),
        rows: vec![(RowId(1), 1, "a")],
    };
    let width_of = |e: &GridEngine, id: ColId| {
        e.solved_columns()
            .cols
            .iter()
            .find(|c| c.col_id == id)
            .unwrap()
            .width_subpx
    };

    // P2-6: Preview(g1, A) active -> Cancel(g2, A) arrives BEFORE Cancel(g1, A) -> evicts g1 & restores scroll_x!
    let mut rev_eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    rev_eng.set_viewport(viewport_px(300, 200)).unwrap();
    rev_eng
        .set_column_width(ColId(1), 400 * SUBPX_PER_PX)
        .unwrap();
    rev_eng
        .set_column_width(ColId(2), 200 * SUBPX_PER_PX)
        .unwrap();
    rev_eng.prepare(&src, &mut effects).unwrap();
    rev_eng.scroll_by(200 * i64::from(SUBPX_PER_PX), 0);
    assert_eq!(
        rev_eng.viewport().scroll_x,
        SubPx(u64::from(200 * SUBPX_PER_PX))
    );
    rev_eng
        .apply_grid_effect(Effect::ColumnResizePreview {
            gesture_id: 1,
            col: ColId(1),
            width_subpx: 50 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(rev_eng.viewport().scroll_x, SubPx::ZERO);
    rev_eng
        .apply_grid_effect(Effect::ColumnResizeCancel {
            gesture_id: 2,
            col: ColId(1),
            original_width_subpx: 400 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(width_of(&rev_eng, ColId(1)), 400 * SUBPX_PER_PX);
    assert_eq!(
        rev_eng.viewport().scroll_x,
        SubPx(u64::from(200 * SUBPX_PER_PX))
    );
    // Late Cancel(g1, A) is harmlessly ignored.
    rev_eng
        .apply_grid_effect(Effect::ColumnResizeCancel {
            gesture_id: 1,
            col: ColId(1),
            original_width_subpx: 400 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(width_of(&rev_eng, ColId(1)), 400 * SUBPX_PER_PX);

    // P2-7 Order A: Delayed Commit(g1, Col1) arrives AFTER Preview(g2, Col2) -> commits Col1 AND preserves Col2 drag!
    let mut eng_a = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_a.set_viewport(viewport_px(600, 200)).unwrap();
    eng_a.prepare(&src, &mut effects).unwrap();
    let mut bufs = FrameBuffers::with_requirements(eng_a.frame_requirements().unwrap());
    let snap = eng_a.project_into(&mut bufs).unwrap();
    let h1 = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: snap.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    let h2 = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: snap.token,
        col_id: ColId(2),
        pin: PinZone::Center,
        current_width_subpx: 120 * SUBPX_PER_PX,
    };

    // Complete g1 on Col1 -> buffer Commit(g1, 160px).
    eng_a
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 100 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            h1,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    eng_a
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: 160 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    let g1_commit = effects
        .as_slice()
        .iter()
        .copied()
        .find(|e| matches!(e, Effect::ColumnResizeCommit { .. }))
        .unwrap();

    // Start g2 on Col2 -> apply Preview(g2, 200px) -> deliver delayed Commit(g1, 160px).
    eng_a
        .reduce(
            Input::PointerDown {
                pointer: PointerId(2),
                x_subpx: 220 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            h2,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    eng_a
        .reduce(
            Input::PointerMove {
                pointer: PointerId(2),
                x_subpx: 300 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng_a.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(width_of(&eng_a, ColId(2)), 200 * SUBPX_PER_PX);

    eng_a.apply_grid_effect(g1_commit).unwrap();
    assert_eq!(width_of(&eng_a, ColId(1)), 160 * SUBPX_PER_PX);
    assert_eq!(width_of(&eng_a, ColId(2)), 200 * SUBPX_PER_PX);

    // g2 continues moving & commits cleanly without being cancelled by g1's layout_epoch bump!
    effects.clear();
    eng_a
        .reduce(
            Input::PointerUp {
                pointer: PointerId(2),
                x_subpx: 340 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng_a.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(width_of(&eng_a, ColId(1)), 160 * SUBPX_PER_PX);
    assert_eq!(width_of(&eng_a, ColId(2)), 240 * SUBPX_PER_PX);

    // P2-7 Order B: Delayed Commit(g1, Col1) arrives AFTER g2 PointerDown on Col2 BEFORE g2's first PointerMove!
    let mut eng_b = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_b.set_viewport(viewport_px(600, 200)).unwrap();
    eng_b.prepare(&src, &mut effects).unwrap();
    bufs.ensure_capacity(eng_b.frame_requirements().unwrap());
    let snap_b = eng_b.project_into(&mut bufs).unwrap();
    let hb1 = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: snap_b.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    let hb2 = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: snap_b.token,
        col_id: ColId(2),
        pin: PinZone::Center,
        current_width_subpx: 120 * SUBPX_PER_PX,
    };
    eng_b
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 100 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            hb1,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    eng_b
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: 160 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    let g1_commit_b = effects
        .as_slice()
        .iter()
        .copied()
        .find(|e| matches!(e, Effect::ColumnResizeCommit { .. }))
        .unwrap();

    eng_b
        .reduce(
            Input::PointerDown {
                pointer: PointerId(2),
                x_subpx: 220 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            hb2,
            &mut effects,
        )
        .unwrap();
    // Deliver Col1 commit BEFORE Col2's first move!
    eng_b.apply_grid_effect(g1_commit_b).unwrap();
    assert_eq!(width_of(&eng_b, ColId(1)), 160 * SUBPX_PER_PX);

    effects.clear();
    eng_b
        .reduce(
            Input::PointerMove {
                pointer: PointerId(2),
                x_subpx: 340 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(
        effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::ColumnResizePreview { col: ColId(2), .. }))
    );
    effects.clear();
    eng_b
        .reduce(
            Input::PointerUp {
                pointer: PointerId(2),
                x_subpx: 340 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng_b.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(width_of(&eng_b, ColId(1)), 160 * SUBPX_PER_PX);
    assert_eq!(width_of(&eng_b, ColId(2)), 240 * SUBPX_PER_PX);

    // P2-8: Direct synthetic Commit(gesture_id=5) advances next_resize_id so immediate real drag succeeds!
    eng_b
        .apply_grid_effect(Effect::ColumnResizeCommit {
            gesture_id: 5,
            col: ColId(1),
            width_subpx: 190 * SUBPX_PER_PX,
        })
        .unwrap();
    assert_eq!(width_of(&eng_b, ColId(1)), 190 * SUBPX_PER_PX);
    bufs.ensure_capacity(eng_b.frame_requirements().unwrap());
    let snap_after = eng_b.project_into(&mut bufs).unwrap();
    let h_real = HitHint::ResizeHandle {
        edge: gridloom_core::ResizeEdge::Right,
        token: snap_after.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 190 * SUBPX_PER_PX,
    };
    effects.clear();
    eng_b
        .reduce(
            Input::PointerDown {
                pointer: PointerId(10),
                x_subpx: 190 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            h_real,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    eng_b
        .reduce(
            Input::PointerMove {
                pointer: PointerId(10),
                x_subpx: 230 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng_b.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(width_of(&eng_b, ColId(1)), 230 * SUBPX_PER_PX);
    effects.clear();
    eng_b
        .reduce(
            Input::PointerUp {
                pointer: PointerId(10),
                x_subpx: 250 * i64::from(SUBPX_PER_PX),
                y_subpx: 10 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng_b.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(width_of(&eng_b, ColId(1)), 250 * SUBPX_PER_PX);
}

#[test]
fn set_focus_with_source_pins_offscreen_identity_flat_row_without_reprepare() {
    let mut effects = EffectQueue::new(16);
    let mut eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng.set_viewport(viewport_px(400, 200)).unwrap();
    eng.prepare(&IdentityThousandSource, &mut effects).unwrap();

    // Viewport shows rows near rank 0; focus offscreen RowId(500) (rank 499) WITHOUT calling prepare() again!
    eng.set_focus_with_source(
        &IdentityThousandSource,
        FocusTarget::Cell {
            key: DisplayKey::Data(OccurrenceId(500)),
            col: ColId(1),
        },
    )
    .unwrap();

    let req = eng.frame_requirements().unwrap();
    let mut bufs = FrameBuffers::with_requirements(req);
    let snap = eng.project_into(&mut bufs).unwrap();
    assert!(
        snap.rows.iter().any(|r| r.rank == ViewRank(499)),
        "offscreen focused IdentityFlat row (rank 499) must be resident immediately after set_focus_with_source"
    );
}
