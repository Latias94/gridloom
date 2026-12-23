//! Compiled end-to-end verification of the recipes in `docs/HOST_INTEGRATION_GUIDE.md`.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use gridloom::prelude::*;

#[derive(Clone)]
struct Employee {
    id: u64,
    dept: &'static str,
    team: &'static str,
    name: String,
    score: i64,
}

fn demo_columns() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Auto {
                fallback_subpx: 100 * SUBPX_PER_PX,
            },
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 300 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::TREE_PRIMARY,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 300 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE
                | ColumnFlags::RESIZABLE
                | ColumnFlags::EDITABLE
                | ColumnFlags::HEIGHT_DRIVING,
            format_id: 0,
            compare_id: 0,
            editor_id: Some(1),
        },
        ColumnDef {
            id: ColId(3),
            field: FieldId(2),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 80 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: Some(2),
        },
    ]
}

#[test]
fn canonical_frame_loop_effect_routing_external_headers_and_host_undo() {
    let mut store = OwnedTableSource::new(SourceId(100), 3);
    let r1 = store.insert_row(vec![
        OwnedValue::Text("Eng".into()),
        OwnedValue::Text("Alice".into()),
        OwnedValue::Int(10),
    ]);
    let r2 = store.insert_row(vec![
        OwnedValue::Text("Eng".into()),
        OwnedValue::Text("Bob".into()),
        OwnedValue::Int(20),
    ]);
    let _r3 = store.insert_row(vec![
        OwnedValue::Text("Sales".into()),
        OwnedValue::Text("Cara".into()),
        OwnedValue::Int(30),
    ]);

    let mut engine = GridEngine::new(demo_columns(), 28 * SUBPX_PER_PX)
        .unwrap()
        .with_auto_invalidate_height_driving(true)
        .with_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
    engine.set_max_measured_entries(Some(1024));
    engine
        .set_viewport(Viewport {
            width_subpx: 480 * SUBPX_PER_PX,
            height_subpx: 160 * SUBPX_PER_PX,
            header_row_height_subpx: 0, // External native header container
            scale: ScaleQ16::ONE,
            max_sticky_depth: 2,
            ..Viewport::default()
        })
        .unwrap();

    // Auto column measurement stays separate from manual_widths.
    assert!(
        engine
            .set_measured_column_width(ColId(1), 150 * SUBPX_PER_PX)
            .unwrap()
    );
    assert_eq!(engine.manual_width(ColId(1)), None);
    assert_eq!(
        engine.measured_column_width(ColId(1)),
        Some(150 * SUBPX_PER_PX)
    );

    let mut effects = EffectQueue::new(32);
    let mut buffers = FrameBuffers::default();
    let mut logical_headers = Vec::new();
    let mut host_undo: Vec<WriteSettlement> = Vec::new();

    engine.flush_layout_effects(&mut effects).unwrap();
    engine.prepare(&store, &mut effects).unwrap();
    let req = engine.frame_requirements().unwrap();
    buffers.ensure_capacity(req);
    let snapshot = engine.project_into(&mut buffers).unwrap();

    // External logical headers still project when header_row_height_subpx == 0.
    engine.project_logical_headers_into(false, &mut logical_headers);
    assert_eq!(logical_headers.len(), 3);
    assert_eq!(snapshot.display_rows().count(), 3);
    assert_eq!(snapshot.columns_in_visual_order().count(), 3);

    // Click cell (0, 2) -> F2 -> SetDraftValue(Int(99)) -> Enter -> Validate -> ApplyWrite -> WriteSettled.
    let col2 = snapshot.column_by_visual_index(2).unwrap();
    let row0 = snapshot.rows[0];
    let hit = engine
        .hit_hint_for(&store, &snapshot, col2.phys_x0 + 4, row0.phys_y0 + 4)
        .unwrap();
    engine
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: col2.local_x0 + 4 * i64::from(SUBPX_PER_PX),
                y_subpx: row0.local_y0 + 4 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count: 1,
                modifiers: Modifiers::NONE,
            },
            hit,
            &mut effects,
        )
        .unwrap();
    engine
        .reduce(
            Input::PointerUp {
                pointer: PointerId(1),
                x_subpx: col2.local_x0 + 4 * i64::from(SUBPX_PER_PX),
                y_subpx: row0.local_y0 + 4 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            },
            hit,
            &mut effects,
        )
        .unwrap();
    effects.clear();

    let focus_hit = engine.focus_hit_hint(&store).unwrap();
    engine
        .reduce(
            Input::KeyDown {
                key: KeyCode::F2,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            focus_hit,
            &mut effects,
        )
        .unwrap();

    let mut session_id = None;
    for effect in effects.drain() {
        match effect.owner() {
            EffectOwner::Engine => {
                engine.apply_grid_effect(effect).unwrap();
            }
            EffectOwner::Host => {
                if let Effect::BeginEditOverlay { session_id: id, .. } = effect {
                    let edit = engine.active_edit().expect("active edit");
                    let target = edit.target;
                    let orig = store
                        .cell(target.row, target.field)
                        .value()
                        .unwrap()
                        .to_owned_value();
                    assert!(engine.initialize_edit(id, target, orig));
                    session_id = Some(id);
                }
            }
        }
    }
    let session_id = session_id.expect("overlay opened");
    assert!(effects.is_empty());

    // Active edit protects the column against hiding/removal.
    assert!(matches!(
        engine.set_column_visible(ColId(3), false),
        Err(GridError::ActiveEditConflict)
    ));

    // Typed draft update + Enter commit.
    engine
        .reduce(
            Input::SetDraftValue {
                session_id,
                value: OwnedValue::Int(99),
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    effects.clear();
    engine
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

    let (draft_rev, req_id) = effects
        .drain()
        .find_map(|e| match e {
            Effect::RequestValidation {
                draft_rev, req_id, ..
            } => Some((draft_rev, req_id)),
            _ => None,
        })
        .expect("validation requested");

    engine
        .reduce(
            Input::ValidationReply {
                session_id,
                draft_rev,
                req_id,
                valid: true,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();

    let (tx_id, atomic) = effects
        .drain()
        .find_map(|e| match e {
            Effect::ApplyWrite { tx_id, atomic } => Some((tx_id, atomic)),
            _ => None,
        })
        .expect("apply write");
    let patches = engine
        .in_flight_write(tx_id)
        .expect("in-flight write")
        .patches
        .clone();
    let outcome = store.apply_patches(&patches, atomic);

    engine
        .reduce(
            Input::WriteReply { tx_id, outcome },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();

    for effect in effects.drain() {
        if let Effect::WriteSettled { tx_id } = effect
            && let Some(settlement) = engine.take_write_settlement(tx_id)
        {
            host_undo.push(settlement);
        }
    }
    assert_eq!(engine.take_dropped_write_settlements(), 0);
    assert_eq!(host_undo.len(), 1);
    assert_eq!(host_undo[0].committed[0].patch.target.row, r1);
    assert_eq!(host_undo[0].committed[0].patch.after, OwnedValue::Int(99));

    // Batch row measurement with register_if_needed.
    let key = MeasurementKey {
        source: SourceId(100),
        target: MeasureTarget::Data(OccurrenceId::from_flat_row(r2)),
        content_rev: 1,
        width_sig: engine.height_driving_width_signature(),
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 1,
        scale_rev: 1,
        request_gen: 1,
    };
    engine.prepare(&store, &mut effects).unwrap();
    let batch = engine
        .record_row_measurements_with_source(
            &store,
            &[RowMeasurementUpdate {
                key,
                height_subpx: 56 * SUBPX_PER_PX,
                reported: true,
                register_if_needed: true,
            }],
        )
        .unwrap();
    assert_eq!(batch.applied, 1);
    assert_eq!(engine.row_height_at(ViewRank(1)), Some(56 * SUBPX_PER_PX));

    // Keyboard navigation emits stamped EnsureCellVisible + resolve_pending_focus upgrades focus.
    effects.clear();
    engine
        .reduce(
            Input::KeyDown {
                key: KeyCode::ArrowDown,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    for effect in effects.drain() {
        if effect.is_engine_effect() {
            engine.apply_grid_effect(effect).unwrap();
        }
    }
    assert!(engine.resolve_pending_focus(&store).unwrap());
    assert_eq!(engine.navigation_target(), Some((ViewRank(1), 2)));
}

#[test]
fn remote_passthrough_paging_snapshot_revision_and_slice_try_index() {
    struct RemotePaged {
        source_id: SourceId,
        rev: u64,
        snapshot_rev: u64,
        known_rows: u64,
        loaded: BTreeMap<u64, RowId>,
    }
    impl DataSource for RemotePaged {
        fn source_id(&self) -> SourceId {
            self.source_id
        }
        fn revision(&self) -> u64 {
            self.rev
        }
        fn snapshot_revision(&self) -> u64 {
            self.snapshot_rev
        }
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities {
                remote_sort: true,
                remote_filter: true,
                remote_grouping: true,
                ..SourceCapabilities::remote_paged()
            }
        }
        fn count(&self) -> Count {
            Count::LowerBound(self.known_rows)
        }
        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            self.loaded
                .get(&ordinal)
                .copied()
                .map_or(Read::Missing, Read::Value)
        }
        fn record_version(&self, _: RowId) -> Read<RecordVersion> {
            Read::Missing
        }
        fn cell(&self, _: RowId, _: FieldId) -> Read<CellValue<'_>> {
            Read::Missing
        }
    }

    let mut remote = RemotePaged {
        source_id: SourceId(77),
        rev: 1,
        snapshot_rev: 500,
        known_rows: 10,
        loaded: (0..5).map(|i| (i, RowId(i + 1))).collect(),
    };

    let mut engine = GridEngine::new(demo_columns(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_projection_mode(ProjectionMode::RemotePassthrough)
        .with_flat_tail_policy(FlatTailPolicy::Placeholder);
    engine.toggle_sort(ColId(2), false);

    let mut effects = EffectQueue::new(16);
    engine.prepare(&remote, &mut effects).unwrap();
    // Query metadata stays preserved for header UI even in RemotePassthrough.
    assert_eq!(engine.query().sort.keys.len(), 1);
    assert_eq!(engine.prepared().unwrap().snapshot_revision(), 500);
    assert_eq!(
        engine.prepared().unwrap().next_page_hint(),
        Some((PageRoute::Flat, 10))
    );

    // Register two sibling page requests under snapshot_rev = 500.
    let key_a = engine
        .make_page_key(PageRoute::Flat, 5, 5, 0, RequestId(1))
        .unwrap();
    let key_b = engine
        .make_page_key(PageRoute::Flat, 10, 5, 0, RequestId(2))
        .unwrap();
    engine.page_tracker_mut().register(key_a).unwrap();
    engine.page_tracker_mut().register(key_b).unwrap();

    // Backfill page A: revision bumps (1 -> 2), snapshot_revision stays 500 -> page B stays alive!
    assert!(engine.accept_page_reply(key_a));
    for i in 5..10 {
        remote.loaded.insert(i, RowId(i + 1));
    }
    remote.rev = 2;
    engine.prepare(&remote, &mut effects).unwrap();
    assert!(engine.accept_page_reply(key_b));

    // Verify SliceSource::try_with_row_id_indexed catches duplicate IDs cleanly.
    let dup = [
        Employee {
            id: 7,
            dept: "Eng",
            team: "Core",
            name: "A".into(),
            score: 1,
        },
        Employee {
            id: 7,
            dept: "Eng",
            team: "Core",
            name: "B".into(),
            score: 2,
        },
    ];
    let err = SliceSource::new(SourceId(88), 1, &dup, |row, field| match field.0 {
        0 => CellValue::Text(row.dept),
        1 => CellValue::Text(row.name.as_str()),
        _ => CellValue::Int(row.score),
    })
    .try_with_row_id_indexed(|row, _| RowId(row.id))
    .unwrap_err();
    assert_eq!(
        err,
        DuplicateRowIdError {
            row_id: RowId(7),
            first_index: 0,
            duplicate_index: 1,
        }
    );
}

#[cfg(feature = "serde")]
#[test]
fn portable_layout_snapshot_and_source_view_state_with_nested_groups() {
    let rows = [
        Employee {
            id: 1,
            dept: "Eng",
            team: "Core",
            name: "Alice".into(),
            score: 10,
        },
        Employee {
            id: 2,
            dept: "Eng",
            team: "Infra",
            name: "Bob".into(),
            score: 20,
        },
        Employee {
            id: 3,
            dept: "Sales",
            team: "West",
            name: "Cara".into(),
            score: 30,
        },
    ];
    let source = SliceSource::new(SourceId(501), 1, &rows, |r, f| match f.0 {
        0 => CellValue::Text(r.dept),
        1 => CellValue::Text(r.team),
        _ => CellValue::Int(r.score),
    })
    .try_with_row_id_indexed(|r, _| RowId(r.id))
    .unwrap();

    let mut engine = GridEngine::new(demo_columns(), 28 * SUBPX_PER_PX).unwrap();
    engine.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
    engine
        .set_measured_column_width(ColId(1), 180 * SUBPX_PER_PX)
        .unwrap();

    let mut effects = EffectQueue::new(16);
    engine.prepare(&source, &mut effects).unwrap();

    // Collapse child [Eng, Core] first, then collapse parent [Eng].
    let core_group = engine
        .find_group_by_path(&[
            (FieldId(0), GroupValue::Text("Eng".into())),
            (FieldId(1), GroupValue::Text("Core".into())),
        ])
        .unwrap();
    let eng_group = engine
        .find_group_by_path(&[(FieldId(0), GroupValue::Text("Eng".into()))])
        .unwrap();
    assert!(engine.set_group_expanded(core_group, false));
    assert!(engine.set_group_expanded(eng_group, false));
    engine.prepare(&source, &mut effects).unwrap();

    let layout = capture_layout(&engine);
    let view_state = capture_view_state(&engine).expect("bound view state");
    // Measured Auto column width must NOT leak into manual_width_subpx.
    assert_eq!(layout.columns[0].manual_width_subpx, None);

    let layout_json = serde_json::to_string(&layout).unwrap();
    let state_json = serde_json::to_string(&view_state).unwrap();

    // Restore into a fresh engine: [Eng, Core] stays pending while [Eng] is collapsed,
    // and takes effect as soon as the user expands [Eng]!
    let mut restored = GridEngine::new(demo_columns(), 28 * SUBPX_PER_PX).unwrap();
    apply_layout(&mut restored, &serde_json::from_str(&layout_json).unwrap()).unwrap();
    apply_view_state(&mut restored, &serde_json::from_str(&state_json).unwrap()).unwrap();
    restored.prepare(&source, &mut effects).unwrap();

    let eng_restored = restored
        .find_group_by_path(&[(FieldId(0), GroupValue::Text("Eng".into()))])
        .unwrap();
    assert!(!restored.group_expansion().is_expanded(eng_restored));
    assert!(restored.set_group_expanded(eng_restored, true));
    restored.prepare(&source, &mut effects).unwrap();

    let core_restored = restored
        .find_group_by_path(&[
            (FieldId(0), GroupValue::Text("Eng".into())),
            (FieldId(1), GroupValue::Text("Core".into())),
        ])
        .unwrap();
    assert!(!restored.group_expansion().is_expanded(core_restored));

    // Multi-tab lifecycle cleanup via unified SourceStagingTable.
    assert!(!restored.clear_staged_source(SourceId(501)));
    assert_eq!(restored.staged_source_count(), 0);
}

#[test]
fn custom_keymap_uses_the_desktop_fallback_outside_normal_mode() {
    let mut store = OwnedTableSource::new(SourceId(42), 3);
    let first = store.insert_row(vec![OwnedValue::Int(1); 3]);
    let second = store.insert_row(vec![OwnedValue::Int(2); 3]);
    let mut engine = GridEngine::new(demo_columns(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_interaction_config(InteractionConfig {
            edit_commit_advance: EditCommitAdvance::Spreadsheet,
            ..InteractionConfig::default()
        });
    let mut effects = EffectQueue::new(8);
    engine.prepare(&store, &mut effects).unwrap();
    let cell = |row| FocusTarget::Cell {
        key: DisplayKey::Data(OccurrenceId::from_flat_row(row)),
        col: ColId(2),
    };
    engine.set_focus_with_source(&store, cell(first)).unwrap();
    for key in [
        KeyCode::Enter,
        KeyCode::Char('j'),
        KeyCode::Char('e'),
        KeyCode::Escape,
    ] {
        let editing = engine.active_edit().is_some();
        let action = match key {
            KeyCode::Char('j') if !editing => Some(GridAction::Move {
                direction: GridMove::Down,
                extend: false,
                additive: false,
                tree_aware: false,
            }),
            KeyCode::Char('e') if !editing => Some(GridAction::BeginEdit { seed_char: None }),
            KeyCode::Enter if !editing => None,
            _ => default_key_action(
                key,
                Modifiers::NONE,
                editing,
                engine.interaction_config().edit_commit_advance,
            ),
        };
        if let Some(action) = action {
            let hint = engine.focus_hit_hint(&store).unwrap();
            engine
                .reduce(Input::Action(action), hint, &mut effects)
                .unwrap();
            engine.resolve_pending_focus(&store).unwrap();
        }
        if key == KeyCode::Char('e') {
            assert_eq!(engine.active_edit().unwrap().target.row, second);
        }
    }
    assert!(engine.active_edit().is_none());
}
