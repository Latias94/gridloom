use std::cell::Cell;

#[path = "wave3/api_additions.rs"]
mod api_additions;
#[path = "wave3/audit.rs"]
mod audit;

use gridloom_core::{
    AnchorMode, BorderEdges, BoundedStringSink, CellRange, CellValue, ColId, ColumnDef,
    ColumnFlags, Count, DataSource, DisplayKey, DuplicateTargetPolicy, Effect, EffectQueue,
    FieldId, FilterExpr, FilterId, FilterOp, FocusTarget, FrameBuffers, FrameToken, GestureFsm,
    GridEngine, GridError, HitHint, HitTarget, Input, KeyCode, LayoutDirection, Modifiers,
    NumericBound, OccurrenceId, OwnedValue, PinZone, PinnedRowSpec, PlanError, PointerButton,
    PointerId, Read, RecordVersion, ResizeEdge, RowId, SUBPX_PER_PX, SortKeySpec, SortSpec,
    SourceCapabilities, SourceId, SubPx, SummaryId, SyntheticRowPastePolicy, TsvDialect,
    VerticalBand, ViewRank, Viewport, WidthPolicy,
};

const UNIT: i64 = SUBPX_PER_PX as i64;
const POINTER: PointerId = PointerId(1);
const FOOTER: SummaryId = SummaryId(50);

struct FixtureSource {
    id: SourceId,
    gap: Option<u64>,
    version_reads: Cell<u32>,
}

impl FixtureSource {
    fn new(id: u64) -> Self {
        Self {
            id: SourceId(id),
            gap: None,
            version_reads: Cell::new(0),
        }
    }
}

impl DataSource for FixtureSource {
    fn source_id(&self) -> SourceId {
        self.id
    }
    fn revision(&self) -> u64 {
        1
    }
    fn capabilities(&self) -> SourceCapabilities {
        if self.gap.is_some() {
            SourceCapabilities {
                ordinal_seek: true,
                cursor_only: false,
                ..SourceCapabilities::remote_paged()
            }
        } else {
            SourceCapabilities::local_complete()
        }
    }
    fn count(&self) -> Count {
        Count::Exact(4)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < 4 && Some(ordinal) != self.gap {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }
    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        self.version_reads.set(self.version_reads.get() + 1);
        Read::Value(RecordVersion(7))
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        Read::Value(match field.0 {
            0 => CellValue::Int([30, 10, 20, 40][row.0 as usize - 1]),
            4 => CellValue::Bool(row.0 > 2),
            _ => CellValue::UInt(row.0 * 10 + u64::from(field.0)),
        })
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0
            .checked_sub(1)
            .filter(|&ordinal| ordinal < 4 && Some(ordinal) != self.gap)
    }
}

fn engine(direction: LayoutDirection) -> GridEngine {
    let columns = [
        PinZone::Left,
        PinZone::Center,
        PinZone::Center,
        PinZone::Right,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, pin)| ColumnDef {
        id: ColId(index as u32 + 1),
        field: FieldId(index as u32),
        width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
        min_subpx: 1,
        max_subpx: 800 * SUBPX_PER_PX,
        pin,
        visible: true,
        pin_priority: index as u16,
        flags: ColumnFlags::EDITABLE | ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    })
    .collect();
    let mut engine = GridEngine::new(columns, 20 * SUBPX_PER_PX).unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 400 * SUBPX_PER_PX,
            height_subpx: 110 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            direction,
            ..Viewport::default()
        })
        .unwrap();
    engine
}

fn frame_buffers(engine: &GridEngine) -> FrameBuffers {
    FrameBuffers::with_requirements(engine.frame_requirements().unwrap())
}

fn hint_at(engine: &GridEngine, source: &FixtureSource, x_px: i32, y_px: i32) -> HitHint {
    let mut buffers = frame_buffers(engine);
    let frame = engine.project_into(&mut buffers).unwrap();
    engine.hit_hint_for(source, &frame, x_px, y_px).unwrap()
}

fn down(x_px: i64) -> Input<'static> {
    Input::PointerDown {
        pointer: POINTER,
        x_subpx: x_px * UNIT,
        y_subpx: 0,
        button: PointerButton::Primary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    }
}

fn move_to(x_px: i64) -> Input<'static> {
    Input::PointerMove {
        pointer: POINTER,
        x_subpx: x_px * UNIT,
        y_subpx: 0,
        modifiers: Modifiers::NONE,
    }
}

fn up(x_px: i64) -> Input<'static> {
    Input::PointerUp {
        pointer: POINTER,
        x_subpx: x_px * UNIT,
        y_subpx: 0,
        button: PointerButton::Primary,
        modifiers: Modifiers::NONE,
    }
}

fn key(key: KeyCode) -> Input<'static> {
    Input::KeyDown {
        key,
        modifiers: Modifiers::NONE,
        ime_composing: false,
    }
}

#[test]
fn pinned_data_moves_once_and_filtered_or_absent_pins_disappear() {
    let source = FixtureSource::new(1);
    let mut engine = engine(LayoutDirection::Rtl);
    engine.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::NumberRange {
                min: Some(NumericBound::Int(20)),
                max: None,
            },
        },
    )));
    let data = |id| PinnedRowSpec::Data(OccurrenceId(id));
    engine.set_pinned_top_rows(vec![data(2), data(3), data(3), data(99)]);
    engine.set_pinned_bottom_rows(vec![data(3), data(4), PinnedRowSpec::Summary(FOOTER)]);
    let view = engine.prepare(&source, &mut EffectQueue::new(8)).unwrap();
    assert_eq!(view.row_count(), 4);
    assert_eq!(view.body_count(), 1);
    assert_eq!(
        [0, 1, 2, 3].map(|rank| view.display_key_at(ViewRank(rank))),
        [
            Some(DisplayKey::Data(OccurrenceId(3))),
            Some(DisplayKey::Data(OccurrenceId(1))),
            Some(DisplayKey::Data(OccurrenceId(4))),
            Some(DisplayKey::Summary(FOOTER)),
        ]
    );
    let mut buffers = frame_buffers(&engine);
    let frame = engine.project_into(&mut buffers).unwrap();
    let hit = engine.hit_test(&frame, 150, frame.pinned_top_clip_y.0);
    let resolved = engine.resolve_hit(&source, hit).unwrap().unwrap();
    assert_eq!(
        (
            resolved.band,
            resolved.rank,
            resolved.row_id,
            resolved.col_id
        ),
        (VerticalBand::PinnedTop, ViewRank(0), RowId(3), ColId(3))
    );
    let mut sink = BoundedStringSink::new(32);
    engine
        .export_range_tsv(
            &source,
            frame.token,
            CellRange::from_corners(0, 1, 0, 2),
            TsvDialect::Quoted,
            &mut sink,
        )
        .unwrap();
    assert_eq!(sink.as_str(), "32\t31");
}

#[test]
fn stale_paste_tokens_fail_before_any_version_read() {
    let first = FixtureSource::new(2);
    let second = FixtureSource::new(3);
    let mut engine = engine(LayoutDirection::Rtl);
    let mut effects = EffectQueue::new(8);
    let input = [vec!["edit".into()]];
    let paste = |engine: &GridEngine, source: &FixtureSource, token: FrameToken, row| {
        engine.plan_paste_patches(
            source,
            token,
            (ViewRank(row), 1),
            &input,
            DuplicateTargetPolicy::RejectConflict,
            SyntheticRowPastePolicy::Reject,
        )
    };
    engine.prepare(&first, &mut effects).unwrap();
    let original = engine.current_token();
    engine.set_sort(SortSpec::single(SortKeySpec {
        field: FieldId(0),
        ..SortKeySpec::default()
    }));
    assert_eq!(
        paste(&engine, &first, original, 0),
        Err(PlanError::StaleFrameToken.into())
    );
    engine.prepare(&first, &mut effects).unwrap();
    let sorted = engine.current_token();
    assert_eq!(
        paste(&engine, &first, original, 0),
        Err(PlanError::StaleFrameToken.into())
    );
    engine.set_group_by(vec![FieldId(4)]).unwrap();
    engine.prepare(&first, &mut effects).unwrap();
    let grouped = engine.current_token();
    assert_eq!(
        paste(&engine, &first, sorted, 1),
        Err(PlanError::StaleFrameToken.into())
    );
    assert_eq!(first.version_reads.get(), 0);
    engine.prepare(&second, &mut effects).unwrap();
    assert_eq!(
        paste(&engine, &second, grouped, 1),
        Err(PlanError::StaleFrameToken.into())
    );
    assert_eq!(second.version_reads.get(), 0);
    let patches = paste(&engine, &second, engine.current_token(), 1).unwrap();
    assert_eq!(patches.len(), 1);
    assert_eq!(second.version_reads.get(), 1);
    assert_eq!(patches[0].target.row, RowId(2));
    assert_eq!(patches[0].target.field, FieldId(2));
    assert_eq!(patches[0].target.source, second.id);
}

#[test]
fn synthetic_paste_policies_advance_distinctly_but_never_skip_a_gap() {
    let source = FixtureSource::new(4);
    let mut engine = engine(LayoutDirection::Rtl);
    engine.set_pinned_top_rows(vec![PinnedRowSpec::Summary(FOOTER)]);
    engine.set_group_by(vec![FieldId(4)]).unwrap();
    let mut effects = EffectQueue::new(8);
    engine.prepare(&source, &mut effects).unwrap();
    let input: Vec<_> = ["first", "second", "third"]
        .into_iter()
        .map(|text| vec![text.into()])
        .collect();
    let paste = |engine: &GridEngine, source: &FixtureSource, policy| {
        engine.plan_paste_patches(
            source,
            engine.current_token(),
            (ViewRank(0), 1),
            &input,
            DuplicateTargetPolicy::RejectConflict,
            policy,
        )
    };
    assert_eq!(
        paste(&engine, &source, SyntheticRowPastePolicy::Reject),
        Err(GridError::InvalidInput)
    );
    assert_eq!(source.version_reads.get(), 0);
    let kept = paste(&engine, &source, SyntheticRowPastePolicy::SkipRowKeepInput).unwrap();
    assert_eq!(
        kept.iter()
            .map(|patch| patch.target.row)
            .collect::<Vec<_>>(),
        [RowId(1), RowId(2), RowId(3)]
    );
    assert_eq!(kept[0].after, OwnedValue::Text("first".into()));
    let consumed = paste(
        &engine,
        &source,
        SyntheticRowPastePolicy::SkipRowConsumeInput,
    )
    .unwrap();
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].target.row, RowId(1));
    assert_eq!(consumed[0].after, OwnedValue::Text("third".into()));

    let gap = FixtureSource {
        gap: Some(0),
        ..FixtureSource::new(5)
    };
    engine.set_group_by(Vec::new()).unwrap();
    engine.set_pinned_top_rows(Vec::new());
    engine.prepare(&gap, &mut effects).unwrap();
    for policy in [
        SyntheticRowPastePolicy::Reject,
        SyntheticRowPastePolicy::SkipRowKeepInput,
        SyntheticRowPastePolicy::SkipRowConsumeInput,
    ] {
        assert_eq!(paste(&engine, &gap, policy), Err(GridError::IncompleteRead));
    }
    assert_eq!(gap.version_reads.get(), 0);
    assert_eq!(
        engine.export_range_tsv(
            &gap,
            engine.current_token(),
            CellRange::from_corners(0, 0, 0, 0),
            TsvDialect::Quoted,
            &mut BoundedStringSink::new(16)
        ),
        Err(GridError::IncompleteRead)
    );
}

#[test]
fn group_hit_hints_toggle_and_all_non_writable_hits_validate_token_first() {
    let source = FixtureSource::new(6);
    let mut engine = engine(LayoutDirection::Ltr);
    engine.set_group_by(vec![FieldId(4)]).unwrap();
    engine.set_pinned_bottom_rows(vec![PinnedRowSpec::Summary(FOOTER)]);
    let mut effects = EffectQueue::new(8);
    engine.prepare(&source, &mut effects).unwrap();
    let inline = hint_at(&engine, &source, 10, 21);
    let HitHint::GroupHeader {
        group_id,
        sticky: false,
        depth: 0,
        ..
    } = inline
    else {
        panic!("inline group must be interactive")
    };
    engine.reduce(down(10), inline, &mut effects).unwrap();
    for (action, expanded) in [(None, false), (Some(KeyCode::Enter), true)] {
        if let Some(action) = action {
            let focus = engine.focus_hit_hint(&source).unwrap();
            engine.reduce(key(action), focus, &mut effects).unwrap();
        }
        let effect = Effect::SetGroupExpanded {
            source: source.source_id(),
            group_id,
            expanded,
        };
        assert!(effects.as_slice().contains(&effect));
        assert!(engine.apply_grid_effect(effect).unwrap());
        effects.clear();
        engine.prepare(&source, &mut effects).unwrap();
        assert_eq!(
            engine.interaction().selection.focus,
            FocusTarget::Row(DisplayKey::Group(group_id))
        );
    }
    engine
        .set_viewport(Viewport {
            max_sticky_depth: 1,
            ..engine.viewport()
        })
        .unwrap();
    engine.scroll_to(SubPx::ZERO, SubPx::from_px(25), AnchorMode::ExplicitJump);
    let mut buffers = frame_buffers(&engine);
    let frame = engine.project_into(&mut buffers).unwrap();
    let hits = [
        engine.hit_test(&frame, 99, 1),
        engine.hit_test(&frame, 10, 1),
        engine.hit_test(&frame, 10, frame.body_clip_y.0),
        engine.hit_test(&frame, 10, frame.pinned_bottom_clip_y.0),
    ];
    assert!(matches!(hits[0], HitTarget::ResizeHandle { .. }));
    assert!(matches!(hits[1], HitTarget::Header { .. }));
    assert!(matches!(hits[2], HitTarget::StickyGroup { group_id: id, .. } if id == group_id));
    assert!(matches!(
        hits[3],
        HitTarget::BodyCell {
            key: Some(DisplayKey::Summary(FOOTER)),
            ..
        }
    ));
    for hit in hits {
        assert_eq!(engine.resolve_hit(&source, hit), Ok(None));
    }
    let sticky = engine
        .hit_hint_for(&source, &frame, 10, frame.body_clip_y.0)
        .unwrap();
    assert!(
        matches!(sticky, HitHint::GroupHeader { group_id: id, sticky: true, .. } if id == group_id)
    );
    engine.reduce(down(10), sticky, &mut effects).unwrap();
    let collapse = Effect::SetGroupExpanded {
        source: source.source_id(),
        group_id,
        expanded: false,
    };
    assert!(effects.as_slice().contains(&collapse));
    engine.apply_grid_effect(collapse).unwrap();
    effects.clear();
    engine.prepare(&source, &mut effects).unwrap();
    let focus = engine.focus_hit_hint(&source).unwrap();
    engine
        .reduce(key(KeyCode::Space), focus, &mut effects)
        .unwrap();
    assert!(effects.as_slice().contains(&Effect::SetGroupExpanded {
        source: source.source_id(),
        group_id,
        expanded: true
    }));
    for hit in hits {
        assert_eq!(
            engine.resolve_hit(&source, hit),
            Err(PlanError::StaleFrameToken)
        );
        assert_eq!(
            gridloom_core::resolve_hit(&source, hit, engine.current_token()),
            Err(PlanError::StaleFrameToken)
        );
    }
    assert_eq!(source.version_reads.get(), 0);
}

#[test]
fn rtl_box_selection_and_keyboard_follow_physical_order() {
    let source = FixtureSource::new(7);
    let mut engine = engine(LayoutDirection::Rtl);
    let mut effects = EffectQueue::new(32);
    engine.prepare(&source, &mut effects).unwrap();
    let left = hint_at(&engine, &source, 10, 21);
    let center = hint_at(&engine, &source, 150, 41);
    engine.reduce(down(10), left, &mut effects).unwrap();
    engine.reduce(move_to(150), center, &mut effects).unwrap();
    engine.reduce(up(150), center, &mut effects).unwrap();
    assert_eq!(
        engine.interaction().selection.ranges.current,
        Some(CellRange::from_corners(0, 0, 1, 1))
    );
    let mut buffers = frame_buffers(&engine);
    let frame = engine.project_into(&mut buffers).unwrap();
    assert_eq!(frame.selections.len(), 2);
    assert_eq!(
        (
            frame.selections[0].phys_rect.x0,
            frame.selections[0].phys_rect.x1
        ),
        (0, 100)
    );
    assert_eq!(
        (
            frame.selections[1].phys_rect.x0,
            frame.selections[1].phys_rect.x1
        ),
        (100, 200)
    );
    assert!(!frame.selections[0].borders.contains(BorderEdges::RIGHT));
    assert_eq!(
        frame.selections[1].borders,
        BorderEdges::ALL.without(BorderEdges::LEFT)
    );
    for (action, expected) in [
        (KeyCode::ArrowRight, ColId(3)),
        (KeyCode::ArrowRight, ColId(2)),
        (KeyCode::ArrowRight, ColId(4)),
        (KeyCode::ArrowLeft, ColId(2)),
        (KeyCode::Home, ColId(1)),
        (KeyCode::End, ColId(4)),
    ] {
        let focus = engine.focus_hit_hint(&source).unwrap();
        engine.reduce(key(action), focus, &mut effects).unwrap();
        assert!(
            matches!(engine.focus_hit_hint(&source).unwrap(), HitHint::Cell { col_id, .. } if col_id == expected)
        );
    }
    engine
        .move_column_relative(ColId(2), ColId(3), true)
        .unwrap();
    let solved = engine.solved_columns();
    let before = solved.visual_to_display(1, LayoutDirection::Rtl).unwrap();
    assert_eq!(solved.cols[before].col_id, ColId(2));
}

#[test]
fn rtl_edge_scrolling_reverses_logical_delta_and_direction_change_releases_capture() {
    let source = FixtureSource::new(8);
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let mut engine = engine(direction);
        let mut effects = EffectQueue::new(16);
        engine.prepare(&source, &mut effects).unwrap();
        engine
            .set_viewport(Viewport {
                width_subpx: 360 * SUBPX_PER_PX,
                ..engine.viewport()
            })
            .unwrap();
        let hint = hint_at(&engine, &source, 180, 25);
        engine.reduce(down(180), hint, &mut effects).unwrap();
        for edge in [101, 259] {
            let hint = hint_at(&engine, &source, edge, 65);
            let movement = Input::PointerMove {
                pointer: POINTER,
                x_subpx: i64::from(edge) * UNIT,
                y_subpx: 65 * UNIT,
                modifiers: Modifiers::NONE,
            };
            engine.reduce(movement, hint, &mut effects).unwrap();
            effects.clear();
            engine
                .reduce(Input::AnimationTick { dt_ms: 16 }, hint, &mut effects)
                .unwrap();
            let expect_positive = (edge == 259) == (direction == LayoutDirection::Ltr);
            assert!(effects.as_slice().iter().any(|effect| matches!(effect, Effect::ScrollBy { dx_subpx, dy_subpx: 0 } if *dx_subpx != 0 && (*dx_subpx > 0) == expect_positive)));
        }
        engine.set_direction(if direction == LayoutDirection::Ltr {
            LayoutDirection::Rtl
        } else {
            LayoutDirection::Ltr
        });
        assert_eq!(engine.interaction().gesture, GestureFsm::Idle);
        assert!(engine.interaction().selection.ranges.current.is_none());
        effects.clear();
        engine.flush_layout_effects(&mut effects).unwrap();
        assert!(effects.as_slice().contains(&Effect::RequestTick(false)));
        assert!(
            effects
                .as_slice()
                .contains(&Effect::ReleasePointer(POINTER))
        );
    }
}

#[test]
fn left_edge_resize_uses_the_same_width_on_move_and_release() {
    let source = FixtureSource::new(9);
    let mut engine = engine(LayoutDirection::Rtl);
    let mut effects = EffectQueue::new(8);
    engine.prepare(&source, &mut effects).unwrap();
    let hint = hint_at(&engine, &source, 200, 1);
    assert!(matches!(
        hint,
        HitHint::ResizeHandle {
            col_id: ColId(2),
            edge: ResizeEdge::Left,
            ..
        }
    ));
    engine.reduce(down(200), hint, &mut effects).unwrap();
    effects.clear();
    engine
        .reduce(move_to(190), HitHint::Empty, &mut effects)
        .unwrap();
    let Effect::ColumnResizePreview {
        gesture_id,
        col,
        width_subpx,
    } = effects.as_slice()[0]
    else {
        panic!("expected a resize preview")
    };
    assert_eq!(width_subpx, 110 * SUBPX_PER_PX);
    engine.apply_grid_effect(effects.as_slice()[0]).unwrap();
    effects.clear();
    engine
        .reduce(up(190), HitHint::Empty, &mut effects)
        .unwrap();
    let commit = Effect::ColumnResizeCommit {
        gesture_id,
        col,
        width_subpx,
    };
    assert!(effects.as_slice().contains(&commit));
    engine.apply_grid_effect(commit).unwrap();
    assert_eq!(engine.manual_width(col), Some(width_subpx));
}

#[test]
fn direction_and_effective_pin_changes_cancel_resize_and_fence_delayed_effects() {
    enum Change {
        Direction,
        Viewport,
        Drag,
    }
    let source = FixtureSource::new(10);
    for change in [Change::Direction, Change::Viewport, Change::Drag] {
        let mut engine = engine(LayoutDirection::Rtl);
        let mut effects = EffectQueue::new(8);
        engine.prepare(&source, &mut effects).unwrap();
        let hint = hint_at(&engine, &source, 99, 1);
        engine.reduce(down(99), hint, &mut effects).unwrap();
        effects.clear();
        let endpoint = if matches!(change, Change::Drag) {
            399
        } else {
            109
        };
        engine
            .reduce(move_to(endpoint), HitHint::Empty, &mut effects)
            .unwrap();
        let delayed = effects.as_slice()[0];
        let Effect::ColumnResizePreview {
            gesture_id,
            col,
            width_subpx,
        } = delayed
        else {
            panic!("expected a resize preview")
        };
        let epoch = engine.col_order_epoch();
        engine.apply_grid_effect(delayed).unwrap();
        match change {
            Change::Direction => engine.set_direction(LayoutDirection::Ltr),
            Change::Viewport => engine
                .set_viewport(Viewport {
                    width_subpx: 195 * SUBPX_PER_PX,
                    ..engine.viewport()
                })
                .unwrap(),
            Change::Drag => {}
        }
        assert_eq!(engine.col_order_epoch(), epoch + 1);
        assert_eq!(engine.interaction().gesture, GestureFsm::Idle);
        assert!(
            engine
                .flush_layout_effects(&mut EffectQueue::new(0))
                .is_err()
        );
        effects.clear();
        engine
            .reduce(up(endpoint), HitHint::Empty, &mut effects)
            .unwrap();
        assert!(
            effects
                .as_slice()
                .contains(&Effect::ReleasePointer(POINTER))
        );
        assert!(
            !effects
                .as_slice()
                .iter()
                .any(|effect| matches!(effect, Effect::ColumnResizeCommit { .. }))
        );
        let current = engine.current_token();
        engine.apply_grid_effect(delayed).unwrap();
        engine
            .apply_grid_effect(Effect::ColumnResizeCommit {
                gesture_id,
                col,
                width_subpx,
            })
            .unwrap();
        assert_eq!(engine.current_token(), current);
        assert_eq!(engine.manual_width(col), None);
    }
}
