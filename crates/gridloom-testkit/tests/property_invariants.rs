//! Property-based invariant suite for `gridloom`.
//!
//! Uses a lightweight local default of 40 cases per property and honors `PROPTEST_CASES`
//! when set in CI/nightly runs.

use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

use proptest::prelude::*;

use gridloom::OwnedTableSource;
use gridloom_core::{
    AnchorMode, CellPatch, CellValue, ColId, ColumnDef, ColumnFlags, CompactSelection, DataSource,
    DisplayKey, Effect, EffectQueue, ExpandDepth, FieldId, FilterExpr, FilterId, FilterOp,
    FrameBuffers, FrameToken, GridEngine, GroupId, GroupValue, HistoryBudget, HistoryOwner,
    HitHint, Input, InteractionState, KeyCode, MissingOrder, Modifiers, NullOrder, NumericBound,
    OccurrenceId, OwnedValue, ParentMatchPolicy, PinZone, PointerButton, PointerId,
    ProjectionInput, Read, RecordVersion, ReduceContext, RowAxis, RowId, SUBPX_PER_PX, ScaleQ16,
    ScrollAnchorState, SortDirection, SortKeySpec, SourceId, SubPx, TextCollation,
    TreeExpansionState, TreeIndex, TreeNodeMeta, TreeTopologySource, TypedValueKey, ViewRank,
    Viewport, WidthPolicy, WriteOutcome, WriteTarget, cmp_numeric, compare_read_cells,
    compile_headers, flatten_tree, hit_test, project_into, reconcile_scroll_anchor,
    solve_column_widths,
};
use gridloom_testkit::oracle::{
    DPI_SCALES, LinearAxisOracle, assert_watertight_snapshot, pixel_hit_oracle,
};
use gridloom_testkit::{sample_header_groups, standard_pinned_columns};

fn config() -> ProptestConfig {
    if std::env::var_os("PROPTEST_CASES").is_some() {
        ProptestConfig::default()
    } else {
        ProptestConfig {
            cases: 40,
            ..ProptestConfig::default()
        }
    }
}

#[derive(Clone, Debug)]
struct SimpleTopo(Vec<TreeNodeMeta>);

impl TreeTopologySource for SimpleTopo {
    fn topology_revision(&self) -> u64 {
        1
    }

    fn occurrence_count(&self) -> gridloom_core::Count {
        gridloom_core::Count::Exact(self.0.len() as u64)
    }

    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.0
            .get(slot as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn root_count(&self) -> gridloom_core::Count {
        gridloom_core::Count::Exact(self.0.iter().filter(|n| n.parent.is_none()).count() as u64)
    }

    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        self.0
            .iter()
            .filter(|n| n.parent.is_none())
            .nth(index as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn child_count(&self, parent: OccurrenceId) -> gridloom_core::Count {
        gridloom_core::Count::Exact(
            self.0.iter().filter(|n| n.parent == Some(parent)).count() as u64
        )
    }

    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        self.0
            .iter()
            .filter(|n| n.parent == Some(parent))
            .nth(index as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        self.0
            .iter()
            .find(|n| n.occurrence == occurrence)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }
}

fn arb_owned_value() -> impl Strategy<Value = Read<OwnedValue>> {
    prop_oneof![
        Just(Read::Missing),
        (0_u16..4).prop_map(Read::Failed),
        Just(Read::Value(OwnedValue::Null)),
        any::<bool>().prop_map(|b| Read::Value(OwnedValue::Bool(b))),
        (-100_i64..=100).prop_map(|n| Read::Value(OwnedValue::Int(n))),
        any::<u64>().prop_map(|n| Read::Value(OwnedValue::UInt(n))),
        prop_oneof![
            Just(-0.0_f64),
            Just(0.0_f64),
            Just(f64::NAN),
            Just(-f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            (-50.0_f64..=50.0_f64),
        ]
        .prop_map(|f| Read::Value(OwnedValue::Float(f))),
        prop_oneof![Just("a"), Just("A"), Just("b"), Just("B"), Just("aa")]
            .prop_map(|s| Read::Value(OwnedValue::Text(Box::from(s)))),
        (0_u64..8).prop_map(|c| Read::Value(OwnedValue::Custom(c))),
    ]
}

fn as_read_cell(v: &Read<OwnedValue>) -> Read<CellValue<'_>> {
    match v {
        Read::Value(inner) => Read::Value(inner.as_cell_value()),
        Read::Missing => Read::Missing,
        Read::Failed(code) => Read::Failed(*code),
    }
}

fn arb_number() -> impl Strategy<Value = CellValue<'static>> {
    let two_53 = 1_i64 << 53;
    prop_oneof![
        any::<i64>().prop_map(CellValue::Int),
        any::<u64>().prop_map(CellValue::UInt),
        any::<u64>().prop_map(|bits| CellValue::Float(f64::from_bits(bits))),
        prop::sample::select(vec![
            CellValue::Int(i64::MIN),
            CellValue::Int(i64::MAX),
            CellValue::UInt(u64::MAX),
            CellValue::Int(-two_53 - 1),
            CellValue::UInt(two_53 as u64 + 1),
            CellValue::Int(0),
            CellValue::UInt(0),
            CellValue::Float(-0.0),
            CellValue::Float(0.0),
            CellValue::Float(f64::INFINITY),
            CellValue::Float(f64::NEG_INFINITY),
            CellValue::Float(f64::NAN),
            CellValue::Float(f64::from_bits(0xfff8_0000_0000_0001)),
        ]),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn prop_exact_numeric_order_and_group_keys_agree(a in arb_number(), b in arb_number(), c in arb_number()) {
        let [na, nb, nc] = [a, b, c].map(|value| NumericBound::from_cell(value).unwrap());
        let ab = cmp_numeric(na, nb);
        let bc = cmp_numeric(nb, nc);
        let ac = cmp_numeric(na, nc);
        prop_assert!(cmp_numeric(na, na).is_eq());
        prop_assert_eq!(ab, cmp_numeric(nb, na).reverse());
        if !ab.is_gt() && !bc.is_gt() {
            prop_assert!(!ac.is_gt());
            prop_assert_eq!(ac.is_eq(), ab.is_eq() && bc.is_eq());
        }
        let (ga, gb) = (GroupValue::from_cell(a), GroupValue::from_cell(b));
        prop_assert_eq!(ga.cmp(&gb), ab);
        prop_assert_eq!(ga == gb, ab.is_eq());
        let hasher = BuildHasherDefault::<DefaultHasher>::default();
        if ab.is_eq() {
            prop_assert_eq!(hasher.hash_one(&ga), hasher.hash_one(&gb));
            prop_assert_eq!(hasher.hash_one(na), hasher.hash_one(nb));
        }
        let key = TypedValueKey::from_cell(a);
        let round_trip = TypedValueKey::from_cell(key.as_cell_value());
        prop_assert_eq!(hasher.hash_one(&key), hasher.hash_one(&round_trip));
        prop_assert_eq!(key, round_trip);
    }

    /// Invariant 1: RowAxis prefix, locate, min_height, and batch height mutations match LinearAxisOracle.
    #[test]
    fn prop_row_axis_matches_linear_oracle_across_updates(
        heights in prop::collection::vec(1_u32..(128 * SUBPX_PER_PX), 1..600),
        updates in prop::collection::vec((0_usize..600, 1_u32..(128 * SUBPX_PER_PX)), 0..40),
    ) {
        let mut axis = RowAxis::chunked_from_heights(&heights).unwrap();
        let mut oracle = LinearAxisOracle::new(heights);
        oracle.assert_matches(&axis);

        let len = oracle.len() as usize;
        let valid_updates: Vec<(u64, u32)> = updates
            .into_iter()
            .map(|(idx, h)| ((idx % len) as u64, h))
            .collect();
        let expected_delta: i128 = valid_updates
            .iter()
            .map(|&(i, h)| oracle.set_height(i, h))
            .sum();
        let actual_delta = axis.batch_set_heights(&valid_updates).unwrap();
        prop_assert_eq!(actual_delta, expected_delta);
        oracle.assert_matches(&axis);
    }

    #[test]
    fn prop_sparse_axis_matches_linear_oracle_after_each_batch(
        len in 2_usize..300,
        default_height in 1_u32..128,
        batches in prop::collection::vec(
            prop::collection::vec((0_usize..300, prop::option::of(1_u32..128)), 1..24),
            1..6,
        ),
    ) {
        let mut axis = RowAxis::fixed(len as u64, default_height).unwrap();
        let mut oracle = LinearAxisOracle::new(vec![default_height; len]);
        for batch in batches {
            let updates: Vec<_> = batch.into_iter()
                .map(|(rank, height)| ((rank % len) as u64, height.unwrap_or(default_height)))
                .collect();
            let delta: i128 = updates.iter().map(|&(rank, height)| oracle.set_height(rank, height)).sum();
            prop_assert_eq!(axis.batch_set_heights(&updates).unwrap(), delta);
            oracle.assert_matches(&axis);
        }
    }

    /// Invariant 2: Watertight DPI snapping + exhaustive EVERY-PIXEL hit_test oracle parity
    /// including multi-level headers, resize handles, sticky groups, and pinned resident rows (P2-16).
    #[test]
    fn prop_watertight_projection_and_hit_test_match_pixel_oracle_every_pixel(
        row_heights in prop::collection::vec((8 * SUBPX_PER_PX)..(24 * SUBPX_PER_PX), 6..16),
        scroll_x_px in 0_u32..180,
        scroll_y_px in 0_u32..180,
        scale_idx in 0_usize..5,
        vp_w_px in 120_u32..200,
        vp_h_px in 90_u32..150,
    ) {
        let axis = RowAxis::chunked_from_heights(&row_heights).unwrap();
        let cols = standard_pinned_columns(3);
        let groups = sample_header_groups(3);
        let solved = solve_column_widths(&cols, u64::from(vp_w_px * SUBPX_PER_PX), 48 * u64::from(SUBPX_PER_PX), &[]).unwrap();
        let leaves: Vec<_> = solved.cols.iter().map(|c| (c.col_id, c.effective_pin)).collect();
        let headers = compile_headers(&leaves, &groups).unwrap();
        let group_spans = gridloom_core::GroupSpanIndex::new(vec![vec![gridloom_core::GroupSpan {
            id: GroupId(1), depth: 0, start_rank: ViewRank(0), end_rank: ViewRank(4),
        }]]).unwrap();
        let viewport = Viewport {
            width_subpx: vp_w_px * SUBPX_PER_PX,
            height_subpx: vp_h_px * SUBPX_PER_PX,
            header_row_height_subpx: 16 * SUBPX_PER_PX,
            direction: gridloom_core::LayoutDirection::Ltr,
            scroll_x: SubPx::from_px(scroll_x_px),
            scroll_y: SubPx::from_px(scroll_y_px),
            scale: ScaleQ16::try_from_f32(DPI_SCALES[scale_idx]).unwrap(),
            overscan_rows: 1,
            overscan_cols: 1,
            max_sticky_depth: 1,
        };
        let input = ProjectionInput {
            token: FrameToken {
                instance_id: 0,
                source: SourceId(1),
                data_rev: 1,
                order_rev: None,
                membership_rev: None,
                topology_rev: 0,
                semantic_rev: 0,
                query_epoch: 1,
                paging_epoch: 1,
                view_epoch: 1,
                layout_epoch: 1,
                frame_id: 1,
            },
            rows: &axis,
            columns: &solved,
            headers: Some(&headers),
            viewport,
            vertical_layout: gridloom_core::VerticalLayout::new(viewport.height_subpx,
                u64::from(headers.depth) * u64::from(viewport.header_row_height_subpx), 0, 0),
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            interaction_residents: &[],
            pinned_resident_ranks: &[ViewRank(0), ViewRank(axis.len() - 1)],
            group_spans: Some(&group_spans),
            resize_handle_half_width_subpx: 3 * SUBPX_PER_PX,
        };
        let req = gridloom_core::compute_frame_requirements(&input, 0).unwrap();
        let mut buffers = FrameBuffers::with_requirements(req);
        let snap = project_into(&input, &mut buffers).unwrap();
        assert_watertight_snapshot(&snap);

        let max_x = viewport.scale.snap_subpx_to_device_px(i64::from(viewport.width_subpx));
        let max_y = viewport.scale.snap_subpx_to_device_px(i64::from(viewport.height_subpx));
        // Exhaustive EVERY-PIXEL verification across the compact viewport + outside borders!
        for py in -1..=max_y + 1 {
            for px in -1..=max_x + 1 {
                prop_assert_eq!(hit_test(&snap, px, py), pixel_hit_oracle(&snap, px, py));
            }
        }
    }

    /// Invariant 3: Scroll anchoring keeps the anchored row's viewport coordinate fixed when heights above change.
    #[test]
    fn prop_scroll_anchor_invariance_under_height_bursts_above(
        mut heights in prop::collection::vec((16 * SUBPX_PER_PX)..(48 * SUBPX_PER_PX), 25..60),
        anchor_rank in 10_usize..20,
        new_above_height in (16 * SUBPX_PER_PX)..(96 * SUBPX_PER_PX),
    ) {
        let mut axis = RowAxis::chunked_from_heights(&heights).unwrap();
        let vp_body = u64::from(180 * SUBPX_PER_PX);
        let old_start = axis.prefix(anchor_rank as u64).unwrap().0;
        let intra = u64::from(heights[anchor_rank] / 3);
        let max_scroll = axis.total_extent().0.saturating_sub(vp_body);
        prop_assume!(old_start + intra <= max_scroll);
        let initial_scroll = SubPx(old_start + intra);
        let state = ScrollAnchorState {
            key: DisplayKey::Data(OccurrenceId(anchor_rank as u64 + 1)),
            sticky_ref_subpx: 0,
            intra_offset_subpx: intra,
        };

        for h in &mut heights[..anchor_rank] {
            *h = new_above_height;
        }
        let updates: Vec<(u64, u32)> = (0..anchor_rank).map(|i| (i as u64, new_above_height)).collect();
        axis.batch_set_heights(&updates).unwrap();

        let reconciled = reconcile_scroll_anchor(
            &axis,
            vp_body,
            initial_scroll,
            AnchorMode::Anchor,
            Some((anchor_rank as u64, state)),
            0,
        );
        let new_max = axis.total_extent().0.saturating_sub(vp_body);
        let expected_y = (axis.prefix(anchor_rank as u64).unwrap().0 + intra).min(new_max);
        prop_assert_eq!(reconciled.0, expected_y);
    }

    /// Invariant 4: TreeGrid filter closure preserves every visible node's ancestor chain & is fully reversible.
    #[test]
    fn prop_tree_filter_prefix_closure_and_reversibility(
        parent_choices in prop::collection::vec(0_usize..100, 1..40),
        match_flags in prop::collection::vec(any::<bool>(), 40),
        base_toggles in prop::collection::vec((0_usize..40, any::<bool>()), 0..10),
    ) {
        let n = parent_choices.len();
        let mut nodes = Vec::with_capacity(n);
        for (i, &choice) in parent_choices.iter().enumerate() {
            let parent = if i == 0 || choice % 4 == 0 {
                None
            } else {
                Some(OccurrenceId((choice % i) as u64 + 1))
            };
            nodes.push(TreeNodeMeta {
                occurrence: OccurrenceId(i as u64 + 1),
                row: RowId(i as u64 + 1),
                parent,
                sibling_rank: i as u32,
                has_children: false,
                child_coverage: gridloom_core::SubtreeCoverage::Complete,
            });
        }
        let index = TreeIndex::from_topology(&SimpleTopo(nodes)).unwrap();
        let mut exp = TreeExpansionState::new(ExpandDepth::Levels(1));
        for (idx, expanded) in base_toggles {
            exp.set_expanded(OccurrenceId((idx % n) as u64 + 1), expanded);
        }
        let before = flatten_tree(&index, &exp, None, ParentMatchPolicy::PathOnly, None);

        exp.sync_filter(Some(FilterId(7)));
        let matched: Vec<gridloom_core::TriMatch> = (0..index.len())
            .map(|slot| {
                if match_flags[slot % match_flags.len()] {
                    gridloom_core::TriMatch::True
                } else {
                    gridloom_core::TriMatch::False
                }
            })
            .collect();
        let filtered = flatten_tree(&index, &exp, Some(&matched), ParentMatchPolicy::PathOnly, None);
        let mut seen = std::collections::BTreeSet::new();
        for node in &filtered {
            if let Some(parent) = node.parent {
                prop_assert!(seen.contains(&parent), "missing ancestor {parent:?} for {:?}", node.occurrence);
            }
            seen.insert(node.occurrence);
        }
        if let Some(first) = filtered.first() {
            exp.set_expanded(first.occurrence, false);
        }
        exp.sync_filter(None);
        let after = flatten_tree(&index, &exp, None, ParentMatchPolicy::PathOnly, None);
        prop_assert_eq!(before, after);
    }

    /// Invariant 5: CompactSelection stays canonical and matches a boolean bitset oracle.
    #[test]
    fn prop_compact_selection_is_canonical(
        ops in prop::collection::vec((0_u8..3, 0_u64..64, 0_u64..64), 1..60),
    ) {
        let mut sel = CompactSelection::new();
        let mut oracle = [false; 64];
        for (kind, a, b) in ops {
            let (s, e) = if a <= b { (a, b) } else { (b, a) };
            match kind {
                0 => {
                    sel.add_range(s, e);
                    for slot in &mut oracle[s as usize..e as usize] {
                        *slot = true;
                    }
                }
                1 => {
                    sel.remove_range(s, e);
                    for slot in &mut oracle[s as usize..e as usize] {
                        *slot = false;
                    }
                }
                _ => {
                    sel.toggle(s);
                    oracle[s as usize] = !oracle[s as usize];
                }
            }
            prop_assert!(sel.ranges().iter().all(|&(lo, hi)| lo < hi));
            prop_assert!(sel.ranges().windows(2).all(|w| w[0].1 < w[1].0));
            for (idx, &flag) in oracle.iter().enumerate() {
                prop_assert_eq!(sel.contains(idx as u64), flag);
            }
        }
    }

    /// Invariant 6: Sort keys define a strict weak order across all cell variants.
    #[test]
    fn prop_sort_order_is_strict_weak_order(
        a in arb_owned_value(),
        b in arb_owned_value(),
        c in arb_owned_value(),
        desc in any::<bool>(),
        nulls_first in any::<bool>(),
        missing_first in any::<bool>(),
        ci in any::<bool>(),
    ) {
        let spec = SortKeySpec {
            field: FieldId(0),
            direction: if desc { SortDirection::Descending } else { SortDirection::Ascending },
            nulls: if nulls_first { NullOrder::First } else { NullOrder::Last },
            missing: if missing_first { MissingOrder::First } else { MissingOrder::Last },
            collation: if ci { TextCollation::AsciiCaseInsensitive } else { TextCollation::Binary },
            compare_id: 0,
        };
        let ca = as_read_cell(&a);
        let cb = as_read_cell(&b);
        let cc = as_read_cell(&c);

        prop_assert_eq!(compare_read_cells(ca, ca, &spec), core::cmp::Ordering::Equal);
        let ab = compare_read_cells(ca, cb, &spec);
        let ba = compare_read_cells(cb, ca, &spec);
        prop_assert_eq!(ab, ba.reverse());
        let bc = compare_read_cells(cb, cc, &spec);
        let ac = compare_read_cells(ca, cc, &spec);
        if ab != core::cmp::Ordering::Greater && bc != core::cmp::Ordering::Greater {
            prop_assert_ne!(ac, core::cmp::Ordering::Greater);
        }
        if ab == core::cmp::Ordering::Equal && bc == core::cmp::Ordering::Equal {
            prop_assert_eq!(ac, core::cmp::Ordering::Equal);
        }
    }

    /// Invariant 7: Strong atomicity of InteractionState::reduce on CapacityError (zero state/queue mutation).
    #[test]
    fn prop_reduce_strong_atomicity_on_capacity_error(
        x_px in 0_i64..600,
        click_count in 1_u8..3,
    ) {
        let mut state = InteractionState::default();
        let snapshot = state.clone();
        let token = FrameToken {
            instance_id: 0,
            source: SourceId(1),
            data_rev: 1,
            order_rev: None,
            membership_rev: None,
            topology_rev: 0,
            semantic_rev: 0,
            query_epoch: 1,
            paging_epoch: 1,
            view_epoch: 1,
            layout_epoch: 1,
            frame_id: 1,
        };
        let ctx = ReduceContext {
            token,
            col_order_epoch: 1,
            row_count: 20,
            col_count: 5,
            center_x0_subpx: 50 * i64::from(SUBPX_PER_PX),
            center_x1_subpx: 400 * i64::from(SUBPX_PER_PX),
            can_write_history: true,
            hit: HitHint::Cell {
                band: gridloom_core::VerticalBand::Body,
                token,
                rank: ViewRank(1),
                key: DisplayKey::Data(OccurrenceId(2)),
                row: Some(RowId(2)),
                version: Some(RecordVersion(1)),
                visual_col: 1,
                col_id: ColId(2),
                field: FieldId(1),
                editable: true,
            },
            ..ReduceContext::default()
        };
        let mut zero_queue = EffectQueue::new(0);
        let res = state.reduce(
            Input::PointerDown {
                pointer: PointerId(1),
                x_subpx: x_px * i64::from(SUBPX_PER_PX),
                y_subpx: 40 * i64::from(SUBPX_PER_PX),
                button: PointerButton::Primary,
                click_count,
                modifiers: Modifiers::NONE,
            },
            &ctx,
            &mut zero_queue,
        );
        prop_assert!(res.is_err());
        prop_assert_eq!(state, snapshot);
        prop_assert_eq!(zero_queue.as_slice(), &[]);
    }

    /// Invariant 8: Multi-field cross-column Undo/Redo isomorphism + external write OCC firewall (P0-01/P1-01/P2-17).
    #[test]
    fn prop_multi_field_undo_redo_and_external_write_conflict_firewall(
        edits in prop::collection::vec((0_u32..2, -500_i64..500_i64), 2..6),
        external_val in 1000_i64..2000_i64,
    ) {
        let mut table = OwnedTableSource::new(SourceId(5), 2);
        let deleted = table.insert_row(vec![OwnedValue::Int(0), OwnedValue::Int(0)]);
        let live = table.insert_row(vec![OwnedValue::Int(10), OwnedValue::Int(20)]);
        prop_assert!(table.remove_row(deleted));
        let fresh = table.insert_row(vec![OwnedValue::Int(30), OwnedValue::Int(40)]);
        prop_assert_ne!(deleted, fresh);

        let cols = vec![
            ColumnDef {
                id: ColId(1),
                field: FieldId(0),
                width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 400 * SUBPX_PER_PX,
                pin: PinZone::Center,
                visible: true,
                pin_priority: 0,
                flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: Some(1),
            },
            ColumnDef {
                id: ColId(2),
                field: FieldId(1),
                width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 400 * SUBPX_PER_PX,
                pin: PinZone::Center,
                visible: true,
                pin_priority: 0,
                flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: Some(1),
            },
        ];
        let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX)
            .unwrap()
            .with_history_owner(HistoryOwner::Grid(HistoryBudget::default()));
        let mut effects = EffectQueue::new(32);
        engine.prepare(&table, &mut effects).unwrap();
        effects.clear();

        // Phase A: continuous cross-field edits submitted through submit_paste_write + WriteReply!
        let mut states = vec![[10_i64, 20_i64]];
        for &(field_idx, next_val) in &edits {
            let mut next_state = *states.last().unwrap();
            let before = OwnedValue::Int(next_state[field_idx as usize]);
            next_state[field_idx as usize] = next_val;
            let cur_ver = table.row_version(live).unwrap();
            let patch = CellPatch {
                target: WriteTarget {
                    source: SourceId(5),
                    row: live,
                    field: FieldId(field_idx),
                    expected_version: cur_ver,
                },
                before,
                after: OwnedValue::Int(next_val),
            };
            effects.clear();
            let tx_id = engine
                .submit_paste_write(vec![patch], true, &mut effects)
                .unwrap();
            let patches = engine.interaction().in_flight.get(tx_id).unwrap().patches.clone();
            let outcome = table.apply_patches(&patches, true);
            let committed = matches!(outcome, WriteOutcome::Committed { .. });
            prop_assert!(committed, "expected committed write, got {:?}", outcome);
            effects.clear();
            engine
                .reduce(Input::WriteReply { tx_id, outcome }, HitHint::Empty, &mut effects)
                .unwrap();
            states.push(next_state);
        }

        // Undo ALL cross-field edits cleanly back to [10, 20], then Redo all the way forward!
        for expected in states[..states.len() - 1].iter().rev() {
            effects.clear();
            engine
                .reduce(
                    Input::KeyDown {
                        key: KeyCode::Undo,
                        modifiers: Modifiers::CTRL,
                        ime_composing: false,
                    },
                    HitHint::Empty,
                    &mut effects,
                )
                .unwrap();
            let tx_id = effects
                .as_slice()
                .iter()
                .find_map(|e| match *e {
                    Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                    _ => None,
                })
                .unwrap();
            let patches = engine.interaction().in_flight.get(tx_id).unwrap().patches.clone();
            let outcome = table.apply_patches(&patches, true);
            let committed = matches!(outcome, WriteOutcome::Committed { .. });
            prop_assert!(committed, "cross-field undo must succeed, got {:?}", outcome);
            effects.clear();
            engine
                .reduce(Input::WriteReply { tx_id, outcome }, HitHint::Empty, &mut effects)
                .unwrap();
            prop_assert_eq!(table.cell(live, FieldId(0)), Read::Value(CellValue::Int(expected[0])));
            prop_assert_eq!(table.cell(live, FieldId(1)), Read::Value(CellValue::Int(expected[1])));
        }
        for expected in &states[1..] {
            effects.clear();
            engine
                .reduce(
                    Input::KeyDown {
                        key: KeyCode::Redo,
                        modifiers: Modifiers::CTRL,
                        ime_composing: false,
                    },
                    HitHint::Empty,
                    &mut effects,
                )
                .unwrap();
            let tx_id = effects
                .as_slice()
                .iter()
                .find_map(|e| match *e {
                    Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                    _ => None,
                })
                .unwrap();
            let patches = engine.interaction().in_flight.get(tx_id).unwrap().patches.clone();
            let outcome = table.apply_patches(&patches, true);
            let committed = matches!(outcome, WriteOutcome::Committed { .. });
            prop_assert!(committed, "cross-field redo must succeed, got {:?}", outcome);
            effects.clear();
            engine
                .reduce(Input::WriteReply { tx_id, outcome }, HitHint::Empty, &mut effects)
                .unwrap();
            prop_assert_eq!(table.cell(live, FieldId(0)), Read::Value(CellValue::Int(expected[0])));
            prop_assert_eq!(table.cell(live, FieldId(1)), Read::Value(CellValue::Int(expected[1])));
        }

        // Phase B (P0-01): External write + local write -> Undo 1 succeeds, Undo 2 MUST hit OCC Conflict!
        table
            .set_cell_unchecked(live, FieldId(0), OwnedValue::Int(external_val))
            .unwrap();
        let ext_ver = table.row_version(live).unwrap();
        let after_ext = CellPatch {
            target: WriteTarget {
                source: SourceId(5),
                row: live,
                field: FieldId(0),
                expected_version: ext_ver,
            },
            before: OwnedValue::Int(external_val),
            after: OwnedValue::Int(9999),
        };
        effects.clear();
        let tx_after = engine
            .submit_paste_write(vec![after_ext], true, &mut effects)
            .unwrap();
        let patches = engine.interaction().in_flight.get(tx_after).unwrap().patches.clone();
        let outcome = table.apply_patches(&patches, true);
        engine
            .reduce(Input::WriteReply { tx_id: tx_after, outcome }, HitHint::Empty, &mut effects)
            .unwrap();

        // Undo #1 reverts 9999 -> external_val
        effects.clear();
        engine
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                HitHint::Empty,
                &mut effects,
            )
            .unwrap();
        let tx_u1 = effects
            .as_slice()
            .iter()
            .find_map(|e| match *e {
                Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                _ => None,
            })
            .unwrap();
        let patches = engine.interaction().in_flight.get(tx_u1).unwrap().patches.clone();
        let outcome = table.apply_patches(&patches, true);
        engine
            .reduce(Input::WriteReply { tx_id: tx_u1, outcome }, HitHint::Empty, &mut effects)
            .unwrap();
        prop_assert_eq!(table.cell(live, FieldId(0)), Read::Value(CellValue::Int(external_val)));

        // Undo #2 MUST NOT overwrite external_val -> MUST hit Conflict & emit Effect::HistoryConflict!
        effects.clear();
        engine
            .reduce(
                Input::KeyDown {
                    key: KeyCode::Undo,
                    modifiers: Modifiers::CTRL,
                    ime_composing: false,
                },
                HitHint::Empty,
                &mut effects,
            )
            .unwrap();
        let tx_u2 = effects
            .as_slice()
            .iter()
            .find_map(|e| match *e {
                Effect::ApplyWrite { tx_id, .. } => Some(tx_id),
                _ => None,
            })
            .unwrap();
        let patches = engine.interaction().in_flight.get(tx_u2).unwrap().patches.clone();
        let outcome = table.apply_patches(&patches, true);
        let is_conflict = matches!(outcome, WriteOutcome::Conflict { .. });
        prop_assert!(is_conflict, "Undo across external write MUST fail OCC conflict");
        effects.clear();
        engine
            .reduce(Input::WriteReply { tx_id: tx_u2, outcome }, HitHint::Empty, &mut effects)
            .unwrap();
        prop_assert!(engine.interaction().last_history_conflict().is_some());
        prop_assert_eq!(table.cell(live, FieldId(0)), Read::Value(CellValue::Int(external_val)));
    }
}

#[test]
fn filter_expr_round_trips_through_grid_engine() {
    let mut table = OwnedTableSource::new(SourceId(3), 2);
    table.insert_row(vec![
        OwnedValue::Int(1),
        OwnedValue::Text(Box::from("alpha")),
    ]);
    table.insert_row(vec![
        OwnedValue::Int(2),
        OwnedValue::Text(Box::from("beta")),
    ]);
    let mut engine = GridEngine::new(standard_pinned_columns(1), 24 * SUBPX_PER_PX).unwrap();
    let mut effects = EffectQueue::new(16);
    engine.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(1),
            op: FilterOp::ContainsAsciiInsensitive(Box::from("ALP")),
        },
    )));
    let view = engine.prepare(&table, &mut effects).unwrap();
    assert_eq!(view.row_count(), 1);
}
