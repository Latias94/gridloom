use super::*;

#[test]
fn clipboard_shortcuts_respect_edit_ime_and_binding() {
    let data = Rows::default();
    let mut g = GridEngine::new(vec![column(0)], 20 * PX).unwrap();
    let cases = [
        (KeyCode::Paste, Effect::RequestClipboardPaste),
        (KeyCode::Cut, Effect::RequestClipboardCut),
    ];
    for (k, _) in cases {
        assert_eq!(dispatch(&mut g, key(k)), []);
    }
    prepare(&mut g, &data);
    for (k, e) in cases {
        assert_eq!(dispatch(&mut g, key(k)), [e]);
        assert_eq!(
            dispatch(
                &mut g,
                Input::KeyDown {
                    key: k,
                    ime_composing: true,
                    modifiers: Modifiers::NONE
                }
            ),
            []
        );
    }
    let hint = hit(&g, &data, 30, 40);
    g.reduce(down(2), hint, &mut EffectQueue::new(4)).unwrap();
    for (k, _) in cases {
        assert_eq!(dispatch(&mut g, key(k)), []);
    }
}

#[test]
fn keyboard_resolves_durable_focus_and_reveals_both_axes() {
    let data = Rows::default();
    let mut g = grid(&data);
    g.set_focus_with_source(&data, cell(1, 0)).unwrap();
    let before = g.interaction().clone();
    assert!(
        g.reduce(
            key(KeyCode::ArrowDown),
            HitHint::Empty,
            &mut EffectQueue::new(1)
        )
        .is_err()
    );
    assert_eq!(&before, g.interaction());
    for (k, r, c) in [
        (KeyCode::ArrowDown, 1, 0),
        (KeyCode::ArrowRight, 1, 1),
        (KeyCode::Home, 1, 0),
        (KeyCode::End, 1, 2),
        (KeyCode::Tab, 2, 0),
        (KeyCode::ArrowUp, 1, 0),
    ] {
        let effects = dispatch(&mut g, key(k));
        assert!(effects.contains(&Effect::EnsureCellVisible {
            source: g.current_token().source,
            view_epoch: g.current_token().view_epoch,
            col_order_epoch: g.col_order_epoch(),
            rank: ViewRank(r),
            visual_col: c
        }));
        assert_eq!(g.navigation_target(), Some((ViewRank(r), c)));
    }
    let stale = Rows {
        rev: 9,
        ..data.clone()
    };
    assert!(g.resolve_pending_focus(&stale).is_err());
    assert!(g.clear_selection_preserving_focus());
    assert!(g.resolve_pending_focus(&data).unwrap());
    assert_eq!(g.interaction().selection.focus, cell(2, 0));
    assert_eq!(g.navigation_target(), Some((ViewRank(1), 0)));
    assert!(!g.resolve_pending_focus(&data).unwrap());
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        g.set_direction(direction);
        g.scroll_to(SubPx::ZERO, SubPx::ZERO, AnchorMode::ExplicitJump);
        let reveal = Effect::EnsureCellVisible {
            source: g.current_token().source,
            view_epoch: g.current_token().view_epoch,
            col_order_epoch: g.col_order_epoch(),
            rank: ViewRank(7),
            visual_col: if direction == LayoutDirection::Ltr {
                2
            } else {
                0
            },
        };
        assert!(g.apply_grid_effect(reveal).unwrap());
        assert_eq!(
            (g.viewport().scroll_x, g.viewport().scroll_y),
            (SubPx::from_px(80), SubPx::from_px(80))
        );
        assert!(!g.apply_grid_effect(reveal).unwrap());
    }
}

#[test]
fn measured_page_keys_use_body_extent_from_current_lead() {
    let data = Rows::default();
    let mut g = grid(&data);
    let measurement = MeasurementKey {
        source: SOURCE,
        target: OccurrenceId(2).into(),
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    };
    assert!(g.register_measurement_key(measurement));
    g.record_row_measurement_with_source(&data, measurement, 55 * PX, true)
        .unwrap();
    g.set_focus_with_source(&data, cell(1, 0)).unwrap();
    for (k, rank) in [
        (KeyCode::PageDown, 2),
        (KeyCode::PageDown, 6),
        (KeyCode::PageUp, 2),
        (KeyCode::PageUp, 0),
    ] {
        let reveal = Effect::EnsureCellVisible {
            source: g.current_token().source,
            view_epoch: g.current_token().view_epoch,
            col_order_epoch: g.col_order_epoch(),
            rank: ViewRank(rank),
            visual_col: 0,
        };
        assert!(dispatch(&mut g, key(k)).contains(&reveal));
        assert_eq!(g.navigation_target(), Some((ViewRank(rank), 0)));
    }
}

fn grouped(data: &Rows) -> GridEngine {
    let mut g = grid(data);
    g.set_group_by(vec![FieldId(0)]).unwrap();
    g.set_viewport(Viewport {
        max_sticky_depth: 1,
        ..g.viewport()
    })
    .unwrap();
    prepare(&mut g, data);
    g.scroll_to(SubPx::ZERO, SubPx::from_px(40), AnchorMode::ExplicitJump);
    g
}

#[test]
fn reveal_places_occluded_row_below_sticky_copy() {
    let data = Rows::default();
    let mut g = grouped(&data);
    let effect = Effect::EnsureCellVisible {
        source: g.current_token().source,
        view_epoch: g.current_token().view_epoch,
        col_order_epoch: g.col_order_epoch(),
        rank: ViewRank(2),
        visual_col: 0,
    };
    assert!(g.apply_grid_effect(effect).unwrap());
    assert_eq!(g.viewport().scroll_y, SubPx::from_px(20));
    assert!(!g.apply_grid_effect(effect).unwrap());
    let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
    let snap = g.project_into(&mut buf).unwrap();
    assert_eq!(
        snap.rows
            .iter()
            .find(|r| r.rank == ViewRank(2))
            .unwrap()
            .phys_y0,
        snap.unoccluded_body_clip_y().0
    );
}

#[test]
fn drag_rechecks_both_axes_sticky_zone_and_rtl_on_ticks() {
    let data = Rows::default();
    let config = DragScrollConfig {
        edge_zone_subpx: 4 * 64,
        max_speed_subpx_per_sec: 100 * 64,
    };
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let mut g = grouped(&data).with_interaction_config(InteractionConfig {
            drag_scroll: config,
            ..InteractionConfig::default()
        });
        g.set_direction(direction);
        assert_eq!(g.interaction_config().drag_scroll, config);
        let hint = hit(&g, &data, 50, 55);
        g.reduce(down(1), hint, &mut EffectQueue::new(4)).unwrap();
        let moved = |x: i64, y: i64| Input::PointerMove {
            pointer: PointerId(1),
            x_subpx: x * 64,
            y_subpx: y * 64,
            modifiers: Modifiers::NONE,
        };
        let tick = Input::AnimationTick { dt_ms: 100 };
        assert!(dispatch(&mut g, moved(159, 30)).contains(&Effect::RequestTick(true)));
        // At 1 px from the trailing edge, penetration is 193 of 256 subpixels.
        // The ramp yields 5061 subpixels/s, or 506 whole subpixels in 100 ms.
        let dx = if direction == LayoutDirection::Ltr {
            506
        } else {
            -506
        };
        assert!(dispatch(&mut g, tick.clone()).contains(&Effect::ScrollBy {
            dx_subpx: dx,
            dy_subpx: -640
        }));
        assert_eq!(dispatch(&mut g, moved(80, 99)), []);
        assert!(dispatch(&mut g, tick.clone()).contains(&Effect::ScrollBy {
            dx_subpx: 0,
            dy_subpx: 506
        }));
        g.set_interaction_config(InteractionConfig {
            drag_scroll: DragScrollConfig {
                edge_zone_subpx: 0,
                ..config
            },
            ..g.interaction_config()
        });
        assert_eq!(dispatch(&mut g, tick), [Effect::RequestTick(false)]);
        g.set_interaction_config(InteractionConfig {
            drag_scroll: config,
            ..g.interaction_config()
        });
        assert!(dispatch(&mut g, moved(80, 30)).contains(&Effect::RequestTick(true)));
        assert!(
            dispatch(
                &mut g,
                Input::PointerCancel {
                    pointer: PointerId(1)
                }
            )
            .contains(&Effect::RequestTick(false))
        );
    }
}
