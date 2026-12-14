//! Client-side sort/filter/tree view materialization and immutable `PreparedView`.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::error::{GridError, OverflowError, PlanError};
use crate::id::{DisplayKey, FrameToken, OccurrenceId, RouteId, RowId, Slot, SourceId, ViewRank};
use crate::plan::{
    ExecutionPlan, QuerySpec, SortKeySpec, SortSpec, StageExecutor, TriMatch, compare_read_cells,
    eval_filter,
};
use crate::source::{CellValue, DataSource, Read, TreeTopologySource};
use crate::tree::{Keep, TreeExpansionState, TreeIndex, VisibleTreeNode, flatten_tree};

const FLAT_ROUTE: RouteId = RouteId(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ViewEpochs {
    pub instance_id: u64,
    pub view_epoch: u64,
    pub layout_epoch: u64,
    pub frame_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedRowInfo {
    pub rank: ViewRank,
    pub key: DisplayKey,
    pub row: Option<RowId>,
    pub depth: u16,
    pub has_children: bool,
    pub expanded: bool,
    pub keep: Keep,
}

impl PreparedRowInfo {
    fn flat(rank: ViewRank, key: DisplayKey, row: Option<RowId>) -> Self {
        Self {
            rank,
            key,
            row,
            depth: 0,
            has_children: false,
            expanded: false,
            keep: if row.is_some() {
                Keep::Yes
            } else {
                Keep::Unknown
            },
        }
    }
}

#[derive(Debug)]
enum PreparedRows {
    IdentityFlat {
        source: SourceId,
        count: u64,
    },
    MappedFlat {
        order: Vec<u32>,
        row_ids: Vec<RowId>,
        row_to_rank: Vec<(RowId, ViewRank)>,
    },
    Tree {
        nodes: Vec<VisibleTreeNode>,
        occ_to_rank: Vec<(OccurrenceId, ViewRank)>,
    },
}

#[derive(Debug)]
pub struct PreparedView {
    token: FrameToken,
    plan: ExecutionPlan,
    row_count: u64,
    is_tree: bool,
    rows: PreparedRows,
}

impl PreparedView {
    pub const fn token(&self) -> FrameToken {
        self.token
    }

    pub const fn plan(&self) -> ExecutionPlan {
        self.plan
    }

    pub const fn row_count(&self) -> u64 {
        self.row_count
    }

    pub const fn is_tree(&self) -> bool {
        self.is_tree
    }

    /// Returns `true` when this view is a zero-permutation identity-flat mapping over source ordinals.
    pub const fn is_identity_flat(&self) -> bool {
        matches!(self.rows, PreparedRows::IdentityFlat { .. })
    }

    /// Validates that `source` matches this prepared view's dataset identity, data revision,
    /// and (when hierarchical) topology revision.
    pub fn validate_lease(&self, source: &dyn DataSource) -> Result<(), PlanError> {
        let actual = source.source_id();
        if actual != self.token.source {
            return Err(PlanError::SourceMismatch {
                expected: self.token.source,
                actual,
            });
        }
        let topo_rev = source
            .topology()
            .map_or(0, TreeTopologySource::topology_revision);
        if source.revision() != self.token.data_rev || topo_rev != self.token.topology_rev {
            return Err(PlanError::StaleFrameToken);
        }
        Ok(())
    }

    /// Reads identity-flat rows only through a lease matching this frame's source
    /// and data revision. Without a lease or a readable row, the rank is a gap.
    pub fn row_info(
        &self,
        rank: ViewRank,
        source: Option<&dyn DataSource>,
    ) -> Option<PreparedRowInfo> {
        if rank.0 >= self.row_count {
            return None;
        }
        match &self.rows {
            PreparedRows::IdentityFlat {
                source: expected, ..
            } => {
                if source.is_some_and(|source| {
                    source.source_id() != *expected || source.revision() != self.token.data_rev
                }) {
                    return None;
                }
                let row = source.and_then(|source| source.row_at(rank.0).value());
                let key = row.map_or_else(
                    || DisplayKey::Gap {
                        source: *expected,
                        query_epoch: self.token.view_epoch,
                        route: FLAT_ROUTE,
                        ordinal: rank.0,
                    },
                    |row| DisplayKey::Data(OccurrenceId::from_flat_row(row)),
                );
                Some(PreparedRowInfo::flat(rank, key, row))
            }
            PreparedRows::MappedFlat { .. } => {
                let row = self.row_id_at(rank)?;
                let key = DisplayKey::Data(OccurrenceId::from_flat_row(row));
                Some(PreparedRowInfo::flat(rank, key, Some(row)))
            }
            PreparedRows::Tree { nodes, .. } => {
                let node = nodes.get(rank.0 as usize)?;
                Some(PreparedRowInfo {
                    rank,
                    key: DisplayKey::Data(node.occurrence),
                    row: Some(node.row),
                    depth: node.depth,
                    has_children: node.has_children,
                    expanded: node.expanded,
                    keep: node.keep,
                })
            }
        }
    }

    /// Identity-flat ranks have source-free gap keys, scoped by `view_epoch`.
    pub fn display_key_at(&self, rank: ViewRank) -> Option<DisplayKey> {
        self.row_info(rank, None).map(|info| info.key)
    }

    /// Returns a materialized [`DisplayKey::Data`] for mapped flat or tree views,
    /// or `None` for zero-copy identity-flat views (where [`crate::geometry::resolve_hit`]
    /// resolves the row directly via `source.row_at(rank)`).
    pub fn materialized_display_key_at(&self, rank: ViewRank) -> Option<DisplayKey> {
        let ordinal = usize::try_from(rank.0).ok()?;
        match &self.rows {
            PreparedRows::IdentityFlat { .. } => None,
            PreparedRows::MappedFlat { order, row_ids, .. } => order
                .get(ordinal)
                .map(|&slot| DisplayKey::Data(OccurrenceId::from_flat_row(row_ids[slot as usize]))),
            PreparedRows::Tree { nodes, .. } => nodes
                .get(ordinal)
                .map(|node| DisplayKey::Data(node.occurrence)),
        }
    }

    pub fn locate_display_key(&self, key: DisplayKey) -> Option<ViewRank> {
        match (&self.rows, key) {
            (
                PreparedRows::IdentityFlat { source, count },
                DisplayKey::Gap {
                    source: key_source,
                    query_epoch,
                    route: FLAT_ROUTE,
                    ordinal,
                },
            ) if key_source == *source
                && query_epoch == self.token.view_epoch
                && ordinal < *count =>
            {
                Some(ViewRank(ordinal))
            }
            (PreparedRows::MappedFlat { row_to_rank, .. }, DisplayKey::Data(occurrence)) => {
                lookup_sorted_rank(row_to_rank, RowId(occurrence.0))
            }
            (PreparedRows::Tree { occ_to_rank, .. }, DisplayKey::Data(occurrence)) => {
                lookup_sorted_rank(occ_to_rank, occurrence)
            }
            _ => None,
        }
    }

    /// Returns materialized row IDs. Identity-flat views require [`Self::row_info`]
    /// with a read lease instead.
    pub fn row_id_at(&self, rank: ViewRank) -> Option<RowId> {
        let ordinal = usize::try_from(rank.0).ok()?;
        match &self.rows {
            PreparedRows::MappedFlat { order, row_ids, .. } => {
                order.get(ordinal).map(|&slot| row_ids[slot as usize])
            }
            PreparedRows::Tree { nodes, .. } => nodes.get(ordinal).map(|node| node.row),
            PreparedRows::IdentityFlat { .. } => None,
        }
    }

    pub fn tree_nodes(&self) -> &[VisibleTreeNode] {
        match &self.rows {
            PreparedRows::Tree { nodes, .. } => nodes,
            PreparedRows::IdentityFlat { .. } | PreparedRows::MappedFlat { .. } => &[],
        }
    }
}

/// Materializes local row ordering and visibility without retaining source borrows.
/// Remote stages are served by the host's lease; grouping and seek are negotiated
/// but do not insert or move rows in this view.
pub fn prepare_view(
    source: &dyn DataSource,
    query: &QuerySpec,
    tree_expansion: Option<&TreeExpansionState>,
    epochs: ViewEpochs,
) -> Result<PreparedView, GridError> {
    let topology = source.topology();
    let count = source.count();
    let plan = ExecutionPlan::negotiate(source.capabilities(), count, topology.is_some(), query)?;
    let token = FrameToken {
        instance_id: epochs.instance_id,
        source: source.source_id(),
        data_rev: source.revision(),
        topology_rev: topology.map_or(0, TreeTopologySource::topology_revision),
        view_epoch: epochs.view_epoch,
        layout_epoch: epochs.layout_epoch,
        frame_id: epochs.frame_id,
    };

    let rows = if let Some(topology) = topology
        && plan.tree == StageExecutor::Local
    {
        if let Some(exp) = tree_expansion
            && exp.has_pending_toggles()
        {
            let mut resolved = exp.clone();
            prepare_tree(source, topology, query, Some(&mut resolved))?
        } else {
            prepare_tree_ref(source, topology, query, tree_expansion)?
        }
    } else {
        prepare_flat(source, count.known_floor(), query, plan, token.source)?
    };

    let (row_count, is_tree) = match &rows {
        PreparedRows::IdentityFlat { count, .. } => (*count, false),
        PreparedRows::MappedFlat { order, .. } => (order.len() as u64, false),
        PreparedRows::Tree { nodes, .. } => (nodes.len() as u64, true),
    };
    Ok(PreparedView {
        token,
        plan,
        row_count,
        is_tree,
        rows,
    })
}

/// Internal variant used by `GridEngine::prepare` that resolves any queued tree toggles
/// directly into the transactional `candidate_expansion`.
pub(crate) fn prepare_view_mut(
    source: &dyn DataSource,
    query: &QuerySpec,
    tree_expansion: Option<&mut TreeExpansionState>,
    epochs: ViewEpochs,
) -> Result<PreparedView, GridError> {
    let topology = source.topology();
    let count = source.count();
    let plan = ExecutionPlan::negotiate(source.capabilities(), count, topology.is_some(), query)?;
    let token = FrameToken {
        instance_id: epochs.instance_id,
        source: source.source_id(),
        data_rev: source.revision(),
        topology_rev: topology.map_or(0, TreeTopologySource::topology_revision),
        view_epoch: epochs.view_epoch,
        layout_epoch: epochs.layout_epoch,
        frame_id: epochs.frame_id,
    };

    let rows = if let Some(topology) = topology
        && plan.tree == StageExecutor::Local
    {
        prepare_tree(source, topology, query, tree_expansion)?
    } else {
        prepare_flat(source, count.known_floor(), query, plan, token.source)?
    };

    let (row_count, is_tree) = match &rows {
        PreparedRows::IdentityFlat { count, .. } => (*count, false),
        PreparedRows::MappedFlat { order, .. } => (order.len() as u64, false),
        PreparedRows::Tree { nodes, .. } => (nodes.len() as u64, true),
    };
    Ok(PreparedView {
        token,
        plan,
        row_count,
        is_tree,
        rows,
    })
}

fn prepare_flat(
    source: &dyn DataSource,
    count: u64,
    query: &QuerySpec,
    plan: ExecutionPlan,
    source_id: SourceId,
) -> Result<PreparedRows, GridError> {
    let local_filter = plan.filter == StageExecutor::Local;
    let local_sort = plan.sort == StageExecutor::Local;
    if !local_filter && !local_sort {
        return Ok(PreparedRows::IdentityFlat {
            source: source_id,
            count,
        });
    }

    let filter = query.filter.as_ref().filter(|_| local_filter);
    let count = u32::try_from(count).map_err(|_| OverflowError::RowCountLimit)?;
    let row_ids = (0..u64::from(count))
        .filter_map(|ordinal| source.row_at(ordinal).value())
        .filter(|&row| {
            filter.is_none_or(|(_, expr)| eval_filter(source, row, expr) == TriMatch::True)
        })
        .collect::<Vec<_>>();
    let mut order = (0..row_ids.len() as u32).collect::<Vec<_>>();
    if local_sort && let Some((primary_key, rest_keys)) = query.sort.keys.split_first() {
        let primary_values = row_ids
            .iter()
            .map(|&row| source.cell(row, primary_key.field))
            .collect::<Vec<Read<CellValue<'_>>>>();
        order.sort_unstable_by(|&left, &right| {
            compare_read_cells(
                primary_values[left as usize],
                primary_values[right as usize],
                primary_key,
            )
            .then_with(|| {
                compare_rows_keys(
                    source,
                    row_ids[left as usize],
                    row_ids[right as usize],
                    rest_keys,
                )
            })
            .then_with(|| left.cmp(&right))
        });
    }
    let mut row_to_rank = Vec::with_capacity(order.len());
    for (rank, &slot) in order.iter().enumerate() {
        row_to_rank.push((row_ids[slot as usize], ViewRank(rank as u64)));
    }
    row_to_rank.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(PreparedRows::MappedFlat {
        order,
        row_ids,
        row_to_rank,
    })
}

fn prepare_tree_ref(
    source: &dyn DataSource,
    topology: &dyn TreeTopologySource,
    query: &QuerySpec,
    tree_expansion: Option<&TreeExpansionState>,
) -> Result<PreparedRows, GridError> {
    u32::try_from(topology.occurrence_count().known_floor())
        .map_err(|_| OverflowError::RowCountLimit)?;
    let index = TreeIndex::from_topology(topology)?;
    let matched = query.filter.as_ref().map(|(_, expr)| {
        (0..index.len() as u32)
            .map(|slot| eval_filter(source, index.row_unchecked(Slot(slot)), expr))
            .collect::<Vec<_>>()
    });
    let sibling_order =
        (!query.sort.is_empty()).then(|| tree_sibling_order(&index, source, &query.sort));
    let default_expansion = TreeExpansionState::default();
    let expansion = tree_expansion
        .unwrap_or(&default_expansion)
        .for_filter(query.filter.as_ref().map(|(id, _)| *id));
    let nodes = flatten_tree(
        &index,
        &expansion,
        matched.as_deref(),
        query.parent_match_policy,
        sibling_order.as_deref(),
    );
    let mut occ_to_rank = Vec::with_capacity(nodes.len());
    for (rank, node) in nodes.iter().enumerate() {
        occ_to_rank.push((node.occurrence, ViewRank(rank as u64)));
    }
    occ_to_rank.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(PreparedRows::Tree { nodes, occ_to_rank })
}

fn prepare_tree(
    source: &dyn DataSource,
    topology: &dyn TreeTopologySource,
    query: &QuerySpec,
    tree_expansion: Option<&mut TreeExpansionState>,
) -> Result<PreparedRows, GridError> {
    u32::try_from(topology.occurrence_count().known_floor())
        .map_err(|_| OverflowError::RowCountLimit)?;
    let index = TreeIndex::from_topology(topology)?;
    let matched = query.filter.as_ref().map(|(_, expr)| {
        (0..index.len() as u32)
            .map(|slot| eval_filter(source, index.row_unchecked(Slot(slot)), expr))
            .collect::<Vec<_>>()
    });
    let sibling_order =
        (!query.sort.is_empty()).then(|| tree_sibling_order(&index, source, &query.sort));
    let filter_id = query.filter.as_ref().map(|(id, _)| *id);
    let nodes = if let Some(exp) = tree_expansion {
        exp.sync_filter(filter_id);
        exp.resolve_pending_toggles(&index, matched.as_deref(), query.parent_match_policy);
        flatten_tree(
            &index,
            exp,
            matched.as_deref(),
            query.parent_match_policy,
            sibling_order.as_deref(),
        )
    } else {
        let default_expansion = TreeExpansionState::default();
        flatten_tree(
            &index,
            &default_expansion,
            matched.as_deref(),
            query.parent_match_policy,
            sibling_order.as_deref(),
        )
    };
    let mut occ_to_rank = Vec::with_capacity(nodes.len());
    for (rank, node) in nodes.iter().enumerate() {
        occ_to_rank.push((node.occurrence, ViewRank(rank as u64)));
    }
    occ_to_rank.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(PreparedRows::Tree { nodes, occ_to_rank })
}

fn lookup_sorted_rank<K: Ord + Copy>(entries: &[(K, ViewRank)], target: K) -> Option<ViewRank> {
    let idx = entries.partition_point(|(k, _)| *k <= target);
    let prev = idx.checked_sub(1)?;
    (entries[prev].0 == target).then_some(entries[prev].1)
}

fn compare_rows_keys(
    source: &dyn DataSource,
    left: RowId,
    right: RowId,
    keys: &[SortKeySpec],
) -> Ordering {
    for key in keys {
        let order = compare_read_cells(
            source.cell(left, key.field),
            source.cell(right, key.field),
            key,
        );
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

fn tree_sibling_order(index: &TreeIndex, source: &dyn DataSource, sort: &SortSpec) -> Vec<u32> {
    let mut ranks = vec![0; index.len()];
    let Some((primary_key, rest_keys)) = sort.keys.split_first() else {
        return ranks;
    };
    let primary_values = (0..index.len() as u32)
        .map(|slot| source.cell(index.row_unchecked(Slot(slot)), primary_key.field))
        .collect::<Vec<Read<CellValue<'_>>>>();
    let mut ordered = Vec::new();
    let sibling_lists = core::iter::once(index.roots())
        .chain((0..index.len() as u32).map(|parent| index.children_unchecked(Slot(parent))));
    for siblings in sibling_lists.filter(|siblings| siblings.len() > 1) {
        ordered.clear();
        ordered.extend_from_slice(siblings);
        ordered.sort_unstable_by(|&left, &right| {
            compare_read_cells(
                primary_values[left as usize],
                primary_values[right as usize],
                primary_key,
            )
            .then_with(|| {
                compare_rows_keys(
                    source,
                    index.row_unchecked(Slot(left)),
                    index.row_unchecked(Slot(right)),
                    rest_keys,
                )
            })
            .then_with(|| left.cmp(&right))
        });
        for (rank, &slot) in ordered.iter().enumerate() {
            ranks[slot as usize] = rank as u32;
        }
    }
    ranks
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    use crate::error::PlanError;
    use crate::id::{FieldId, FilterId, RecordVersion};
    use crate::plan::{FilterExpr, FilterOp, SortKeySpec};
    use crate::source::{CellValue, Count, OwnedValue, Read, SourceCapabilities};
    use crate::tree::test_support::{TestTopology, node};
    use crate::units::SortDirection;

    const SOURCE: SourceId = SourceId(17);
    const EPOCHS: ViewEpochs = ViewEpochs {
        instance_id: 0,
        view_epoch: 3,
        layout_epoch: 4,
        frame_id: 5,
    };

    #[derive(Debug)]
    struct Record {
        row: RowId,
        cells: [Read<CellValue<'static>>; 3],
    }

    fn record(id: u64, primary: i64, secondary: i64, keep: Read<CellValue<'static>>) -> Record {
        Record {
            row: RowId(id),
            cells: [
                Read::Value(CellValue::Int(primary)),
                Read::Value(CellValue::Int(secondary)),
                keep,
            ],
        }
    }

    #[derive(Debug)]
    struct Fixture<'a> {
        records: &'a [Record],
        topology: Option<TestTopology<'a>>,
        caps: SourceCapabilities,
        count: Count,
        revision: u64,
        row_reads: Cell<u64>,
        cell_reads: Cell<u64>,
    }

    impl<'a> Fixture<'a> {
        fn local(records: &'a [Record]) -> Self {
            Self {
                records,
                topology: None,
                caps: SourceCapabilities::local_complete(),
                count: Count::Exact(records.len() as u64),
                revision: 11,
                row_reads: Cell::new(0),
                cell_reads: Cell::new(0),
            }
        }
    }

    impl DataSource for Fixture<'_> {
        fn source_id(&self) -> SourceId {
            SOURCE
        }

        fn revision(&self) -> u64 {
            self.revision
        }

        fn capabilities(&self) -> SourceCapabilities {
            self.caps
        }

        fn count(&self) -> Count {
            self.count
        }

        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            self.row_reads.set(self.row_reads.get() + 1);
            usize::try_from(ordinal)
                .ok()
                .and_then(|ordinal| self.records.get(ordinal))
                .map_or(Read::Missing, |record| Read::Value(record.row))
        }

        fn record_version(&self, _row: RowId) -> Read<RecordVersion> {
            Read::Missing
        }

        fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
            self.cell_reads.set(self.cell_reads.get() + 1);
            self.records
                .iter()
                .find(|record| record.row == row)
                .and_then(|record| record.cells.get(field.0 as usize))
                .copied()
                .unwrap_or(Read::Missing)
        }

        fn topology(&self) -> Option<&dyn TreeTopologySource> {
            self.topology
                .as_ref()
                .map(|topology| topology as &dyn TreeTopologySource)
        }
    }

    const MATCH: Read<CellValue<'static>> = Read::Value(CellValue::Bool(true));
    const NO_MATCH: Read<CellValue<'static>> = Read::Value(CellValue::Bool(false));

    fn matching_rows() -> FilterExpr {
        FilterExpr::Predicate {
            field: FieldId(2),
            op: FilterOp::Equals(OwnedValue::Bool(true)),
        }
    }

    #[test]
    fn identity_flat_has_no_permutation_or_row_scan() {
        let records = [record(99, 0, 0, MATCH)];
        let views = [
            (SourceCapabilities::local_complete(), 1),
            (SourceCapabilities::remote_paged(), u64::from(u32::MAX) + 2),
        ];
        for (caps, count) in views {
            let source = Fixture {
                caps,
                count: Count::Exact(count),
                ..Fixture::local(&records)
            };
            let view = prepare_view(&source, &QuerySpec::default(), None, EPOCHS).unwrap();
            assert!(
                matches!(view.rows, PreparedRows::IdentityFlat { source: SOURCE, count: stored } if stored == count)
            );
            assert_eq!(view.row_count(), count);
            assert_eq!(
                view.token(),
                FrameToken {
                    instance_id: 0,
                    source: SOURCE,
                    data_rev: 11,
                    topology_rev: 0,
                    view_epoch: 3,
                    layout_epoch: 4,
                    frame_id: 5
                }
            );
            assert!(!view.is_tree());
            assert_eq!(view.tree_nodes(), []);
            assert_eq!(source.row_reads.get(), 0);
            assert_eq!(source.cell_reads.get(), 0);

            let last = ViewRank(count - 1);
            let gap = DisplayKey::Gap {
                source: SOURCE,
                query_epoch: EPOCHS.view_epoch,
                route: FLAT_ROUTE,
                ordinal: last.0,
            };
            assert_eq!(view.display_key_at(last), Some(gap));
            assert_eq!(view.locate_display_key(gap), Some(last));
            assert_eq!(view.display_key_at(ViewRank(count)), None);
            assert_eq!(view.row_id_at(last), None);
            assert_eq!(source.row_reads.get(), 0);

            let info = view.row_info(ViewRank(0), Some(&source)).unwrap();
            assert_eq!(info.key, DisplayKey::Data(OccurrenceId(99)));
            assert_eq!(info.row, Some(RowId(99)));
            assert_eq!(info.keep, Keep::Yes);
            assert_eq!(source.row_reads.get(), 1);
            if last != ViewRank(0) {
                let missing = view.row_info(last, Some(&source)).unwrap();
                assert_eq!(missing.key, gap);
                assert_eq!(missing.row, None);
                assert_eq!(missing.keep, Keep::Unknown);
            }
        }
    }

    #[test]
    fn identity_flat_rejects_stale_gap_scope_and_read_lease() {
        let records = [record(99, 0, 0, MATCH)];
        let mut source = Fixture::local(&records);
        let view = prepare_view(&source, &QuerySpec::default(), None, EPOCHS).unwrap();
        for (source, query_epoch, route) in [
            (SourceId(0), EPOCHS.view_epoch, FLAT_ROUTE),
            (SOURCE, EPOCHS.view_epoch + 1, FLAT_ROUTE),
            (SOURCE, EPOCHS.view_epoch, RouteId(1)),
        ] {
            assert_eq!(
                view.locate_display_key(DisplayKey::Gap {
                    source,
                    query_epoch,
                    route,
                    ordinal: 0
                }),
                None
            );
        }
        assert_eq!(
            view.locate_display_key(DisplayKey::Data(OccurrenceId(0))),
            None
        );
        source.revision += 1;
        assert_eq!(view.row_info(ViewRank(0), Some(&source)), None);
        assert_eq!(source.row_reads.get(), 0);
    }

    #[test]
    fn mapped_flat_filters_and_sorts_with_source_order_ties() {
        let records = [
            record(900, 2, 5, MATCH),
            record(800, 1, 3, MATCH),
            record(600, 1, 7, MATCH),
            record(200, 1, 7, MATCH),
            record(50, 0, 0, NO_MATCH),
            record(400, 0, 0, Read::Missing),
            record(500, 2, 6, MATCH),
        ];
        let source = Fixture::local(&records);
        let query = QuerySpec {
            filter: Some((FilterId(1), matching_rows())),
            sort: SortSpec {
                keys: vec![
                    SortKeySpec::default(),
                    SortKeySpec {
                        field: FieldId(1),
                        direction: SortDirection::Descending,
                        ..SortKeySpec::default()
                    },
                ],
            },
            ..QuerySpec::default()
        };
        let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
        assert!(
            matches!(&view.rows, PreparedRows::MappedFlat { order, .. } if order == &[2, 3, 1, 4, 0])
        );
        assert_eq!(view.row_count(), 5);
        assert_eq!(source.row_reads.get(), records.len() as u64);
        for (rank, id) in [600, 200, 800, 500, 900].into_iter().enumerate() {
            let rank = ViewRank(rank as u64);
            let key = DisplayKey::Data(OccurrenceId(id));
            assert_eq!(view.row_id_at(rank), Some(RowId(id)));
            assert_eq!(view.display_key_at(rank), Some(key));
            assert_eq!(view.locate_display_key(key), Some(rank));
            assert_eq!(view.row_info(rank, None).unwrap().row, Some(RowId(id)));
        }
        assert_eq!(
            view.locate_display_key(DisplayKey::Data(OccurrenceId(400))),
            None
        );
        assert_eq!(view.row_id_at(ViewRank(1_u64 << 32)), None);
    }

    #[test]
    fn remote_stages_never_reapply_sort_or_filter_to_the_window() {
        let mut source = Fixture {
            caps: SourceCapabilities::remote_paged(),
            count: Count::LowerBound(100),
            ..Fixture::local(&[])
        };
        let query = QuerySpec {
            filter: Some((FilterId(1), matching_rows())),
            sort: SortSpec::single(SortKeySpec::default()),
            ..QuerySpec::default()
        };
        let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
        assert_eq!(view.plan().sort, StageExecutor::Remote);
        assert_eq!(view.plan().filter, StageExecutor::Remote);
        assert_eq!(view.row_count(), 100);
        assert!(matches!(view.rows, PreparedRows::IdentityFlat { .. }));
        source.caps.remote_sort = false;
        assert_eq!(
            prepare_view(&source, &query, None, EPOCHS).unwrap_err(),
            GridError::Plan(PlanError::UnsupportedGlobalSort)
        );
        assert_eq!(source.row_reads.get(), 0);
        assert_eq!(source.cell_reads.get(), 0);
    }

    #[test]
    fn tree_view_sorts_siblings_and_revalidates_filter_scope() {
        let topology = [
            node(12, 42, Some(10), 0),
            node(11, 77, Some(10), 1),
            node(111, 42, Some(11), 0),
            node(10, 90, None, 0),
            node(20, 80, None, 1),
            node(21, 42, Some(20), 0),
        ];
        let records = [
            record(42, 5, 0, MATCH),
            record(77, 2, 0, NO_MATCH),
            record(90, 3, 0, NO_MATCH),
            record(80, 1, 0, NO_MATCH),
        ];
        let source = Fixture {
            topology: Some(TestTopology(&topology)),
            ..Fixture::local(&records)
        };
        let mut query = QuerySpec {
            filter: Some((FilterId(1), matching_rows())),
            sort: SortSpec::single(SortKeySpec::default()),
            ..QuerySpec::default()
        };
        let mut expansion = TreeExpansionState::default();
        expansion.set_expanded(OccurrenceId(10), true);
        expansion.sync_filter(Some(FilterId(1)));
        expansion.set_expanded(OccurrenceId(11), false);
        let occurrences = |view: &PreparedView| {
            view.tree_nodes()
                .iter()
                .map(|node| node.occurrence.0)
                .collect::<Vec<_>>()
        };

        let collapsed = prepare_view(&source, &query, Some(&expansion), EPOCHS).unwrap();
        assert!(collapsed.is_tree());
        assert_eq!(occurrences(&collapsed), [20, 21, 10, 11, 12]);
        assert_eq!(
            collapsed.locate_display_key(DisplayKey::Data(OccurrenceId(111))),
            None
        );

        query.filter = Some((FilterId(2), matching_rows()));
        let filtered = prepare_view(&source, &query, Some(&expansion), EPOCHS).unwrap();
        assert_eq!(occurrences(&filtered), [20, 21, 10, 11, 111, 12]);
        assert_eq!(filtered.row_count(), 6);
        for (occurrence, rank, depth) in [(21, 1, 1), (111, 4, 2), (12, 5, 1)] {
            let rank = ViewRank(rank);
            let key = DisplayKey::Data(OccurrenceId(occurrence));
            assert_eq!(filtered.locate_display_key(key), Some(rank));
            let info = filtered.row_info(rank, None).unwrap();
            assert_eq!(info.key, key);
            assert_eq!(info.row, Some(RowId(42)));
            assert_eq!(info.depth, depth);
        }

        query.filter = None;
        let unfiltered = prepare_view(&source, &query, Some(&expansion), EPOCHS).unwrap();
        assert_eq!(occurrences(&unfiltered), [20, 10, 11, 12]);
    }
}
