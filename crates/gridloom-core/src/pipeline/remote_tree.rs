use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;

use super::PreparedView;
use crate::error::{GridError, OverflowError, TopologyError};
use crate::id::{OccurrenceId, PageRoute, RowId, Slot, ViewRank};
use crate::source::{Count, TreeNodeMeta, TreeTopologySource};
use crate::tree::{ChildPresence, Keep, TreeExpansionState, VisibleTreeNode};

/// Limits both the resident index and the materialized segment list. Root depth is zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteTreeBudgets {
    pub max_segments: usize,
    pub max_depth: u16,
}

impl Default for RemoteTreeBudgets {
    fn default() -> Self {
        Self {
            max_segments: 16_384,
            max_depth: 256,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteTreeSegment {
    Node(VisibleTreeNode),
    GapRun {
        route: PageRoute,
        start_ordinal: u64,
        len: u64,
        depth: u16,
    },
    UnknownTail {
        route: PageRoute,
        next_ordinal: u64,
        depth: u16,
    },
}

pub(crate) fn remote_tree_segments_equal(previous: &PreparedView, next: &PreparedView) -> bool {
    use RemoteTreeSegment::Node;

    match (previous.remote_tree_segments(), next.remote_tree_segments()) {
        (Some(before), Some(after)) => {
            before.len() == after.len()
                && before
                    .iter()
                    .zip(after)
                    .all(|(before, after)| match (before, after) {
                        (Node(before), Node(after)) => {
                            (before.occurrence, before.row, before.parent, before.depth)
                                == (after.occurrence, after.row, after.parent, after.depth)
                        }
                        _ => before == after,
                    })
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug, Default)]
pub(super) struct RemoteTreeRows {
    pub(super) segments: Vec<RemoteTreeSegment>,
    pub(super) tree_nodes: Vec<VisibleTreeNode>,
    pub(super) direct_match_rows: Vec<RowId>,
    pub(super) resident_rows: Vec<RowId>,
    ends: Vec<u64>,
    data_ranks: BTreeMap<OccurrenceId, ViewRank>,
    page_ranks: BTreeMap<(PageRoute, u64), (ViewRank, u64)>,
}

impl RemoteTreeRows {
    pub(super) fn len(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    pub(super) fn segment_at(&self, rank: ViewRank) -> Option<(RemoteTreeSegment, u64)> {
        let idx = self.ends.partition_point(|&end| end <= rank.0);
        let start = idx.checked_sub(1).map_or(0, |prev| self.ends[prev]);
        Some((*self.segments.get(idx)?, rank.0 - start))
    }

    pub(super) fn locate_occurrence(&self, id: OccurrenceId) -> Option<ViewRank> {
        self.data_ranks.get(&id).copied()
    }

    pub(super) fn locate_page(&self, route: PageRoute, ordinal: u64) -> Option<ViewRank> {
        let (&(found_route, start), &(rank, len)) =
            self.page_ranks.range(..=(route, ordinal)).next_back()?;
        let offset = ordinal.checked_sub(start)?;
        (found_route == route && offset < len).then(|| ViewRank(rank.0 + offset))
    }

    fn push(
        &mut self,
        segment: RemoteTreeSegment,
        route: PageRoute,
        ordinal: u64,
        max_segments: usize,
    ) -> Result<(), GridError> {
        if self.segments.len() == max_segments {
            return Err(TopologyError::RemoteTreeSegmentLimit.into());
        }
        let rank = ViewRank(self.len());
        let len = match segment {
            RemoteTreeSegment::Node(node) => {
                self.data_ranks.insert(node.occurrence, rank);
                self.tree_nodes.push(node);
                1
            }
            RemoteTreeSegment::GapRun { len, .. } => len,
            RemoteTreeSegment::UnknownTail { .. } => 1,
        };
        let end = rank
            .0
            .checked_add(len)
            .ok_or(OverflowError::RowCountLimit)?;
        self.page_ranks.insert((route, ordinal), (rank, len));
        self.ends.push(end);
        self.segments.push(segment);
        Ok(())
    }
}

type ResidentBranch = BTreeMap<u64, (Slot, TreeNodeMeta, bool)>;

#[derive(Default)]
struct ResidentIndex {
    branches: BTreeMap<PageRoute, ResidentBranch>,
    parents: BTreeMap<OccurrenceId, Option<OccurrenceId>>,
}

impl ResidentIndex {
    fn build(
        topology: &dyn TreeTopologySource,
        filtering: bool,
        max_segments: usize,
    ) -> Result<Self, TopologyError> {
        let mut index = Self::default();
        let mut slot = 0_u32;
        while let Some((ordinal, node)) = topology.resident_occurrence_at(slot) {
            if slot as usize >= max_segments {
                return Err(TopologyError::RemoteTreeSegmentLimit);
            }
            let route = node
                .parent
                .map_or(PageRoute::TreeRoots, PageRoute::TreeChildren);
            if index.parents.insert(node.occurrence, node.parent).is_some() {
                return Err(TopologyError::DuplicateOccurrence(node.occurrence));
            }
            if branch_count(topology, route)
                .exact()
                .is_some_and(|count| ordinal >= count)
                || index
                    .branches
                    .entry(route)
                    .or_default()
                    .insert(
                        ordinal,
                        (
                            Slot(slot),
                            node,
                            !filtering || topology.remote_direct_match(node.occurrence),
                        ),
                    )
                    .is_some()
            {
                return Err(TopologyError::InvalidPageOrdinal { route, ordinal });
            }
            slot = slot
                .checked_add(1)
                .ok_or(TopologyError::OccurrenceCountLimit)?;
        }
        index.validate_acyclic()?;
        Ok(index)
    }

    fn validate_acyclic(&self) -> Result<(), TopologyError> {
        let mut done = BTreeSet::new();
        let mut path = BTreeSet::new();
        for &id in self.parents.keys() {
            let mut next = Some(id);
            while let Some(id) = next {
                if done.contains(&id) {
                    break;
                }
                if !path.insert(id) {
                    return Err(TopologyError::ParentCycle(id));
                }
                next = self.parents.get(&id).copied().flatten();
            }
            done.extend(core::mem::take(&mut path));
        }
        Ok(())
    }
}

fn branch_count(topology: &dyn TreeTopologySource, route: PageRoute) -> Count {
    match route {
        PageRoute::TreeRoots => topology.root_count(),
        PageRoute::TreeChildren(parent) => topology.child_count(parent),
        PageRoute::Flat => Count::Exact(0),
    }
}

struct BranchWalk<'a> {
    route: PageRoute,
    depth: u16,
    next: u64,
    count: Count,
    residents: Option<alloc::collections::btree_map::Iter<'a, u64, (Slot, TreeNodeMeta, bool)>>,
}

impl<'a> BranchWalk<'a> {
    fn new(
        topology: &dyn TreeTopologySource,
        index: &'a ResidentIndex,
        route: PageRoute,
        depth: u16,
    ) -> Self {
        Self {
            route,
            depth,
            next: 0,
            count: branch_count(topology, route),
            residents: index.branches.get(&route).map(BTreeMap::iter),
        }
    }

    fn push_gap(
        &self,
        rows: &mut RemoteTreeRows,
        end: u64,
        budgets: RemoteTreeBudgets,
    ) -> Result<(), GridError> {
        if end > self.next {
            rows.push(
                RemoteTreeSegment::GapRun {
                    route: self.route,
                    start_ordinal: self.next,
                    len: end - self.next,
                    depth: self.depth,
                },
                self.route,
                self.next,
                budgets.max_segments,
            )?;
        }
        Ok(())
    }

    fn finish(
        &self,
        rows: &mut RemoteTreeRows,
        budgets: RemoteTreeBudgets,
    ) -> Result<(), GridError> {
        let next = self.count.known_floor().max(self.next);
        self.push_gap(rows, next, budgets)?;
        if self.count.exact().is_none() {
            rows.push(
                RemoteTreeSegment::UnknownTail {
                    route: self.route,
                    next_ordinal: next,
                    depth: self.depth,
                },
                self.route,
                next,
                budgets.max_segments,
            )?;
        }
        Ok(())
    }
}

pub(super) fn prepare_remote_tree(
    topology: &dyn TreeTopologySource,
    expansion: &mut TreeExpansionState,
    filtering: bool,
    expand_filter_paths: bool,
    budgets: RemoteTreeBudgets,
) -> Result<RemoteTreeRows, GridError> {
    let index = ResidentIndex::build(topology, filtering, budgets.max_segments)?;
    let mut rows = RemoteTreeRows::default();
    rows.direct_match_rows
        .extend(index.branches.values().flat_map(|branch| {
            branch
                .values()
                .filter_map(|&(_, node, direct)| direct.then_some(node.row))
        }));
    rows.direct_match_rows.sort_unstable();
    rows.direct_match_rows.dedup();
    rows.resident_rows.extend(
        index
            .branches
            .values()
            .flat_map(|branch| branch.values().map(|&(_, node, _)| node.row)),
    );
    rows.resident_rows.sort_unstable();
    rows.resident_rows.dedup();
    let mut walk = vec![BranchWalk::new(topology, &index, PageRoute::TreeRoots, 0)];
    while let Some(branch) = walk.last_mut() {
        let Some((&ordinal, &(slot, node, direct_match))) =
            branch.residents.as_mut().and_then(Iterator::next)
        else {
            branch.finish(&mut rows, budgets)?;
            walk.pop();
            continue;
        };
        branch.push_gap(&mut rows, ordinal, budgets)?;
        let route = PageRoute::TreeChildren(node.occurrence);
        let child_count = topology.child_count(node.occurrence);
        let has_resident_child = index.branches.contains_key(&route);
        let has_children = node.has_children || has_resident_child || child_count.known_floor() > 0;
        let depth = branch.depth;
        let expanded = expansion.remote_expanded(
            node.occurrence,
            u32::from(depth),
            has_resident_child || child_count.known_floor() > 0,
            expand_filter_paths,
        ) && has_children;
        rows.push(
            RemoteTreeSegment::Node(VisibleTreeNode {
                slot,
                occurrence: node.occurrence,
                row: node.row,
                parent: node.parent,
                depth,
                structural_depth: u32::from(depth),
                group_depth: 0,
                children: if has_children {
                    ChildPresence::Present
                } else {
                    ChildPresence::None
                },
                expanded,
                direct_match,
                keep: Keep::Yes,
            }),
            branch.route,
            ordinal,
            budgets.max_segments,
        )?;
        branch.next = ordinal.checked_add(1).ok_or(OverflowError::RowCountLimit)?;
        if expanded && (child_count != Count::Exact(0) || has_resident_child) {
            let depth = depth
                .checked_add(1)
                .filter(|&depth| depth <= budgets.max_depth)
                .ok_or(TopologyError::RemoteTreeDepthLimit)?;
            walk.push(BranchWalk::new(topology, &index, route, depth));
        }
    }
    Ok(rows)
}
