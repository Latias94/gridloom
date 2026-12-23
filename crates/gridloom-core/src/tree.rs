//! DAG-safe CSR `TreeIndex`, explicit boolean expansion overrides, and ancestor-preserving visibility.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::error::TopologyError;
use crate::id::{FilterId, OccurrenceId, RowId, Slot};
use crate::plan::{ParentMatchPolicy, TriMatch};
use crate::source::{Read, SubtreeCoverage, TreeNodeMeta, TreeTopologySource};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExpandDepth {
    #[default]
    None,
    All,
    Levels(u32),
}

impl ExpandDepth {
    pub const fn expands(self, depth: u16) -> bool {
        self.expands_at_depth(depth as u32)
    }

    const fn expands_at_depth(self, depth: u32) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Levels(levels) => depth < levels,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Keep {
    Yes,
    No,
    Unknown,
}

impl Keep {
    const fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Yes, _) | (_, Self::Yes) => Self::Yes,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::No, Self::No) => Self::No,
        }
    }
}

/// Resident topology in parent-before-child preorder, with CSR child lists.
#[derive(Debug)]
pub struct TreeIndex {
    occurrences: Vec<OccurrenceId>,
    rows: Vec<RowId>,
    parent_slot: Vec<Option<u32>>,
    depths: Vec<u32>,
    subtree_end: Vec<u32>,
    child_offsets: Vec<u32>,
    children: Vec<u32>,
    roots: Vec<u32>,
    child_coverage: Vec<SubtreeCoverage>,
    has_children: Vec<bool>,
    occ_to_slot: BTreeMap<OccurrenceId, u32>,
}

impl TreeIndex {
    /// Indexes an exact dense set of readable occurrence slots from `topo`.
    /// Every indexed non-root must have its parent in those slots.
    pub fn from_topology(topo: &dyn TreeTopologySource) -> Result<Self, TopologyError> {
        if !topo.is_complete() {
            return Err(TopologyError::IncompleteTopology);
        }
        let exact = topo
            .occurrence_count()
            .exact()
            .ok_or(TopologyError::IncompleteTopology)?;
        let count = u32::try_from(exact)
            .ok()
            .filter(|&n| n < u32::MAX)
            .ok_or(TopologyError::OccurrenceCountLimit)?;
        let mut nodes = Vec::new();
        let mut original_slots = BTreeMap::new();
        for ordinal in 0..count {
            let Read::Value(node) = topo.occurrence_at(ordinal) else {
                return Err(TopologyError::IncompleteTopology);
            };
            if original_slots
                .insert(node.occurrence, nodes.len() as u32)
                .is_some()
            {
                return Err(TopologyError::DuplicateOccurrence(node.occurrence));
            }
            nodes.push(node);
        }

        let parents = nodes
            .iter()
            .map(|node| {
                node.parent
                    .map(|parent| {
                        original_slots
                            .get(&parent)
                            .copied()
                            .ok_or(TopologyError::MissingParent {
                                occurrence: node.occurrence,
                                parent,
                            })
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        drop(original_slots);
        validate_acyclic(&nodes, &parents)?;
        let original = ChildLists::new(&nodes, &parents);
        drop(parents);

        let len = nodes.len();
        let mut index = Self {
            occurrences: Vec::with_capacity(len),
            rows: Vec::with_capacity(len),
            parent_slot: Vec::with_capacity(len),
            depths: Vec::with_capacity(len),
            subtree_end: Vec::with_capacity(len),
            child_offsets: Vec::with_capacity(len + 1),
            children: vec![0; original.slots.len()],
            roots: Vec::with_capacity(original.roots.len()),
            child_coverage: Vec::with_capacity(len),
            has_children: Vec::with_capacity(len),
            occ_to_slot: BTreeMap::new(),
        };
        index.child_offsets.push(0);

        let mut walk = Vec::new();
        for &root in &original.roots {
            let children = original.children(root);
            let slot = index.push_node(nodes[root as usize], None, 0, children.len());
            index.roots.push(slot);
            walk.push((slot, children.iter().enumerate()));
            loop {
                let depth = walk.len();
                let Some((parent, siblings)) = walk.last_mut() else {
                    break;
                };
                if let Some((offset, &child)) = siblings.next() {
                    let parent = *parent;
                    let dest = index.child_offsets[parent as usize] as usize + offset;
                    let children = original.children(child);
                    let slot =
                        index.push_node(nodes[child as usize], Some(parent), depth, children.len());
                    index.children[dest] = slot;
                    walk.push((slot, children.iter().enumerate()));
                } else {
                    index.subtree_end[*parent as usize] = index.len() as u32;
                    walk.pop();
                }
            }
        }
        Ok(index)
    }

    fn push_node(
        &mut self,
        node: TreeNodeMeta,
        parent: Option<u32>,
        depth: usize,
        child_count: usize,
    ) -> u32 {
        let slot = self.len() as u32;
        self.occurrences.push(node.occurrence);
        self.rows.push(node.row);
        self.parent_slot.push(parent);
        self.depths.push(depth as u32);
        self.subtree_end.push(0);
        self.child_offsets
            .push(self.child_offsets[slot as usize] + child_count as u32);
        self.child_coverage.push(node.child_coverage);
        self.has_children
            .push(node.has_children || child_count != 0);
        self.occ_to_slot.insert(node.occurrence, slot);
        slot
    }

    pub fn len(&self) -> usize {
        self.occurrences.len()
    }

    pub fn is_empty(&self) -> bool {
        self.occurrences.is_empty()
    }

    pub fn slot_of(&self, occurrence: OccurrenceId) -> Option<Slot> {
        self.occ_to_slot.get(&occurrence).copied().map(Slot)
    }

    pub fn occurrence(&self, slot: Slot) -> Option<OccurrenceId> {
        self.occurrences.get(slot.0 as usize).copied()
    }

    pub fn row(&self, slot: Slot) -> Option<RowId> {
        self.rows.get(slot.0 as usize).copied()
    }

    pub fn parent(&self, slot: Slot) -> Option<Slot> {
        self.parent_slot
            .get(slot.0 as usize)
            .copied()
            .flatten()
            .map(Slot)
    }

    /// Display depth, saturated at `u16::MAX`. Traversal and level expansion
    /// still use the full structural depth.
    pub fn depth(&self, slot: Slot) -> Option<u16> {
        self.structural_depth(slot)
            .map(|depth| u16::try_from(depth).unwrap_or(u16::MAX))
    }

    pub fn structural_depth(&self, slot: Slot) -> Option<u32> {
        self.depths.get(slot.0 as usize).copied()
    }

    pub fn subtree_end(&self, slot: Slot) -> Option<u32> {
        self.subtree_end.get(slot.0 as usize).copied()
    }

    pub fn children(&self, slot: Slot) -> Option<&[u32]> {
        let idx = slot.0 as usize;
        if idx >= self.occurrences.len() {
            return None;
        }
        Some(&self.children[self.child_range_unchecked(slot)])
    }

    fn child_range_unchecked(&self, slot: Slot) -> Range<usize> {
        let slot = slot.0 as usize;
        self.child_offsets[slot] as usize..self.child_offsets[slot + 1] as usize
    }

    pub fn has_children(&self, slot: Slot) -> Option<bool> {
        self.has_children.get(slot.0 as usize).copied()
    }

    pub fn child_coverage(&self, slot: Slot) -> Option<SubtreeCoverage> {
        self.child_coverage.get(slot.0 as usize).copied()
    }

    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    #[inline]
    pub(crate) fn row_unchecked(&self, slot: Slot) -> RowId {
        self.rows[slot.0 as usize]
    }

    #[inline]
    pub(crate) fn children_unchecked(&self, slot: Slot) -> &[u32] {
        &self.children[self.child_range_unchecked(slot)]
    }
}

fn validate_acyclic(nodes: &[TreeNodeMeta], parents: &[Option<u32>]) -> Result<(), TopologyError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit {
        Unseen,
        Visiting,
        Done,
    }

    let mut visits = vec![Visit::Unseen; nodes.len()];
    for start in 0..nodes.len() as u32 {
        let mut current = Some(start);
        while let Some(slot) = current {
            let slot = slot as usize;
            match visits[slot] {
                Visit::Unseen => visits[slot] = Visit::Visiting,
                Visit::Visiting => return Err(TopologyError::ParentCycle(nodes[slot].occurrence)),
                Visit::Done => break,
            }
            current = parents[slot];
        }
        let mut current = Some(start);
        while let Some(slot) = current {
            let slot = slot as usize;
            if visits[slot] != Visit::Visiting {
                break;
            }
            visits[slot] = Visit::Done;
            current = parents[slot];
        }
    }
    Ok(())
}

struct ChildLists {
    offsets: Vec<u32>,
    slots: Vec<u32>,
    roots: Vec<u32>,
}

impl ChildLists {
    fn new(nodes: &[TreeNodeMeta], parents: &[Option<u32>]) -> Self {
        let mut offsets = vec![0; nodes.len() + 1];
        let mut roots = Vec::new();
        for (slot, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                offsets[*parent as usize + 1] += 1;
            } else {
                roots.push(slot as u32);
            }
        }
        for slot in 1..offsets.len() {
            offsets[slot] += offsets[slot - 1];
        }

        let mut slots = vec![0; nodes.len() - roots.len()];
        let mut cursors = offsets[..nodes.len()].to_vec();
        for (slot, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                let cursor = &mut cursors[*parent as usize];
                slots[*cursor as usize] = slot as u32;
                *cursor += 1;
            }
        }

        let rank = |&slot: &u32| (nodes[slot as usize].sibling_rank, slot);
        roots.sort_unstable_by_key(rank);
        for range in offsets.windows(2) {
            slots[range[0] as usize..range[1] as usize].sort_unstable_by_key(rank);
        }
        Self {
            offsets,
            slots,
            roots,
        }
    }

    fn children(&self, slot: u32) -> &[u32] {
        let slot = slot as usize;
        &self.slots[self.offsets[slot] as usize..self.offsets[slot + 1] as usize]
    }
}

/// Controls how tree node disclosure behaves while a filter is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FilterExpandPolicy {
    /// Automatically expands ancestor paths leading to matched descendants in an isolated
    /// per-filter override scope, restoring base disclosure when the filter clears.
    #[default]
    AutoExpandAncestors,
    /// Preserves the user's base disclosure state while filtering. Matching descendants still
    /// retain their ancestor path, and toggling disclosure updates base state directly.
    PreserveExpansion,
}

#[derive(Clone, Debug, Default)]
pub struct TreeExpansionState {
    default_depth: ExpandDepth,
    filter_expand_policy: FilterExpandPolicy,
    base_overrides: BTreeMap<OccurrenceId, bool>,
    active_filter: Option<FilterId>,
    filter_overrides: BTreeMap<OccurrenceId, bool>,
    filter_collapse_all: bool,
    pending_base_toggles: BTreeSet<OccurrenceId>,
    pending_filter_toggles: BTreeSet<OccurrenceId>,
    visible_override_fresh: BTreeSet<OccurrenceId>,
}

impl TreeExpansionState {
    pub const fn new(default_depth: ExpandDepth) -> Self {
        Self {
            default_depth,
            filter_expand_policy: FilterExpandPolicy::AutoExpandAncestors,
            base_overrides: BTreeMap::new(),
            active_filter: None,
            filter_overrides: BTreeMap::new(),
            filter_collapse_all: false,
            pending_base_toggles: BTreeSet::new(),
            pending_filter_toggles: BTreeSet::new(),
            visible_override_fresh: BTreeSet::new(),
        }
    }

    /// Explicit base disclosure intent, independent of temporary filter overrides.
    pub fn base_overrides(&self) -> impl Iterator<Item = (OccurrenceId, bool)> + '_ {
        self.base_overrides
            .iter()
            .map(|(&occ, &expanded)| (occ, expanded))
    }

    pub(crate) fn replace_base_overrides(
        &mut self,
        entries: impl IntoIterator<Item = (OccurrenceId, bool)>,
    ) -> bool {
        let next = entries.into_iter().collect();
        if self.base_overrides == next && self.pending_base_toggles.is_empty() {
            return false;
        }
        self.base_overrides = next;
        self.pending_base_toggles.clear();
        if !self.use_filter_scope() {
            self.visible_override_fresh.clear();
            self.visible_override_fresh
                .extend(self.base_overrides.keys().copied());
        }
        true
    }

    pub(crate) fn default_depth(&self) -> ExpandDepth {
        self.default_depth
    }
    pub(crate) fn set_default_depth(&mut self, depth: ExpandDepth) {
        self.default_depth = depth;
    }
    pub(crate) fn retain_overrides(&mut self, mut keep: impl FnMut(OccurrenceId) -> bool) -> usize {
        let identities: BTreeSet<_> = self
            .base_overrides
            .keys()
            .chain(self.filter_overrides.keys())
            .chain(&self.pending_base_toggles)
            .chain(&self.pending_filter_toggles)
            .copied()
            .collect();
        identities
            .into_iter()
            .filter(|&occ| !keep(occ) && self.clear_override(occ))
            .count()
    }
    pub(crate) fn clear_overrides(&mut self) -> bool {
        let changed = self.filter_collapse_all
            || !self.base_overrides.is_empty()
            || !self.filter_overrides.is_empty()
            || !self.pending_base_toggles.is_empty()
            || !self.pending_filter_toggles.is_empty();
        self.reset_for_source_switch(self.default_depth);
        changed
    }
    pub const fn filter_expand_policy(&self) -> FilterExpandPolicy {
        self.filter_expand_policy
    }

    #[must_use]
    pub fn with_filter_expand_policy(mut self, policy: FilterExpandPolicy) -> Self {
        self.set_filter_expand_policy(policy);
        self
    }

    pub fn set_filter_expand_policy(&mut self, policy: FilterExpandPolicy) -> bool {
        if self.filter_expand_policy == policy {
            return false;
        }
        self.filter_expand_policy = policy;
        self.filter_overrides.clear();
        self.filter_collapse_all = false;
        self.pending_filter_toggles.clear();
        self.visible_override_fresh.clear();
        true
    }

    const fn use_filter_scope(&self) -> bool {
        self.active_filter.is_some()
            && matches!(
                self.filter_expand_policy,
                FilterExpandPolicy::AutoExpandAncestors
            )
    }

    pub fn sync_filter(&mut self, filter_id: Option<FilterId>) {
        if self.active_filter != filter_id {
            self.active_filter = filter_id;
            self.filter_overrides.clear();
            self.filter_collapse_all = false;
            self.pending_filter_toggles.clear();
            self.visible_override_fresh.clear();
        }
    }

    pub fn base_expanded(&self, occ: OccurrenceId, depth: u16) -> bool {
        self.base_expanded_at_depth(occ, u32::from(depth))
    }

    fn base_expanded_at_depth(&self, occ: OccurrenceId, depth: u32) -> bool {
        self.base_overrides
            .get(&occ)
            .copied()
            .unwrap_or_else(|| self.default_depth.expands_at_depth(depth))
    }

    pub fn is_expanded(
        &self,
        occ: OccurrenceId,
        depth: u16,
        has_kept_child: bool,
        filtering: bool,
    ) -> bool {
        self.expanded_at_depth(occ, u32::from(depth), has_kept_child, filtering)
    }

    pub(crate) fn expanded_at_depth(
        &self,
        occ: OccurrenceId,
        depth: u32,
        has_kept_child: bool,
        filtering: bool,
    ) -> bool {
        if filtering && self.filter_expand_policy == FilterExpandPolicy::AutoExpandAncestors {
            self.filter_overrides.get(&occ).copied().unwrap_or_else(|| {
                !self.filter_collapse_all
                    && (has_kept_child || self.base_expanded_at_depth(occ, depth))
            })
        } else {
            self.base_expanded_at_depth(occ, depth)
        }
    }

    pub fn set_expanded(&mut self, occ: OccurrenceId, expanded: bool) {
        if self.use_filter_scope() {
            self.pending_filter_toggles.remove(&occ);
            self.filter_overrides.insert(occ, expanded);
        } else {
            self.pending_base_toggles.remove(&occ);
            self.base_overrides.insert(occ, expanded);
        }
        self.visible_override_fresh.insert(occ);
    }

    pub(crate) fn fresh_visible_override(&self, occ: OccurrenceId) -> Option<bool> {
        if !self.visible_override_fresh.contains(&occ) {
            return None;
        }
        self.current_override(occ)
    }

    pub(crate) fn clear_visible_toggle_cache(&mut self) {
        self.visible_override_fresh.clear();
    }

    /// Queues an exact toggle in the active scope (base vs filter) to be resolved against
    /// true `u32` structural depth and live filter closure during the next `prepare` pass.
    /// Toggling twice cancels out cleanly, and switching filters preserves base pending toggles.
    pub fn queue_toggle(&mut self, occ: OccurrenceId) {
        let target = if self.use_filter_scope() {
            &mut self.pending_filter_toggles
        } else {
            &mut self.pending_base_toggles
        };
        if !target.remove(&occ) {
            target.insert(occ);
        }
    }

    pub(crate) fn has_pending_toggle_in_active_scope(&self, occ: OccurrenceId) -> bool {
        if self.use_filter_scope() {
            self.pending_filter_toggles.contains(&occ)
        } else {
            self.pending_base_toggles.contains(&occ)
        }
    }

    /// Resolves any queued base and filter toggles against the authoritative `TreeIndex`
    /// (`u32` structural depth) and the active filter + [`ParentMatchPolicy`] closure.
    pub(crate) fn resolve_pending_toggles(
        &mut self,
        index: &TreeIndex,
        matched: Option<&[TriMatch]>,
        policy: ParentMatchPolicy,
    ) {
        if self.pending_base_toggles.is_empty() && self.pending_filter_toggles.is_empty() {
            return;
        }
        let apply_filter_scope = matched.is_some()
            && self.filter_expand_policy == FilterExpandPolicy::AutoExpandAncestors;
        let need_filter = !self.pending_filter_toggles.is_empty() && apply_filter_scope;
        let closure = if need_filter {
            matched.map_or_else(Vec::new, |matched| filter_closure(index, matched))
        } else {
            Vec::new()
        };
        let mut include_subtrees = vec![false; index.len()];
        if need_filter {
            for slot in 0..index.len() {
                let inherited =
                    index.parent_slot[slot].is_some_and(|parent| include_subtrees[parent as usize]);
                include_subtrees[slot] = inherited
                    || (policy == ParentMatchPolicy::IncludeSubtree
                        && matched.is_some_and(|m| own_match(m, slot) == TriMatch::True));
            }
        }
        let pending_base = core::mem::take(&mut self.pending_base_toggles);
        for occ in pending_base {
            let Some(&slot_u32) = index.occ_to_slot.get(&occ) else {
                continue;
            };
            let cur = self.base_expanded_at_depth(occ, index.depths[slot_u32 as usize]);
            self.base_overrides.insert(occ, !cur);
        }
        let pending_filter = core::mem::take(&mut self.pending_filter_toggles);
        if apply_filter_scope {
            for occ in pending_filter {
                let Some(&slot_u32) = index.occ_to_slot.get(&occ) else {
                    continue;
                };
                let idx = slot_u32 as usize;
                let state = closure.get(idx).copied().unwrap_or(Closure {
                    keep: Keep::Yes,
                    has_kept_child: false,
                });
                let has_child_slots = !index.child_range_unchecked(Slot(slot_u32)).is_empty();
                let has_kept_child =
                    state.has_kept_child || (include_subtrees[idx] && has_child_slots);
                let cur = self.expanded_at_depth(occ, index.depths[idx], has_kept_child, true);
                self.filter_overrides.insert(occ, !cur);
            }
        }
    }

    pub(crate) fn remote_expanded(
        &mut self,
        occ: OccurrenceId,
        depth: u32,
        has_kept_child: bool,
        filtering: bool,
    ) -> bool {
        if self.pending_base_toggles.remove(&occ) {
            let current = self.base_expanded_at_depth(occ, depth);
            self.base_overrides.insert(occ, !current);
        }
        let expanded = self.expanded_at_depth(occ, depth, has_kept_child, filtering);
        if filtering
            && self.filter_expand_policy == FilterExpandPolicy::AutoExpandAncestors
            && self.pending_filter_toggles.remove(&occ)
        {
            self.filter_overrides.insert(occ, !expanded);
            return !expanded;
        }
        expanded
    }

    /// While filtering under [`FilterExpandPolicy::AutoExpandAncestors`], reopens auto-expanded
    /// paths without changing the base.
    pub fn expand_all(&mut self) {
        self.visible_override_fresh.clear();
        if self.use_filter_scope() {
            self.pending_filter_toggles.clear();
            self.filter_collapse_all = false;
            self.filter_overrides.retain(|_, expanded| *expanded);
        } else {
            self.pending_base_toggles.clear();
            self.default_depth = ExpandDepth::All;
            self.base_overrides.clear();
        }
    }

    pub fn collapse_all(&mut self, ancestors_to_close: &[OccurrenceId]) {
        self.visible_override_fresh.clear();
        if self.use_filter_scope() {
            self.pending_filter_toggles.clear();
            self.filter_collapse_all = true;
            self.filter_overrides.clear();
            self.filter_overrides
                .extend(ancestors_to_close.iter().map(|&occ| (occ, false)));
        } else {
            self.pending_base_toggles.clear();
            self.default_depth = ExpandDepth::None;
            self.base_overrides.clear();
        }
    }

    /// Returns the explicit override recorded for `occ` in the active scope, if any.
    pub fn current_override(&self, occ: OccurrenceId) -> Option<bool> {
        if self.use_filter_scope() {
            self.filter_overrides.get(&occ).copied()
        } else {
            self.base_overrides.get(&occ).copied()
        }
    }

    /// Returns the currently synchronized filter scope.
    pub const fn active_filter(&self) -> Option<FilterId> {
        self.active_filter
    }

    /// Removes all expansion overrides and pending toggles for `occ` across both base and filter scopes.
    pub fn clear_override(&mut self, occ: OccurrenceId) -> bool {
        let removed_base = self.base_overrides.remove(&occ).is_some();
        let removed_filter = self.filter_overrides.remove(&occ).is_some();
        let removed_pending_base = self.pending_base_toggles.remove(&occ);
        let removed_pending_filter = self.pending_filter_toggles.remove(&occ);
        self.visible_override_fresh.remove(&occ);
        removed_base || removed_filter || removed_pending_base || removed_pending_filter
    }

    /// Resets per-dataset overrides while restoring the configured default expand depth.
    pub fn reset_for_source_switch(&mut self, configured_default: ExpandDepth) {
        self.default_depth = configured_default;
        self.base_overrides.clear();
        self.filter_overrides.clear();
        self.filter_collapse_all = false;
        self.pending_base_toggles.clear();
        self.pending_filter_toggles.clear();
        self.visible_override_fresh.clear();
    }
}

/// Structural and filter-visible child presence for a projected row or tree node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChildPresence {
    /// Leaf row with no children.
    #[default]
    None,
    /// Structurally has children, all of which are excluded by the active filter.
    FilteredOut,
    /// Has at least one child present in the active view (or unloaded children in a remote tree).
    Present,
}

impl ChildPresence {
    /// Returns `true` when the row has structural children (even if currently filtered out).
    pub const fn has_structural(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` when at least one child survives the active filter.
    pub const fn has_kept(self) -> bool {
        matches!(self, Self::Present)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleTreeNode {
    pub slot: Slot,
    pub occurrence: OccurrenceId,
    pub row: RowId,
    pub parent: Option<OccurrenceId>,
    pub depth: u16,
    pub structural_depth: u32,
    pub group_depth: u16,
    pub direct_match: bool,
    pub children: ChildPresence,
    pub expanded: bool,
    pub keep: Keep,
}

impl VisibleTreeNode {
    /// Returns `true` when the node structurally has children.
    pub const fn has_children(&self) -> bool {
        self.children.has_structural()
    }

    /// Returns `true` when at least one child survives the active filter.
    pub const fn has_kept_children(&self) -> bool {
        self.children.has_kept()
    }
}

#[derive(Clone, Copy)]
struct Closure {
    keep: Keep,
    has_kept_child: bool,
}

fn own_match(matched: &[TriMatch], slot: usize) -> TriMatch {
    matched.get(slot).copied().unwrap_or(TriMatch::Unknown)
}

fn filter_closure(index: &TreeIndex, matched: &[TriMatch]) -> Vec<Closure> {
    let mut closure = vec![
        Closure {
            keep: Keep::No,
            has_kept_child: false
        };
        index.len()
    ];
    for slot in (0..index.len()).rev() {
        let own_keep = match own_match(matched, slot) {
            TriMatch::True => Keep::Yes,
            TriMatch::False if index.child_coverage[slot] == SubtreeCoverage::Complete => Keep::No,
            TriMatch::False | TriMatch::Unknown => Keep::Unknown,
        };
        let keep = closure[slot].keep.union(own_keep);
        closure[slot].keep = keep;
        if keep != Keep::No
            && let Some(parent) = index.parent_slot[slot]
        {
            let parent = &mut closure[parent as usize];
            parent.keep = parent.keep.union(keep);
            parent.has_kept_child = true;
        }
    }
    closure
}

/// Flattens the visible forest. Matches and optional sibling sort ranks are
/// indexed by canonical slot; a missing match is treated as unknown.
pub fn flatten_tree(
    index: &TreeIndex,
    expansion: &TreeExpansionState,
    matched: Option<&[TriMatch]>,
    policy: ParentMatchPolicy,
    sibling_order: Option<&[u32]>,
) -> Vec<VisibleTreeNode> {
    let closure = matched.map_or_else(Vec::new, |matched| filter_closure(index, matched));
    let sorted = sibling_order.map(|ranks| {
        let mut roots = index.roots.clone();
        let mut children = index.children.clone();
        let rank = |&slot: &u32| (ranks.get(slot as usize).copied().unwrap_or(u32::MAX), slot);
        roots.sort_unstable_by_key(rank);
        for slot in 0..index.len() as u32 {
            children[index.child_range_unchecked(Slot(slot))].sort_unstable_by_key(rank);
        }
        (roots, children)
    });
    let (roots, children) = sorted.as_ref().map_or(
        (index.roots.as_slice(), index.children.as_slice()),
        |(roots, children)| (roots.as_slice(), children.as_slice()),
    );

    let mut visible = Vec::new();
    let mut walk = vec![(roots.iter(), false)];
    while let Some((siblings, inherited)) = walk.last_mut() {
        let Some(&slot) = siblings.next() else {
            walk.pop();
            continue;
        };
        let direct_match =
            matched.is_none_or(|matched| own_match(matched, slot as usize) == TriMatch::True);
        let include_subtree =
            *inherited || (policy == ParentMatchPolicy::IncludeSubtree && direct_match);
        let state = closure.get(slot as usize).copied().unwrap_or(Closure {
            keep: Keep::Yes,
            has_kept_child: false,
        });
        let keep = if include_subtree {
            Keep::Yes
        } else {
            state.keep
        };
        if keep == Keep::No {
            continue;
        }
        let slot = Slot(slot);
        let idx = slot.0 as usize;
        let occurrence = index.occurrences[idx];
        let has_children = index.has_children[idx];
        let child_slots = &children[index.child_range_unchecked(slot)];
        let has_kept_child = state.has_kept_child || (include_subtree && !child_slots.is_empty());
        let structural_depth = index.depths[idx];
        let expanded = has_children
            && expansion.expanded_at_depth(
                occurrence,
                structural_depth,
                has_kept_child,
                matched.is_some(),
            );
        let children_state = if !has_children {
            ChildPresence::None
        } else if matched.is_some() && !has_kept_child {
            ChildPresence::FilteredOut
        } else {
            ChildPresence::Present
        };
        visible.push(VisibleTreeNode {
            slot,
            occurrence,
            row: index.rows[idx],
            parent: index.parent_slot[idx].map(|parent| index.occurrences[parent as usize]),
            depth: u16::try_from(structural_depth).unwrap_or(u16::MAX),
            structural_depth,
            group_depth: 0,
            direct_match,
            children: children_state,
            expanded,
            keep,
        });
        if expanded && !child_slots.is_empty() {
            walk.push((child_slots.iter(), include_subtree));
        }
    }
    visible
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::source::Count;

    #[derive(Debug)]
    pub(crate) struct TestTopology<'a>(pub(crate) &'a [TreeNodeMeta]);

    pub(crate) fn node(
        occurrence: u64,
        row: u64,
        parent: Option<u64>,
        sibling_rank: u32,
    ) -> TreeNodeMeta {
        TreeNodeMeta {
            occurrence: OccurrenceId(occurrence),
            row: RowId(row),
            parent: parent.map(OccurrenceId),
            sibling_rank,
            has_children: false,
            child_coverage: SubtreeCoverage::Complete,
        }
    }

    impl TestTopology<'_> {
        fn with_parent(
            &self,
            parent: Option<OccurrenceId>,
        ) -> impl Iterator<Item = TreeNodeMeta> + '_ {
            self.0
                .iter()
                .copied()
                .filter(move |node| node.parent == parent)
        }
    }

    impl TreeTopologySource for TestTopology<'_> {
        fn topology_revision(&self) -> u64 {
            1
        }

        fn occurrence_count(&self) -> Count {
            Count::Exact(self.0.len() as u64)
        }

        fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
            self.0
                .get(slot as usize)
                .copied()
                .map_or(Read::Missing, Read::Value)
        }

        fn root_count(&self) -> Count {
            Count::Exact(self.with_parent(None).count() as u64)
        }

        fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
            self.with_parent(None)
                .nth(index as usize)
                .map_or(Read::Missing, Read::Value)
        }

        fn child_count(&self, parent: OccurrenceId) -> Count {
            Count::Exact(self.with_parent(Some(parent)).count() as u64)
        }

        fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
            self.with_parent(Some(parent))
                .nth(index as usize)
                .map_or(Read::Missing, Read::Value)
        }

        fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
            self.0
                .iter()
                .copied()
                .find(|node| node.occurrence == occurrence)
                .map_or(Read::Missing, Read::Value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TestTopology, node};
    use super::*;

    fn occurrences(nodes: &[VisibleTreeNode]) -> Vec<u64> {
        nodes.iter().map(|node| node.occurrence.0).collect()
    }

    #[test]
    fn canonical_preorder_preserves_sibling_ranks_and_csr_ranges() {
        let nodes = [
            node(12, 12, Some(10), 1),
            node(22, 22, Some(20), 1),
            node(10, 10, None, 1),
            node(121, 121, Some(12), 0),
            node(11, 11, Some(10), 0),
            node(20, 20, None, 0),
            node(21, 21, Some(20), 0),
        ];
        let index = TreeIndex::from_topology(&TestTopology(&nodes)).unwrap();
        assert_eq!(index.len(), 7);
        assert!(!index.is_empty());
        assert_eq!(index.roots(), [0, 3]);
        assert_eq!(index.children(Slot(0)), Some([1, 2].as_slice()));
        assert_eq!(index.children(Slot(3)), Some([4, 5].as_slice()));
        assert_eq!(index.children(Slot(5)), Some([6].as_slice()));
        assert_eq!(index.children(Slot(6)), Some([].as_slice()));
        assert_eq!(index.has_children(Slot(5)), Some(true));
        assert_eq!(index.has_children(Slot(6)), Some(false));
        // P0-11: out-of-bounds / stale Slot returns None instead of panicking!
        assert_eq!(index.occurrence(Slot(999)), None);
        assert_eq!(index.children(Slot(999)), None);
        let expected = [
            (20, None, 0, 3),
            (21, Some(0), 1, 2),
            (22, Some(0), 1, 3),
            (10, None, 0, 7),
            (11, Some(3), 1, 5),
            (12, Some(3), 1, 7),
            (121, Some(5), 2, 7),
        ];
        for (slot, (occurrence, parent, depth, end)) in expected.into_iter().enumerate() {
            let slot = Slot(slot as u32);
            assert_eq!(index.occurrence(slot), Some(OccurrenceId(occurrence)));
            assert_eq!(index.row(slot), Some(RowId(occurrence)));
            assert_eq!(index.slot_of(OccurrenceId(occurrence)), Some(slot));
            assert_eq!(index.parent(slot), parent.map(Slot));
            assert_eq!(index.depth(slot), Some(depth));
            assert_eq!(index.subtree_end(slot), Some(end));
        }
    }

    #[test]
    fn invalid_topologies_report_duplicate_missing_parent_and_disconnected_cycle() {
        let root = node(1, 1, None, 0);
        let duplicate = [root, node(1, 2, None, 1)];
        assert_eq!(
            TreeIndex::from_topology(&TestTopology(&duplicate)).unwrap_err(),
            TopologyError::DuplicateOccurrence(OccurrenceId(1)),
        );

        let missing = [root, node(2, 2, Some(99), 0)];
        assert_eq!(
            TreeIndex::from_topology(&TestTopology(&missing)).unwrap_err(),
            TopologyError::MissingParent {
                occurrence: OccurrenceId(2),
                parent: OccurrenceId(99)
            },
        );

        let cycle = [root, node(2, 2, Some(3), 0), node(3, 3, Some(2), 0)];
        assert_eq!(
            TreeIndex::from_topology(&TestTopology(&cycle)).unwrap_err(),
            TopologyError::ParentCycle(OccurrenceId(2)),
        );
    }

    #[test]
    fn builds_and_filters_a_hundred_thousand_deep_chain_iteratively() {
        let count = 100_000_u32;
        let nodes = (0..count)
            .rev()
            .map(|slot| {
                node(
                    u64::from(slot),
                    u64::from(slot),
                    slot.checked_sub(1).map(u64::from),
                    0,
                )
            })
            .collect::<Vec<_>>();
        let index = TreeIndex::from_topology(&TestTopology(&nodes)).unwrap();
        let leaf = Slot(count - 1);
        assert_eq!(index.roots(), [0]);
        assert_eq!(index.depth(Slot(65_534)), Some(65_534));
        assert_eq!(index.depth(leaf), Some(u16::MAX));
        assert_eq!(index.parent(leaf), Some(Slot(count - 2)));
        assert_eq!(index.subtree_end(Slot(0)), Some(count));
        assert_eq!(index.subtree_end(Slot(count / 2)), Some(count));
        assert_eq!(index.subtree_end(leaf), Some(count));

        let expansion = TreeExpansionState::default();
        let policy = ParentMatchPolicy::PathOnly;
        assert_eq!(
            flatten_tree(&index, &expansion, None, policy, None).len(),
            1
        );
        let mut matched = vec![TriMatch::False; count as usize];
        matched[leaf.0 as usize] = TriMatch::True;
        let visible = flatten_tree(&index, &expansion, Some(&matched), policy, None);
        assert_eq!(visible.len(), count as usize);
        assert!(
            visible
                .iter()
                .enumerate()
                .all(|(slot, node)| node.slot == Slot(slot as u32) && node.keep == Keep::Yes)
        );
        assert!(!visible.last().unwrap().expanded);

        let expansion = TreeExpansionState::new(ExpandDepth::Levels(70_000));
        let visible = flatten_tree(&index, &expansion, None, policy, None);
        assert_eq!(visible.len(), 70_001);
        assert!(!visible.last().unwrap().expanded);
    }

    #[test]
    fn repeated_rows_have_independent_expansion_paths() {
        let nodes = [
            node(10, 10, None, 0),
            node(11, 99, Some(10), 0),
            node(12, 42, Some(11), 0),
            node(20, 20, None, 1),
            node(21, 99, Some(20), 0),
            node(22, 42, Some(21), 0),
        ];
        let index = TreeIndex::from_topology(&TestTopology(&nodes)).unwrap();
        let mut expansion = TreeExpansionState::new(ExpandDepth::Levels(1));
        assert_eq!(
            occurrences(&flatten_tree(
                &index,
                &expansion,
                None,
                ParentMatchPolicy::PathOnly,
                None
            )),
            [10, 11, 20, 21]
        );
        expansion.set_expanded(OccurrenceId(11), true);
        let left = flatten_tree(&index, &expansion, None, ParentMatchPolicy::PathOnly, None);
        assert_eq!(occurrences(&left), [10, 11, 12, 20, 21]);
        assert_eq!(
            (left[2].row, left[2].parent),
            (RowId(42), Some(OccurrenceId(11)))
        );
        expansion.set_expanded(OccurrenceId(11), false);
        expansion.set_expanded(OccurrenceId(21), true);
        let right = flatten_tree(&index, &expansion, None, ParentMatchPolicy::PathOnly, None);
        assert_eq!(occurrences(&right), [10, 11, 20, 21, 22]);
        assert_eq!(
            (right[4].row, right[4].parent),
            (RowId(42), Some(OccurrenceId(21)))
        );
    }

    #[test]
    fn filter_scope_is_reversible_without_altering_explicit_base_intent() {
        let mut expansion = TreeExpansionState::new(ExpandDepth::Levels(1));
        let closed = OccurrenceId(1);
        let opened = OccurrenceId(2);
        let untouched = OccurrenceId(3);
        expansion.set_expanded(closed, false);
        expansion.set_expanded(opened, true);
        assert!(expansion.base_expanded(opened, 2));
        assert!(!expansion.base_expanded(closed, 0));

        expansion.sync_filter(Some(FilterId(1)));
        assert!(expansion.is_expanded(closed, 0, true, true));
        expansion.set_expanded(closed, false);
        expansion.sync_filter(Some(FilterId(1)));
        assert!(!expansion.is_expanded(closed, 0, true, true));
        expansion.expand_all();
        assert!(expansion.is_expanded(closed, 0, true, true));
        expansion.collapse_all(&[closed, opened, untouched]);
        assert!(!expansion.is_expanded(opened, 2, true, true));
        assert!(expansion.base_expanded(opened, 2));

        expansion.sync_filter(Some(FilterId(2)));
        assert!(expansion.is_expanded(closed, 0, true, true));
        expansion.set_expanded(closed, true);
        expansion.sync_filter(None);
        assert!(!expansion.is_expanded(closed, 0, false, false));
        assert!(expansion.is_expanded(opened, 2, false, false));
        assert!(expansion.base_expanded(untouched, 0));
        assert!(!expansion.base_expanded(untouched, 1));

        expansion.collapse_all(&[]);
        assert!(!expansion.base_expanded(opened, 0));
        expansion.expand_all();
        assert!(expansion.base_expanded(closed, u16::MAX));
    }

    #[test]
    fn parent_match_policy_is_distinct_from_unknown_subtree_visibility() {
        let nodes = [
            node(0, 0, None, 0),
            node(1, 1, Some(0), 0),
            node(2, 2, Some(1), 0),
            node(3, 3, None, 1),
            TreeNodeMeta {
                child_coverage: SubtreeCoverage::Unknown,
                has_children: true,
                ..node(4, 4, Some(3), 0)
            },
            node(5, 5, None, 2),
            TreeNodeMeta {
                child_coverage: SubtreeCoverage::Partial,
                ..node(6, 6, None, 3)
            },
            node(7, 7, None, 4),
        ];
        let index = TreeIndex::from_topology(&TestTopology(&nodes)).unwrap();
        let mut expansion = TreeExpansionState::default();
        let mut matched = [TriMatch::False; 8];
        matched[0] = TriMatch::True;
        matched[7] = TriMatch::Unknown;
        let path = flatten_tree(
            &index,
            &expansion,
            Some(&matched),
            ParentMatchPolicy::PathOnly,
            None,
        );
        assert_eq!(occurrences(&path), [0, 3, 4, 6, 7]);
        assert_eq!(path[0].keep, Keep::Yes);
        assert!(!path[0].expanded);
        assert!(path[1..].iter().all(|node| node.keep == Keep::Unknown));
        assert!(path[1].expanded);
        assert!(path[2].has_children());
        assert_eq!(
            index.child_coverage(path[2].slot),
            Some(SubtreeCoverage::Unknown)
        );

        let include = ParentMatchPolicy::IncludeSubtree;
        let subtree = flatten_tree(&index, &expansion, Some(&matched), include, None);
        assert_eq!(occurrences(&subtree), [0, 1, 2, 3, 4, 6, 7]);
        assert!(subtree[..3].iter().all(|node| node.keep == Keep::Yes));

        expansion.sync_filter(Some(FilterId(7)));
        expansion.set_expanded(OccurrenceId(0), false);
        assert_eq!(
            occurrences(&flatten_tree(
                &index,
                &expansion,
                Some(&matched),
                include,
                None
            )),
            [0, 3, 4, 6, 7]
        );
    }
}
