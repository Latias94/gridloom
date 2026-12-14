#![forbid(unsafe_code)]

use gridloom_core::{
    CellPatch, CellValue, ColId, ColumnDef, ColumnFlags, Count, DataSource, DirtyFlags, DisplayKey,
    Effect, EffectQueue, ExpandDepth, FieldId, FilterExpr, FilterId, FilterOp, FocusTarget,
    FrameBuffers, GridEngine, GridError, HistoryBudget, HistoryOwner, HitHint, Input, KeyCode,
    MAX_CHUNKED_ROW_HEIGHT_SUBPX, MeasurementKey, Modifiers, OccurrenceId, OverflowError,
    OwnedValue, PinZone, PlanError, PointerButton, PointerId, Read, RecordVersion, ReduceContext,
    RowId, SUBPX_PER_PX, ScaleQ16, SourceCapabilities, SourceId, SubPx, SubtreeCoverage,
    TreeNodeMeta, TreeTopologySource, VersionScope, ViewRank, Viewport, WidthPolicy, WriteTarget,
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

struct ScopedSource {
    id: SourceId,
    rev: u64,
    scope: Option<VersionScope>,
    caps: SourceCapabilities,
    rows: Vec<(RowId, i64, &'static str)>,
}

impl DataSource for ScopedSource {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        self.rev
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.caps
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
        self.scope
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

fn patch_for(source: u64, row: u64, field: u32) -> CellPatch {
    CellPatch {
        target: WriteTarget {
            source: SourceId(source),
            row: RowId(row),
            field: FieldId(field),
            expected_version: RecordVersion(1),
        },
        before: OwnedValue::Int(1),
        after: OwnedValue::Int(2),
    }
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

#[test]
fn sealed_binding_blocks_scope_bypass_and_unbound_or_cross_source_writes() {
    let mut effects = EffectQueue::new(32);
    let field_src = ScopedSource {
        id: SourceId(100),
        rev: 1,
        scope: Some(VersionScope::Field),
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 10, "a"), (RowId(2), 20, "b")],
    };
    let other_src = ScopedSource {
        id: SourceId(101),
        rev: 1,
        scope: Some(VersionScope::Row),
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 30, "x")],
    };
    let unsupported_sort_src = ScopedSource {
        id: SourceId(102),
        rev: 1,
        scope: Some(VersionScope::Row),
        caps: SourceCapabilities {
            remote_sort: false,
            ..SourceCapabilities::remote_paged()
        },
        rows: vec![(RowId(1), 99, "z")],
    };

    // P0: Authoritative Field scope stays bound across failed switches, and calling
    // on_source_changed on any InteractionState transitions Bound -> UnboundEngine,
    // locking out all writes rather than clearing scope while retaining Bound(A).
    let mut engine = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    engine.set_viewport(viewport_px(400, 200)).unwrap();
    engine.prepare(&field_src, &mut effects).unwrap();
    assert_eq!(
        engine.set_history_owner(HistoryOwner::Grid(HistoryBudget::default())),
        Err(GridError::InvalidInput)
    );

    // Failed source switch leaves Bound(100, Field) completely intact.
    engine.toggle_sort(ColId(1), false);
    assert_eq!(
        engine.prepare(&unsupported_sort_src, &mut effects).err(),
        Some(GridError::Plan(PlanError::UnsupportedGlobalSort))
    );
    assert_eq!(
        engine.set_history_owner(HistoryOwner::Grid(HistoryBudget::default())),
        Err(GridError::InvalidInput)
    );

    // Even on a cloned InteractionState, on_source_changed demotes Bound -> UnboundEngine,
    // so changing to Grid(Row) can never submit writes or edits against source 100.
    let mut cloned_bound = engine.interaction().clone();
    effects.clear();
    cloned_bound.on_source_changed(&mut effects).unwrap();
    cloned_bound
        .set_history_owner(HistoryOwner::Grid(HistoryBudget::default()))
        .unwrap();
    effects.clear();
    assert_eq!(
        cloned_bound.submit_paste_write(vec![patch_for(100, 1, 0)], true, &mut effects),
        Err(GridError::InvalidInput)
    );

    // Build a genuine editable BodyCell hit & ReduceContext from the prepared engine.
    let mut bufs = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    let snap = engine.project_into(&mut bufs).unwrap();
    let hit_a = engine.hit_hint_for(&field_src, &snap, 20, 40).unwrap();
    assert!(matches!(hit_a, HitHint::BodyCell { editable: true, .. }));
    let ctx_a = ReduceContext {
        token: snap.token,
        col_order_epoch: engine.col_order_epoch(),
        row_count: 2,
        col_count: 2,
        center_x0_subpx: 0,
        center_x1_subpx: i64::from(400 * SUBPX_PER_PX),
        can_write_history: true,
        hit: hit_a,
    };

    // P1-2: Unbound engine (and cloned unbound InteractionState) rejects double-click edit,
    // body cell selection, navigation, SelectAll, and paste writes even with valid ReduceContext.
    let unbound = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    let mut cloned_unbound = unbound.interaction().clone();
    effects.clear();
    let dbl_click = Input::PointerDown {
        pointer: PointerId(1),
        x_subpx: 20 * i64::from(SUBPX_PER_PX),
        y_subpx: 40 * i64::from(SUBPX_PER_PX),
        button: PointerButton::Primary,
        click_count: 2,
        modifiers: Modifiers::NONE,
    };
    assert_eq!(
        cloned_unbound
            .reduce(dbl_click.clone(), &ctx_a, &mut effects)
            .unwrap(),
        DirtyFlags::NONE
    );
    assert!(cloned_unbound.edit.is_none());
    assert_eq!(effects.as_slice(), []);

    let single_click = Input::PointerDown {
        pointer: PointerId(1),
        x_subpx: 20 * i64::from(SUBPX_PER_PX),
        y_subpx: 40 * i64::from(SUBPX_PER_PX),
        button: PointerButton::Primary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    };
    assert_eq!(
        cloned_unbound
            .reduce(single_click, &ctx_a, &mut effects)
            .unwrap(),
        DirtyFlags::NONE
    );
    assert!(cloned_unbound.selection.ranges.current.is_none());

    assert_eq!(
        cloned_unbound
            .reduce(
                Input::KeyDown {
                    key: KeyCode::SelectAll,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                &ctx_a,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert!(cloned_unbound.selection.all_matching.is_none());

    assert_eq!(
        cloned_unbound
            .reduce(
                Input::KeyDown {
                    key: KeyCode::ArrowRight,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                &ctx_a,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );

    // Cross-source Bound(other_src) cloned InteractionState also rejects ctx_a double-click edit.
    let mut eng_b = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_b.prepare(&other_src, &mut effects).unwrap();
    let mut cloned_b = eng_b.interaction().clone();
    effects.clear();
    assert_eq!(
        cloned_b.reduce(dbl_click, &ctx_a, &mut effects).unwrap(),
        DirtyFlags::NONE
    );
    assert!(cloned_b.edit.is_none());
    assert_eq!(effects.as_slice(), []);
}

#[test]
fn constructor_validates_max_default_row_height_immediately() {
    // P1-1: u32::MAX and MAX_CHUNKED_ROW_HEIGHT_SUBPX + 1 fail at construction, never panic later.
    assert_eq!(
        GridEngine::new(editable_cols(), u32::MAX).err(),
        Some(GridError::Overflow(OverflowError::RowHeightLimit))
    );
    assert_eq!(
        GridEngine::new(editable_cols(), MAX_CHUNKED_ROW_HEIGHT_SUBPX + 1).err(),
        Some(GridError::Overflow(OverflowError::RowHeightLimit))
    );

    // Exact maximum limit constructs and prepares cleanly without panic.
    let src = ScopedSource {
        id: SourceId(110),
        rev: 1,
        scope: None,
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 1, "ok")],
    };
    let mut effects = EffectQueue::new(16);
    let mut max_eng = GridEngine::new(editable_cols(), MAX_CHUNKED_ROW_HEIGHT_SUBPX).unwrap();
    max_eng.prepare(&src, &mut effects).unwrap();
    assert_eq!(
        max_eng.row_axis().height_at(0),
        Some(MAX_CHUNKED_ROW_HEIGHT_SUBPX)
    );
}

#[test]
fn diverged_preview_blocks_all_selection_navigation_and_focus_hint_paths() {
    // P1-3: Schema [ColId(2)(Center), ColId(1)(Left)] displays [1, 2]; preview pin demotion flips to [2, 1].
    let mut cols = editable_cols();
    cols[0].pin = PinZone::Left;
    cols.swap(0, 1);

    let src = ScopedSource {
        id: SourceId(120),
        rev: 1,
        scope: Some(VersionScope::Row),
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 10, "a"), (RowId(2), 20, "b")],
    };
    let mut effects = EffectQueue::new(32);
    let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
    engine.set_viewport(viewport_px(800, 200)).unwrap();
    engine.prepare(&src, &mut effects).unwrap();
    assert_eq!(engine.solved_columns().cols[0].col_id, ColId(1));

    // Seed pending_nav_focus before preview to confirm focus_hit_hint also respects divergence.
    let mut bufs = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    let snap0 = engine.project_into(&mut bufs).unwrap();
    let cell00 = engine.hit_hint_for(&src, &snap0, 20, 40).unwrap();
    engine
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: 20 * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            cell00,
            &mut effects,
        )
        .unwrap();
    engine
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: 20 * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            cell00,
            &mut effects,
        )
        .unwrap();
    engine
        .reduce(
            Input::KeyDown {
                key: KeyCode::ArrowRight,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    assert!(matches!(
        engine.focus_hit_hint(&src).unwrap(),
        HitHint::BodyCell {
            col_id: ColId(2),
            ..
        }
    ));

    // Trigger pin-demotion preview: display order flips to [2, 1].
    engine
        .preview_column_width(ColId(1), 750 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(engine.solved_columns().cols[0].col_id, ColId(2));

    // All visual range mutations and focus_hit_hint must refuse diverged order.
    assert!(!engine.begin_selection_range(0, 0, false));
    assert!(!engine.extend_selection_range(0, 1));
    assert_eq!(engine.focus_hit_hint(&src).unwrap(), HitHint::Empty);

    bufs.ensure_capacity(engine.frame_requirements().unwrap());
    let snap_div = engine.project_into(&mut bufs).unwrap();
    let hit_div = engine.hit_hint_for(&src, &snap_div, 20, 40).unwrap();
    assert!(matches!(
        hit_div,
        HitHint::BodyCell {
            col_id: ColId(2),
            display_col: 0,
            ..
        }
    ));

    effects.clear();
    assert_eq!(
        engine
            .reduce(
                Input::KeyDown {
                    key: KeyCode::ArrowRight,
                    modifiers: Modifiers::NONE,
                    ime_composing: false,
                },
                hit_div,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );
    assert_eq!(
        engine
            .reduce(
                Input::PointerDown {
                    pointer: PointerId(2),
                    x_subpx: 20 * i64::from(SUBPX_PER_PX),
                    y_subpx: 40 * i64::from(SUBPX_PER_PX),
                    button: PointerButton::Primary,
                    click_count: 1,
                    modifiers: Modifiers::NONE,
                },
                hit_div,
                &mut effects,
            )
            .unwrap(),
        DirtyFlags::NONE
    );

    // Cancel preview: order returns to [1, 2], stale preview token is rejected by *_with_token,
    // while fresh token & original focus_hit_hint recover cleanly!
    let stale_preview_token = snap_div.token;
    engine.cancel_column_width_preview().unwrap();
    assert_eq!(engine.solved_columns().cols[0].col_id, ColId(1));
    assert!(!engine.begin_selection_range_with_token(stale_preview_token, 0, 0, false));
    assert!(!engine.extend_selection_range_with_token(stale_preview_token, 0, 1));
    assert!(matches!(
        engine.focus_hit_hint(&src).unwrap(),
        HitHint::BodyCell {
            col_id: ColId(2),
            ..
        }
    ));
    bufs.ensure_capacity(engine.frame_requirements().unwrap());
    let fresh_token = engine.project_into(&mut bufs).unwrap().token;
    assert!(engine.begin_selection_range_with_token(fresh_token, 0, 0, false));
    assert!(engine.extend_selection_range_with_token(fresh_token, 0, 1));
}

#[test]
fn prebind_height_precedence_and_clear_symmetry() {
    let mut effects = EffectQueue::new(16);
    let src_a = ScopedSource {
        id: SourceId(130),
        rev: 1,
        scope: None,
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 1, "a"), (RowId(2), 2, "b")],
    };
    let src_b = ScopedSource {
        id: SourceId(131),
        rev: 1,
        scope: None,
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 1, "x")],
    };
    let occ1 = OccurrenceId(1);

    // P2-1: Generic override (90px) beats source-A measurement (60px) on BOTH 1st and 2nd prepare(A).
    let mut eng1 = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng1.set_row_height_override(occ1, 90 * SUBPX_PER_PX)
        .unwrap();
    let key_a = MeasurementKey {
        source: SourceId(130),
        occurrence: occ1,
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    };
    assert!(eng1.register_measurement_key(key_a));
    assert!(
        eng1.record_row_measurement(key_a, 60 * SUBPX_PER_PX, true)
            .unwrap()
    );
    eng1.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(eng1.row_axis().height_at(0), Some(90 * SUBPX_PER_PX));
    eng1.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(eng1.row_axis().height_at(0), Some(90 * SUBPX_PER_PX));

    // P2-2: clear_row_height_override_with_source(&A, occ1) clears generic override for A while keeping B.
    let mut eng_a = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_a
        .set_row_height_override(occ1, 90 * SUBPX_PER_PX)
        .unwrap();
    eng_a
        .clear_row_height_override_with_source(&src_a, occ1)
        .unwrap();
    eng_a.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(eng_a.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));

    let mut eng_b = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_b
        .set_row_height_override(occ1, 90 * SUBPX_PER_PX)
        .unwrap();
    eng_b
        .clear_row_height_override_with_source(&src_a, occ1)
        .unwrap();
    eng_b.prepare(&src_b, &mut effects).unwrap();
    assert_eq!(eng_b.row_axis().height_at(0), Some(90 * SUBPX_PER_PX));

    // Symmetry: source-specific override cleared by generic clear; later generic set never erases
    // an existing source-specific override (source override > generic override > measurement > default).
    let mut eng_sym_clear = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_sym_clear
        .set_row_height_override_with_source(&src_a, occ1, 80 * SUBPX_PER_PX)
        .unwrap();
    eng_sym_clear.clear_row_height_override(occ1).unwrap();
    eng_sym_clear.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(
        eng_sym_clear.row_axis().height_at(0),
        Some(24 * SUBPX_PER_PX)
    );

    let mut eng_sym_set_a = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_sym_set_a
        .set_row_height_override_with_source(&src_a, occ1, 80 * SUBPX_PER_PX)
        .unwrap();
    eng_sym_set_a
        .set_row_height_override(occ1, 90 * SUBPX_PER_PX)
        .unwrap();
    eng_sym_set_a.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(
        eng_sym_set_a.row_axis().height_at(0),
        Some(80 * SUBPX_PER_PX)
    );
    eng_sym_set_a.prepare(&src_a, &mut effects).unwrap();
    assert_eq!(
        eng_sym_set_a.row_axis().height_at(0),
        Some(80 * SUBPX_PER_PX)
    );

    let mut eng_sym_set_b = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng_sym_set_b
        .set_row_height_override_with_source(&src_a, occ1, 80 * SUBPX_PER_PX)
        .unwrap();
    eng_sym_set_b
        .set_row_height_override(occ1, 90 * SUBPX_PER_PX)
        .unwrap();
    eng_sym_set_b.prepare(&src_b, &mut effects).unwrap();
    assert_eq!(
        eng_sym_set_b.row_axis().height_at(0),
        Some(90 * SUBPX_PER_PX)
    );
}

struct MutableTree {
    id: SourceId,
    data_rev: u64,
    topo_rev: u64,
    nodes: Vec<(OccurrenceId, RowId, Option<OccurrenceId>, &'static str)>,
}

impl MutableTree {
    fn has_children(&self, occ: OccurrenceId) -> bool {
        self.nodes.iter().any(|n| n.2 == Some(occ))
    }

    fn meta(&self, idx: usize) -> TreeNodeMeta {
        let (occ, row, parent, _) = self.nodes[idx];
        let sibling_rank = self.nodes[..idx].iter().filter(|n| n.2 == parent).count() as u32;
        TreeNodeMeta {
            occurrence: occ,
            row,
            parent,
            sibling_rank,
            has_children: self.has_children(occ),
            child_coverage: SubtreeCoverage::Complete,
        }
    }
}

impl TreeTopologySource for MutableTree {
    fn topology_revision(&self) -> u64 {
        self.topo_rev
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(self.nodes.len() as u64)
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        let idx = slot as usize;
        if idx < self.nodes.len() {
            Read::Value(self.meta(idx))
        } else {
            Read::Missing
        }
    }
    fn root_count(&self) -> Count {
        Count::Exact(self.nodes.iter().filter(|n| n.2.is_none()).count() as u64)
    }
    fn root_at(&self, index: u32) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.2.is_none())
            .nth(index as usize)
            .map_or(Read::Missing, |(idx, _)| Read::Value(self.meta(idx)))
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        Count::Exact(self.nodes.iter().filter(|n| n.2 == Some(parent)).count() as u64)
    }
    fn child_at(&self, parent: OccurrenceId, index: u32) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.2 == Some(parent))
            .nth(index as usize)
            .map_or(Read::Missing, |(idx, _)| Read::Value(self.meta(idx)))
    }
    fn node(&self, occ: OccurrenceId) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .position(|n| n.0 == occ)
            .map_or(Read::Missing, |idx| Read::Value(self.meta(idx)))
    }
}

impl DataSource for MutableTree {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        self.data_rev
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
fn tree_base_toggles_survive_filter_churn_and_visible_toggle_is_remount_proof() {
    let mut effects = EffectQueue::new(32);
    let occ_r = OccurrenceId(1);
    let occ_p = OccurrenceId(2);
    let occ_c = OccurrenceId(3);

    // P2-3: Unfiltered toggle_expand on both visible (R) and hidden (P) survives set_filter(Some) -> set_filter(None).
    let tree = MutableTree {
        id: SourceId(140),
        data_rev: 1,
        topo_rev: 1,
        nodes: vec![
            (occ_r, RowId(1), None, "root"),
            (occ_p, RowId(2), Some(occ_r), "parent"),
            (occ_c, RowId(3), Some(occ_p), "child"),
        ],
    };
    let mut eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::None);
    eng.prepare(&tree, &mut effects).unwrap();
    assert_eq!(eng.prepared().unwrap().tree_nodes().len(), 1);

    eng.toggle_expand(occ_r); // visible -> explicit base override true
    eng.toggle_expand(occ_p); // hidden -> queued in pending_base_toggles
    eng.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(1),
            op: FilterOp::ContainsAsciiInsensitive("child".into()),
        },
    )));
    eng.set_filter(None);
    eng.prepare(&tree, &mut effects).unwrap();
    let visible: Vec<(OccurrenceId, bool)> = eng
        .prepared()
        .unwrap()
        .tree_nodes()
        .iter()
        .map(|n| (n.occurrence, n.expanded))
        .collect();
    assert_eq!(visible, vec![(occ_r, true), (occ_p, true), (occ_c, false)]);

    // P2-4 (ADR-0004): Clicking visible collapsed node P at depth 1 under Levels(1), then remounting P to depth 0
    // before prepare(), MUST preserve user intent (explicit expanded = true, NOT flipped to false).
    let mut remount_tree = MutableTree {
        id: SourceId(141),
        data_rev: 1,
        topo_rev: 1,
        nodes: vec![
            (occ_r, RowId(1), None, "root"),
            (occ_p, RowId(2), Some(occ_r), "parent"),
            (occ_c, RowId(3), Some(occ_p), "child"),
        ],
    };
    let mut remount_eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_tree_expand_depth(ExpandDepth::Levels(1));
    remount_eng.prepare(&remount_tree, &mut effects).unwrap();
    let p_before = remount_eng
        .prepared()
        .unwrap()
        .tree_nodes()
        .iter()
        .find(|n| n.occurrence == occ_p)
        .unwrap();
    assert_eq!(p_before.depth, 1);
    assert!(!p_before.expanded);

    // Repeated no-op set_filter(None) must NOT mark expansion_policy_dirty or break remount-proof toggle!
    remount_eng.set_filter(None);
    // User clicks P to expand it.
    remount_eng.toggle_expand(occ_p);
    // Before next prepare(), P is remounted to root (depth 0).
    remount_tree.topo_rev = 2;
    remount_tree.nodes[1].2 = None;
    remount_eng.prepare(&remount_tree, &mut effects).unwrap();
    let nodes = remount_eng.prepared().unwrap().tree_nodes();
    let p_after = nodes.iter().find(|n| n.occurrence == occ_p).unwrap();
    assert_eq!(p_after.depth, 0);
    assert!(p_after.expanded, "remounted P must stay expanded");
    assert!(
        nodes.iter().any(|n| n.occurrence == occ_c),
        "child C must be visible after remounted P stays expanded"
    );
}

#[test]
fn same_source_out_of_order_resize_and_unrelated_commit_scroll_preservation() {
    let mut effects = EffectQueue::new(32);
    let src = ScopedSource {
        id: SourceId(150),
        rev: 1,
        scope: None,
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 1, "a")],
    };

    // P2-5: Same-source delayed Preview(g1) & Commit(g1) after Cancel(g1) + Preview(g2) cannot clobber g2.
    let mut eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng.set_viewport(viewport_px(400, 200)).unwrap();
    eng.prepare(&src, &mut effects).unwrap();
    let col1_w = |e: &GridEngine| {
        e.solved_columns()
            .cols
            .iter()
            .find(|c| c.col_id == ColId(1))
            .unwrap()
            .width_subpx
    };

    let mut bufs = FrameBuffers::with_requirements(eng.frame_requirements().unwrap());
    let snap = eng.project_into(&mut bufs).unwrap();
    let handle_hit = HitHint::ResizeHandle {
        token: snap.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };

    // Start g1 -> move to 150px (buffer preview) -> cancel g1.
    effects.clear();
    eng.reduce(
        Input::PointerDown {
            pointer: PointerId(1),
            x_subpx: 100 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        handle_hit,
        &mut effects,
    )
    .unwrap();
    effects.clear();
    eng.reduce(
        Input::PointerMove {
            pointer: PointerId(1),
            x_subpx: 150 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            modifiers: Modifiers::NONE,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    let delayed_g1_preview = effects
        .as_slice()
        .iter()
        .copied()
        .find(|e| matches!(e, Effect::ColumnResizePreview { .. }))
        .unwrap();
    let Effect::ColumnResizePreview {
        gesture_id: g1_id, ..
    } = delayed_g1_preview
    else {
        unreachable!();
    };

    effects.clear();
    eng.reduce(
        Input::PointerCancel {
            pointer: PointerId(1),
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng.apply_grid_effect(eff).unwrap();
    }

    // Start g2 -> move to 220px and apply Preview(g2).
    bufs.ensure_capacity(eng.frame_requirements().unwrap());
    let snap2 = eng.project_into(&mut bufs).unwrap();
    let handle_hit2 = HitHint::ResizeHandle {
        token: snap2.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    effects.clear();
    eng.reduce(
        Input::PointerDown {
            pointer: PointerId(2),
            x_subpx: 100 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        handle_hit2,
        &mut effects,
    )
    .unwrap();
    effects.clear();
    eng.reduce(
        Input::PointerMove {
            pointer: PointerId(2),
            x_subpx: 220 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            modifiers: Modifiers::NONE,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    let g2_preview = effects
        .as_slice()
        .iter()
        .copied()
        .find(|e| matches!(e, Effect::ColumnResizePreview { .. }))
        .unwrap();
    let Effect::ColumnResizePreview {
        gesture_id: g2_id, ..
    } = g2_preview
    else {
        unreachable!();
    };
    assert!(g2_id > g1_id);
    eng.apply_grid_effect(g2_preview).unwrap();
    assert_eq!(col1_w(&eng), 220 * SUBPX_PER_PX);

    // Delayed g1 Preview AND delayed g1 Commit are BOTH rejected without disturbing g2!
    eng.apply_grid_effect(delayed_g1_preview).unwrap();
    assert_eq!(col1_w(&eng), 220 * SUBPX_PER_PX);
    eng.apply_grid_effect(Effect::ColumnResizeCommit {
        gesture_id: g1_id,
        col: ColId(1),
        width_subpx: 150 * SUBPX_PER_PX,
    })
    .unwrap();
    assert_eq!(col1_w(&eng), 220 * SUBPX_PER_PX);

    // Cancelling g2 still restores original 100px cleanly.
    effects.clear();
    eng.reduce(
        Input::PointerCancel {
            pointer: PointerId(2),
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    for eff in effects.as_slice().to_vec() {
        eng.apply_grid_effect(eff).unwrap();
    }
    assert_eq!(col1_w(&eng), 100 * SUBPX_PER_PX);

    // Direct Commit without intermediate Preview still works, and late Preview for same gesture is rejected.
    let g3_id = g2_id + 1;
    eng.apply_grid_effect(Effect::ColumnResizeCommit {
        gesture_id: g3_id,
        col: ColId(1),
        width_subpx: 180 * SUBPX_PER_PX,
    })
    .unwrap();
    assert_eq!(col1_w(&eng), 180 * SUBPX_PER_PX);
    eng.apply_grid_effect(Effect::ColumnResizePreview {
        gesture_id: g3_id,
        col: ColId(1),
        width_subpx: 90 * SUBPX_PER_PX,
    })
    .unwrap();
    assert_eq!(col1_w(&eng), 180 * SUBPX_PER_PX);

    // P2-6: set_column_width(B, ...) while previewing unrelated A restores A's saved_scroll_x.
    let mut scroll_eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    scroll_eng.set_viewport(viewport_px(300, 200)).unwrap();
    scroll_eng
        .set_column_width(ColId(1), 400 * SUBPX_PER_PX)
        .unwrap();
    scroll_eng
        .set_column_width(ColId(2), 200 * SUBPX_PER_PX)
        .unwrap();
    scroll_eng.prepare(&src, &mut effects).unwrap();
    scroll_eng.scroll_by(200 * i64::from(SUBPX_PER_PX), 0);
    assert_eq!(
        scroll_eng.viewport().scroll_x,
        SubPx(u64::from(200 * SUBPX_PER_PX))
    );

    // Preview shrinks A so total width is 250px < 300px viewport -> scroll_x clamps to 0.
    scroll_eng
        .preview_column_width(ColId(1), 50 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(scroll_eng.viewport().scroll_x, SubPx::ZERO);

    // Committing unrelated column B cancels A's preview and restores A's saved_scroll_x (200px)!
    scroll_eng
        .set_column_width(ColId(2), 220 * SUBPX_PER_PX)
        .unwrap();
    assert_eq!(
        scroll_eng.viewport().scroll_x,
        SubPx(u64::from(200 * SUBPX_PER_PX))
    );
}

#[test]
fn resize_handle_noop_click_preserves_pending_nav_focus_for_space_and_f2() {
    let mut effects = EffectQueue::new(32);
    let src = ScopedSource {
        id: SourceId(160),
        rev: 1,
        scope: Some(VersionScope::Row),
        caps: SourceCapabilities::local_complete(),
        rows: vec![(RowId(1), 10, "alpha"), (RowId(2), 20, "beta")],
    };

    // P2-7: ArrowRight sets pending_nav_focus -> clicking & releasing ResizeHandle in place
    // must keep focus_hit_hint resolving (0, 1) so Space and F2 continue working.
    let mut eng = GridEngine::new(editable_cols(), 24 * SUBPX_PER_PX).unwrap();
    eng.set_viewport(viewport_px(400, 200)).unwrap();
    eng.prepare(&src, &mut effects).unwrap();

    let mut bufs = FrameBuffers::with_requirements(eng.frame_requirements().unwrap());
    let snap = eng.project_into(&mut bufs).unwrap();
    let cell00 = eng.hit_hint_for(&src, &snap, 20, 40).unwrap();

    // Click (0, 0), release, ArrowRight -> pending_nav_focus at (0, 1).
    eng.reduce(
        Input::PointerDown {
            pointer: PointerId(1),
            x_subpx: 20 * i64::from(SUBPX_PER_PX),
            y_subpx: 40 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        cell00,
        &mut effects,
    )
    .unwrap();
    eng.reduce(
        Input::PointerUp {
            pointer: PointerId(1),
            x_subpx: 20 * i64::from(SUBPX_PER_PX),
            y_subpx: 40 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        cell00,
        &mut effects,
    )
    .unwrap();
    eng.reduce(
        Input::KeyDown {
            key: KeyCode::ArrowRight,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    assert_eq!(eng.interaction().selection.focus, FocusTarget::None);
    assert!(matches!(
        eng.focus_hit_hint(&src).unwrap(),
        HitHint::BodyCell {
            rank: ViewRank(0),
            col_id: ColId(2),
            ..
        }
    ));

    // Press and release ResizeHandle in place (no width change), plus a cancelled resize gesture.
    let handle_hit = HitHint::ResizeHandle {
        token: snap.token,
        col_id: ColId(1),
        pin: PinZone::Center,
        current_width_subpx: 100 * SUBPX_PER_PX,
    };
    effects.clear();
    eng.reduce(
        Input::PointerDown {
            pointer: PointerId(2),
            x_subpx: 100 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        handle_hit,
        &mut effects,
    )
    .unwrap();
    eng.reduce(
        Input::PointerUp {
            pointer: PointerId(2),
            x_subpx: 100 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        handle_hit,
        &mut effects,
    )
    .unwrap();

    // Focus hint MUST still resolve (0, 1), and F2 MUST open edit overlay on ColId(2)!
    let nav_hint = eng.focus_hit_hint(&src).unwrap();
    assert!(matches!(
        nav_hint,
        HitHint::BodyCell {
            rank: ViewRank(0),
            col_id: ColId(2),
            ..
        }
    ));
    effects.clear();
    eng.reduce(
        Input::KeyDown {
            key: KeyCode::F2,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        nav_hint,
        &mut effects,
    )
    .unwrap();
    assert!(
        effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::BeginEditOverlay { .. }))
    );

    // Close edit, re-navigate to (1, 1), do a PointerCancel on ResizeHandle, and verify Space toggles selection!
    eng.reduce(
        Input::KeyDown {
            key: KeyCode::Escape,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    eng.reduce(
        Input::KeyDown {
            key: KeyCode::ArrowDown,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    assert_eq!(eng.interaction().selection.focus, FocusTarget::None);
    eng.reduce(
        Input::PointerDown {
            pointer: PointerId(3),
            x_subpx: 100 * i64::from(SUBPX_PER_PX),
            y_subpx: 10 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        handle_hit,
        &mut effects,
    )
    .unwrap();
    eng.reduce(
        Input::PointerCancel {
            pointer: PointerId(3),
        },
        HitHint::Empty,
        &mut effects,
    )
    .unwrap();
    let nav_hint2 = eng.focus_hit_hint(&src).unwrap();
    assert!(matches!(
        nav_hint2,
        HitHint::BodyCell {
            rank: ViewRank(1),
            col_id: ColId(2),
            ..
        }
    ));
    eng.reduce(
        Input::KeyDown {
            key: KeyCode::Space,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        nav_hint2,
        &mut effects,
    )
    .unwrap();
    assert!(
        eng.interaction()
            .selection
            .selected_rows
            .contains(&RowId(2))
    );
    assert_eq!(
        eng.interaction().selection.focus,
        FocusTarget::Cell {
            key: DisplayKey::Data(OccurrenceId(2)),
            col: ColId(2),
        }
    );
}
