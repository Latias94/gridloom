//! Group identity, expansion intent, and the shared sticky-header geometry.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::axis::RowAxis;
use crate::error::PlanError;
use crate::id::{FieldId, GroupId, ViewRank};
use crate::source::GroupValue;
use crate::units::{SortDirection, SubPx};

pub const MAX_GROUP_DEPTH: usize = 16;
pub const DEFAULT_GROUP_BUDGET: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GroupNode {
    pub parent: Option<GroupId>,
    pub field: FieldId,
    pub value: GroupValue,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupCacheStats {
    pub active: usize,
    pub pinned: usize,
    pub collapsed: usize,
    pub retained: usize,
    pub budget: usize,
}

pub(crate) type GroupPath = Vec<(FieldId, GroupValue)>;
#[derive(Debug, Default)]
pub(crate) struct GroupState {
    pub interner: GroupInterner,
    pub expansion: GroupExpansionState,
    pub pending: BTreeMap<GroupPath, bool>,
    pub pending_dirty: bool,
}
impl GroupState {
    pub(crate) fn path_capacity(&self) -> usize {
        let budget = self.interner.max_nodes;
        budget.saturating_add(budget.max(1))
    }
    pub(crate) fn restore_paths(
        &self,
        paths: impl IntoIterator<Item = GroupPath>,
    ) -> BTreeMap<GroupPath, bool> {
        paths
            .into_iter()
            .take(self.path_capacity())
            .filter(|p| !p.is_empty() && p.len() <= MAX_GROUP_DEPTH)
            .map(|p| (p, false))
            .collect()
    }
    pub(crate) fn can_collapse(
        &self,
        id: GroupId,
        staged: Option<&BTreeMap<GroupPath, bool>>,
    ) -> bool {
        // A bound restore replaces pending intent on the next successful prepare.
        let pending = staged.unwrap_or(&self.pending);
        !self.expansion.is_expanded(id)
            || pending.len().saturating_add(self.expansion.collapsed.len()) < self.path_capacity()
            || self
                .interner
                .path(id)
                .is_some_and(|path| pending.contains_key(&path))
    }
    pub(crate) fn collect_paths(
        &self,
        entries: impl IntoIterator<Item = (GroupPath, bool)>,
    ) -> BTreeMap<GroupPath, bool> {
        entries
            .into_iter()
            .take(self.interner.max_nodes.max(1))
            .filter(|(p, _)| !p.is_empty() && p.len() <= MAX_GROUP_DEPTH)
            .collect()
    }
    pub(crate) fn set_group_expansion_paths(
        &mut self,
        entries: impl IntoIterator<Item = (GroupPath, bool)>,
    ) {
        self.pending = self.collect_paths(entries);
        self.pending_dirty = !self.pending.is_empty();
    }
    pub(crate) fn set_expanded(&mut self, id: GroupId, expanded: bool) -> bool {
        let removed = !self.pending.is_empty()
            && self
                .interner
                .path(id)
                .is_some_and(|path| self.pending.remove(&path).is_some());
        self.pending_dirty &= !self.pending.is_empty();
        self.expansion.set_expanded(id, expanded) || removed
    }
    pub(crate) fn clear_overrides(&mut self) -> bool {
        let changed = !self.pending.is_empty();
        self.pending.clear();
        self.pending_dirty = false;
        self.expansion.clear_overrides() || changed
    }
    pub(crate) fn stage(&self, switched: bool, staged: Option<&BTreeMap<GroupPath, bool>>) -> Self {
        let pending = match staged {
            Some(paths) => paths.clone(),
            None if switched => BTreeMap::new(),
            None => self.pending.clone(),
        };
        Self {
            interner: self.interner.stage(switched, self.interner.max_nodes),
            expansion: if switched {
                GroupExpansionState::default()
            } else {
                self.expansion.clone()
            },
            pending_dirty: !pending.is_empty() && (staged.is_some() || self.pending_dirty),
            pending,
        }
    }
    pub(crate) fn stats(&self, active: usize) -> GroupCacheStats {
        GroupCacheStats {
            active,
            pinned: self.interner.pinned.len(),
            collapsed: self.expansion.collapsed.len(),
            retained: self.interner.len(),
            budget: self.interner.max_nodes,
        }
    }
    pub(crate) fn apply_paths(&mut self) {
        self.pending.retain(|path, expanded| {
            if let Some(id) = self.interner.find(path) {
                // Bucketing can intern descendants before the emitter reaches them.
                // Paths sort parent-first, so ancestor intent is already resolved here.
                let mut parent = self.interner.node(id).and_then(|node| node.parent);
                while let Some(ancestor) = parent {
                    if !self.expansion.is_expanded(ancestor) {
                        return true;
                    }
                    parent = self.interner.node(ancestor).and_then(|node| node.parent);
                }
                self.expansion.set_expanded(id, *expanded);
                false
            } else {
                true
            }
        });
    }
}

/// A bounded trie. Source resets discard paths without resetting the ID sequence.
#[derive(Clone, Debug)]
pub struct GroupInterner {
    nodes: BTreeMap<GroupId, Arc<GroupNode>>,
    ids: BTreeMap<Arc<GroupNode>, GroupId>,
    pub(crate) pinned: BTreeSet<GroupId>,
    last_id: u64,
    pub(crate) max_nodes: usize,
}

impl Default for GroupInterner {
    fn default() -> Self {
        Self::new(DEFAULT_GROUP_BUDGET)
    }
}

impl GroupInterner {
    pub const fn new(max_nodes: usize) -> Self {
        Self {
            nodes: BTreeMap::new(),
            ids: BTreeMap::new(),
            pinned: BTreeSet::new(),
            last_id: 0,
            max_nodes,
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node(&self, id: GroupId) -> Option<&GroupNode> {
        self.nodes.get(&id).map(Arc::as_ref)
    }

    pub(crate) fn find(&self, path: &[(FieldId, GroupValue)]) -> Option<GroupId> {
        let mut parent = None;
        for (field, value) in path {
            parent = Some(*self.ids.get(&GroupNode {
                parent,
                field: *field,
                value: value.clone(),
            })?);
        }
        parent
    }
    pub fn path(&self, id: GroupId) -> Option<Vec<(FieldId, GroupValue)>> {
        group_path(id, |id| self.node(id))
    }

    pub(crate) fn shared_node(&self, id: GroupId) -> Arc<GroupNode> {
        Arc::clone(&self.nodes[&id])
    }

    pub fn set_pinned(&mut self, id: GroupId, pinned: bool) -> bool {
        if self.node(id).is_none() {
            return false;
        }
        if pinned {
            self.pinned.insert(id);
        } else {
            self.pinned.remove(&id);
        }
        true
    }

    pub(crate) fn stage(&self, source_changed: bool, max_nodes: usize) -> Self {
        if source_changed {
            Self {
                last_id: self.last_id,
                ..Self::new(max_nodes)
            }
        } else {
            Self {
                max_nodes,
                ..self.clone()
            }
        }
    }

    pub(crate) fn retention(
        &self,
        expansion: &GroupExpansionState,
    ) -> Result<BTreeSet<GroupId>, PlanError> {
        let mut retained = BTreeSet::new();
        for &id in self.pinned.iter().chain(&expansion.collapsed) {
            let mut next = Some(id);
            while let Some(id) = next {
                let Some(node) = self.node(id) else { break };
                if !retained.insert(id) {
                    break;
                }
                next = node.parent;
            }
        }
        if retained.len() > self.max_nodes {
            return Err(PlanError::GroupBudgetExceeded);
        }
        Ok(retained)
    }

    pub(crate) fn intern(
        &mut self,
        node: GroupNode,
        retained: &mut BTreeSet<GroupId>,
    ) -> Result<GroupId, PlanError> {
        if let Some(&id) = self.ids.get(&node) {
            if retained.len() == self.max_nodes && !retained.contains(&id) {
                return Err(PlanError::GroupBudgetExceeded);
            }
            retained.insert(id);
            return Ok(id);
        }
        if retained.len() == self.max_nodes {
            return Err(PlanError::GroupBudgetExceeded);
        }
        self.last_id = self
            .last_id
            .checked_add(1)
            .ok_or(PlanError::GroupBudgetExceeded)?;
        let id = GroupId(self.last_id);
        let node = Arc::new(node);
        self.ids.insert(Arc::clone(&node), id);
        self.nodes.insert(id, node);
        retained.insert(id);
        Ok(id)
    }

    pub(crate) fn evict(&mut self, mut retained: BTreeSet<GroupId>) {
        if self.nodes.len() <= self.max_nodes {
            return;
        }
        for &id in self.nodes.keys() {
            if retained.len() == self.max_nodes {
                break;
            }
            retained.insert(id);
        }
        self.nodes.retain(|id, node| {
            if retained.contains(id) {
                true
            } else {
                self.ids.remove(node);
                false
            }
        });
    }
}

pub(crate) fn group_path<'a>(
    id: GroupId,
    node_at: impl Fn(GroupId) -> Option<&'a GroupNode>,
) -> Option<Vec<(FieldId, GroupValue)>> {
    let mut path = Vec::new();
    let mut next = Some(id);
    while let Some(id) = next {
        let node = node_at(id)?;
        path.push((node.field, node.value.clone()));
        next = node.parent;
    }
    path.reverse();
    Some(path)
}

#[derive(Clone, Debug, Default)]
pub struct GroupExpansionState {
    pub(crate) collapsed: BTreeSet<GroupId>,
}

impl GroupExpansionState {
    pub fn is_expanded(&self, id: GroupId) -> bool {
        !self.collapsed.contains(&id)
    }

    pub fn set_expanded(&mut self, id: GroupId, expanded: bool) -> bool {
        if expanded {
            self.clear_override(id)
        } else {
            self.collapsed.insert(id)
        }
    }

    /// Restores the default expanded state for this group.
    pub fn clear_override(&mut self, id: GroupId) -> bool {
        self.collapsed.remove(&id)
    }

    /// Restores the default expanded state for all groups.
    pub fn clear_overrides(&mut self) -> bool {
        let changed = !self.collapsed.is_empty();
        self.collapsed.clear();
        changed
    }

    pub fn toggle(&mut self, id: GroupId) -> bool {
        let expanded = !self.is_expanded(id);
        self.set_expanded(id, expanded);
        expanded
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GroupSortPolicy {
    #[default]
    ByFirstMember,
    ByGroupValue(SortDirection),
}

/// The visible half-open rank interval of a group, including its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupSpan {
    pub id: GroupId,
    pub depth: u16,
    pub start_rank: ViewRank,
    pub end_rank: ViewRank,
}

#[derive(Clone, Debug, Default)]
pub struct GroupSpanIndex {
    spans_by_depth: Vec<Vec<GroupSpan>>,
}

impl GroupSpanIndex {
    pub fn new(spans_by_depth: Vec<Vec<GroupSpan>>) -> Result<Self, PlanError> {
        if spans_by_depth.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        for (depth, spans) in spans_by_depth.iter().enumerate() {
            let mut previous_end = ViewRank(0);
            for span in spans {
                if usize::from(span.depth) != depth
                    || span.start_rank < previous_end
                    || span.start_rank >= span.end_rank
                {
                    return Err(PlanError::InvalidGroupSpans);
                }
                previous_end = span.end_rank;
            }
        }
        Ok(Self { spans_by_depth })
    }

    pub fn spans_by_depth(&self) -> &[Vec<GroupSpan>] {
        &self.spans_by_depth
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StickyLayer {
    pub id: GroupId,
    pub rank: ViewRank,
    pub depth: u16,
    pub offset_start_subpx: i64,
    pub offset_end_subpx: i64,
    pub clip_start_subpx: u64,
    pub clip_end_subpx: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StickyPushOff {
    pub id: GroupId,
    pub outgoing_visible_subpx: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StickyStack {
    layers: [StickyLayer; MAX_GROUP_DEPTH],
    len: usize,
    pub sticky_inset_subpx: u64,
    pub outgoing: Option<StickyPushOff>,
    pub body_occluded: bool,
}

impl StickyStack {
    pub fn layers(&self) -> &[StickyLayer] {
        &self.layers[..self.len]
    }
}

/// Finds sticky headers and their clipped offsets relative to the body top without allocating.
pub fn sticky_stack_at(
    axis: &RowAxis,
    spans_by_depth: &[Vec<GroupSpan>],
    scroll_y: SubPx,
    body_height: u64,
    max_sticky_depth: u8,
) -> StickyStack {
    let mut stack = StickyStack::default();
    let mut enclosing = ViewRank(0)..ViewRank(axis.len());
    let body_height = body_height.min(i64::MAX as u64);
    let cap = usize::from(max_sticky_depth).min(MAX_GROUP_DEPTH);
    for spans in spans_by_depth.iter().take(cap) {
        let slot = stack.sticky_inset_subpx;
        if slot >= body_height {
            break;
        }
        let Some((rank, _)) = axis.locate(SubPx(scroll_y.0.saturating_add(slot))) else {
            break;
        };
        let rank = ViewRank(rank);
        let idx = spans.partition_point(|span| span.start_rank <= rank);
        let Some(span) = idx.checked_sub(1).and_then(|idx| spans.get(idx)) else {
            break;
        };
        if rank >= span.end_rank
            || span.start_rank < enclosing.start
            || span.end_rank > enclosing.end
        {
            break;
        }
        let Some((end, height)) = axis
            .prefix(span.end_rank.0)
            .zip(axis.height_at(span.start_rank.0))
        else {
            break;
        };
        let limit = end.0.saturating_sub(scroll_y.0);
        let ideal_end = slot.saturating_add(u64::from(height));
        let offset_end = limit.min(ideal_end);
        let clip_end = offset_end.min(body_height);
        enclosing = span.start_rank..span.end_rank;
        stack.layers[stack.len] = StickyLayer {
            id: span.id,
            rank: span.start_rank,
            depth: span.depth,
            offset_start_subpx: (i128::from(offset_end) - i128::from(height)) as i64,
            offset_end_subpx: i64::try_from(offset_end).unwrap_or(i64::MAX),
            clip_start_subpx: slot,
            clip_end_subpx: clip_end,
        };
        stack.len += 1;
        stack.sticky_inset_subpx = clip_end;
        if offset_end < ideal_end {
            stack.outgoing = Some(StickyPushOff {
                id: span.id,
                outgoing_visible_subpx: clip_end - slot,
            });
            break;
        }
    }
    stack.body_occluded = body_height != 0 && stack.sticky_inset_subpx == body_height;
    stack
}
