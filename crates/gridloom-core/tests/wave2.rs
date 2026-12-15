use std::cell::Cell;
use std::collections::BTreeMap;

#[path = "wave2/audit.rs"]
mod audit;

use gridloom_core::{
    Aggregation, AnchorMode, CellValue, Count, CustomFilterId, DataSource, DisplayKey, EffectQueue,
    FieldId, FilterExpr, FilterId, FilterOp, FrameBuffers, GridEngine, GridError, GroupId,
    GroupSortPolicy, GroupValue, HeightMutationStatus, HitHint, Input, Keep, KeyCode,
    MAX_GROUP_DEPTH, MeasureTarget, MeasurementKey, Modifiers, OccurrenceId, OwnedValue, PageKey,
    PageRoute, ParentMatchPolicy, PlanError, QuerySpec, Read, RecordVersion, RemoteTreeBudgets,
    RemoteTreeSegment, RequestId, RowId, ScaleQ16, SortDirection, SortKeySpec, SortSpec,
    SourceCapabilities, SourceId, StageExecutor, SubPx, SubtreeCoverage, TableView, TopologyError,
    TreeNodeMeta, TreeTopologySource, TriMatch, TypedValueKey, ViewEpochs, ViewRank, Viewport,
    eval_filter, prepare_view, prepare_view_with_budgets, sticky_stack_at,
};

const GROUP: FieldId = FieldId(0);
const SUBGROUP: FieldId = FieldId(1);
const AMOUNT: FieldId = FieldId(2);
const MATCH: FieldId = FieldId(3);
const ORDER: FieldId = FieldId(4);

struct FixtureSource<'a> {
    source: SourceId,
    revision: u64,
    order_revision: u64,
    semantic_revision: u64,
    unloaded: Option<u64>,
    rows: Vec<(RowId, Vec<CellValue<'static>>)>,
    caps: SourceCapabilities,
    topology: Option<&'a Topology>,
}

impl FixtureSource<'_> {
    fn local(rows: impl IntoIterator<Item = Vec<CellValue<'static>>>) -> Self {
        Self {
            source: SourceId(1),
            revision: 1,
            order_revision: 1,
            semantic_revision: 1,
            unloaded: None,
            rows: rows
                .into_iter()
                .enumerate()
                .map(|(index, cells)| (RowId(index as u64 + 1), cells))
                .collect(),
            caps: SourceCapabilities::local_complete(),
            topology: None,
        }
    }
}

impl DataSource for FixtureSource<'_> {
    fn source_id(&self) -> SourceId {
        self.source
    }
    fn revision(&self) -> u64 {
        self.revision
    }
    fn order_revision(&self) -> Option<u64> {
        Some(self.order_revision)
    }
    fn membership_revision(&self) -> Option<u64> {
        Some(self.order_revision)
    }
    fn semantic_revision(&self) -> u64 {
        self.semantic_revision
    }
    fn supports_custom_comparator(&self, compare_id: u16, _: FieldId) -> bool {
        compare_id == 1
    }
    fn compare_rows(
        &self,
        _: u16,
        _: FieldId,
        left: RowId,
        right: RowId,
        spec: &SortKeySpec,
    ) -> core::cmp::Ordering {
        let order = left.cmp(&right);
        if (self.semantic_revision & 1 == 0) == (spec.direction == SortDirection::Descending) {
            order
        } else {
            order.reverse()
        }
    }
    fn capabilities(&self) -> SourceCapabilities {
        self.caps
    }
    fn count(&self) -> Count {
        Count::Exact(self.rows.len() as u64)
    }
    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if self.unloaded == Some(ordinal) {
            return Read::Missing;
        }
        self.rows
            .get(ordinal as usize)
            .map_or(Read::Missing, |(row, _)| Read::Value(*row))
    }
    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.rows
            .iter()
            .position(|(id, _)| *id == row)
            .map(|ordinal| ordinal as u64)
    }
    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.rows
            .iter()
            .find(|(id, _)| *id == row)
            .and_then(|(_, cells)| cells.get(field.0 as usize))
            .map_or(Read::Missing, |value| Read::Value(*value))
    }
    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.locate_row(row)
            .map_or(Read::Missing, |_| Read::Value(RecordVersion(1)))
    }
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        self.topology.map(|topology| topology as _)
    }
    fn supports_custom_filter(&self, id: CustomFilterId, _: Option<FieldId>) -> bool {
        matches!(id, CustomFilterId(1 | 2))
    }
    fn eval_custom_filter(
        &self,
        row: RowId,
        id: CustomFilterId,
        field: Option<FieldId>,
    ) -> TriMatch {
        if id == CustomFilterId(2) && row == RowId(2) {
            TriMatch::Unknown
        } else if field.is_some() && row == RowId(1) || field.is_none() && row != RowId(15) {
            TriMatch::True
        } else {
            TriMatch::False
        }
    }
}

#[derive(Clone)]
struct Topology {
    complete: bool,
    revision: u64,
    roots: Count,
    children: BTreeMap<OccurrenceId, Count>,
    nodes: Vec<(u64, TreeNodeMeta)>,
    resident_reads: Cell<usize>,
    direct_matches: Vec<OccurrenceId>,
}

impl Topology {
    fn new(complete: bool, roots: Count, nodes: Vec<(u64, TreeNodeMeta)>) -> Self {
        Self {
            complete,
            revision: 1,
            roots,
            nodes,
            children: BTreeMap::new(),
            resident_reads: Cell::new(0),
            direct_matches: Vec::new(),
        }
    }
}

impl TreeTopologySource for Topology {
    fn topology_revision(&self) -> u64 {
        self.revision
    }
    fn occurrence_count(&self) -> Count {
        if self.complete {
            Count::Exact(self.nodes.len() as u64)
        } else {
            Count::Unknown
        }
    }
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        assert!(self.complete);
        self.nodes
            .get(slot as usize)
            .map_or(Read::Missing, |&(_, node)| Read::Value(node))
    }
    fn resident_occurrence_at(&self, slot: u32) -> Option<(u64, TreeNodeMeta)> {
        self.resident_reads.set(self.resident_reads.get() + 1);
        self.nodes.get(slot as usize).copied()
    }
    fn remote_direct_match(&self, occurrence: OccurrenceId) -> bool {
        self.direct_matches.contains(&occurrence)
    }
    fn root_count(&self) -> Count {
        self.roots
    }
    fn root_at(&self, _: u64) -> Read<TreeNodeMeta> {
        panic!("do not probe ordinals")
    }
    fn child_count(&self, parent: OccurrenceId) -> Count {
        self.children.get(&parent).copied().unwrap_or_else(|| {
            Count::Exact(
                self.nodes
                    .iter()
                    .filter(|(_, node)| node.parent == Some(parent))
                    .count() as u64,
            )
        })
    }
    fn child_at(&self, _: OccurrenceId, _: u64) -> Read<TreeNodeMeta> {
        panic!("do not probe ordinals")
    }
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        self.nodes
            .iter()
            .find(|(_, node)| node.occurrence == occurrence)
            .map_or(Read::Missing, |&(_, node)| Read::Value(node))
    }
    fn is_complete(&self) -> bool {
        self.complete
    }
}

fn node(ordinal: u32, id: u64, row: u64, parent: Option<u64>) -> (u64, TreeNodeMeta) {
    (
        u64::from(ordinal),
        TreeNodeMeta {
            occurrence: OccurrenceId(id),
            row: RowId(row),
            parent: parent.map(OccurrenceId),
            sibling_rank: ordinal,
            has_children: false,
            child_coverage: SubtreeCoverage::Complete,
        },
    )
}

fn equals(field: FieldId, value: CellValue<'_>) -> FilterExpr {
    FilterExpr::Predicate {
        field,
        op: FilterOp::Equals(TypedValueKey::from_cell(value)),
    }
}

fn group_at(engine: &GridEngine, rank: u64) -> GroupId {
    let Some(DisplayKey::Group(id)) = engine.prepared().unwrap().display_key_at(ViewRank(rank))
    else {
        panic!("expected a group header")
    };
    id
}

fn engine(row_height: u32) -> GridEngine {
    GridEngine::new(Vec::new(), row_height).unwrap()
}

#[test]
fn grouping_composes_with_sort_filter_and_dag_folds() {
    use CellValue::{Bool, Int, Text};
    let topology = Topology::new(
        true,
        Count::Exact(2),
        vec![
            node(0, 10, 1, None),
            node(1, 20, 2, None),
            node(0, 31, 3, Some(10)),
            node(0, 32, 3, Some(20)),
            node(1, 41, 4, Some(10)),
            node(0, 51, 5, Some(41)),
        ],
    );
    let mut source = FixtureSource::local([
        vec![Text("A"), Text("x"), Int(100), Bool(false), Int(10)],
        vec![Text("B"), Text("y"), Int(200), Bool(false), Int(1)],
        vec![Text("shared"), Text("child"), Int(7), Bool(true), Int(9)],
        vec![Text("direct"), Text("child"), Int(5), Bool(true), Int(2)],
        vec![
            Text("inherited"),
            Text("child"),
            Int(50),
            Bool(false),
            Int(3),
        ],
    ]);
    source.topology = Some(&topology);
    let mut engine = engine(20).with_tree_expand_depth(gridloom_core::ExpandDepth::Levels(1));
    let mut effects = EffectQueue::new(16);
    engine.set_sort(SortSpec::single(SortKeySpec {
        field: ORDER,
        ..SortKeySpec::default()
    }));
    engine.set_filter(Some((FilterId(1), equals(MATCH, Bool(true)))));
    engine.set_parent_match_policy(ParentMatchPolicy::IncludeSubtree);
    engine.set_group_by(vec![GROUP, SUBGROUP]).unwrap();
    let prepared = engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(prepared.plan().grouping, StageExecutor::Local);
    assert_eq!(prepared.query().group_by, [GROUP, SUBGROUP]);
    assert_eq!(prepared.direct_matches().unwrap().len(), 3);
    let nodes = prepared.tree_nodes();
    assert_eq!(
        nodes
            .iter()
            .map(|node| node.occurrence.0)
            .collect::<Vec<_>>(),
        [20, 32, 10, 41, 51, 31]
    );
    assert_eq!(
        nodes
            .iter()
            .map(|node| node.direct_match)
            .collect::<Vec<_>>(),
        [false, true, false, true, false, true]
    );
    assert_eq!(
        (
            nodes[4].structural_depth,
            nodes[4].group_depth,
            nodes[4].depth,
            nodes[4].keep
        ),
        (2, 2, 4, Keep::Yes)
    );
    let group_b = group_at(&engine, 0);
    let group_a = group_at(&engine, 4);
    let subgroup_a = group_at(&engine, 5);
    assert_eq!(
        engine.group_path(subgroup_a).unwrap(),
        [
            (GROUP, GroupValue::from_cell(Text("A"))),
            (SUBGROUP, GroupValue::from_cell(Text("x")))
        ]
    );
    let epochs = engine.epochs();
    engine
        .reduce(
            Input::KeyDown {
                key: KeyCode::SelectAll,
                modifiers: Modifiers::CTRL,
                ime_composing: false,
            },
            HitHint::Empty,
            &mut effects,
        )
        .unwrap();
    engine.set_group_expanded(group_a, false);
    engine.set_expanded(OccurrenceId(20), false);
    let prepared = engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(prepared.row_count(), 4);
    assert_eq!(prepared.query_epoch(), epochs.query_epoch);
    assert!(prepared.view_epoch() > epochs.view_epoch);
    assert!(engine.is_row_selected(RowId(3)));
    assert!(engine.is_row_selected(RowId(4)));
    for row in [RowId(1), RowId(2), RowId(5), RowId(999)] {
        assert!(!engine.is_row_selected(row));
    }
    assert!(engine.toggle_row_selection(RowId(5)));
    assert!(engine.is_row_selected(RowId(5)));
    assert!(engine.toggle_row_selection(RowId(5)));
    assert!(!engine.is_row_selected(RowId(5)));
    assert!(engine.toggle_row_selection(RowId(3)));
    assert!(!engine.is_row_selected(RowId(3)));
    let requests = [(AMOUNT, Aggregation::Sum), (AMOUNT, Aggregation::CountRows)];
    for group in [group_a, subgroup_a] {
        assert_eq!(
            engine.group_aggregates(&source, group, &requests).unwrap(),
            [OwnedValue::Float(12.0), OwnedValue::UInt(2)]
        );
    }
    assert_eq!(
        engine
            .group_aggregates(&source, group_b, &requests)
            .unwrap(),
        [OwnedValue::Float(7.0), OwnedValue::UInt(1)]
    );
    assert_eq!(
        engine.footer_aggregates(&source, &requests).unwrap(),
        [OwnedValue::Float(12.0), OwnedValue::UInt(2)]
    );
    engine.toggle_group_expanded(group_a);
    engine.set_group_sort_policy(GroupSortPolicy::ByGroupValue(SortDirection::Ascending));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(group_at(&engine, 0), group_a);
    assert_eq!(engine.epochs().query_epoch, epochs.query_epoch);
    assert!(engine.interaction().selection.all_matching.is_some());
}

#[test]
fn aggregates_use_exact_integers_compensated_floats_and_finite_extrema() {
    use Aggregation::{Avg, CountNonNull, CountRows, Max, Min, Sum};
    use CellValue::{Float, Int, Null, UInt};
    let source = FixtureSource::local([
        vec![
            UInt((1 << 53) + 1),
            Float(1.7e308),
            Float(1e16),
            Float(f64::NAN),
            Float(f64::MAX),
        ],
        vec![
            Int(-(1 << 53)),
            Float(1.7e308),
            Float(1.0),
            Float(f64::INFINITY),
            Float(f64::MAX),
        ],
        vec![
            Null,
            Float(f64::NEG_INFINITY),
            Float(-1e16),
            Null,
            Float(-f64::MAX),
        ],
    ]);
    let mut engine = engine(20);
    engine.prepare(&source, &mut EffectQueue::new(4)).unwrap();
    let requests = [
        (GROUP, Sum),
        (GROUP, Min),
        (GROUP, Max),
        (GROUP, CountRows),
        (GROUP, CountNonNull),
        (SUBGROUP, Avg),
        (AMOUNT, Sum),
        (MATCH, Sum),
        (MATCH, Avg),
        (MATCH, Min),
        (MATCH, Max),
        (MATCH, CountNonNull),
        (ORDER, Sum),
    ];
    assert_eq!(
        engine.footer_aggregates(&source, &requests).unwrap(),
        [
            OwnedValue::Float(1.0),
            OwnedValue::Int(-(1 << 53)),
            OwnedValue::UInt((1 << 53) + 1),
            OwnedValue::UInt(3),
            OwnedValue::UInt(2),
            OwnedValue::Float(1.7e308),
            OwnedValue::Float(1.0),
            OwnedValue::Null,
            OwnedValue::Null,
            OwnedValue::Null,
            OwnedValue::Null,
            OwnedValue::UInt(2),
            OwnedValue::Float(f64::MAX),
        ]
    );
    let opposite = FixtureSource::local([vec![Float(1.7e308)], vec![Float(-1.7e308)]]);
    engine.prepare(&opposite, &mut EffectQueue::new(4)).unwrap();
    assert_eq!(
        engine
            .footer_aggregates(&opposite, &[(GROUP, Avg)])
            .unwrap(),
        [OwnedValue::Float(0.0)]
    );
}

#[test]
fn facets_exclude_only_single_field_conjuncts_and_round_trip_typed_keys() {
    use CellValue::{Bool, Float, Int, Null, Text, UInt};
    let source = FixtureSource::local([
        vec![Float(-0.0), Bool(true)],
        vec![Float(0.0), Bool(true)],
        vec![Int(0), Bool(false)],
        vec![UInt(0), Bool(true)],
        vec![UInt((1 << 53) + 1), Bool(true)],
        vec![Float((1_u64 << 53) as f64), Bool(true)],
        vec![Float(f64::NAN), Bool(true)],
        vec![Float(f64::from_bits(0x7ff8_0000_0000_0123)), Bool(true)],
        vec![Null, Bool(true)],
        vec![Float(f64::NEG_INFINITY), Bool(true)],
        vec![Float(f64::INFINITY), Bool(true)],
        vec![UInt(u64::MAX), Bool(true)],
        vec![Text("blocked"), Bool(true)],
        vec![Int(100), Bool(false)],
        vec![Int(-100), Bool(true)],
        vec![Int(-1), Bool(true)],
    ]);
    let either = FilterExpr::Or(vec![equals(GROUP, Int(0)), equals(SUBGROUP, Bool(true))]);
    let not = FilterExpr::Not(Box::new(FilterExpr::And(vec![
        equals(GROUP, Text("blocked")),
        equals(SUBGROUP, Bool(true)),
    ])));
    let custom = FilterExpr::Custom {
        id: CustomFilterId(1),
        field: None,
    };
    let filter = FilterExpr::And(vec![
        equals(GROUP, Float(0.0)),
        FilterExpr::And(vec![
            FilterExpr::Or(vec![
                equals(GROUP, Float(0.0)),
                FilterExpr::Not(Box::new(equals(GROUP, Null))),
            ]),
            either.clone(),
            not.clone(),
        ]),
        FilterExpr::Custom {
            id: CustomFilterId(1),
            field: Some(GROUP),
        },
        custom.clone(),
    ]);
    let mut engine = engine(20);
    engine.set_filter(Some((FilterId(1), filter)));
    engine.prepare(&source, &mut EffectQueue::new(4)).unwrap();
    let facets = engine.column_facets(&source, GROUP).unwrap();
    assert_eq!(
        facets.min_max,
        Some((OwnedValue::Int(-1), OwnedValue::UInt(u64::MAX)))
    );
    let expected = [
        Float(f64::NEG_INFINITY),
        Int(-1),
        Int(0),
        UInt(0),
        Float(0.0),
        Float((1_u64 << 53) as f64),
        UInt((1 << 53) + 1),
        UInt(u64::MAX),
        Float(f64::INFINITY),
        Float(f64::NAN),
        Null,
    ];
    assert_eq!(
        facets
            .unique_counts
            .iter()
            .map(|(key, _, _)| key.clone())
            .collect::<Vec<_>>(),
        expected.map(TypedValueKey::from_cell)
    );
    for (key, value, count) in facets.unique_counts {
        assert_eq!(key, TypedValueKey::from_cell(value.as_cell_value()));
        let selected = FilterExpr::And(vec![
            either.clone(),
            not.clone(),
            custom.clone(),
            FilterExpr::Predicate {
                field: GROUP,
                op: FilterOp::OneOf(vec![key]),
            },
        ]);
        let matches = source
            .rows
            .iter()
            .filter(|(row, _)| eval_filter(&source, *row, &selected) == TriMatch::True)
            .count();
        assert_eq!(count, matches as u64);
    }
}

#[test]
fn analytics_require_a_clean_complete_committed_lease() {
    let mut source = FixtureSource::local([vec![CellValue::Int(1)]]);
    let mut engine = engine(20);
    let mut effects = EffectQueue::new(4);
    let check = |engine: &GridEngine, source: &FixtureSource<'_>, error| {
        assert_eq!(engine.column_facets(source, GROUP), Err(error));
        assert_eq!(engine.group_aggregates(source, GroupId(1), &[]), Err(error));
        assert_eq!(engine.footer_aggregates(source, &[]), Err(error));
    };
    check(&engine, &source, PlanError::DirtyView);
    engine.set_group_by(vec![GROUP]).unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    engine.set_group_expanded(GroupId(1), false);
    check(&engine, &source, PlanError::DirtyView);
    engine.prepare(&source, &mut effects).unwrap();
    source.revision += 1;
    check(&engine, &source, PlanError::StaleFrameToken);
    engine.set_group_by(vec![]).unwrap();
    source.caps = SourceCapabilities::remote_paged();
    engine.prepare(&source, &mut effects).unwrap();
    source.caps = SourceCapabilities::local_complete();
    check(&engine, &source, PlanError::IncompleteData);
}

#[test]
fn group_ids_are_transactional_stable_bounded_and_source_scoped() {
    use CellValue::Text;
    let mut source = FixtureSource::local([
        vec![Text("first")],
        vec![Text("second")],
        vec![Text("third")],
    ]);
    let mut engine = engine(20);
    let mut effects = EffectQueue::new(4);
    assert_eq!(
        engine.set_group_by(vec![GROUP; MAX_GROUP_DEPTH + 1]),
        Err(PlanError::GroupDepthLimit)
    );
    assert_eq!(engine.query().group_by, []);
    assert_eq!(
        prepare_view(
            &source,
            &QuerySpec {
                group_by: vec![GROUP; MAX_GROUP_DEPTH + 1],
                ..QuerySpec::default()
            },
            None,
            ViewEpochs::default()
        )
        .unwrap_err(),
        GridError::Plan(PlanError::GroupDepthLimit)
    );
    engine.set_group_by(vec![GROUP]).unwrap();
    engine.set_group_budget(2);
    assert_eq!(
        engine.prepare(&source, &mut effects).unwrap_err(),
        GridError::Plan(PlanError::GroupBudgetExceeded)
    );
    assert!(engine.prepared().is_none());
    assert!(engine.group_path(GroupId(1)).is_none());
    engine.set_group_budget(3);
    engine.prepare(&source, &mut effects).unwrap();
    let pinned = group_at(&engine, 0);
    let toggled = group_at(&engine, 2);
    let unreferenced = group_at(&engine, 4);
    assert_eq!(
        [pinned, toggled, unreferenced],
        [GroupId(1), GroupId(2), GroupId(3)]
    );
    assert!(engine.set_group_pinned(pinned, true));
    assert!(engine.toggle_group_expanded(toggled));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.prepared().unwrap().row_count(), 5);
    let epochs = engine.epochs();

    source.rows[2].1[0] = Text("new");
    source.rows[1].1.clear();
    source.rows.swap(1, 2);
    source.revision += 1;
    assert_eq!(
        engine.prepare(&source, &mut effects).unwrap_err(),
        GridError::Plan(PlanError::IncompleteData)
    );
    assert_eq!(engine.epochs(), epochs);
    assert!(engine.group_path(unreferenced).is_some());
    assert!(engine.group_path(GroupId(4)).is_none());

    source.rows[2].1.push(Text("second"));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(group_at(&engine, 2), GroupId(4));
    assert!(engine.group_path(unreferenced).is_none());
    assert_eq!(engine.epochs().query_epoch, epochs.query_epoch);
    assert!(engine.epochs().view_epoch > epochs.view_epoch);
    assert_eq!(engine.prepared().unwrap().row_count(), 5);
    assert!(!engine.group_expansion().is_expanded(toggled));

    source.rows.truncate(1);
    source.revision += 1;
    source.order_revision += 1;
    engine.set_group_budget(2);
    engine.prepare(&source, &mut effects).unwrap();
    assert!(engine.group_path(pinned).is_some());
    assert!(engine.group_path(toggled).is_some());
    assert!(engine.group_path(GroupId(4)).is_none());
    engine.set_group_by(vec![]).unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    assert!(engine.group_path(pinned).is_some());
    source.source = SourceId(2);
    engine.set_group_by(vec![GROUP]).unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(group_at(&engine, 0), GroupId(5));
    assert!(engine.group_path(pinned).is_none());
    assert!(!engine.toggle_group_expanded(toggled));
    assert!(engine.group_expansion().is_expanded(toggled));
}

#[test]
fn table_view_and_standalone_share_the_grouped_candidate_order() {
    let source = FixtureSource::local([
        vec![CellValue::Int(2)],
        vec![CellValue::Int(1)],
        vec![CellValue::Float(1.0)],
    ]);
    let policy = GroupSortPolicy::ByGroupValue(SortDirection::Ascending);
    let query = QuerySpec {
        group_by: vec![GROUP],
        group_sort: policy,
        ..QuerySpec::default()
    };
    let standalone = prepare_view(&source, &query, None, ViewEpochs::default()).unwrap();
    let mut table = TableView::new(vec![], 20).unwrap();
    table.set_group_by(vec![GROUP]).unwrap();
    table.set_group_sort_policy(policy);
    let from_table = table.prepare(&source).unwrap();
    assert_eq!(from_table.row_count(), 5);
    for ordinal in 0..from_table.row_count() {
        let rank = ViewRank(ordinal);
        assert_eq!(
            from_table.row_info(rank, None),
            standalone.row_info(rank, None)
        );
    }
}

fn sticky_engine() -> GridEngine {
    let mut engine = engine(20);
    let summary = gridloom_core::SummaryId(1);
    engine.set_pinned_top_rows(vec![gridloom_core::PinnedRowSpec::Summary(summary)]);
    engine
        .set_row_height_override(MeasureTarget::Summary(summary), 21)
        .unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 300,
            height_subpx: 92,
            scale: ScaleQ16::try_from_f32(1.25).unwrap(),
            max_sticky_depth: 2,
            ..Viewport::default()
        })
        .unwrap();
    engine
}

#[test]
fn sticky_push_off_capture_restore_is_exact_at_every_subpixel() {
    use CellValue::Text;
    for (group_by, first, boundary, expected_inset) in
        [(vec![GROUP], 4, 90, 10), (vec![GROUP, SUBGROUP], 3, 75, 25)]
    {
        let source = FixtureSource::local((0..14).map(|index| {
            vec![
                Text(if index < first { "first" } else { "second" }),
                Text("sub"),
            ]
        }));
        let mut engine = sticky_engine();
        engine.set_group_by(group_by).unwrap();
        let mut effects = EffectQueue::new(4);
        engine.prepare(&source, &mut effects).unwrap();
        engine.scroll_to(SubPx::ZERO, SubPx(boundary), AnchorMode::Anchor);
        engine.prepare(&source, &mut effects).unwrap();
        assert_eq!(engine.viewport().scroll_y, SubPx(boundary));
        let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
        let snapshot = engine.project_into(&mut buffers).unwrap();
        assert_eq!(snapshot.sticky_inset_subpx, expected_inset);
        assert_eq!(snapshot.phys_sticky_inset, 1);
        assert_ne!(
            snapshot.phys_sticky_inset,
            engine
                .viewport()
                .scale
                .snap_subpx_to_device_px(expected_inset)
        );
        assert!(
            snapshot
                .rows
                .iter()
                .all(|row| row.key == engine.prepared().unwrap().display_key_at(row.rank))
        );
        let max = engine.row_axis().total_extent().0 - 71;
        for scroll in 0..=max {
            engine.scroll_to(SubPx::ZERO, SubPx(scroll), AnchorMode::Anchor);
            engine.prepare(&source, &mut effects).unwrap();
            assert_eq!(engine.viewport().scroll_y, SubPx(scroll));
        }
    }
}

#[test]
fn anchor_restores_outgoing_phase_after_group_measurement() {
    use CellValue::Int;
    let source =
        FixtureSource::local((0..12).map(|index| vec![Int(i64::from(index >= 3)), Int(0)]));
    let mut engine = sticky_engine();
    let mut effects = EffectQueue::new(4);
    engine.set_group_by(vec![GROUP, SUBGROUP]).unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    let group = group_at(&engine, 1);
    engine.scroll_to(SubPx::ZERO, SubPx(75), AnchorMode::Anchor);
    let key = MeasurementKey {
        source: source.source,
        target: MeasureTarget::Group(group),
        content_rev: 1,
        width_sig: 0,
        indent_level: 0,
        font_rev: 0,
        wrap_mode: 0,
        scale_rev: 0,
        request_gen: 1,
    };
    assert!(engine.register_measurement_key(key));
    assert_eq!(
        engine.record_row_measurement(key, 30, true).unwrap(),
        Some(HeightMutationStatus::Applied)
    );
    assert_eq!(engine.row_axis().height_at(0), Some(30));
    assert_eq!(engine.viewport().scroll_y, SubPx(75));
    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    assert_eq!(
        engine
            .project_into(&mut buffers)
            .unwrap()
            .sticky_inset_subpx,
        35
    );
    assert_eq!(
        engine
            .set_row_height_override(MeasureTarget::Group(group), 25)
            .unwrap(),
        HeightMutationStatus::Applied
    );
    assert_eq!(engine.row_axis().height_at(0), Some(25));
    engine
        .clear_row_height_override(MeasureTarget::Group(group))
        .unwrap();
    assert_eq!(engine.row_axis().height_at(0), Some(30));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.viewport().scroll_y, SubPx(75));
}

#[test]
fn anchor_uses_a_surviving_previous_neighbor_and_clamps_occluded_body() {
    let mut source =
        FixtureSource::local((0..20).map(|index| vec![CellValue::Int(i64::from(index >= 12))]));
    let mut engine = sticky_engine();
    let mut effects = EffectQueue::new(4);
    engine.set_group_by(vec![GROUP]).unwrap();
    engine.prepare(&source, &mut effects).unwrap();
    engine.scroll_to(SubPx::ZERO, SubPx(45), AnchorMode::Anchor);
    source.rows.drain(0..3);
    source.revision += 1;
    source.order_revision += 1;
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.viewport().scroll_y, SubPx(5));

    let mut viewport = engine.viewport();
    viewport.height_subpx = 31;
    engine.set_viewport(viewport).unwrap();
    engine.scroll_to(SubPx::ZERO, SubPx(10), AnchorMode::Anchor);
    let prepared = engine.prepared().unwrap();
    let stack = sticky_stack_at(
        engine.row_axis(),
        prepared.group_spans().unwrap().spans_by_depth(),
        SubPx(10),
        10,
        2,
    );
    assert!(stack.body_occluded);
    assert_eq!(stack.sticky_inset_subpx, 10);
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.viewport().scroll_y, SubPx(10));
    let first = group_at(&engine, 1);
    let second_rank = engine
        .prepared()
        .unwrap()
        .group_spans()
        .unwrap()
        .spans_by_depth()[0][1]
        .start_rank;
    let second = group_at(&engine, second_rank.0 + 1);
    engine.scroll_to(SubPx::ZERO, SubPx(u64::MAX), AnchorMode::FollowTail);
    assert!(engine.set_group_expanded(first, false));
    assert!(engine.set_group_expanded(second, false));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.viewport().scroll_y, SubPx(30));
}

#[test]
fn remote_tree_keeps_exact_gaps_segmented_and_validates_budgets() {
    let topology = Topology::new(
        false,
        Count::Exact(1_000_000),
        (0..64)
            .map(|ordinal| node(ordinal, u64::from(ordinal), u64::from(ordinal), None))
            .collect(),
    );
    let mut source = FixtureSource::local([]);
    source.caps = SourceCapabilities::remote_paged();
    source.topology = Some(&topology);
    let epochs = ViewEpochs {
        query_epoch: 9,
        paging_epoch: 7,
        view_epoch: 17,
        ..ViewEpochs::default()
    };
    let query = QuerySpec::default();
    let view = prepare_view_with_budgets(
        &source,
        &query,
        None,
        epochs,
        RemoteTreeBudgets {
            max_segments: 65,
            max_depth: 0,
        },
    )
    .unwrap();
    assert_eq!(view.plan().tree, StageExecutor::Remote);
    assert_eq!(view.row_count(), 1_000_000);
    assert_eq!(topology.resident_reads.get(), 65);
    assert_eq!(view.remote_tree_segments().unwrap().len(), 65);
    assert_eq!(
        view.remote_tree_segments().unwrap()[64],
        RemoteTreeSegment::GapRun {
            route: PageRoute::TreeRoots,
            start_ordinal: 64,
            len: 999_936,
            depth: 0
        }
    );
    for ordinal in [0, 63, 64, 123_456, 999_999] {
        let key = view.display_key_at(ViewRank(ordinal)).unwrap();
        if ordinal >= 64 {
            assert_eq!(
                key,
                DisplayKey::Gap {
                    source: source.source,
                    paging_epoch: 7,
                    route: PageRoute::TreeRoots,
                    ordinal
                }
            );
        }
        assert_eq!(view.locate_display_key(key), Some(ViewRank(ordinal)));
    }
    assert_eq!(
        prepare_view_with_budgets(
            &source,
            &query,
            None,
            epochs,
            RemoteTreeBudgets {
                max_segments: 64,
                max_depth: 0
            }
        )
        .unwrap_err(),
        GridError::Topology(TopologyError::RemoteTreeSegmentLimit)
    );
    let filtered = QuerySpec {
        filter: Some((FilterId(1), equals(GROUP, CellValue::Int(0)))),
        ..QuerySpec::default()
    };
    assert_eq!(
        prepare_view(&source, &filtered, None, epochs).unwrap_err(),
        GridError::Plan(PlanError::UnsupportedTreeClosure)
    );
    source.caps.ancestor_closure = true;
    assert_eq!(
        prepare_view(&source, &filtered, None, epochs)
            .unwrap()
            .plan()
            .filter,
        StageExecutor::Remote
    );
    let grouped = QuerySpec {
        group_by: vec![GROUP],
        ..filtered
    };
    assert_eq!(
        prepare_view(&source, &grouped, None, epochs).unwrap_err(),
        GridError::Plan(PlanError::UnsupportedGrouping)
    );
}

#[test]
fn remote_tree_routes_and_tails_advance_without_enumerating_unknown_ordinals() {
    let mut topology = Topology::new(false, Count::Unknown, vec![node(0, 0, 1, None)]);
    topology.nodes[0].1.has_children = true;
    topology
        .children
        .insert(OccurrenceId(0), Count::LowerBound(3));
    topology.nodes.push(node(0, 1, 2, Some(0)));
    let mut source = FixtureSource::local([]);
    source.caps = SourceCapabilities::remote_paged();
    source.topology = Some(&topology);
    let mut engine = engine(20).with_tree_expand_depth(gridloom_core::ExpandDepth::All);
    let mut effects = EffectQueue::new(4);
    engine.set_remote_tree_budgets(RemoteTreeBudgets {
        max_segments: 10,
        max_depth: 0,
    });
    assert_eq!(
        engine.prepare(&source, &mut effects).unwrap_err(),
        GridError::Topology(TopologyError::RemoteTreeDepthLimit)
    );
    engine.set_remote_tree_budgets(RemoteTreeBudgets {
        max_segments: 10,
        max_depth: 1,
    });
    let view = engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.row_count(), 6);
    let child_route = PageRoute::TreeChildren(OccurrenceId(0));
    assert_eq!(
        &view.remote_tree_segments().unwrap()[2..],
        &[
            RemoteTreeSegment::GapRun {
                route: child_route,
                start_ordinal: 1,
                len: 2,
                depth: 1
            },
            RemoteTreeSegment::UnknownTail {
                route: child_route,
                next_ordinal: 3,
                depth: 1
            },
            RemoteTreeSegment::UnknownTail {
                route: PageRoute::TreeRoots,
                next_ordinal: 1,
                depth: 0
            },
        ]
    );
    let child_tail = view.display_key_at(ViewRank(4)).unwrap();
    let root_tail = view.display_key_at(ViewRank(5)).unwrap();
    let epochs = engine.epochs();
    let mut next_topology = topology.clone();
    next_topology.nodes.push(node(3, 2, 3, Some(0)));
    next_topology.nodes.push(node(1, 3, 4, None));
    let source = FixtureSource {
        topology: Some(&next_topology),
        revision: 2,
        ..source
    };
    let view = engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(view.query_epoch(), epochs.query_epoch);
    assert!(view.view_epoch() > epochs.view_epoch);
    assert_eq!(view.locate_display_key(child_tail), Some(ViewRank(4)));
    assert_eq!(view.row_id_at(ViewRank(4)), Some(RowId(3)));
    assert_eq!(view.locate_display_key(root_tail), Some(ViewRank(6)));
    let segments = view.remote_tree_segments().unwrap();
    assert_eq!(
        segments[4],
        RemoteTreeSegment::UnknownTail {
            route: child_route,
            next_ordinal: 4,
            depth: 1
        }
    );
    assert_eq!(
        segments[6],
        RemoteTreeSegment::UnknownTail {
            route: PageRoute::TreeRoots,
            next_ordinal: 2,
            depth: 0
        }
    );
    assert_eq!(
        view.locate_display_key(DisplayKey::Gap {
            source: source.source,
            paging_epoch: epochs.paging_epoch,
            route: PageRoute::Flat,
            ordinal: 0
        }),
        None
    );
}

#[test]
fn remote_page_requests_survive_folding_but_not_remote_sort_changes() {
    let topology = Topology::new(false, Count::Exact(1), vec![node(0, 0, 1, None)]);
    let mut source = FixtureSource::local([]);
    source.topology = Some(&topology);
    source.caps = SourceCapabilities::remote_paged();
    let mut engine = engine(20);
    let mut effects = EffectQueue::new(4);
    engine.prepare(&source, &mut effects).unwrap();
    let epochs = engine.epochs();
    let request = PageKey {
        source: source.source,
        paging_epoch: epochs.paging_epoch,
        snapshot_rev: source.revision,
        route: PageRoute::TreeRoots,
        projection_hash: 1,
        start: 0,
        limit: 1,
        request_id: RequestId(1),
    };
    engine.page_tracker_mut().register(request).unwrap();
    engine.set_expanded(OccurrenceId(0), false);
    engine.prepare(&source, &mut effects).unwrap();
    assert!(engine.epochs().view_epoch > epochs.view_epoch);
    assert_eq!(engine.epochs().query_epoch, epochs.query_epoch);
    assert_eq!(engine.epochs().paging_epoch, epochs.paging_epoch);
    assert!(engine.page_tracker_mut().accept(
        request,
        source.source,
        epochs.paging_epoch,
        source.revision
    ));

    let request = PageKey {
        request_id: RequestId(2),
        ..request
    };
    engine.page_tracker_mut().register(request).unwrap();
    engine.set_sort(SortSpec::single(SortKeySpec::default()));
    engine.prepare(&source, &mut effects).unwrap();
    assert_eq!(engine.epochs().query_epoch, epochs.query_epoch);
    let paging_epoch = engine.epochs().paging_epoch;
    assert!(paging_epoch > epochs.paging_epoch);
    assert!(engine.page_tracker().is_empty());
    assert!(!engine.page_tracker_mut().accept(
        request,
        source.source,
        paging_epoch,
        source.revision
    ));
}

#[test]
fn remote_tree_validates_hidden_residents_and_supports_u64_ordinals() {
    let validate = |nodes, error| {
        let topology = Topology::new(false, Count::Exact(1), nodes);
        let mut source = FixtureSource::local([]);
        source.topology = Some(&topology);
        source.caps = SourceCapabilities::remote_paged();
        assert_eq!(
            prepare_view(&source, &QuerySpec::default(), None, ViewEpochs::default()).unwrap_err(),
            GridError::Topology(error)
        );
    };
    validate(
        vec![
            node(0, 0, 1, None),
            node(0, 1, 2, Some(0)),
            node(1, 1, 2, Some(0)),
        ],
        TopologyError::DuplicateOccurrence(OccurrenceId(1)),
    );
    validate(
        vec![
            node(0, 0, 1, None),
            node(0, 1, 2, Some(2)),
            node(0, 2, 3, Some(1)),
        ],
        TopologyError::ParentCycle(OccurrenceId(1)),
    );
    let ordinal = u64::from(u32::MAX) + 100;
    let topology = Topology::new(
        false,
        Count::LowerBound(ordinal + 2),
        vec![(ordinal, node(0, 5, 6, None).1)],
    );
    let mut source = FixtureSource::local([]);
    source.topology = Some(&topology);
    source.caps = SourceCapabilities::remote_paged();
    let view = prepare_view(&source, &QuerySpec::default(), None, ViewEpochs::default()).unwrap();
    assert_eq!(view.row_count(), ordinal + 3);
    assert_eq!(view.remote_tree_segments().unwrap().len(), 4);
    assert_eq!(
        view.locate_display_key(DisplayKey::Data(OccurrenceId(5))),
        Some(ViewRank(ordinal))
    );
    assert_eq!(view.row_id_at(ViewRank(ordinal)), Some(RowId(6)));
}
