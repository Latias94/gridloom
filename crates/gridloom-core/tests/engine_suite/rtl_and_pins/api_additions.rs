use gridloom_core::{
    AnchorMode, CellValue, ColId, ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, Count,
    CustomFilterId, DataSource, Effect, EffectQueue, ExpandDepth, FacetOrder, FieldId,
    FilterExpandPolicy, FilterExpr, FilterId, FilterOp, FocusTarget, FrameBuffers, GridEngine,
    GridError, HeaderId, HeaderKind, Input, Modifiers, OccurrenceId, OverflowError, OwnedValue,
    PinDemotionPolicy, PinZone, PinnedRowSpec, PlanError, PointerButton, PointerId, Read,
    RecordVersion, RowId, SUBPX_PER_PX, SortDirection, SortKeySpec, SortSpec, SourceCapabilities,
    SourceId, SubPx, SubtreeCoverage, SummaryId, TableView, TopologyError, TreeNodeMeta,
    TreeTopologySource, TypedValueKey, Viewport, WidthPolicy, compute_column_facets,
};

fn fixed_col(id: u32, field: u32, width_px: u32, pin: PinZone) -> ColumnDef {
    ColumnDef {
        id: ColId(id),
        field: FieldId(field),
        width: WidthPolicy::Fixed(width_px * SUBPX_PER_PX),
        min_subpx: SUBPX_PER_PX,
        max_subpx: 1_000 * SUBPX_PER_PX,
        pin,
        visible: true,
        pin_priority: id as u16,
        flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::EDITABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }
}

struct VecSource {
    id: SourceId,
    rows: Vec<(RowId, Vec<OwnedValue>)>,
    tree: Option<Vec<TreeNodeMeta>>,
    caps: SourceCapabilities,
}

impl VecSource {
    fn flat(id: u64, rows: Vec<(u64, Vec<OwnedValue>)>) -> Self {
        Self {
            id: SourceId(id),
            rows: rows.into_iter().map(|(r, c)| (RowId(r), c)).collect(),
            tree: None,
            caps: SourceCapabilities::local_complete(),
        }
    }

    fn tree(id: u64, rows: Vec<(u64, Vec<OwnedValue>)>, nodes: Vec<TreeNodeMeta>) -> Self {
        Self {
            id: SourceId(id),
            rows: rows.into_iter().map(|(r, c)| (RowId(r), c)).collect(),
            tree: Some(nodes),
            caps: SourceCapabilities::local_complete(),
        }
    }
}

impl TreeTopologySource for VecSource {
    fn topology_revision(&self) -> u64 {
        1
    }

    fn occurrence_count(&self) -> Count {
        Count::Exact(self.tree.as_ref().map_or(0, Vec::len) as u64)
    }

    fn is_complete(&self) -> bool {
        true
    }

    fn occurrence_at(&self, ordinal: u32) -> Read<TreeNodeMeta> {
        self.tree
            .as_ref()
            .and_then(|nodes| nodes.get(ordinal as usize).copied())
            .map_or(Read::Missing, Read::Value)
    }

    fn root_count(&self) -> Count {
        let count = self.tree.as_ref().map_or(0, |nodes| {
            nodes.iter().filter(|n| n.parent.is_none()).count()
        });
        Count::Exact(count as u64)
    }

    fn root_at(&self, ordinal: u64) -> Read<TreeNodeMeta> {
        self.tree
            .as_ref()
            .and_then(|nodes| {
                nodes
                    .iter()
                    .filter(|n| n.parent.is_none())
                    .nth(ordinal as usize)
                    .copied()
            })
            .map_or(Read::Missing, Read::Value)
    }

    fn child_count(&self, parent: OccurrenceId) -> Count {
        let count = self.tree.as_ref().map_or(0, |nodes| {
            nodes.iter().filter(|n| n.parent == Some(parent)).count()
        });
        Count::Exact(count as u64)
    }

    fn child_at(&self, parent: OccurrenceId, ordinal: u64) -> Read<TreeNodeMeta> {
        self.tree
            .as_ref()
            .and_then(|nodes| {
                nodes
                    .iter()
                    .filter(|n| n.parent == Some(parent))
                    .nth(ordinal as usize)
                    .copied()
            })
            .map_or(Read::Missing, Read::Value)
    }

    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        self.tree
            .as_ref()
            .and_then(|nodes| nodes.iter().find(|n| n.occurrence == occurrence).copied())
            .map_or(Read::Missing, Read::Value)
    }
}

impl DataSource for VecSource {
    fn source_id(&self) -> SourceId {
        self.id
    }

    fn revision(&self) -> u64 {
        1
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
            .map_or(Read::Missing, |(id, _)| Read::Value(*id))
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.rows
            .iter()
            .any(|(id, _)| *id == row)
            .then_some(RecordVersion(1))
            .map_or(Read::Missing, Read::Value)
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.rows
            .iter()
            .find(|(id, _)| *id == row)
            .and_then(|(_, cells)| cells.get(field.0 as usize))
            .map_or(Read::Value(CellValue::Null), |v| {
                Read::Value(v.as_cell_value())
            })
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.rows
            .iter()
            .position(|(id, _)| *id == row)
            .map(|idx| idx as u64)
    }

    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        self.tree.as_ref().map(|_| self as &dyn TreeTopologySource)
    }
}

fn tree_node(id: u64, parent: Option<u64>, rank: u32, has_children: bool) -> TreeNodeMeta {
    TreeNodeMeta {
        occurrence: OccurrenceId(id),
        row: RowId(id),
        parent: parent.map(OccurrenceId),
        sibling_rank: rank,
        has_children,
        child_coverage: SubtreeCoverage::Complete,
    }
}

#[test]
fn pin_demotion_policy_never_keeps_pins_and_clips_narrow_viewports() {
    let cols = vec![
        fixed_col(1, 0, 20, PinZone::Left),
        fixed_col(2, 1, 30, PinZone::Center),
        fixed_col(3, 2, 15, PinZone::Right),
    ];
    let source = VecSource::flat(1, vec![(1, vec![OwnedValue::Int(1)])]);
    let mut effects = EffectQueue::new(16);

    let mut engine = GridEngine::new(cols.clone(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_pin_demotion_policy(PinDemotionPolicy::Never)
        .unwrap();
    assert_eq!(engine.pin_demotion_policy(), PinDemotionPolicy::Never);
    engine
        .set_viewport(Viewport {
            width_subpx: 10 * SUBPX_PER_PX,
            height_subpx: 100 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            ..Viewport::default()
        })
        .unwrap();
    engine.prepare(&source, &mut effects).unwrap();

    // Pinned columns remain pinned even when left + right > viewport.
    let solved = engine.solved_columns();
    assert_eq!(solved.left_count, 1);
    assert_eq!(solved.center_end, 2);
    assert_eq!(solved.cols[0].effective_pin, PinZone::Left);
    assert_eq!(solved.cols[1].effective_pin, PinZone::Center);
    assert_eq!(solved.cols[2].effective_pin, PinZone::Right);

    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    let snap = engine.project_into(&mut buffers).unwrap();
    // Left pane takes precedence and fills [0, 10px]; center & right are clipped away.
    assert_eq!(snap.cols.len(), 1);
    assert_eq!(snap.cols[0].col_id, ColId(1));
    assert_eq!(snap.cols[0].local_x0, 0);
    assert_eq!(snap.cols[0].local_x1, 20 * i64::from(SUBPX_PER_PX));
    assert_eq!(snap.cols[0].clip_x0, 0);
    assert_eq!(snap.cols[0].clip_x1, 10 * i64::from(SUBPX_PER_PX));

    // Partial right-pane clip: viewport=10px, Left=5px, Right=15px -> left [0,5], right [5,10].
    let mut partial = GridEngine::new(
        vec![
            fixed_col(1, 0, 5, PinZone::Left),
            fixed_col(2, 1, 30, PinZone::Center),
            fixed_col(3, 2, 15, PinZone::Right),
        ],
        24 * SUBPX_PER_PX,
    )
    .unwrap()
    .with_pin_demotion_policy(PinDemotionPolicy::Never)
    .unwrap();
    partial
        .set_viewport(Viewport {
            width_subpx: 10 * SUBPX_PER_PX,
            height_subpx: 100 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            ..Viewport::default()
        })
        .unwrap();
    partial.prepare(&source, &mut effects).unwrap();
    let mut buffers2 = FrameBuffers::with_requirements(partial.frame_requirements().unwrap());
    let snap2 = partial.project_into(&mut buffers2).unwrap();
    assert_eq!(snap2.cols.len(), 2);
    assert_eq!(snap2.cols[0].col_id, ColId(1));
    assert_eq!(snap2.cols[0].clip_x0, 0);
    assert_eq!(snap2.cols[0].clip_x1, 5 * i64::from(SUBPX_PER_PX));
    assert_eq!(snap2.cols[1].col_id, ColId(3));
    assert_eq!(snap2.cols[1].local_x0, -5 * i64::from(SUBPX_PER_PX));
    assert_eq!(snap2.cols[1].local_x1, 10 * i64::from(SUBPX_PER_PX));
    assert_eq!(snap2.cols[1].clip_x0, 5 * i64::from(SUBPX_PER_PX));
    assert_eq!(snap2.cols[1].clip_x1, 10 * i64::from(SUBPX_PER_PX));

    // Switching back to PreserveCenter demotes pins and bumps col_order_epoch.
    let epoch_before = engine.col_order_epoch();
    engine
        .set_pin_demotion_policy(PinDemotionPolicy::PreserveCenter(
            4 * u64::from(SUBPX_PER_PX),
        ))
        .unwrap();
    assert_eq!(engine.solved_columns().left_count, 0);
    assert_eq!(engine.solved_columns().center_end, 3);
    assert!(engine.col_order_epoch() > epoch_before);
}

#[test]
fn filter_expand_policy_preserve_expansion_respects_disclosure_and_persists_across_filters_and_sources()
 {
    let make_tree = |source_id| {
        VecSource::tree(
            source_id,
            vec![
                (1, vec![OwnedValue::Text("parent".into())]),
                (2, vec![OwnedValue::Text("keep-leaf".into())]),
            ],
            vec![tree_node(1, None, 0, true), tree_node(2, Some(1), 0, false)],
        )
    };
    let source1 = make_tree(1);
    let source2 = make_tree(2);
    let filter = FilterExpr::Predicate {
        field: FieldId(0),
        op: FilterOp::Contains("keep".into()),
    };
    let mut effects = EffectQueue::new(16);
    let mut engine = GridEngine::new(
        vec![fixed_col(1, 0, 100, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap()
    .with_filter_expand_policy(FilterExpandPolicy::PreserveExpansion)
    .with_tree_expand_depth(ExpandDepth::None);
    assert_eq!(
        engine.filter_expand_policy(),
        FilterExpandPolicy::PreserveExpansion
    );

    engine.set_filter(Some((FilterId(1), filter.clone())));
    let view = engine.prepare(&source1, &mut effects).unwrap();
    // Ancestor path is retained, but collapsed parent stays closed!
    assert_eq!(view.tree_nodes().len(), 1);
    assert_eq!(view.tree_nodes()[0].occurrence, OccurrenceId(1));
    assert!(view.tree_nodes()[0].has_children());
    assert!(view.tree_nodes()[0].has_kept_children());
    assert!(!view.tree_nodes()[0].expanded);

    // Expanding while filtered updates base disclosure and reveals the matching child.
    engine.toggle_expand(OccurrenceId(1));
    let view = engine.prepare(&source1, &mut effects).unwrap();
    assert_eq!(view.tree_nodes().len(), 2);
    assert!(view.tree_nodes()[0].expanded);
    assert_eq!(view.tree_nodes()[1].occurrence, OccurrenceId(2));

    // Clearing the filter preserves the user's expanded state.
    engine.set_filter(None);
    let view = engine.prepare(&source1, &mut effects).unwrap();
    assert_eq!(view.tree_nodes().len(), 2);
    assert!(view.tree_nodes()[0].expanded);

    // Switching sources keeps FilterExpandPolicy::PreserveExpansion while resetting overrides.
    engine.set_filter(Some((FilterId(2), filter)));
    let view = engine.prepare(&source2, &mut effects).unwrap();
    assert_eq!(view.tree_nodes().len(), 1);
    assert!(!view.tree_nodes()[0].expanded);
    assert_eq!(
        engine.filter_expand_policy(),
        FilterExpandPolicy::PreserveExpansion
    );
}

#[test]
fn set_columns_prunes_nested_headers_in_order_clears_stale_widths_focus_and_gestures() {
    let cols = vec![
        fixed_col(1, 0, 80, PinZone::Center),
        fixed_col(2, 1, 80, PinZone::Center),
        fixed_col(3, 2, 80, PinZone::Center),
        fixed_col(4, 3, 80, PinZone::Center),
    ];
    let groups = vec![ColumnGroup {
        id: HeaderId(10),
        children: vec![
            ColumnGroupChild::Leaf(ColId(1)),
            ColumnGroupChild::Group(ColumnGroup {
                id: HeaderId(20),
                children: vec![
                    ColumnGroupChild::Leaf(ColId(2)),
                    ColumnGroupChild::Leaf(ColId(3)),
                ],
            }),
            ColumnGroupChild::Group(ColumnGroup {
                id: HeaderId(30),
                children: vec![ColumnGroupChild::Leaf(ColId(4))],
            }),
        ],
    }];
    let source = VecSource::flat(1, vec![(1, vec![OwnedValue::Int(1)])]);
    let mut effects = EffectQueue::new(16);
    let mut engine = GridEngine::new(cols.clone(), 24 * SUBPX_PER_PX)
        .unwrap()
        .with_header_groups(groups.clone())
        .unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    engine
        .set_column_width(ColId(1), 150 * SUBPX_PER_PX)
        .unwrap();
    engine.set_focus(FocusTarget::Header(ColId(4)));

    // Start a resize drag on ColId(1) so we verify set_columns cancels & fences it.
    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    let snap = engine.project_into(&mut buffers).unwrap();
    let handle = snap.handles.iter().find(|h| h.col_id == ColId(1)).unwrap();
    let hint = engine
        .hit_hint_for(
            &source,
            &snap,
            handle.phys_rect.x0 + 1,
            handle.phys_rect.y0 + 1,
        )
        .unwrap();
    engine
        .reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                button: PointerButton::Primary,
                x_subpx: i64::from(handle.phys_rect.x0 + 1) * i64::from(SUBPX_PER_PX),
                y_subpx: i64::from(handle.phys_rect.y0 + 1) * i64::from(SUBPX_PER_PX),
                modifiers: Modifiers::NONE,
                click_count: 1,
            },
            hint,
            &mut effects,
        )
        .unwrap();
    effects.clear();

    // Invalid replacement fails atomically, preserving schema, manual width, and focus.
    let invalid = vec![
        fixed_col(1, 0, 80, PinZone::Center),
        fixed_col(1, 1, 80, PinZone::Center),
    ];
    assert_eq!(
        engine.set_columns(invalid),
        Err(GridError::Topology(TopologyError::DuplicateColumn(ColId(
            1
        ))))
    );
    assert_eq!(engine.columns().len(), 4);
    assert_eq!(engine.manual_width(ColId(1)), Some(150 * SUBPX_PER_PX));
    assert_eq!(
        engine.interaction().selection.focus,
        FocusTarget::Header(ColId(4))
    );

    // Valid replacement removes ColId(3) and ColId(4) and updates ColId(1)'s schema width to 95px.
    // Nested group 20 keeps ColId(2) in order; group 30 becomes empty and is pruned.
    engine
        .set_columns(vec![
            fixed_col(1, 0, 95, PinZone::Center),
            fixed_col(2, 1, 80, PinZone::Center),
        ])
        .unwrap();
    assert_eq!(engine.manual_width(ColId(1)), None);
    assert_eq!(
        engine.solved_columns().cols[0].width_subpx,
        95 * SUBPX_PER_PX
    );
    assert_eq!(engine.interaction().selection.focus, FocusTarget::None);
    // Cancelled drag releases capture cleanly.
    engine.flush_layout_effects(&mut effects).unwrap();
    assert!(
        effects
            .as_slice()
            .iter()
            .any(|e| matches!(e, Effect::ReleasePointer { .. }))
    );

    // Header depth stays 3 (Group 10 -> Group 20 -> Leaf 2), with Group 30 pruned and exact order preserved!
    let headers = engine.compiled_headers();
    assert_eq!(headers.depth, 3);
    assert_eq!(headers.rows[0].len(), 1);
    assert_eq!(headers.rows[0][0].kind, HeaderKind::Group(HeaderId(10)));
    assert_eq!(headers.rows[1].len(), 2);
    assert_eq!(headers.rows[1][0].kind, HeaderKind::Leaf(ColId(1)));
    assert_eq!(headers.rows[1][1].kind, HeaderKind::Group(HeaderId(20)));
    assert_eq!(headers.rows[2][1].kind, HeaderKind::Leaf(ColId(2)));

    // Runtime set_header_groups replaces groups cleanly and rejects invalid groups atomically.
    assert!(matches!(
        engine.set_header_groups(vec![ColumnGroup {
            id: HeaderId(99),
            children: vec![ColumnGroupChild::Leaf(ColId(999))],
        }]),
        Err(GridError::Topology(TopologyError::UnknownGroupLeaf(ColId(
            999
        ))))
    ));
    assert_eq!(engine.compiled_headers().depth, 3);
    engine.set_header_groups(Vec::new()).unwrap();
    assert_eq!(engine.compiled_headers().depth, 1);
}

#[test]
fn set_default_row_height_reconciles_overrides_pins_scroll_anchor_and_identity_flat() {
    let source = VecSource::flat(
        1,
        (1..=10)
            .map(|i| (i, vec![OwnedValue::Int(i as i64)]))
            .collect(),
    );
    let mut effects = EffectQueue::new(16);
    let mut engine = GridEngine::new(
        vec![fixed_col(1, 0, 100, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 200 * SUBPX_PER_PX,
            height_subpx: 120 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            ..Viewport::default()
        })
        .unwrap();
    engine.set_pinned_top_rows(vec![PinnedRowSpec::Summary(SummaryId(1))]);
    engine.prepare(&source, &mut effects).unwrap();

    assert_eq!(
        engine.set_default_row_height(0),
        Err(GridError::Overflow(OverflowError::RowHeightZero))
    );
    assert_eq!(engine.set_default_row_height(24 * SUBPX_PER_PX), Ok(false));

    // Record an override equal to the OLD default height (24px) on row 2, and a custom height (40px) on row 3.
    engine
        .set_row_height_override_with_source(&source, OccurrenceId(2), 24 * SUBPX_PER_PX)
        .unwrap();
    engine
        .set_row_height_override_with_source(&source, OccurrenceId(3), 40 * SUBPX_PER_PX)
        .unwrap();

    // Anchor on row 5 (prefix = 24 + 24 + 40 + 24 = 112px) with intra offset 5px.
    engine.scroll_to(
        SubPx::ZERO,
        SubPx(117 * u64::from(SUBPX_PER_PX)),
        AnchorMode::Anchor,
    );

    // Changing default height via _with_source reconciles IdentityFlat overrides immediately!
    assert!(
        engine
            .set_default_row_height_with_source(&source, 30 * SUBPX_PER_PX)
            .unwrap()
    );
    assert_eq!(engine.default_row_height_subpx(), 30 * SUBPX_PER_PX);
    assert_eq!(engine.row_axis().height_at(0), Some(30 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(1), Some(24 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(2), Some(40 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(3), Some(30 * SUBPX_PER_PX));
    // Pinned summary row resized from 24px -> 30px as well.
    let top_clip = engine
        .vertical_layout()
        .clip(gridloom_core::VerticalBand::PinnedTop);
    assert_eq!(top_clip.1 - top_clip.0, 30 * SUBPX_PER_PX);
    // Row 5 now starts at 30 + 24 + 40 + 30 = 124px; scroll_y anchored at 124 + 5 = 129px!
    assert_eq!(
        engine.viewport().scroll_y,
        SubPx(129 * u64::from(SUBPX_PER_PX))
    );

    // Also test materialized sorted view without passing source.
    engine.set_sort(SortSpec {
        keys: vec![SortKeySpec {
            field: FieldId(0),
            direction: SortDirection::Ascending,
            ..SortKeySpec::default()
        }],
    });
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.set_default_row_height(28 * SUBPX_PER_PX), Ok(true));
    assert_eq!(engine.row_axis().height_at(0), Some(28 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(1), Some(24 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(2), Some(40 * SUBPX_PER_PX));

    // TableView mirrors the new mutators cleanly.
    let mut table_view =
        TableView::new(vec![fixed_col(1, 0, 80, PinZone::Left)], 24 * SUBPX_PER_PX)
            .unwrap()
            .with_pin_demotion_policy(PinDemotionPolicy::Never)
            .unwrap();
    table_view.prepare(&source).unwrap();
    assert_eq!(
        table_view.set_default_row_height(32 * SUBPX_PER_PX),
        Ok(true)
    );
    assert_eq!(table_view.default_row_height_subpx(), 32 * SUBPX_PER_PX);
    assert_eq!(
        table_view.row_axis().total_extent(),
        SubPx(320 * u64::from(SUBPX_PER_PX))
    );
}

#[test]
fn facets_support_first_seen_order_and_stateless_computation() {
    let source = VecSource::flat(
        1,
        vec![
            (1, vec![OwnedValue::Text("z".into()), OwnedValue::Int(10)]),
            (2, vec![OwnedValue::Null, OwnedValue::Int(20)]),
            (3, vec![OwnedValue::Text("a".into()), OwnedValue::Int(30)]),
            (4, vec![OwnedValue::Text("z".into()), OwnedValue::Int(40)]),
        ],
    );

    // Stateless compute_column_facets works before prepare and excludes self-column filter.
    let self_and_other = FilterExpr::And(vec![
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::Equals(TypedValueKey::Text("a".into())),
        },
        FilterExpr::Predicate {
            field: FieldId(1),
            op: FilterOp::NotNull,
        },
    ]);
    let first_seen = compute_column_facets(
        &source,
        FieldId(0),
        Some(&self_and_other),
        FacetOrder::FirstSeen,
    )
    .unwrap();
    assert_eq!(
        first_seen
            .unique_counts
            .iter()
            .map(|(_, v, c)| (v.clone(), *c))
            .collect::<Vec<_>>(),
        vec![
            (OwnedValue::Text("z".into()), 2),
            (OwnedValue::Null, 1),
            (OwnedValue::Text("a".into()), 1),
        ]
    );

    // Unsupported custom filter is rejected cleanly.
    assert_eq!(
        compute_column_facets(
            &source,
            FieldId(0),
            Some(&FilterExpr::Custom {
                id: CustomFilterId(7),
                field: None,
            }),
            FacetOrder::FirstSeen,
        ),
        Err(PlanError::UnsupportedFilter(CustomFilterId(7)))
    );

    // GridEngine::column_facets defaults to ByValue while column_facets_with_order supports FirstSeen.
    let mut engine = GridEngine::new(
        vec![fixed_col(1, 0, 80, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap();
    let mut effects = EffectQueue::new(16);
    engine.prepare(&source, &mut effects).unwrap();
    let by_value = engine.column_facets(&source, FieldId(0)).unwrap();
    assert_eq!(
        by_value
            .unique_counts
            .iter()
            .map(|(_, v, c)| (v.clone(), *c))
            .collect::<Vec<_>>(),
        vec![
            (OwnedValue::Text("a".into()), 1),
            (OwnedValue::Text("z".into()), 2),
            (OwnedValue::Null, 1),
        ]
    );
    let engine_first_seen = engine
        .column_facets_with_order(&source, FieldId(0), FacetOrder::FirstSeen)
        .unwrap();
    assert_eq!(engine_first_seen, first_seen);
}

struct IncompleteTree(VecSource);

impl TreeTopologySource for IncompleteTree {
    fn topology_revision(&self) -> u64 {
        1
    }
    fn occurrence_count(&self) -> Count {
        Count::Exact(1)
    }
    fn is_complete(&self) -> bool {
        false
    }
    fn occurrence_at(&self, ordinal: u32) -> Read<TreeNodeMeta> {
        self.0.occurrence_at(ordinal)
    }
    fn root_count(&self) -> Count {
        self.0.root_count()
    }
    fn root_at(&self, ordinal: u64) -> Read<TreeNodeMeta> {
        self.0.root_at(ordinal)
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        self.0.child_count(parent)
    }
    fn child_at(&self, parent: OccurrenceId, ordinal: u64) -> Read<TreeNodeMeta> {
        self.0.child_at(parent, ordinal)
    }
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        self.0.node(occurrence)
    }
}

impl DataSource for IncompleteTree {
    fn source_id(&self) -> SourceId {
        self.0.source_id()
    }
    fn revision(&self) -> u64 {
        self.0.revision()
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.0.capabilities()
    }
    fn count(&self) -> Count {
        self.0.count()
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        self.0.row_at(ordinal)
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.0.record_version(row)
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.0.cell(row, field)
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        Some(self)
    }
}

#[test]
fn audit_regressions_edit_fence_deferred_identity_reconcile_and_policy_builder() {
    use gridloom_core::{KeyCode, TreeExpansionState};

    // P1: set_columns rejects incompatible active EditSession (field rebind / removal / hide)
    // while allowing compatible schema updates.
    let mut source = VecSource::flat(
        1,
        (1..=10)
            .map(|i| {
                (
                    i,
                    vec![OwnedValue::Int(i as i64), OwnedValue::Int(i as i64 * 10)],
                )
            })
            .collect(),
    );
    source.caps.revisioned_write = true;
    let mut effects = EffectQueue::new(16);
    let mut engine = GridEngine::new(
        vec![
            fixed_col(1, 0, 80, PinZone::Center),
            fixed_col(2, 1, 80, PinZone::Center),
        ],
        24 * SUBPX_PER_PX,
    )
    .unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 200 * SUBPX_PER_PX,
            height_subpx: 120 * SUBPX_PER_PX,
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            ..Viewport::default()
        })
        .unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    engine
        .set_focus_with_source(
            &source,
            FocusTarget::Cell {
                key: gridloom_core::DisplayKey::Data(OccurrenceId(1)),
                col: ColId(1),
            },
        )
        .unwrap();
    effects.clear();
    let focus_hint = engine.focus_hit_hint(&source).unwrap();
    engine
        .reduce(
            Input::KeyDown {
                key: KeyCode::F2,
                modifiers: Modifiers::NONE,
                ime_composing: false,
            },
            focus_hint,
            &mut effects,
        )
        .unwrap();
    assert!(engine.interaction().edit.is_some());

    // Rebinding ColId(1) from FieldId(0) to FieldId(1) during active edit fails atomically!
    assert_eq!(
        engine.set_columns(vec![fixed_col(1, 1, 80, PinZone::Center)]),
        Err(GridError::ActiveEditConflict)
    );
    assert_eq!(engine.columns().len(), 2);
    // Keeping ColId(1) visible, editable, and bound to FieldId(0) succeeds cleanly!
    engine
        .set_columns(vec![fixed_col(1, 0, 110, PinZone::Center)])
        .unwrap();
    assert_eq!(
        engine.solved_columns().cols[0].width_subpx,
        110 * SUBPX_PER_PX
    );

    // P2-1/2/3: IdentityFlat unleased set_default_row_height preserves pre-change anchor,
    // does NOT dirty analytics_view or clear visual selection, and reconciles on same-height
    // _with_source call!
    let mut engine = GridEngine::new(
        vec![fixed_col(1, 0, 100, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 200 * SUBPX_PER_PX,
            height_subpx: 120 * SUBPX_PER_PX, // header=20px, body=100px
            header_row_height_subpx: 20 * SUBPX_PER_PX,
            ..Viewport::default()
        })
        .unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    for id in 1..=8 {
        engine
            .set_row_height_override_with_source(&source, OccurrenceId(id), 24 * SUBPX_PER_PX)
            .unwrap();
    }
    assert!(engine.begin_selection_range(0, 0, false));
    engine.scroll_to(
        SubPx::ZERO,
        SubPx(100 * u64::from(SUBPX_PER_PX)),
        AnchorMode::Anchor,
    );
    // Unleased height change shrinks temp axis to 100px (clamping scroll_y to 0),
    // but analytics stays clean and pending anchor is retained!
    assert_eq!(engine.set_default_row_height(10 * SUBPX_PER_PX), Ok(true));
    assert!(engine.column_facets(&source, FieldId(0)).is_ok());
    // Follow-up _with_source at the SAME height reconciles overrides & restores exact anchor (100px)!
    assert_eq!(
        engine.set_default_row_height_with_source(&source, 10 * SUBPX_PER_PX),
        Ok(true)
    );
    assert_eq!(engine.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));
    assert_eq!(engine.row_axis().height_at(8), Some(10 * SUBPX_PER_PX));
    assert_eq!(
        engine.viewport().scroll_y,
        SubPx(100 * u64::from(SUBPX_PER_PX))
    );
    // Visual selection survived intact!
    let view_epoch_before = engine.epochs().view_epoch;
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.epochs().view_epoch, view_epoch_before);
    assert!(engine.interaction().selection.ranges.current.is_some());

    // P2-4: TreeExpansionState::with_filter_expand_policy clears ephemeral filter scope identically to setter.
    let mut exp = TreeExpansionState::new(ExpandDepth::None);
    exp.sync_filter(Some(FilterId(1)));
    exp.collapse_all(&[OccurrenceId(1)]);
    exp = exp.with_filter_expand_policy(FilterExpandPolicy::PreserveExpansion);
    exp.set_expanded(OccurrenceId(1), true);
    exp = exp.with_filter_expand_policy(FilterExpandPolicy::AutoExpandAncestors);
    assert!(exp.is_expanded(OccurrenceId(1), 0, false, true));

    // P2-5: compute_column_facets rejects incomplete tree topology consistently with GridEngine.
    let partial_tree = IncompleteTree(VecSource::tree(
        9,
        vec![(1, vec![OwnedValue::Int(1)])],
        vec![tree_node(1, None, 0, false)],
    ));
    assert_eq!(
        compute_column_facets(&partial_tree, FieldId(0), None, FacetOrder::FirstSeen),
        Err(PlanError::IncompleteData)
    );

    // P2-7: Deeply nested ColumnGroup drops iteratively without stack overflow.
    let mut deep = ColumnGroup {
        id: HeaderId(0),
        children: vec![ColumnGroupChild::Leaf(ColId(1))],
    };
    for i in 1..20_000_u32 {
        deep = ColumnGroup {
            id: HeaderId(i),
            children: vec![ColumnGroupChild::Group(deep)],
        };
    }
    drop(deep);
}

#[test]
fn filtered_tree_has_kept_children_identity_retirement_and_source_order_footer_ties() {
    use gridloom_core::{Aggregation, MeasureTarget, MeasurementKey};

    // 1. Filtered parent matching directly with zero matching children has has_kept_children == false.
    let tree = VecSource::tree(
        1,
        vec![
            (1, vec![OwnedValue::Text("parent-match".into())]),
            (2, vec![OwnedValue::Text("child-miss".into())]),
        ],
        vec![tree_node(1, None, 0, true), tree_node(2, Some(1), 0, false)],
    );
    let mut effects = EffectQueue::new(16);
    let mut engine = GridEngine::new(
        vec![fixed_col(1, 0, 100, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap()
    .with_filter_expand_policy(FilterExpandPolicy::PreserveExpansion);
    engine.set_expanded(OccurrenceId(1), true);
    engine.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::Contains("parent".into()),
        },
    )));
    let view = engine.prepare(&tree, &mut effects).unwrap();
    assert_eq!(view.tree_nodes().len(), 1);
    assert!(view.tree_nodes()[0].has_children());
    assert!(!view.tree_nodes()[0].has_kept_children());

    // 2. Identity retirement clears tree expansion overrides and frees measurement slots cleanly.
    assert!(engine.clear_tree_expansion_override(OccurrenceId(1)));
    assert!(!engine.clear_tree_expansion_override(OccurrenceId(1)));
    engine.set_filter(None);
    let view = engine.prepare(&tree, &mut effects).unwrap();
    assert!(!view.tree_nodes()[0].expanded);

    let key = MeasurementKey {
        source: SourceId(1),
        target: MeasureTarget::Data(OccurrenceId(1)),
        content_rev: 1,
        width_sig: 1,
        indent_level: 0,
        font_rev: 0,
        wrap_mode: 0,
        scale_rev: 0,
        request_gen: 1,
    };
    engine.set_max_measured_entries(Some(1));
    assert!(engine.register_measurement_key(key));
    assert!(
        engine
            .record_row_measurement_with_source(&tree, key, 48 * SUBPX_PER_PX, true)
            .unwrap()
            .is_some()
    );
    assert_eq!(engine.row_axis().height_at(0), Some(48 * SUBPX_PER_PX));
    engine
        .clear_row_measurement_with_source(&tree, OccurrenceId(1))
        .unwrap();
    assert_eq!(engine.row_axis().height_at(0), Some(24 * SUBPX_PER_PX));
    // Slot was freed, so registering a different target succeeds under cap = 1!
    let key2 = MeasurementKey {
        target: MeasureTarget::Data(OccurrenceId(2)),
        ..key
    };
    assert!(engine.register_measurement_key(key2));

    // 3. Materialized footer_aggregates preserves source order for equal numeric values
    // (row 20 with UInt(1) precedes row 10 with Int(1) in source order!).
    let tie_source = VecSource::flat(
        2,
        vec![
            (20, vec![OwnedValue::UInt(1)]),
            (10, vec![OwnedValue::Int(1)]),
        ],
    );
    let mut flat = GridEngine::new(
        vec![fixed_col(1, 0, 100, PinZone::Center)],
        24 * SUBPX_PER_PX,
    )
    .unwrap();
    flat.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::NotNull,
        },
    )));
    flat.prepare(&tie_source, &mut effects).unwrap();
    let agg = flat
        .footer_aggregates(&tie_source, &[(FieldId(0), Aggregation::Min)])
        .unwrap();
    assert_eq!(agg, vec![OwnedValue::UInt(1)]);
}
