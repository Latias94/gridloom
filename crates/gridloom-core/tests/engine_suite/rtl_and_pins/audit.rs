use super::{down, engine, frame_buffers, up};
use gridloom_core::{
    AnchorMode, BoundedStringSink, CellRange, CellValue, ColId, Count, DataSource, DisplayKey,
    DuplicateTargetPolicy, Effect, EffectQueue, FieldId, FocusTarget, GestureFsm, GridEngine,
    GridError, HitHint, HitTarget, Input, KeyCode, LayoutDirection, Modifiers, OccurrenceId,
    PinnedRowSpec, PlanError, Read, RecordVersion, RowId, SUBPX_PER_PX, SourceCapabilities,
    SourceId, SubPx, SummaryId, SyntheticRowPastePolicy, TsvDialect, VerticalBand, ViewRank,
    Viewport,
};
use std::cell::Cell;

struct FlatLease {
    rows: [RowId; 4],
    revision: u64,
    order_rev: Option<u64>,
    membership_rev: u64,
    unloaded: Option<u64>,
    reverse_lookup: bool,
    row_reads: Cell<usize>,
    version_reads: Cell<usize>,
}

impl Default for FlatLease {
    fn default() -> Self {
        Self {
            rows: [RowId(100), RowId(1), RowId(2), RowId(3)],
            revision: 1,
            order_rev: Some(1),
            membership_rev: 1,
            unloaded: None,
            reverse_lookup: false,
            row_reads: Cell::new(0),
            version_reads: Cell::new(0),
        }
    }
}

impl DataSource for FlatLease {
    fn source_id(&self) -> SourceId {
        SourceId(20)
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn order_revision(&self) -> Option<u64> {
        self.order_rev
    }

    fn membership_revision(&self) -> Option<u64> {
        Some(self.membership_rev)
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            locate_by_id: self.reverse_lookup,
            ..SourceCapabilities::remote_paged()
        }
    }

    fn count(&self) -> Count {
        Count::Exact(self.rows.len() as u64)
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        self.row_reads.set(self.row_reads.get() + 1);
        if self.unloaded == Some(ordinal) {
            return Read::Missing;
        }
        self.rows
            .get(ordinal as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.reverse_lookup
            .then(|| self.rows.iter().position(|&id| id == row))
            .flatten()
            .map(|ordinal| ordinal as u64)
    }

    fn record_version(&self, _: RowId) -> Read<RecordVersion> {
        self.version_reads.set(self.version_reads.get() + 1);
        Read::Value(RecordVersion(11))
    }

    fn field_version(&self, _: RowId, field: FieldId) -> Read<RecordVersion> {
        self.version_reads.set(self.version_reads.get() + 1);
        Read::Value(RecordVersion(100 + u64::from(field.0)))
    }

    fn cell(&self, row: RowId, _: FieldId) -> Read<CellValue<'_>> {
        Read::Value(CellValue::UInt(row.0))
    }
}

fn hint_at(engine: &GridEngine, source: &dyn DataSource, x: i32, y: i32) -> HitHint {
    let mut buffers = frame_buffers(engine);
    let snapshot = engine.project_into(&mut buffers).unwrap();
    engine.hit_hint_for(source, &snapshot, x, y).unwrap()
}

fn key_down(key: KeyCode, modifiers: Modifiers) -> Input<'static> {
    Input::KeyDown {
        key,
        modifiers,
        ime_composing: false,
    }
}

#[test]
fn independent_structure_drift_rejects_identity_reads_before_resolving_the_row() {
    for order_changed in [true, false] {
        let mut source = FlatLease::default();
        let mut grid = engine(LayoutDirection::Ltr);
        grid.prepare(&source, &mut EffectQueue::new(8)).unwrap();
        let view = grid.prepared().unwrap();
        assert!(view.is_identity_flat());
        assert_eq!(view.token().order_rev, Some(1));
        assert_eq!(view.token().membership_rev, Some(1));
        let mut buffers = frame_buffers(&grid);
        let snapshot = grid.project_into(&mut buffers).unwrap();
        let hit = grid.hit_test(&snapshot, 10, 21);
        assert_eq!(
            grid.resolve_hit(&source, hit).unwrap().unwrap().row_id,
            RowId(100)
        );
        source.row_reads.set(0);
        source.version_reads.set(0);
        if order_changed {
            source.rows.swap(0, 1);
            source.order_rev = Some(2);
        } else {
            source.rows[0] = RowId(200);
            source.membership_rev += 1;
        }
        assert_eq!(source.revision(), snapshot.token.data_rev);
        assert_eq!(
            view.validate_lease(&source),
            Err(PlanError::StaleFrameToken)
        );
        assert_eq!(view.row_info(ViewRank(0), Some(&source)), None);
        assert_eq!(
            grid.resolve_hit(&source, hit),
            Err(PlanError::StaleFrameToken)
        );
        assert_eq!(
            grid.hit_hint_for(&source, &snapshot, 10, 21),
            Err(PlanError::StaleFrameToken)
        );
        let stale = GridError::Plan(PlanError::StaleFrameToken);
        assert_eq!(
            grid.plan_paste_patches(
                &source,
                snapshot.token,
                (ViewRank(0), 0),
                &[vec!["1".into()]],
                DuplicateTargetPolicy::RejectConflict,
                SyntheticRowPastePolicy::Reject,
            ),
            Err(stale)
        );
        let mut sink = BoundedStringSink::new(100);
        assert_eq!(
            grid.export_range_tsv(
                &source,
                snapshot.token,
                CellRange::from_corners(0, 0, 0, 0),
                TsvDialect::Plain,
                &mut sink,
            ),
            Err(stale)
        );
        assert_eq!(sink.as_str(), "");
        assert_eq!(source.row_reads.get(), 0);
        assert_eq!(source.version_reads.get(), 0);
    }
}

#[test]
fn same_count_reorder_without_order_revision_rejects_the_old_gap() {
    let mut source = FlatLease {
        order_rev: None,
        unloaded: Some(0),
        ..FlatLease::default()
    };
    let mut grid = engine(LayoutDirection::Ltr);
    let mut effects = EffectQueue::new(8);
    let rank = ViewRank(0);
    let view = grid.prepare(&source, &mut effects).unwrap();
    let before = view.token();
    let count = view.row_count();
    let gap = view.row_info(rank, Some(&source)).unwrap().key;
    assert!(matches!(gap, DisplayKey::Gap { .. }));
    assert_eq!(view.locate_display_key(gap), Some(rank));
    assert_eq!(before.order_rev, None);

    source.rows.swap(0, 1);
    source.unloaded = None;
    source.revision += 1;
    let view = grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.token().order_rev, None);
    assert_eq!(view.row_count(), count);
    assert_eq!(view.query_epoch(), before.query_epoch);
    assert!(view.paging_epoch() > before.paging_epoch);
    assert_eq!(view.locate_display_key(gap), None);
    assert_eq!(
        view.row_info(rank, Some(&source)).unwrap().row,
        Some(RowId(1))
    );
}

#[test]
fn identity_anchor_verifies_the_original_ordinal_without_reverse_lookup() {
    let source = FlatLease::default();
    let mut grid = engine(LayoutDirection::Ltr);
    grid.set_viewport(Viewport {
        height_subpx: 60 * SUBPX_PER_PX,
        ..grid.viewport()
    })
    .unwrap();
    let mut effects = EffectQueue::new(8);
    grid.scroll_to(SubPx::ZERO, SubPx::ZERO, AnchorMode::Anchor);
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(source.locate_row(RowId(100)), None);
    assert_eq!(grid.viewport().scroll_y, SubPx::ZERO);
    assert_eq!(
        grid.prepared()
            .unwrap()
            .row_info(ViewRank(0), Some(&source))
            .unwrap()
            .row,
        Some(RowId(100))
    );
    grid.prepare(&source, &mut effects).unwrap();
    assert_eq!(grid.viewport().scroll_y, SubPx::ZERO);
}

#[test]
fn identity_keyboard_focus_works_without_reverse_lookup() {
    let source = FlatLease::default();
    for key in [
        KeyCode::F2,
        KeyCode::Enter,
        KeyCode::Char('x'),
        KeyCode::Space,
    ] {
        let mut grid = engine(LayoutDirection::Ltr);
        let mut effects = EffectQueue::new(8);
        grid.prepare(&source, &mut effects).unwrap();
        let click = hint_at(&grid, &source, 120, 21);
        assert!(matches!(
            click,
            HitHint::Cell {
                row: Some(RowId(100)),
                editable: true,
                ..
            }
        ));
        grid.reduce(down(120), click, &mut effects).unwrap();
        grid.reduce(up(120), click, &mut effects).unwrap();
        assert_eq!(grid.focus_hit_hint(&source), Ok(click));
        grid.prepare(&source, &mut effects).unwrap();
        let focus = grid.focus_hit_hint(&source).unwrap();
        assert!(matches!(
            focus,
            HitHint::Cell {
                row: Some(RowId(100)),
                rank: ViewRank(0),
                ..
            }
        ));
        effects.clear();
        grid.reduce(key_down(key, Modifiers::NONE), focus, &mut effects)
            .unwrap();
        if key == KeyCode::Space {
            assert!(grid.is_row_selected(RowId(100)));
        } else {
            let edit = grid.interaction().edit.as_ref().unwrap();
            assert_eq!(edit.target.row, RowId(100));
            assert_eq!(edit.target.field, FieldId(1));
            assert_eq!(edit.target.expected_version, RecordVersion(101));
        }
    }
}

#[test]
fn loaded_gap_upgrades_focus_for_keyboard_actions_only_in_the_same_paging_epoch() {
    for (row_focus, reorder) in [(false, false), (true, false), (false, true)] {
        let mut source = FlatLease {
            unloaded: Some(0),
            ..FlatLease::default()
        };
        let mut grid = engine(LayoutDirection::Ltr);
        let mut effects = EffectQueue::new(8);
        let paging_epoch = grid.prepare(&source, &mut effects).unwrap().paging_epoch();
        let click = hint_at(&grid, &source, 120, 21);
        let HitHint::Cell {
            key: gap @ DisplayKey::Gap { .. },
            row: None,
            col_id,
            ..
        } = click
        else {
            panic!("expected an unloaded cell, got {click:?}");
        };
        grid.reduce(down(120), click, &mut effects).unwrap();
        grid.reduce(up(120), click, &mut effects).unwrap();
        assert_eq!(
            grid.interaction().selection.focus,
            FocusTarget::Cell {
                key: gap,
                col: col_id
            }
        );
        if row_focus {
            grid.set_focus(FocusTarget::Row(gap));
        }
        source.unloaded = None;
        source.revision += 1;
        if reorder {
            source.rows.swap(0, 1);
            source.order_rev = Some(2);
        }
        let view = grid.prepare(&source, &mut effects).unwrap();
        if reorder {
            assert!(view.paging_epoch() > paging_epoch);
            assert_eq!(
                grid.interaction().selection.focus,
                FocusTarget::Cell {
                    key: gap,
                    col: col_id
                }
            );
            assert_eq!(grid.focus_hit_hint(&source), Ok(HitHint::Empty));
            continue;
        }

        assert_eq!(view.paging_epoch(), paging_epoch);
        let key = DisplayKey::Data(OccurrenceId(100));
        let expected = if row_focus {
            FocusTarget::Row(key)
        } else {
            FocusTarget::Cell { key, col: col_id }
        };
        assert_eq!(grid.interaction().selection.focus, expected);
        let hit = grid.focus_hit_hint(&source).unwrap();
        assert!(matches!(
            hit,
            HitHint::Cell {
                row: Some(RowId(100)),
                rank: ViewRank(0),
                editable: true,
                ..
            }
        ));
        effects.clear();
        grid.reduce(key_down(KeyCode::Space, Modifiers::NONE), hit, &mut effects)
            .unwrap();
        assert!(grid.is_row_selected(RowId(100)));
        if !row_focus {
            grid.reduce(key_down(KeyCode::F2, Modifiers::NONE), hit, &mut effects)
                .unwrap();
            let edit = grid.interaction().edit.as_ref().unwrap();
            assert_eq!(edit.target.row, RowId(100));
            assert_eq!(edit.target.field, FieldId(1));
            assert_eq!(edit.target.expected_version, RecordVersion(101));
        }
    }
}

#[test]
fn identity_focus_and_edit_residents_follow_source_ordinal_across_a_new_top_pin() {
    let source = FlatLease::default();
    assert_eq!(source.locate_row(RowId(100)), None);
    for edit_active in [false, true] {
        let mut grid = engine(LayoutDirection::Ltr);
        let mut effects = EffectQueue::new(8);
        grid.prepare(&source, &mut effects).unwrap();
        let click = hint_at(&grid, &source, 120, 21);
        assert!(matches!(
            click,
            HitHint::Cell {
                rank: ViewRank(0),
                row: Some(RowId(100)),
                ..
            }
        ));
        grid.reduce(down(120), click, &mut effects).unwrap();
        grid.reduce(up(120), click, &mut effects).unwrap();
        if edit_active {
            grid.reduce(key_down(KeyCode::F2, Modifiers::NONE), click, &mut effects)
                .unwrap();
            assert_eq!(
                grid.interaction().edit.as_ref().unwrap().target.row,
                RowId(100)
            );
            grid.set_focus(FocusTarget::None);
        }

        let summary = SummaryId(90);
        grid.set_pinned_top_rows(vec![PinnedRowSpec::Summary(summary)]);
        let view = grid.prepare(&source, &mut effects).unwrap();
        assert_eq!(
            view.display_key_at(ViewRank(0)),
            Some(DisplayKey::Summary(summary))
        );
        let mut buffers = frame_buffers(&grid);
        let snapshot = grid.project_into(&mut buffers).unwrap();
        assert!(
            snapshot
                .rows
                .iter()
                .any(|row| row.rank == ViewRank(1) && row.pinned_resident)
        );
        if !edit_active {
            let focus = grid.focus_hit_hint(&source).unwrap();
            assert!(matches!(
                focus,
                HitHint::Cell {
                    rank: ViewRank(1),
                    row: Some(RowId(100)),
                    ..
                }
            ));
            grid.reduce(key_down(KeyCode::F2, Modifiers::NONE), focus, &mut effects)
                .unwrap();
        }
        let edit = grid.interaction().edit.as_ref().unwrap();
        assert_eq!(edit.target.row, RowId(100));
        assert_eq!(edit.target.expected_version, RecordVersion(101));
    }
}

#[test]
fn shift_navigation_seeds_the_current_cell_when_the_anchor_is_missing() {
    let source = FlatLease {
        reverse_lookup: true,
        ..FlatLease::default()
    };
    for change_direction in [false, true] {
        let mut grid = engine(LayoutDirection::Ltr);
        let mut effects = EffectQueue::new(8);
        grid.prepare(&source, &mut effects).unwrap();
        if change_direction {
            let click = hint_at(&grid, &source, 120, 21);
            grid.reduce(down(120), click, &mut effects).unwrap();
            grid.reduce(up(120), click, &mut effects).unwrap();
            assert!(grid.interaction().selection.ranges.anchor.is_some());
            grid.set_direction(LayoutDirection::Rtl);
        } else {
            grid.set_focus(FocusTarget::Cell {
                key: DisplayKey::Data(OccurrenceId(100)),
                col: ColId(2),
            });
        }
        assert_eq!(grid.interaction().selection.ranges.anchor, None);
        let focus = grid.focus_hit_hint(&source).unwrap();
        let HitHint::Cell { visual_col, .. } = focus else {
            panic!("expected a focused cell")
        };
        effects.clear();
        let input = key_down(KeyCode::ArrowRight, Modifiers::SHIFT);
        let prior = grid.interaction().selection.clone();
        assert!(
            grid.reduce(input.clone(), focus, &mut EffectQueue::new(0))
                .is_err()
        );
        assert_eq!(grid.interaction().selection, prior);
        grid.reduce(input, focus, &mut effects).unwrap();
        let ranges = &grid.interaction().selection.ranges;
        assert_eq!(ranges.anchor, Some((0, visual_col)));
        assert_eq!(
            ranges.current,
            Some(CellRange::from_corners(0, visual_col, 0, visual_col + 1))
        );
    }
}

#[test]
fn pointer_release_without_move_cancels_a_demoting_resize() {
    let source = FlatLease::default();
    let mut grid = engine(LayoutDirection::Rtl);
    let mut effects = EffectQueue::new(8);
    grid.prepare(&source, &mut effects).unwrap();
    let before = grid.solved_columns().clone();
    let scroll = grid.viewport().scroll_x;
    let epoch = grid.col_order_epoch();
    let handle = hint_at(&grid, &source, 99, 1);
    grid.reduce(down(99), handle, &mut effects).unwrap();
    effects.clear();
    grid.reduce(up(399), HitHint::Empty, &mut effects).unwrap();
    let commit = effects
        .as_slice()
        .iter()
        .copied()
        .find(|effect| matches!(effect, Effect::ColumnResizeCommit { .. }))
        .unwrap();
    let Effect::ColumnResizeCommit {
        gesture_id,
        col,
        width_subpx,
    } = commit
    else {
        unreachable!()
    };
    assert_eq!(width_subpx, 400 * SUBPX_PER_PX);
    assert!(
        effects
            .as_slice()
            .contains(&Effect::ReleasePointer(super::POINTER))
    );
    grid.apply_grid_effect(commit).unwrap();
    assert_eq!(grid.solved_columns(), &before);
    assert_eq!(grid.viewport().scroll_x, scroll);
    assert_eq!(grid.col_order_epoch(), epoch + 1);
    assert_eq!(grid.interaction().gesture, GestureFsm::Idle);
    assert_eq!(grid.manual_width(col), None);
    let token = grid.current_token();
    grid.apply_grid_effect(Effect::ColumnResizePreview {
        gesture_id,
        col,
        width_subpx: 110 * SUBPX_PER_PX,
    })
    .unwrap();
    grid.apply_grid_effect(Effect::ColumnResizeCommit {
        gesture_id,
        col,
        width_subpx: 110 * SUBPX_PER_PX,
    })
    .unwrap();
    assert_eq!(grid.current_token(), token);
    assert_eq!(grid.manual_width(col), None);
}

#[test]
fn inline_groups_hit_across_whitespace_and_without_visible_columns() {
    let source = super::FixtureSource::new(20);
    let mut grid = engine(LayoutDirection::Ltr);
    grid.set_group_by(vec![FieldId(4)]).unwrap();
    for visible_cols in [1, 0] {
        for index in (visible_cols..4).rev() {
            grid.set_column_visible(ColId(index + 1), false).unwrap();
        }
        grid.prepare(&source, &mut EffectQueue::new(8)).unwrap();
        let mut buffers = frame_buffers(&grid);
        let snapshot = grid.project_into(&mut buffers).unwrap();
        let row = snapshot.rows[0];
        let Some(DisplayKey::Group(group_id)) = row.key else {
            panic!("expected a group row")
        };
        assert_eq!(snapshot.cols.len(), visible_cols as usize);
        assert_eq!(
            grid.hit_test(&snapshot, 200, row.phys_y0),
            HitTarget::InlineGroup {
                token: snapshot.token,
                group_id,
                rank: ViewRank(0),
                depth: 0,
            }
        );
        assert_eq!(
            grid.hit_hint_for(&source, &snapshot, 200, row.phys_y0),
            Ok(HitHint::GroupHeader {
                token: snapshot.token,
                group_id,
                rank: ViewRank(0),
                depth: 0,
                sticky: false,
            })
        );
        assert_eq!(grid.hit_test(&snapshot, 400, row.phys_y0), HitTarget::Empty);
    }
}

#[test]
fn resolved_hit_uses_the_field_version_in_all_vertical_bands() {
    let source = FlatLease {
        reverse_lookup: true,
        ..FlatLease::default()
    };
    let mut grid = engine(LayoutDirection::Ltr);
    grid.set_pinned_top_rows(vec![PinnedRowSpec::Data(OccurrenceId(100))]);
    grid.set_pinned_bottom_rows(vec![PinnedRowSpec::Data(OccurrenceId(3))]);
    grid.prepare(&source, &mut EffectQueue::new(8)).unwrap();
    let mut buffers = frame_buffers(&grid);
    let snapshot = grid.project_into(&mut buffers).unwrap();
    for (band, strip, row) in [
        (
            VerticalBand::PinnedTop,
            snapshot.pinned_top_rows,
            RowId(100),
        ),
        (VerticalBand::Body, snapshot.rows, RowId(1)),
        (
            VerticalBand::PinnedBottom,
            snapshot.pinned_bottom_rows,
            RowId(3),
        ),
    ] {
        let y = strip[0].phys_y0;
        let hit = grid.hit_test(&snapshot, 120, y);
        let resolved = grid.resolve_hit(&source, hit).unwrap().unwrap();
        assert_eq!(
            (resolved.row_id, resolved.band, resolved.version),
            (row, band, RecordVersion(101))
        );
        let reducer_hit = grid.hit_hint_for(&source, &snapshot, 120, y).unwrap();
        assert!(matches!(
            reducer_hit,
            HitHint::Cell {
                field: FieldId(1),
                version: Some(RecordVersion(101)),
                ..
            }
        ));
        let patches = grid
            .plan_paste_patches(
                &source,
                snapshot.token,
                (resolved.rank, 1),
                &[vec!["999".into()]],
                DuplicateTargetPolicy::RejectConflict,
                SyntheticRowPastePolicy::Reject,
            )
            .unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(
            (
                patches[0].target.row,
                patches[0].target.field,
                patches[0].target.expected_version
            ),
            (row, FieldId(1), resolved.version)
        );
    }
}
