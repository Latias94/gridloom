use super::*;

fn secondary() -> Input<'static> {
    Input::PointerDown {
        pointer: POINTER,
        x_subpx: 12 * P,
        y_subpx: 22 * P,
        button: PointerButton::Secondary,
        click_count: 1,
        modifiers: Modifiers::NONE,
    }
}
#[test]
fn secondary_click_preflights_the_whole_edit_transition() {
    let menu = Effect::RequestContextMenu {
        x_subpx: 12 * P,
        y_subpx: 22 * P,
    };
    for (policy, dirty) in [
        (ClickOutsideEditPolicy::Commit, false),
        (ClickOutsideEditPolicy::Cancel, true),
    ] {
        let mut s = InteractionState::default().with_interaction_config(InteractionConfig {
            click_outside_edit: policy,
            ..spreadsheet()
        });
        let session_id = edit(&mut s, 0, 0, dirty);
        let before = s.clone();
        assert_eq!(atomic(&mut s, secondary(), cell(0, 0), 1), [menu]);
        assert_eq!(s, before);
        assert_eq!(
            atomic(&mut s, secondary(), cell(2, 1), 3),
            [
                Effect::CloseEditOverlay { session_id },
                menu,
                Effect::NeedsRedraw
            ]
        );
        assert!(s.active_edit().is_none());
        assert_eq!(s.selection.focus, focus(3, 1));
    }
}
#[test]
fn secondary_click_blocks_composition_validation_and_write() {
    let mut s = InteractionState::default().with_interaction_config(spreadsheet());
    let session_id = edit(&mut s, 0, 0, true);
    let blocked = |s: &mut InteractionState| {
        let before = s.clone();
        assert_eq!(run(s, secondary(), cell(1, 1)), []);
        assert_eq!(*s, before);
    };
    let mut other = ctx(EMPTY);
    other.token.source = SourceId(99);
    assert_eq!(send(&mut s, secondary(), &other).1, []);
    run(
        &mut s,
        Input::ImeComposition {
            session_id,
            active: true,
        },
        EMPTY,
    );
    blocked(&mut s);
    run(
        &mut s,
        Input::ImeComposition {
            session_id,
            active: false,
        },
        EMPTY,
    );
    let events = atomic(&mut s, secondary(), cell(1, 1), 2);
    assert!(matches!(
        events.as_slice(),
        [Effect::RequestValidation { .. }, Effect::NeedsRedraw]
    ));
    blocked(&mut s);
    let reply = write(&mut s, events[0]);
    blocked(&mut s);
    assert!(!run(&mut s, reply, EMPTY).iter().any(is_move));
    assert_eq!(s.selection.focus, focus(1, 0));
}
#[test]
fn menu_preserves_only_current_visual_rows_and_columns() {
    for row in [true, false] {
        let mut s = InteractionState::default();
        if row {
            s.selection.visual_rows.toggle(2);
        } else {
            s.selection.visual_cols.toggle(1);
        }
        let before = s.clone();
        assert_eq!(run(&mut s, secondary(), cell(2, 1)).len(), 1);
        assert_eq!(s, before);
        if row {
            s.selection.ranges.view_epoch = 4;
        } else {
            s.selection.ranges.col_order_epoch = 4;
        }
        assert_eq!(run(&mut s, secondary(), cell(2, 1)).len(), 2);
        assert_eq!(s.selection.focus, focus(3, 1));
        assert!(s.selection.visual_rows.is_empty() && s.selection.visual_cols.is_empty());
    }
}
#[test]
fn draft_float_bits_and_reverted_edits_control_outside_validation() {
    for (base, drafts, dirty) in [
        (f64::NAN, vec![], false),
        (0.0, vec![-0.0], true),
        (3.0, vec![4.0, 3.0], false),
    ] {
        for click in [down(1), secondary()] {
            let mut s = InteractionState::default().with_interaction_config(spreadsheet());
            run(&mut s, down(2), cell(0, 0));
            let e = s.active_edit().unwrap();
            let session_id = e.session_id;
            assert!(s.initialize_edit(session_id, e.target, OwnedValue::Float(base)));
            for &v in &drafts {
                run(
                    &mut s,
                    Input::SetDraftValue {
                        session_id,
                        value: OwnedValue::Float(v),
                        ime_composing: false,
                    },
                    EMPTY,
                );
            }
            let events = run(&mut s, click, cell(1, 1));
            assert_eq!(matches!(events[0], Effect::RequestValidation { .. }), dirty);
            assert_eq!(s.active_edit().is_some(), dirty);
        }
    }
}
#[test]
fn shift_click_slop_uses_the_press_cell() {
    let mut s = InteractionState::default();
    run(&mut s, down(1), cell(0, 0));
    run(&mut s, up(12 * P), cell(0, 0));
    let mut context = ctx(cell(9, 1));
    context.row_count = 12;
    let mut press = down(1);
    if let Input::PointerDown { modifiers, .. } = &mut press {
        *modifiers = Modifiers::SHIFT;
    }
    send(&mut s, press, &context);
    assert_eq!(send(&mut s, moved(13 * P, 22 * P), &context).1, []);
    assert!(matches!(
        s.gesture,
        GestureFsm::BoxSelecting {
            dragging: false,
            ..
        }
    ));
    assert_eq!(
        s.selection.ranges.current,
        Some(CellRange::from_corners(0, 0, 9, 1))
    );
}
#[test]
fn first_child_navigation_finds_the_bottom_pinned_occurrence() {
    let data = tree();
    let mut g = grid(&data);
    g.expand_all();
    g.set_pinned_bottom_rows([PinnedRowSpec::Data(OccurrenceId(3))]);
    prepare(&mut g, &data);
    g.set_focus(focus(2, 0));
    assert_eq!(g.navigation_target(), Some((ViewRank(1), 0)));
    dispatch(&mut g, key(KeyCode::ArrowRight, false));
    assert_eq!(g.navigation_target(), Some((ViewRank(4), 0)));
    assert!(g.resolve_pending_focus(&data).unwrap());
    assert_eq!(g.interaction().selection.focus, focus(3, 0));
}
#[test]
fn deferred_expansion_cannot_cross_filter_scopes() {
    let data = tree();
    let mut g = grid(&data);
    for filtered in [true, false] {
        g.set_focus(focus(1, 0));
        let deferred = dispatch(
            &mut g,
            Input::Action(GridAction::SetFocusedExpanded(filtered)),
        )[0];
        assert!(matches!(deferred, Effect::SetExpanded { .. }));
        g.set_filter_expr(filtered.then_some(FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::NotNull,
        }));
        assert_eq!(g.apply_grid_effect(deferred), Ok(false));
        prepare(&mut g, &data);
        let before = format!("{:?}", g.tree_expansion());
        assert_eq!(g.apply_grid_effect(deferred), Ok(false));
        assert_eq!(format!("{:?}", g.tree_expansion()), before);
    }
}
#[test]
fn advance_relocates_the_origin_before_commit_and_again_at_settlement() {
    let data = Rows::default();
    for case in 0..6 {
        let mut g = grid(&data).with_interaction_config(spreadsheet());
        g.set_focus_with_source(&data, focus(2, 1)).unwrap();
        let hint = g.focus_hit_hint(&data).unwrap();
        g.reduce(key(KeyCode::F2, false), hint, &mut EffectQueue::new(8))
            .unwrap();
        let e = g.active_edit().unwrap();
        let target = e.target;
        assert!(g.initialize_edit(e.session_id, target, OwnedValue::UInt(1)));
        if case == 0 {
            g.reorder_column(ColId(1), 0).unwrap();
        }
        if case == 1 {
            assert!(matches!(
                g.set_column_visible(ColId(1), false),
                Err(GridError::ActiveEditConflict)
            ));
            g.set_column_visible(ColId(0), false).unwrap();
        }
        if case == 5 {
            g.set_pin_demotion_policy(PinDemotionPolicy::PreserveCenter(50 * u64::from(PX)))
                .unwrap();
            g.set_column_pin(ColId(2), PinZone::Left).unwrap();
        }
        let request = dispatch(
            &mut g,
            key(
                if case == 3 {
                    KeyCode::Enter
                } else {
                    KeyCode::Tab
                },
                false,
            ),
        )[0];
        let Effect::ApplyWrite { tx_id, .. } = dispatch(&mut g, validate(request, true))[0] else {
            panic!()
        };
        match case {
            2 => {
                g.reorder_column(ColId(1), 0).unwrap();
                g.set_direction(LayoutDirection::Rtl);
            }
            3 => {
                g.set_sort(SortSpec::single(SortKeySpec {
                    field: FieldId(1),
                    direction: SortDirection::Descending,
                    ..Default::default()
                }));
                prepare(&mut g, &data);
            }
            4 => {
                g.set_filter_expr(Some(FilterExpr::Predicate {
                    field: FieldId(1),
                    op: FilterOp::IsNull,
                }));
                prepare(&mut g, &data);
            }
            5 => {
                g.preview_column_width(ColId(2), 140 * PX).unwrap();
                assert_eq!(g.navigation_target(), None);
            }
            _ => {}
        }
        let effects = dispatch(
            &mut g,
            Input::WriteReply {
                tx_id,
                outcome: WriteOutcome::Committed {
                    new_versions: vec![(target.row, target.field, RecordVersion(12))],
                },
            },
        );
        if case >= 4 {
            assert!(!effects.iter().any(is_move));
            continue;
        }
        g.resolve_pending_focus(&data).unwrap();
        let (rank, visual, occ, col) =
            [(1, 1, 2, 0), (1, 1, 2, 2), (2, 0, 3, 2), (23, 1, 1, 1)][case];
        assert_eq!(
            g.navigation_target(),
            Some((ViewRank(rank), visual)),
            "case {case}"
        );
        assert_eq!(g.interaction().selection.focus, focus(occ, col));
    }
}

#[test]
fn out_of_bounds_drag_tracks_scrolling_body_through_release() {
    let data = Rows::default();
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        for pinned in [false, true] {
            let mut g = grid(&data);
            if pinned {
                g.set_pinned_top_rows([PinnedRowSpec::Data(OccurrenceId(23))]);
                g.set_pinned_bottom_rows([PinnedRowSpec::Data(OccurrenceId(24))]);
                g.set_column_pin(ColId(0), PinZone::Left).unwrap();
                g.set_column_pin(ColId(2), PinZone::Right).unwrap();
            }
            g.set_viewport(Viewport {
                direction,
                width_subpx: if pinned { 240 * PX } else { 160 * PX },
                height_subpx: 140 * PX,
                ..g.viewport()
            })
            .unwrap();
            prepare(&mut g, &data);
            g.set_focus_with_source(&data, focus(1, 1)).unwrap();
            let hint = g.focus_hit_hint(&data).unwrap();
            g.reduce(down(1), hint, &mut EffectQueue::new(8)).unwrap();
            assert!(dispatch(&mut g, moved(400 * P, 400 * P)).contains(&Effect::RequestTick(true)));
            let end = |g: &GridEngine| g.interaction().selection.ranges.current.unwrap().row_end;
            let initial = if pinned { 5 } else { 6 };
            assert_eq!(end(&g), initial);
            let right = if pinned || direction == LayoutDirection::Rtl {
                2
            } else {
                1
            };
            assert_eq!(
                g.interaction().selection.ranges.current.unwrap().col_end,
                right + 1
            );
            for i in 0..2 {
                let tick = dispatch(&mut g, Input::AnimationTick { dt_ms: 16 });
                let dy = tick
                    .iter()
                    .find_map(|e| {
                        if let Effect::ScrollBy { dy_subpx, .. } = e {
                            Some(*dy_subpx)
                        } else {
                            None
                        }
                    })
                    .unwrap();
                assert!(dy > 0);
                assert_eq!(end(&g), initial + i);
                g.scroll_by(0, 20 * P);
            }
            let release = Input::PointerUp {
                pointer: POINTER,
                x_subpx: -P,
                y_subpx: 400 * P,
                button: PointerButton::Primary,
                modifiers: Modifiers::NONE,
            };
            assert!(dispatch(&mut g, release).contains(&Effect::RequestTick(false)));
            assert_eq!(end(&g), initial + 2);
            assert_eq!(
                g.interaction().selection.ranges.current.unwrap().col_start,
                u32::from(!pinned && direction == LayoutDirection::Rtl)
            );
        }
    }
}
#[test]
fn drag_above_sticky_header_skips_the_obscured_row() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    g.set_viewport(Viewport {
        max_sticky_depth: 1,
        ..g.viewport()
    })
    .unwrap();
    prepare(&mut g, &data);
    g.scroll_to(SubPx::ZERO, SubPx::from_px(40), AnchorMode::Anchor);
    g.set_focus(focus(5, 0));
    let hit = g.focus_hit_hint(&data).unwrap();
    g.reduce(down(1), hit, &mut EffectQueue::new(8)).unwrap();
    dispatch(&mut g, moved(10 * P, -P));
    assert_eq!(
        g.interaction().selection.ranges.current.unwrap().row_start,
        3
    );
    g.scroll_by(0, -20 * P);
    dispatch(&mut g, Input::AnimationTick { dt_ms: 16 });
    assert_eq!(
        g.interaction().selection.ranges.current.unwrap().row_start,
        2
    );
    dispatch(
        &mut g,
        Input::PointerUp {
            pointer: POINTER,
            x_subpx: 10 * P,
            y_subpx: -P,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
    );
    assert_eq!(
        g.interaction().selection.ranges.current.unwrap().row_start,
        2
    );
}
