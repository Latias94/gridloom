use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use super::{DirectMatch, PreparedRowInfo};
use crate::error::PlanError;
use crate::group::{
    GroupExpansionState, GroupNode, GroupSortPolicy, GroupSpan, GroupSpanIndex, GroupState,
};
use crate::id::{DisplayKey, GroupId, OccurrenceId, RowId, ViewRank};
use crate::plan::QuerySpec;
use crate::source::{DataSource, GroupValue};
use crate::tree::{ChildPresence, Keep, VisibleTreeNode};
use crate::units::SortDirection;

#[derive(Debug)]
pub(super) struct GroupedRows {
    pub(super) rows: Vec<PreparedRowInfo>,
    pub(super) tree_nodes: Vec<VisibleTreeNode>,
    pub(super) ranks: BTreeMap<DisplayKey, ViewRank>,
    pub(super) nodes: BTreeMap<GroupId, Arc<GroupNode>>,
    pub(super) spans: GroupSpanIndex,
    pub(super) members: Vec<DirectMatch>,
    pub(super) member_ranges: BTreeMap<GroupId, Range<usize>>,
}

pub(super) struct GroupRoot {
    pub(super) row: RowId,
    pub(super) visible: Range<usize>,
    pub(super) direct: Range<usize>,
}

#[derive(Default)]
struct Bucket {
    children: Vec<GroupId>,
    roots: Vec<GroupRoot>,
}

pub(super) enum GroupInput<'a> {
    Flat(&'a [DirectMatch]),
    Tree(&'a [VisibleTreeNode]),
}

pub(super) fn group_rows(
    source: &dyn DataSource,
    query: &QuerySpec,
    state: &mut GroupState,
    roots: impl Iterator<Item = GroupRoot>,
    input: GroupInput<'_>,
    matches: &[DirectMatch],
) -> Result<GroupedRows, PlanError> {
    state.apply_paths();
    let interner = &mut state.interner;
    let mut retained = interner.retention(&state.expansion)?;
    let mut top = Bucket::default();
    let mut buckets = BTreeMap::<GroupId, Bucket>::new();
    let mut nodes = BTreeMap::new();
    for root in roots {
        let mut parent = None;
        for &field in &query.group_by {
            let value = source
                .cell(root.row, field)
                .value()
                .ok_or(PlanError::IncompleteData)?;
            let id = interner.intern(
                GroupNode {
                    parent,
                    field,
                    value: match query.group_key_mode {
                        crate::GroupKeyMode::NumericCoalesce => GroupValue::from_cell(value),
                        crate::GroupKeyMode::TypedExact => GroupValue::from_cell_typed_exact(value),
                    },
                },
                &mut retained,
            )?;
            if let alloc::collections::btree_map::Entry::Vacant(entry) = buckets.entry(id) {
                entry.insert(Bucket::default());
                if let Some(parent) = parent {
                    buckets
                        .get_mut(&parent)
                        .expect("interned parent")
                        .children
                        .push(id);
                } else {
                    top.children.push(id);
                }
                nodes.insert(id, interner.shared_node(id));
            }
            parent = Some(id);
        }
        buckets
            .get_mut(&parent.expect("nonempty grouping"))
            .expect("interned group")
            .roots
            .push(root);
    }
    if let GroupSortPolicy::ByGroupValue(direction) = query.group_sort {
        for bucket in core::iter::once(&mut top).chain(buckets.values_mut()) {
            bucket.children.sort_unstable_by(|left, right| {
                let order = nodes[left].value.cmp(&nodes[right].value);
                match direction {
                    SortDirection::Ascending => order,
                    SortDirection::Descending => order.reverse(),
                }
            });
        }
    }
    interner.evict(retained);
    state.apply_paths();
    let expansion = &state.expansion;
    let mut emitter = Emitter {
        rows: Vec::new(),
        tree_nodes: Vec::new(),
        ranks: BTreeMap::new(),
        spans: vec![Vec::new(); query.group_by.len()],
        members: Vec::new(),
        member_ranges: BTreeMap::new(),
        buckets: &buckets,
        input,
        matches,
        expansion,
        indent: query.group_by.len() as u16,
    };
    for id in top.children {
        emitter.emit(id, 0, true);
    }
    Ok(GroupedRows {
        rows: emitter.rows,
        tree_nodes: emitter.tree_nodes,
        ranks: emitter.ranks,
        spans: GroupSpanIndex::new(emitter.spans)?,
        nodes,
        members: emitter.members,
        member_ranges: emitter.member_ranges,
    })
}

struct Emitter<'a> {
    rows: Vec<PreparedRowInfo>,
    tree_nodes: Vec<VisibleTreeNode>,
    ranks: BTreeMap<DisplayKey, ViewRank>,
    spans: Vec<Vec<GroupSpan>>,
    members: Vec<DirectMatch>,
    member_ranges: BTreeMap<GroupId, Range<usize>>,
    buckets: &'a BTreeMap<GroupId, Bucket>,
    input: GroupInput<'a>,
    matches: &'a [DirectMatch],
    expansion: &'a GroupExpansionState,
    indent: u16,
}

impl Emitter<'_> {
    fn rank(&self) -> ViewRank {
        ViewRank(self.rows.len() as u64)
    }

    fn push(&mut self, info: PreparedRowInfo) {
        self.ranks.insert(info.key, info.rank);
        self.rows.push(info);
    }

    fn emit(&mut self, id: GroupId, depth: u16, visible: bool) {
        let start_rank = self.rank();
        let start_member = self.members.len();
        let expanded = self.expansion.is_expanded(id);
        if visible {
            self.push(PreparedRowInfo {
                rank: start_rank,
                key: DisplayKey::Group(id),
                row: None,
                depth,
                structural_depth: 0,
                group_depth: depth,
                children: ChildPresence::Present,
                expanded,
                keep: Keep::Yes,
                direct_match: false,
            });
        }
        let bucket = &self.buckets[&id];
        for &child in &bucket.children {
            self.emit(child, depth + 1, visible && expanded);
        }
        for root in &bucket.roots {
            self.members
                .extend_from_slice(&self.matches[root.direct.clone()]);
            if visible && expanded {
                self.emit_root(root.visible.clone());
            }
        }
        self.member_ranges
            .insert(id, start_member..self.members.len());
        if visible {
            let end_rank = self.rank();
            self.spans[usize::from(depth)].push(GroupSpan {
                id,
                depth,
                start_rank,
                end_rank,
            });
        }
    }

    fn emit_root(&mut self, range: Range<usize>) {
        match self.input {
            GroupInput::Flat(rows) => {
                for entry in &rows[range] {
                    let mut info = PreparedRowInfo::flat(
                        self.rank(),
                        DisplayKey::Data(OccurrenceId::from_flat_row(entry.row)),
                        Some(entry.row),
                    );
                    info.depth = self.indent;
                    info.group_depth = self.indent;
                    self.push(info);
                }
            }
            GroupInput::Tree(nodes) => {
                for &node in &nodes[range] {
                    let node = VisibleTreeNode {
                        depth: node.depth.saturating_add(self.indent),
                        group_depth: self.indent,
                        ..node
                    };
                    self.push(PreparedRowInfo::tree(self.rank(), node));
                    self.tree_nodes.push(node);
                }
            }
        }
    }
}
