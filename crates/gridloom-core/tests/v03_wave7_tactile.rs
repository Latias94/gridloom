//! Desktop interactions, including failure and retry at the effect boundary.
use gridloom_core::*;
#[path = "support/interaction.rs"]
mod fixture;
use fixture::*;

const P: i64 = SUBPX_PER_PX as i64;
const POINTER: PointerId = PointerId(7);
const EMPTY: HitHint = HitHint::Empty;
fn spreadsheet() -> InteractionConfig {
    InteractionConfig {
        edit_commit_advance: EditCommitAdvance::Spreadsheet,
        ..InteractionConfig::default()
    }
}

fn ctx(hit: HitHint) -> ReduceContext {
    ReduceContext {
        row_count: 4,
        col_count: 3,
        hit,
        hit_direct_match: true,
        center_x0_subpx: 10 * P,
        center_x1_subpx: 110 * P,
        vertical_layout: VerticalLayout::new(120 * PX, 10 * P as u64, 0, 10 * P as u64),
        sticky_inset_subpx: 10 * P,
        drag_scroll_config: DragScrollConfig {
            edge_zone_subpx: 10 * P,
            max_speed_subpx_per_sec: 6400,
        },
        ..ReduceContext::default()
    }
}

fn cell(r: u64, c: u32) -> HitHint {
    HitHint::Cell {
        token: FrameToken::default(),
        band: VerticalBand::Body,
        rank: ViewRank(r),
        key: DisplayKey::Data(OccurrenceId(r + 1)),
        row: Some(RowId(r + 1)),
        version: Some(RecordVersion(1)),
        visual_col: c,
        col_id: ColId(c),
        field: FieldId(c),
        editable: true,
    }
}

fn handle() -> HitHint {
    HitHint::ResizeHandle {
        token: FrameToken::default(),
        col_id: ColId(0),
        pin: PinZone::Center,
        edge: ResizeEdge::Right,
        current_width_subpx: 100 * PX,
    }
}

fn header() -> HitHint {
    HitHint::Header {
        token: FrameToken::default(),
        col_id: ColId(0),
        pin: PinZone::Center,
        display_col: 0,
    }
}

fn down(click_count: u8) -> Input<'static> {
    Input::PointerDown {
        pointer: POINTER,
        x_subpx: 12 * P,
        y_subpx: 22 * P,
        button: PointerButton::Primary,
        click_count,
        modifiers: Modifiers::NONE,
    }
}

fn moved(x_subpx: i64, y_subpx: i64) -> Input<'static> {
    Input::PointerMove {
        pointer: POINTER,
        x_subpx,
        y_subpx,
        modifiers: Modifiers::NONE,
    }
}

fn up(x_subpx: i64) -> Input<'static> {
    Input::PointerUp {
        pointer: POINTER,
        x_subpx,
        y_subpx: 22 * P,
        button: PointerButton::Primary,
        modifiers: Modifiers::NONE,
    }
}

fn key(key: KeyCode, shift: bool) -> Input<'static> {
    Input::KeyDown {
        key,
        modifiers: if shift {
            Modifiers::SHIFT
        } else {
            Modifiers::NONE
        },
        ime_composing: false,
    }
}

fn send(
    s: &mut InteractionState,
    input: Input<'_>,
    context: &ReduceContext,
) -> (DirtyFlags, Vec<Effect>) {
    let mut q = EffectQueue::new(16);
    let flags = s.reduce(input, context, &mut q).unwrap();
    (flags, q.as_slice().to_vec())
}

fn run(s: &mut InteractionState, input: Input<'_>, hit: HitHint) -> Vec<Effect> {
    send(s, input, &ctx(hit)).1
}

fn atomic(s: &mut InteractionState, input: Input<'_>, hit: HitHint, needed: usize) -> Vec<Effect> {
    let before = s.clone();
    let mut q = EffectQueue::new(needed);
    q.try_push_slice(&[Effect::HostUndoRequest]).unwrap();
    let old = q.clone();
    let error = s.reduce(input.clone(), &ctx(hit), &mut q).unwrap_err();
    assert_eq!(error.required, needed);
    assert_eq!(*s, before);
    assert_eq!(q, old);
    q.clear();
    s.reduce(input, &ctx(hit), &mut q).unwrap();
    q.as_slice().to_vec()
}

#[test]
fn hover_and_click_cursors_are_atomic_and_quiet() {
    let mut s = InteractionState::default();
    let resize = Effect::CursorChanged(CursorHint::ColResize);
    let reset = Effect::CursorChanged(CursorHint::Default);
    let hover = moved(0, 0);
    s.selection
        .ranges
        .begin((42, 0, LayoutDirection::Ltr), 1, 1, false);
    let initial = s.selection.clone();
    assert_eq!(atomic(&mut s, hover.clone(), handle(), 1), [resize]);
    assert_eq!(
        send(&mut s, hover.clone(), &ctx(handle())),
        (DirtyFlags::NONE, vec![])
    );
    assert_eq!(
        send(&mut s, hover.clone(), &ctx(EMPTY)),
        (DirtyFlags::NONE, vec![reset])
    );
    assert_eq!(s.selection, initial);
    for hit in [cell(0, 0), header()] {
        for hovered in [false, true] {
            if hovered {
                assert_eq!(run(&mut s, hover.clone(), handle()), [resize]);
            }
            let mut expected = vec![Effect::CapturePointer(POINTER)];
            if hovered {
                expected.push(reset);
            }
            expected.push(Effect::NeedsRedraw);
            assert_eq!(run(&mut s, down(1), hit), expected);
            run(&mut s, up(12 * P), hit);
        }
    }
    for release in [
        up(12 * P),
        Input::PointerCancel { pointer: POINTER },
        key(KeyCode::Escape, false),
    ] {
        assert_eq!(
            run(&mut s, down(1), handle()),
            [Effect::CapturePointer(POINTER), resize]
        );
        assert!(run(&mut s, release, EMPTY).contains(&reset));
        assert_eq!(run(&mut s, hover.clone(), handle()), [resize]);
    }
    let before = s.clone();
    assert_eq!(s.required_source_change_effects(), 2);
    assert!(s.on_source_changed(&mut EffectQueue::new(1)).is_err());
    assert_eq!(s, before);
    let mut effects = EffectQueue::new(2);
    s.on_source_changed(&mut effects).unwrap();
    assert_eq!(effects.as_slice(), [reset, Effect::NeedsRedraw]);
    assert_eq!(run(&mut s, hover, handle()), [resize]);
}

#[test]
fn resize_threshold_is_only_for_drag_start_and_double_click_never_captures() {
    let mut s = InteractionState::default();
    run(&mut s, down(1), handle());
    assert_eq!(run(&mut s, moved(14 * P, 0), EMPTY), []);
    assert_eq!(
        run(&mut s, up(14 * P), EMPTY),
        [
            Effect::ReleasePointer(POINTER),
            Effect::CursorChanged(CursorHint::Default)
        ]
    );
    run(&mut s, down(1), handle());
    for delta in [2 * P + 1, 1, -1] {
        let events = run(&mut s, moved(12 * P + delta, 0), EMPTY);
        assert!(
            matches!(events[0],Effect::ColumnResizePreview{width_subpx,..} if i64::from(width_subpx)==100*P+delta)
        );
    }
    assert!(
        matches!(run(&mut s,up(12*P+1),EMPTY)[0],Effect::ColumnResizeCommit{width_subpx,..} if width_subpx==100*PX+1)
    );
    for clicks in [2, 3] {
        let fit = Effect::AutoFitColumn { col: ColId(0) };
        assert_eq!(fit.owner(), EffectOwner::Host);
        assert_eq!(atomic(&mut s, down(clicks), handle(), 1), [fit]);
        assert_eq!(s.gesture, GestureFsm::Idle);
    }
}

#[test]
fn cell_slop_delays_ticks_until_crossing_a_cell_or_four_pixels() {
    for (x, y, hit) in [
        (17, 22, cell(0, 0)),
        (12, 27, cell(0, 0)),
        (13, 22, cell(1, 0)),
    ] {
        let mut s = InteractionState::default();
        run(&mut s, down(1), cell(0, 0));
        let before = s.clone();
        for jitter in [2, 4] {
            assert_eq!(
                send(&mut s, moved((12 + jitter) * P, 22 * P), &ctx(cell(0, 0))),
                (DirtyFlags::NONE, vec![])
            );
            assert_eq!(run(&mut s, Input::AnimationTick { dt_ms: 20 }, EMPTY), []);
            assert_eq!(s, before);
        }
        assert_eq!(
            atomic(&mut s, moved(x * P, y * P), hit, 2),
            [Effect::RequestTick(true), Effect::NeedsRedraw]
        );
        assert!(matches!(
            s.gesture,
            GestureFsm::BoxSelecting { dragging: true, .. }
        ));
        assert_eq!(
            s.selection.ranges.current.unwrap().row_count(),
            if x == 13 { 2 } else { 1 }
        );
        assert!(run(&mut s, up(x * P), hit).contains(&Effect::RequestTick(false)));
    }
}

#[test]
fn progressive_drag_is_symmetric_and_continues_outside_body_and_panes() {
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let mut s = InteractionState::default();
        let mut c = ctx(cell(0, 0));
        c.direction = direction;
        send(&mut s, down(1), &c);
        c.hit = EMPTY;
        let sign = if direction == LayoutDirection::Ltr {
            1
        } else {
            -1
        };
        let mut check = |x, y, dx, dy| {
            send(&mut s, moved(x, y), &c);
            let events = send(&mut s, Input::AnimationTick { dt_ms: 1000 }, &c).1;
            assert!(
                events.contains(&Effect::ScrollBy {
                    dx_subpx: dx * sign,
                    dy_subpx: dy
                }),
                "{x} {y} {events:?}"
            );
        };
        for depth in [1, 2, 64, 320, 639, 640] {
            let speed = 960 + 5440 * depth / 640;
            check(20 * P - depth, 30 * P - depth, -speed, -speed);
            check(100 * P + depth - 1, 100 * P + depth - 1, speed, speed);
        }
        for y in [19 * P, 5 * P, -P, i64::MIN] {
            check(9 * P, y, -6400, -6400);
        }
        check(i64::MIN, 110 * P, -6400, 6400);
        check(110 * P, 121 * P, 6400, 6400);
        check(i64::MAX, i64::MAX, 6400, 6400);
        assert_eq!(
            send(&mut s, moved(60 * P, 60 * P), &c).1,
            [Effect::RequestTick(false)]
        );
    }
}

#[test]
fn tiny_speeds_keep_signed_remainders_and_zero_zones_stop_ticks() {
    let mut s = InteractionState::default();
    run(&mut s, down(1), cell(0, 0));
    let mut c = ctx(EMPTY);
    c.drag_scroll_config.max_speed_subpx_per_sec = 1;
    send(&mut s, moved(0, 120 * P), &c);
    assert_eq!(send(&mut s, Input::AnimationTick { dt_ms: 999 }, &c).1, []);
    assert!(
        send(&mut s, Input::AnimationTick { dt_ms: 1 }, &c)
            .1
            .contains(&Effect::ScrollBy {
                dx_subpx: -1,
                dy_subpx: 1
            })
    );
    c.drag_scroll_config.edge_zone_subpx = 0;
    assert_eq!(
        send(&mut s, Input::AnimationTick { dt_ms: 1 }, &c).1,
        [Effect::RequestTick(false)]
    );
    c.drag_scroll_config = DragScrollConfig::default();
    c.center_x1_subpx = c.center_x0_subpx;
    c.vertical_layout = VerticalLayout::default();
    assert_eq!(send(&mut s, moved(0, 120 * P), &c).1, []);
}

fn edit(s: &mut InteractionState, r: u64, c: u32, dirty: bool) -> EditSessionId {
    run(s, down(2), cell(r, c));
    let e = s.active_edit().unwrap();
    let id = e.session_id;
    assert!(s.initialize_edit(id, e.target, OwnedValue::Int(1)));
    if dirty {
        run(
            s,
            Input::SetDraftValue {
                session_id: id,
                value: OwnedValue::Int(2),
                ime_composing: false,
            },
            EMPTY,
        );
    }
    id
}

fn validate(request: Effect, valid: bool) -> Input<'static> {
    let Effect::RequestValidation {
        session_id,
        draft_rev,
        req_id,
    } = request
    else {
        panic!("{request:?}")
    };
    Input::ValidationReply {
        session_id,
        draft_rev,
        req_id,
        valid,
    }
}

fn write(s: &mut InteractionState, request: Effect) -> Input<'static> {
    let Effect::ApplyWrite { tx_id, .. } = run(s, validate(request, true), EMPTY)[0] else {
        panic!()
    };
    let t = s.active_edit().unwrap().target;
    Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![(t.row, t.field, RecordVersion(2))],
        },
    }
}

#[test]
fn outside_click_closes_and_selects_in_one_preflight() {
    for (policy, dirty, composing) in [
        (ClickOutsideEditPolicy::Commit, false, false),
        (ClickOutsideEditPolicy::Cancel, true, false),
        (ClickOutsideEditPolicy::Cancel, true, true),
    ] {
        let mut s = InteractionState::default().with_interaction_config(InteractionConfig {
            click_outside_edit: policy,
            ..InteractionConfig::default()
        });
        let session_id = edit(&mut s, 0, 0, dirty);
        if composing {
            run(
                &mut s,
                Input::ImeComposition {
                    session_id,
                    active: true,
                },
                EMPTY,
            );
        }
        let events = atomic(&mut s, down(1), cell(1, 1), 3);
        assert_eq!(
            events,
            [
                Effect::CloseEditOverlay { session_id },
                Effect::CapturePointer(POINTER),
                Effect::NeedsRedraw
            ]
        );
        assert!(s.edit.is_none());
        assert_eq!(s.selection.ranges.anchor, Some((1, 1)));
    }
    for hit in [
        EMPTY,
        header(),
        handle(),
        HitHint::TreeChevron {
            token: FrameToken::default(),
            occurrence: OccurrenceId(1),
        },
        HitHint::GroupHeader {
            token: FrameToken::default(),
            group_id: GroupId(1),
            rank: ViewRank(0),
            depth: 0,
            sticky: false,
        },
    ] {
        let mut s = InteractionState::default();
        run(&mut s, down(2), cell(0, 0));
        let (flags, events) = send(&mut s, down(1), &ctx(hit));
        assert!(flags.contains(DirtyFlags::EDIT));
        assert!(matches!(events[0], Effect::CloseEditOverlay { .. }));
        assert!(s.edit.is_none());
    }
    let mut s = InteractionState::default();
    let first = edit(&mut s, 0, 0, false);
    let events = atomic(&mut s, down(2), cell(1, 1), 3);
    assert_eq!(events[0], Effect::CloseEditOverlay { session_id: first });
    assert!(matches!(events[1],Effect::BeginEditOverlay{session_id,..} if session_id!=first));
}

#[test]
fn commit_on_click_respects_composition_and_in_flight_sessions() {
    let mut s = InteractionState::default().with_interaction_config(spreadsheet());
    let session_id = edit(&mut s, 0, 0, true);
    run(
        &mut s,
        Input::ImeComposition {
            session_id,
            active: true,
        },
        EMPTY,
    );
    assert_eq!(run(&mut s, down(1), header()), []);
    run(
        &mut s,
        Input::ImeComposition {
            session_id,
            active: false,
        },
        EMPTY,
    );
    let request = atomic(&mut s, down(1), cell(1, 1), 2)[0];
    assert_eq!(s.selection.ranges.anchor, Some((0, 0)));
    s.set_interaction_config(InteractionConfig {
        click_outside_edit: ClickOutsideEditPolicy::Cancel,
        ..s.interaction_config()
    });
    assert_eq!(run(&mut s, down(1), EMPTY), []);
    let reply = write(&mut s, request);
    assert_eq!(run(&mut s, down(1), handle()), []);
    assert!(s.active_edit().is_some());
    assert!(!run(&mut s, reply, EMPTY).iter().any(is_move));
}

fn is_move(e: &Effect) -> bool {
    matches!(
        e,
        Effect::EnsureCellVisible { .. } | Effect::FocusBoundaryExited { .. }
    )
}

#[test]
fn escape_unwinds_gesture_then_edit_then_multiple_selection_then_bubbles() {
    let mut s = InteractionState::default();
    let session_id = edit(&mut s, 0, 0, true);
    run(&mut s, down(1), cell(0, 0));
    run(&mut s, moved(12 * P, 22 * P), cell(1, 1));
    let esc = key(KeyCode::Escape, false);
    assert!(run(&mut s, esc.clone(), EMPTY).contains(&Effect::ReleasePointer(POINTER)));
    assert!(s.edit.is_some());
    assert_eq!(
        run(&mut s, esc.clone(), EMPTY),
        [Effect::CloseEditOverlay { session_id }, Effect::NeedsRedraw]
    );
    let focus = s.selection.focus;
    assert!(s.selection.ranges.current.is_some());
    assert_eq!(atomic(&mut s, esc.clone(), EMPTY, 1), [Effect::NeedsRedraw]);
    assert_eq!(s.selection.focus, focus);
    assert!(s.selection.ranges.current.is_none());
    assert_eq!(
        send(&mut s, esc.clone(), &ctx(EMPTY)),
        (DirtyFlags::NONE, vec![])
    );
    run(&mut s, key(KeyCode::ArrowDown, false), cell(0, 0));
    assert_eq!(run(&mut s, esc.clone(), EMPTY), []);
    run(&mut s, key(KeyCode::ArrowDown, true), EMPTY);
    assert_eq!(send(&mut s, esc, &ctx(EMPTY)).0, DirtyFlags::SELECTION);
    run(&mut s, key(KeyCode::ArrowRight, false), EMPTY);
    assert_eq!(s.selection.ranges.anchor, Some((2, 1)));
}

#[test]
fn escape_recognizes_each_selection_domain() {
    for domain in 0..6 {
        let mut s = InteractionState::default();
        let sel = &mut s.selection;
        match domain {
            0 => {
                sel.selected_rows.insert(RowId(1));
            }
            1 => {
                sel.selected_occurrences.insert(OccurrenceId(1));
            }
            2 => sel.select_all_matching(SourceId(1), 0),
            3 => sel.visual_cols.add_range(1, 3),
            4 => sel.visual_rows.add_range(1, 3),
            _ => sel.ranges.stack.push(CellRange::from_corners(0, 0, 0, 0)),
        }
        assert_eq!(
            run(&mut s, key(KeyCode::Escape, false), EMPTY),
            [Effect::NeedsRedraw]
        );
        assert_eq!(s.selection, SelectionModel::default());
    }
}

#[test]
fn tab_boundaries_work_before_and_after_editing() {
    for (shift, r, c) in [(true, 0, 0), (false, 3, 2)] {
        let mut s = InteractionState::default();
        let tab = key(KeyCode::Tab, shift);
        assert!(
            matches!(run(&mut s,tab.clone(),cell(r,c))[0],Effect::EnsureCellVisible{rank,visual_col,..} if (rank.0,visual_col)==(r,c))
        );
        s.set_interaction_config(InteractionConfig {
            tab_boundary: TabNavigationPolicy::ExitAtBoundary,
            ..s.interaction_config()
        });
        let exit = Effect::FocusBoundaryExited { forward: !shift };
        assert_eq!(exit.owner(), EffectOwner::Host);
        assert_eq!(
            send(&mut s, tab.clone(), &ctx(cell(r, c))),
            (DirtyFlags::FOCUS, vec![exit, Effect::NeedsRedraw])
        );
        s.set_interaction_config(InteractionConfig {
            edit_commit_advance: EditCommitAdvance::Spreadsheet,
            ..s.interaction_config()
        });
        edit(&mut s, r, c, true);
        let request = run(&mut s, tab, EMPTY)[0];
        let reply = write(&mut s, request);
        let events = atomic(&mut s, reply, EMPTY, 5);
        assert_eq!(
            events.into_iter().filter(is_move).collect::<Vec<_>>(),
            [exit]
        );
    }
}

#[test]
fn spreadsheet_advance_follows_only_verified_commit_and_updates_pending_focus() {
    for (k, shift, r, c, target) in [
        (KeyCode::Enter, false, 1, 1, (2, 1)),
        (KeyCode::Enter, true, 1, 1, (0, 1)),
        (KeyCode::Enter, false, 3, 0, (3, 0)),
        (KeyCode::Enter, true, 0, 1, (0, 1)),
        (KeyCode::Tab, false, 1, 1, (1, 2)),
        (KeyCode::Tab, true, 1, 1, (1, 0)),
        (KeyCode::Tab, false, 1, 2, (2, 0)),
        (KeyCode::Tab, true, 1, 0, (0, 2)),
    ] {
        let mut s = InteractionState::default().with_interaction_config(spreadsheet());
        edit(&mut s, r, c, true);
        let request = run(&mut s, key(k, shift), EMPTY)[0];
        let reply = write(&mut s, request);
        assert_eq!(s.selection.ranges.anchor, Some((r, c)));
        let events = atomic(&mut s, reply.clone(), EMPTY, 5);
        assert!(events.iter().any(|e| matches!(e,Effect::EnsureCellVisible{rank,visual_col,..} if (rank.0,*visual_col)==target)));
        assert_eq!(s.selection.ranges.anchor, Some(target));
        assert!(s.active_edit().is_none());
        assert_eq!(run(&mut s, reply, EMPTY), []);
        run(&mut s, key(KeyCode::Home, false), cell(1, 2));
        assert_eq!(s.selection.ranges.anchor, Some((target.0, 0)));
    }
}

#[test]
fn cancelled_failed_and_late_writes_do_not_move_focus() {
    for failure in 0..5 {
        let mut s = InteractionState::default().with_interaction_config(spreadsheet());
        edit(&mut s, 1, 1, true);
        let request = run(&mut s, key(KeyCode::Tab, false), EMPTY)[0];
        if failure == 0 {
            run(&mut s, validate(request, false), EMPTY);
        } else {
            let reply = write(&mut s, request);
            let Input::WriteReply { tx_id, .. } = reply else {
                unreachable!()
            };
            let target = s.active_edit().unwrap().target;
            let reply = match failure {
                1 => Input::WriteReply {
                    tx_id,
                    outcome: WriteOutcome::Conflict {
                        target,
                        actual_version: Some(RecordVersion(10)),
                    },
                },
                2 => Input::WriteReply {
                    tx_id,
                    outcome: WriteOutcome::CancelledByBackend,
                },
                3 => {
                    run(&mut s, key(KeyCode::Escape, false), EMPTY);
                    reply
                }
                _ => {
                    s.on_source_changed(&mut EffectQueue::new(8)).unwrap();
                    reply
                }
            };
            assert!(!run(&mut s, reply, EMPTY).iter().any(is_move));
        }
        if failure == 0 || failure == 2 {
            let request = run(&mut s, down(1), EMPTY)[0];
            let reply = write(&mut s, request);
            assert!(!run(&mut s, reply, EMPTY).iter().any(is_move));
        }
    }
}

#[test]
fn context_menu_respects_visual_order_rows_occurrences_and_capture() {
    let right = || Input::PointerDown {
        pointer: POINTER,
        x_subpx: -12,
        y_subpx: 45,
        button: PointerButton::Secondary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    };
    let menu = Effect::RequestContextMenu {
        x_subpx: -12,
        y_subpx: 45,
    };
    assert_eq!(menu.owner(), EffectOwner::Host);
    let mut s = InteractionState::default();
    let order = (0, 0, LayoutDirection::Ltr);
    s.selection.ranges.begin(order, 0, 0, false);
    s.selection.ranges.extend(order, 1, 1);
    s.selection.ranges.begin(order, 3, 2, true);
    s.selection.selected_rows.insert(RowId(3));
    s.selection.selected_occurrences.insert(OccurrenceId(4));
    let before = s.clone();
    for hit in [
        cell(0, 1),
        cell(3, 2),
        cell(2, 1),
        cell(3, 0),
        header(),
        EMPTY,
        handle(),
        HitHint::TreeChevron {
            token: FrameToken::default(),
            occurrence: OccurrenceId(1),
        },
        HitHint::GroupHeader {
            token: FrameToken::default(),
            group_id: GroupId(1),
            rank: ViewRank(0),
            depth: 0,
            sticky: false,
        },
    ] {
        assert_eq!(
            send(&mut s, right(), &ctx(hit)),
            (DirtyFlags::NONE, vec![menu])
        );
        assert_eq!(s, before);
    }
    s.selection.select_all_matching(
        FrameToken::default().source,
        FrameToken::default().query_epoch,
    );
    assert_eq!(run(&mut s, right(), cell(0, 2)), [menu]);
    let mut miss = ctx(cell(0, 2));
    miss.hit_direct_match = false;
    let (dirty, events) = send(&mut s, right(), &miss);
    assert_eq!(events, [menu, Effect::NeedsRedraw]);
    assert_eq!(dirty, DirtyFlags::SELECTION | DirtyFlags::FOCUS);
    assert!(
        s.selection.selected_rows.is_empty()
            && s.selection.selected_occurrences.is_empty()
            && s.selection.all_matching.is_none()
            && s.selection.ranges.stack.is_empty()
    );
    assert_eq!(
        s.selection.focus,
        FocusTarget::Cell {
            key: DisplayKey::Data(OccurrenceId(1)),
            col: ColId(2)
        }
    );
    assert_eq!(
        s.selection.ranges.current,
        Some(CellRange::from_corners(0, 2, 0, 2))
    );
    s.selection.ranges.view_epoch = 99;
    assert_eq!(
        atomic(&mut s, right(), cell(0, 2), 2),
        [menu, Effect::NeedsRedraw]
    );
    run(&mut s, down(1), cell(0, 0));
    assert_eq!(run(&mut s, right(), header()), []);
}

fn dispatch(g: &mut GridEngine, input: Input<'_>) -> Vec<Effect> {
    let mut q = EffectQueue::new(12);
    g.reduce(input, EMPTY, &mut q).unwrap();
    q.as_slice().to_vec()
}

fn focus(occ: u64, col: u32) -> FocusTarget {
    FocusTarget::Cell {
        key: DisplayKey::Data(OccurrenceId(occ)),
        col: ColId(col),
    }
}

#[test]
fn tree_arrows_follow_visible_occurrences_in_both_directions() {
    let data = tree();
    for rtl in [false, true] {
        for explicit in [false, true] {
            let mut cols = vec![column(0), column(1), column(2)];
            cols[0].flags = ColumnFlags::NONE;
            let tree_col = if explicit {
                cols[1].flags = ColumnFlags::TREE_PRIMARY;
                1
            } else {
                0
            };
            let mut g = GridEngine::new(cols, 20 * PX).unwrap();
            let (descend, ascend) = if rtl {
                g.set_direction(LayoutDirection::Rtl);
                (KeyCode::ArrowLeft, KeyCode::ArrowRight)
            } else {
                (KeyCode::ArrowRight, KeyCode::ArrowLeft)
            };
            prepare(&mut g, &data);
            let visual = if rtl { 2 - tree_col } else { tree_col };
            g.set_focus(focus(1, tree_col));
            let expand = Effect::SetExpanded {
                view_epoch: g.epochs().view_epoch,
                source: SOURCE,
                occurrence: OccurrenceId(1),
                expanded: true,
            };
            assert_eq!(
                dispatch(&mut g, key(descend, false)),
                [expand, Effect::NeedsRedraw]
            );
            assert!(g.apply_grid_effect(expand).unwrap());
            prepare(&mut g, &data);
            for (arrow, row) in [(descend, 1), (ascend, 0)] {
                let events = dispatch(&mut g, key(arrow, false));
                assert!(
                    matches!(events[0],Effect::EnsureCellVisible{rank,visual_col,..} if (rank.0,visual_col)==(row,visual))
                );
                assert_eq!(g.navigation_target(), Some((ViewRank(row), visual)));
            }
            let collapse = Effect::SetExpanded {
                view_epoch: g.epochs().view_epoch,
                source: SOURCE,
                occurrence: OccurrenceId(1),
                expanded: false,
            };
            assert_eq!(
                dispatch(&mut g, key(ascend, false)),
                [collapse, Effect::NeedsRedraw]
            );
            assert!(matches!(
                dispatch(&mut g, key(descend, true))[0],
                Effect::EnsureCellVisible {
                    rank: ViewRank(0),
                    ..
                }
            ));
            g.set_focus(focus(1, u32::from(!explicit)));
            assert!(matches!(
                dispatch(&mut g, key(descend, false))[0],
                Effect::EnsureCellVisible {
                    rank: ViewRank(0),
                    ..
                }
            ));
            g.set_focus(focus(4, tree_col));
            let expand_branch = dispatch(&mut g, key(descend, false))[0];
            assert!(g.apply_grid_effect(expand_branch).unwrap());
            prepare(&mut g, &data);
            g.set_focus(focus(5, tree_col));
            dispatch(&mut g, key(ascend, false));
            assert_eq!(g.navigation_target(), Some((ViewRank(2), visual)));
        }
    }
}

fn wheel(horizontal: i64, vertical: i64, unit: WheelUnit, modifiers: Modifiers) -> Input<'static> {
    Input::Wheel {
        dx_subpx: horizontal,
        dy_subpx: vertical,
        unit,
        modifiers,
    }
}

#[test]
fn wheel_uses_body_and_row_metrics_and_only_remaps_vertical_shift() {
    let mut g = grid(&Rows::default());
    let defaults = g.interaction_config();
    assert_eq!(defaults.click_outside_edit, ClickOutsideEditPolicy::Commit);
    assert_eq!(defaults.tab_boundary, TabNavigationPolicy::Clamp);
    assert_eq!(defaults.edit_commit_advance, EditCommitAdvance::None);
    let config = InteractionConfig {
        click_outside_edit: ClickOutsideEditPolicy::Cancel,
        tab_boundary: TabNavigationPolicy::ExitAtBoundary,
        edit_commit_advance: EditCommitAdvance::Spreadsheet,
        ..defaults
    };
    g = g.with_interaction_config(config);
    assert_eq!(g.interaction_config(), config);
    assert_eq!(g.interaction().interaction_config(), config);
    for (unit, x, y, mods, dx, dy) in [
        (WheelUnit::SubPx, 0, 30, Modifiers::SHIFT, 30, 0),
        (WheelUnit::Lines, 0, -2, Modifiers::SHIFT, -40 * P, 0),
        (WheelUnit::Lines, 1, -2, Modifiers::SHIFT, 20 * P, -40 * P),
        (WheelUnit::Pages, 0, 1, Modifiers::NONE, 0, 80 * P),
        (WheelUnit::Pages, 0, i64::MIN, Modifiers::SHIFT, i64::MIN, 0),
        (WheelUnit::Lines, i64::MAX, 0, Modifiers::NONE, i64::MAX, 0),
    ] {
        assert_eq!(
            dispatch(&mut g, wheel(x, y, unit, mods)),
            [
                Effect::ScrollBy {
                    dx_subpx: dx,
                    dy_subpx: dy
                },
                Effect::NeedsRedraw
            ]
        );
    }
    let mut s = InteractionState::default();
    let mut c = ReduceContext::default();
    for (unit, dy) in [(WheelUnit::Lines, 16 * P), (WheelUnit::Pages, 384 * P)] {
        assert_eq!(
            send(&mut s, wheel(0, 1, unit, Modifiers::NONE), &c).1[0],
            Effect::ScrollBy {
                dx_subpx: 0,
                dy_subpx: dy
            }
        );
    }
    c.wheel_line_subpx = 0;
    assert_eq!(
        send(&mut s, wheel(0, 1, WheelUnit::Lines, Modifiers::NONE), &c).1[0],
        Effect::ScrollBy {
            dx_subpx: 0,
            dy_subpx: 1
        }
    );
}

#[test]
fn engine_commits_unchanged_draft_then_resolves_next_cell_under_lease() {
    let data = Rows::default();
    let mut g = grid(&data).with_interaction_config(spreadsheet());
    g.set_focus_with_source(&data, focus(1, 2)).unwrap();
    let hint = g.focus_hit_hint(&data).unwrap();
    g.reduce(key(KeyCode::F2, false), hint, &mut EffectQueue::new(4))
        .unwrap();
    let e = g.active_edit().unwrap();
    let target = e.target;
    assert!(g.initialize_edit(e.session_id, target, OwnedValue::UInt(0)));
    let request = dispatch(&mut g, key(KeyCode::Tab, false))[0];
    let Effect::ApplyWrite { tx_id, .. } = dispatch(&mut g, validate(request, true))[0] else {
        panic!()
    };
    let reply = Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![(target.row, target.field, RecordVersion(11))],
        },
    };
    let before = g.interaction().clone();
    let mut small = EffectQueue::new(4);
    assert_eq!(
        g.reduce(reply.clone(), EMPTY, &mut small)
            .unwrap_err()
            .required,
        5
    );
    assert_eq!(g.interaction(), &before);
    assert!(small.is_empty());
    let events = dispatch(&mut g, reply);
    assert!(events.contains(&Effect::EnsureCellVisible {
        source: SOURCE,
        view_epoch: g.current_token().view_epoch,
        col_order_epoch: g.col_order_epoch(),
        rank: ViewRank(1),
        visual_col: 0,
    }));
    assert_eq!(g.navigation_target(), Some((ViewRank(1), 0)));
    assert!(g.resolve_pending_focus(&data).unwrap());
    assert_eq!(g.interaction().selection.focus, focus(2, 0));
}

#[test]
fn advance_uses_current_bounds_and_ignores_invalid_receipts() {
    let mut s = InteractionState::default().with_interaction_config(spreadsheet());
    edit(&mut s, 3, 2, true);
    let request = run(&mut s, key(KeyCode::Enter, false), EMPTY)[0];
    let reply = write(&mut s, request);
    let Input::WriteReply { tx_id, .. } = reply else {
        unreachable!()
    };
    let before = s.clone();
    let invalid = Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![],
        },
    };
    assert_eq!(run(&mut s, invalid, EMPTY), []);
    assert_eq!(s, before);
    let mut smaller = ctx(EMPTY);
    smaller.row_count = 2;
    smaller.col_count = 1;
    smaller.token.view_epoch += 1;
    smaller.edit_origin = Some((ViewRank(1), 0));
    let events = send(&mut s, reply, &smaller).1;
    assert!(events.iter().any(|e| matches!(
        e,
        Effect::EnsureCellVisible {
            rank: ViewRank(1),
            visual_col: 0,
            ..
        }
    )));
    assert_eq!(s.selection.ranges.anchor, Some((1, 0)));
}

fn movement(direction: GridMove) -> GridAction {
    GridAction::Move {
        direction,
        extend: false,
        additive: false,
        tree_aware: false,
    }
}

fn vim(command: &str) -> Option<GridAction> {
    Some(match command {
        "j" => movement(GridMove::Down),
        "k" => movement(GridMove::Up),
        "h" => movement(GridMove::Left),
        "l" => movement(GridMove::Right),
        "e" => GridAction::BeginEdit { seed_char: None },
        "zo" => GridAction::SetFocusedExpanded(true),
        "zc" => GridAction::SetFocusedExpanded(false),
        _ => return None,
    })
}

#[test]
fn vim_navigation_keeps_tree_disclosure_explicit_and_enter_unbound() {
    let data = tree();
    let mut g = grid(&data);
    g.set_focus(focus(1, 0));
    let command = |name| Input::Action(vim(name).unwrap());
    assert_eq!(vim("Enter"), None);
    assert!(g.active_edit().is_none());
    for (name, expanded) in [("zo", true), ("zc", false)] {
        let expansion = Effect::SetExpanded {
            view_epoch: g.epochs().view_epoch,
            source: SOURCE,
            occurrence: OccurrenceId(1),
            expanded,
        };
        assert_eq!(
            dispatch(&mut g, command(name)),
            [expansion, Effect::NeedsRedraw]
        );
        // Resolve rank-only focus before disclosure changes the view epoch.
        g.resolve_pending_focus(&data).unwrap();
        assert!(g.apply_grid_effect(expansion).unwrap());
        prepare(&mut g, &data);
        if expanded {
            for (name, row, col) in [("l", 0, 1), ("h", 0, 0), ("j", 1, 0), ("k", 0, 0)] {
                let effects = dispatch(&mut g, command(name));
                assert!(
                    matches!(effects[0], Effect::EnsureCellVisible { rank, visual_col, .. } if (rank.0,visual_col)==(row,col))
                );
                assert_eq!(g.navigation_target(), Some((ViewRank(row), col)));
            }
        }
    }
    let hint = g.focus_hit_hint(&data).unwrap();
    let mut effects = EffectQueue::new(2);
    g.reduce(command("e"), hint, &mut effects).unwrap();
    assert_eq!(g.active_edit().unwrap().target.row, RowId(1));
}

#[test]
fn group_actions_require_focus_and_enter_activates_the_header() {
    let mut s = InteractionState::default();
    let group_id = GroupId(7);
    let hit = HitHint::GroupHeader {
        token: FrameToken::default(),
        group_id,
        rank: ViewRank(0),
        depth: 0,
        sticky: false,
    };
    let collapse = Input::Action(GridAction::SetFocusedExpanded(false));
    s.selection.focus = focus(1, 0);
    assert_eq!(run(&mut s, collapse.clone(), hit), []);
    s.selection.focus = FocusTarget::Row(DisplayKey::Group(group_id));
    for input in [
        collapse,
        key(KeyCode::Enter, false),
        Input::Action(GridAction::ActivateFocus),
    ] {
        assert_eq!(
            atomic(&mut s, input, hit, 2),
            [
                Effect::SetGroupExpanded {
                    source: FrameToken::default().source,
                    group_id,
                    expanded: false
                },
                Effect::NeedsRedraw
            ]
        );
    }
    let mut context = ctx(hit);
    context.group_expanded = false;
    assert!(matches!(
        send(
            &mut s,
            Input::Action(GridAction::SetFocusedExpanded(true)),
            &context
        )
        .1[0],
        Effect::SetGroupExpanded { expanded: true, .. }
    ));
}

#[test]
fn explicit_commit_advance_is_per_request_and_atomic() {
    for (advance, expected) in [
        (None, (1, 1)),
        (Some(GridMove::Right), (1, 2)),
        (Some(GridMove::Left), (1, 0)),
        (Some(GridMove::Up), (0, 1)),
        (Some(GridMove::Down), (2, 1)),
        (Some(GridMove::GridEnd), (3, 2)),
        (Some(GridMove::GridStart), (0, 0)),
        (Some(GridMove::RowStart), (1, 0)),
        (Some(GridMove::RowEnd), (1, 2)),
        (Some(GridMove::NextCell), (1, 2)),
        (Some(GridMove::PrevCell), (1, 0)),
    ] {
        let mut s = InteractionState::default();
        let commit = Input::Action(GridAction::CommitEdit { advance });
        assert_eq!(run(&mut s, commit.clone(), EMPTY), []);
        edit(&mut s, 1, 1, true);
        let request = atomic(&mut s, commit, EMPTY, 2)[0];
        let reply = write(&mut s, request);
        assert_eq!(s.selection.ranges.anchor, Some((1, 1)));
        let effects = atomic(&mut s, reply, EMPTY, if advance.is_some() { 5 } else { 4 });
        assert_eq!(effects.iter().any(is_move), advance.is_some());
        assert_eq!(s.selection.ranges.anchor, Some(expected));
        assert!(s.edit.is_none());
        assert_eq!(s.interaction_config(), InteractionConfig::default());
    }
}

#[test]
fn page_actions_and_settled_edits_use_current_measured_body_extent() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_focus_with_source(&data, focus(1, 1)).unwrap();
    let hint = g.focus_hit_hint(&data).unwrap();
    g.reduce(
        Input::Action(GridAction::BeginEdit { seed_char: None }),
        hint,
        &mut EffectQueue::new(2),
    )
    .unwrap();
    let e = g.active_edit().unwrap();
    let target = e.target;
    assert!(g.initialize_edit(e.session_id, target, OwnedValue::UInt(0)));
    let request = dispatch(
        &mut g,
        Input::Action(GridAction::CommitEdit {
            advance: Some(GridMove::PageDown),
        }),
    )[0];
    let Effect::ApplyWrite { tx_id, .. } = dispatch(&mut g, validate(request, true))[0] else {
        panic!()
    };
    // Between validation and settlement the second row grows from 20 to 55 px.
    g.set_row_height_override_with_source(&data, OccurrenceId(2), 55 * PX)
        .unwrap();
    let reply = Input::WriteReply {
        tx_id,
        outcome: WriteOutcome::Committed {
            new_versions: vec![(target.row, target.field, RecordVersion(11))],
        },
    };
    dispatch(&mut g, reply);
    assert_eq!(g.navigation_target(), Some((ViewRank(2), 1)));
    for (direction, row) in [
        (GridMove::PageDown, 6),
        (GridMove::PageUp, 2),
        (GridMove::PageUp, 0),
        (GridMove::PageDown, 2),
    ] {
        let input = Input::Action(movement(direction));
        let before = g.interaction().clone();
        let mut small = EffectQueue::new(2);
        small.try_push_slice(&[Effect::HostRedoRequest]).unwrap();
        assert!(g.reduce(input.clone(), EMPTY, &mut small).is_err());
        assert_eq!(small.as_slice(), &[Effect::HostRedoRequest]);
        assert_eq!(g.interaction(), &before);
        assert!(
            matches!(dispatch(&mut g,input)[0], Effect::EnsureCellVisible { rank,visual_col:1,.. } if rank == ViewRank(row))
        );
        assert_eq!(g.navigation_target(), Some((ViewRank(row), 1)));
    }
}

#[test]
fn explicit_cancel_during_composition_and_clear_preserve_focus() {
    for cancel in [GridAction::CancelEdit, GridAction::CancelOrClearSelection] {
        let mut s = InteractionState::default();
        let session_id = edit(&mut s, 1, 1, true);
        run(
            &mut s,
            Input::ImeComposition {
                session_id,
                active: true,
            },
            EMPTY,
        );
        let before = s.clone();
        for input in [
            key(KeyCode::Escape, false),
            Input::Action(GridAction::CommitEdit { advance: None }),
            Input::Action(GridAction::ClearSelection),
            Input::Action(GridAction::Undo),
        ] {
            assert_eq!(run(&mut s, input, EMPTY), []);
            assert_eq!(s, before);
        }
        assert_eq!(
            atomic(&mut s, Input::Action(cancel), EMPTY, 2),
            [Effect::CloseEditOverlay { session_id }, Effect::NeedsRedraw]
        );
        assert!(s.edit.is_none());
        assert_eq!(
            run(
                &mut s,
                Input::Action(GridAction::CancelOrClearSelection),
                EMPTY
            ),
            []
        );
        assert_eq!(
            atomic(&mut s, Input::Action(GridAction::ClearSelection), EMPTY, 1),
            [Effect::NeedsRedraw]
        );
        assert_eq!(s.selection.focus, focus(2, 1));
        assert!(s.selection.ranges.current.is_none());
        assert_eq!(
            run(&mut s, Input::Action(GridAction::ClearSelection), EMPTY),
            []
        );
        run(&mut s, Input::Action(GridAction::SelectAll), EMPTY);
        assert!(s.selection.all_matching.is_some());
        atomic(
            &mut s,
            Input::Action(GridAction::CancelOrClearSelection),
            EMPTY,
            1,
        );
        assert!(s.selection.all_matching.is_none());
        assert_eq!(s.selection.focus, focus(2, 1));
    }
}

#[test]
fn desktop_map_is_const_and_respects_modifiers_and_editor_ownership() {
    const BACK_TAB: Option<GridAction> = default_key_action(
        KeyCode::Tab,
        Modifiers::SHIFT,
        false,
        EditCommitAdvance::None,
    );
    assert_eq!(BACK_TAB, Some(movement(GridMove::PrevCell)));
    let map =
        |key, mods, editing| default_key_action(key, mods, editing, EditCommitAdvance::Spreadsheet);
    for c in [
        '\0', '\n', '\u{1f}', ' ', '~', '\u{7f}', '\u{80}', '\u{9f}', '\u{a0}', '界',
    ] {
        assert_eq!(
            map(KeyCode::Char(c), Modifiers::NONE, false),
            (!c.is_control()).then_some(GridAction::BeginEdit { seed_char: Some(c) })
        );
    }
    for modifier in [Modifiers::CTRL, Modifiers::META, Modifiers::ALT] {
        assert_eq!(map(KeyCode::Char('a'), modifier, false), None);
    }
    for (key, mods, expected) in [
        (KeyCode::Home, Modifiers::CTRL, GridMove::GridStart),
        (KeyCode::End, Modifiers::META, GridMove::GridEnd),
        (KeyCode::ArrowRight, Modifiers::CTRL, GridMove::Right),
        (KeyCode::ArrowLeft, Modifiers::META, GridMove::Left),
    ] {
        for shift in [false, true] {
            let mods = if shift { mods | Modifiers::SHIFT } else { mods };
            assert_eq!(
                map(key, mods, false),
                Some(GridAction::Move {
                    direction: expected,
                    extend: shift,
                    additive: true,
                    tree_aware: !shift && matches!(expected, GridMove::Left | GridMove::Right),
                })
            );
            assert_eq!(
                map(KeyCode::Tab, mods, false),
                Some(movement(if shift {
                    GridMove::PrevCell
                } else {
                    GridMove::NextCell
                }))
            );
        }
    }
    for key in [
        KeyCode::Copy,
        KeyCode::Paste,
        KeyCode::Cut,
        KeyCode::SelectAll,
        KeyCode::Char('a'),
        KeyCode::Space,
        KeyCode::F2,
        KeyCode::ArrowLeft,
    ] {
        assert_eq!(map(key, Modifiers::NONE, true), None);
    }
}

#[test]
fn desktop_and_direct_dispatch_match_flags_effects_and_state() {
    for editing in [false, true] {
        let mut base = InteractionState::default().with_interaction_config(spreadsheet());
        base.selection.focus = focus(2, 1);
        if editing {
            edit(&mut base, 1, 1, true);
        }
        for key in [
            KeyCode::Escape,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::F2,
            KeyCode::Char('x'),
            KeyCode::Space,
            KeyCode::Copy,
            KeyCode::Paste,
            KeyCode::Cut,
            KeyCode::SelectAll,
            KeyCode::Undo,
            KeyCode::Redo,
            KeyCode::ArrowUp,
            KeyCode::ArrowDown,
            KeyCode::ArrowLeft,
            KeyCode::ArrowRight,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Home,
            KeyCode::End,
        ] {
            for modifiers in [
                Modifiers::NONE,
                Modifiers::SHIFT,
                Modifiers::CTRL,
                Modifiers::SHIFT | Modifiers::META,
            ] {
                let mut desktop = base.clone();
                let mut direct = base.clone();
                let context = ctx(cell(1, 1));
                let action = default_key_action(
                    key,
                    modifiers,
                    editing,
                    base.interaction_config().edit_commit_advance,
                );
                let expected = action.map_or_else(
                    || (DirtyFlags::NONE, vec![]),
                    |a| send(&mut direct, Input::Action(a), &context),
                );
                let actual = send(
                    &mut desktop,
                    Input::KeyDown {
                        key,
                        modifiers,
                        ime_composing: false,
                    },
                    &context,
                );
                assert_eq!(actual, expected, "{key:?} {modifiers:?} editing={editing}");
                assert_eq!(desktop, direct, "{key:?} {modifiers:?} editing={editing}");
            }
        }
    }
}

#[path = "v03_wave9/interaction.rs"]
mod wave9;
