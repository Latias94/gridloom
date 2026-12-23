use super::*;

#[test]
fn row_membership_retirement_and_preserving_focus() {
    let mut data = Rows::default();
    let mut g = grid(&data);
    assert!(g.set_row_selected(RowId(1), true));
    assert!(!g.set_row_selected(RowId(1), true));
    assert!(
        g.set_row_selected_with_source(&data, RowId(1), false)
            .unwrap()
    );
    assert!(
        !g.set_row_selected_with_source(&data, RowId(100), true)
            .unwrap()
    );
    dispatch(&mut g, key(KeyCode::SelectAll));
    assert!(
        !g.set_row_selected_with_source(&data, RowId(2), true)
            .unwrap()
    );
    assert!(
        g.set_row_selected_with_source(&data, RowId(2), false)
            .unwrap()
    );
    assert!(!g.is_row_selected_at(&data, ViewRank(1)).unwrap());
    assert!(g.replace_selected_rows([RowId(1), RowId(3)]));
    assert!(!g.replace_selected_rows([RowId(3), RowId(1)]));
    assert!(g.interaction().selection.all_matching.is_none());
    g.set_focus_with_source(&data, cell(1, 0)).unwrap();
    g.begin_selection_range(0, 0, false);
    assert!(g.clear_selection_preserving_focus());
    assert!(!g.clear_selection_preserving_focus());
    assert_eq!(g.interaction().selection.focus, cell(1, 0));
    assert!(g.interaction().selection.ranges.current.is_none());
    g.replace_selected_rows([RowId(1), RowId(3)]);
    g.set_occurrence_selected(OccurrenceId(4), true);
    data.rev += 1;
    data.n = 2;
    let before = g.interaction().clone();
    assert!(g.retire_selection_identities(&data).is_err());
    assert!(
        g.set_row_selected_with_source(&data, RowId(1), false)
            .is_err()
    );
    assert_eq!(&before, g.interaction());
    prepare(&mut g, &data);
    g.set_focus(cell(3, 0));
    assert_eq!(g.retire_selection_identities(&data), Ok(2));
    assert_eq!(g.interaction().selection.focus, FocusTarget::None);
    assert!(g.is_row_selected(RowId(1)));
    assert!(!g.is_row_selected(RowId(3)));
    assert!(!g.is_occurrence_selected(OccurrenceId(4)));
    assert_eq!(
        g.select_tree_subtree(
            &data,
            OccurrenceId(1),
            SubtreeSelectionScope::VisibleOnly,
            false
        ),
        Err(PlanError::UnsupportedTreeClosure)
    );
}

#[test]
fn dag_occurrences_survive_folding_independently() {
    let data = tree();
    let mut g = grid(&data);
    g.set_expanded(OccurrenceId(1), true);
    g.set_expanded(OccurrenceId(2), true);
    prepare(&mut g, &data);
    assert!(g.set_occurrence_selected(OccurrenceId(5), true));
    assert!(!g.set_occurrence_selected(OccurrenceId(5), true));
    assert!(!g.is_occurrence_selected(OccurrenceId(3)));
    assert!(!g.is_row_selected(RowId(3)));
    assert!(g.replace_selected_occurrences([OccurrenceId(3), OccurrenceId(99)]));
    assert_eq!(g.retire_selection_identities(&data), Ok(1));
    assert!(g.is_occurrence_selected(OccurrenceId(3)));
    assert_eq!(
        g.select_tree_subtree(
            &data,
            OccurrenceId(1),
            SubtreeSelectionScope::VisibleOnly,
            false
        ),
        Ok(4)
    );
    assert!(!g.is_occurrence_selected(OccurrenceId(5)));
    assert_eq!(
        g.select_tree_subtree(
            &data,
            OccurrenceId(4),
            SubtreeSelectionScope::AllInTopology,
            true
        ),
        Ok(2)
    );
    assert_eq!(g.interaction().selection.selected_occurrences.len(), 5);
    assert_eq!(
        g.select_tree_subtree(
            &data,
            OccurrenceId(4),
            SubtreeSelectionScope::AllInTopology,
            false
        ),
        Ok(2)
    );
    assert!(g.is_occurrence_selected(OccurrenceId(5)));
    assert!(!g.is_occurrence_selected(OccurrenceId(3)));
    let mut stale = data.clone();
    stale.rev += 1;
    assert!(
        g.select_tree_subtree(
            &stale,
            OccurrenceId(1),
            SubtreeSelectionScope::VisibleOnly,
            false
        )
        .is_err()
    );
    assert_eq!(g.interaction().selection.selected_occurrences.len(), 2);
}

#[test]
fn disclosure_rect_and_hit_share_snapping_clipping_and_direction() {
    let data = tree();
    let metrics = TreeDisclosureMetrics {
        indent_subpx: 8 * PX,
        chevron_width_subpx: 10 * PX,
        leading_padding_subpx: 4 * PX,
    };
    for direction in [LayoutDirection::Ltr, LayoutDirection::Rtl] {
        let mut g = grid(&data);
        g.expand_all();
        g.set_viewport(Viewport {
            direction,
            width_subpx: 240 * PX,
            scale: ScaleQ16::try_from_f32(1.5).unwrap(),
            ..g.viewport()
        })
        .unwrap();
        prepare(&mut g, &data);
        let mut buf = FrameBuffers::with_requirements(g.frame_requirements().unwrap());
        let snap = g.project_into(&mut buf).unwrap();
        let row = &snap.rows[1];
        let col = snap.cols.iter().find(|c| c.col_id == ColId(0)).unwrap();
        let rect = tree_disclosure_rect(&snap, row, col, 1, metrics).unwrap();
        assert_eq!(rect.width(), 15);
        assert_eq!(
            if direction == LayoutDirection::Ltr {
                rect.x0 - col.phys_x0
            } else {
                col.phys_x1 - rect.x1
            },
            18
        );
        let hint = |x, y| g.hit_hint_for_tree(&data, &snap, x, y, metrics).unwrap();
        assert_eq!(
            hint(rect.x0, rect.y0),
            HitHint::TreeChevron {
                token: snap.token,
                occurrence: OccurrenceId(2)
            }
        );
        assert!(matches!(hint(rect.x1, rect.y0), HitHint::Cell { .. }));
        assert!(matches!(hint(rect.x0, rect.y1), HitHint::Cell { .. }));
        let other = &snap.cols[1];
        let r = tree_disclosure_rect(&snap, row, other, 1, metrics).unwrap();
        assert!(matches!(hint(r.x0, r.y0), HitHint::Cell { .. }));
        assert!(tree_disclosure_rect(&snap, row, col, 100, metrics).is_none());
        assert!(
            tree_disclosure_rect(
                &snap,
                &RowBand {
                    visible: false,
                    ..*row
                },
                col,
                1,
                metrics
            )
            .is_none()
        );
        let clipped = ColBand {
            phys_x0: rect.x0 + 3,
            ..*col
        };
        assert_eq!(
            tree_disclosure_rect(&snap, row, &clipped, 1, metrics)
                .unwrap()
                .width(),
            12
        );
        g.set_direction(if direction == LayoutDirection::Ltr {
            LayoutDirection::Rtl
        } else {
            LayoutDirection::Ltr
        });
        assert_eq!(
            g.hit_hint_for_tree(&data, &snap, rect.x0, rect.y0, metrics),
            Err(PlanError::StaleFrameToken)
        );
    }
}

#[test]
fn scoped_effects_reject_stale_sources_and_epochs() {
    let data = tree();
    let mut g = grid(&data);
    let source = SourceId(123);
    let view_epoch = g.current_token().view_epoch;
    let occurrence = OccurrenceId(1);
    let before = format!("{g:?}");
    for effect in [
        Effect::ToggleSort {
            source,
            col: ColId(0),
            additive: false,
        },
        Effect::ToggleExpand {
            source,
            view_epoch,
            occurrence,
        },
        Effect::ToggleExpand {
            source: SOURCE,
            view_epoch: view_epoch + 1,
            occurrence,
        },
        Effect::SetExpanded {
            view_epoch,
            source,
            occurrence,
            expanded: true,
        },
        Effect::SetGroupExpanded {
            source,
            group_id: GroupId(1),
            expanded: false,
        },
    ] {
        assert!(!g.apply_grid_effect(effect).unwrap());
        assert_eq!(format!("{g:?}"), before);
    }
    let mut q = EffectQueue::new(8);
    g.reduce(
        down(1),
        HitHint::TreeChevron {
            token: g.current_token(),
            occurrence,
        },
        &mut q,
    )
    .unwrap();
    let toggle = Effect::ToggleExpand {
        source: SOURCE,
        view_epoch,
        occurrence,
    };
    assert!(q.as_slice().contains(&toggle));
    assert!(g.apply_grid_effect(toggle).unwrap());
    prepare(&mut g, &data);
    assert_eq!(g.prepared().unwrap().row_count(), 3);
    assert!(!g.apply_grid_effect(toggle).unwrap());
    assert!(
        g.apply_grid_effect(Effect::SetExpanded {
            view_epoch: g.epochs().view_epoch,
            source: SOURCE,
            occurrence,
            expanded: false
        })
        .unwrap()
    );
    prepare(&mut g, &data);
    assert_eq!(g.prepared().unwrap().row_count(), 1);
    g.set_focus(FocusTarget::Header(ColId(0)));
    let effect = Effect::ToggleSort {
        source: SOURCE,
        col: ColId(0),
        additive: false,
    };
    assert!(dispatch(&mut g, key(KeyCode::Space)).contains(&effect));
    assert!(g.apply_grid_effect(effect).unwrap());
}
