//! Client-side sort/filter/tree view materialization and immutable `PreparedView`.

mod body_map;
mod grouping;
mod remote_tree;

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use body_map::BodyMap;
pub use body_map::PinnedRowSpec;
use grouping::{GroupInput, GroupRoot, GroupedRows, group_rows};
use remote_tree::remote_tree_segments_equal;
pub use remote_tree::{RemoteTreeBudgets, RemoteTreeSegment};
use remote_tree::{RemoteTreeRows, prepare_remote_tree};

use crate::error::{GridError, OverflowError, PlanError};
use crate::group::{GroupNode, GroupSpanIndex, GroupState, group_path};
use crate::id::{
    DisplayKey, FieldId, FrameToken, GroupId, OccurrenceId, PageRoute, RowId, Slot, SourceId,
    ViewRank,
};
use crate::plan::{
    CompiledFilter, ExecutionPlan, FilterExpr, QuerySpec, SortKeySpec, SortSpec, StageExecutor,
    TriMatch, compare_read_cells,
};
use crate::selection::MatchMembership;
use crate::source::{
    CellValue, Count, DataCoverage, DataSource, GroupValue, Read, TreeTopologySource,
};
use crate::tree::{
    ChildPresence, Keep, TreeExpansionState, TreeIndex, VisibleTreeNode, flatten_tree,
};
use crate::units::VerticalBand;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ViewEpochs {
    pub instance_id: u64,
    pub query_epoch: u64,
    pub paging_epoch: u64,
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
    pub structural_depth: u32,
    pub group_depth: u16,
    pub direct_match: bool,
    pub children: ChildPresence,
    pub expanded: bool,
    pub keep: Keep,
}

impl PreparedRowInfo {
    /// Returns `true` when the row structurally has children.
    pub const fn has_children(&self) -> bool {
        self.children.has_structural()
    }

    /// Returns `true` when at least one child survives the active filter.
    pub const fn has_kept_children(&self) -> bool {
        self.children.has_kept()
    }

    fn flat(rank: ViewRank, key: DisplayKey, row: Option<RowId>) -> Self {
        Self {
            rank,
            key,
            row,
            depth: 0,
            structural_depth: 0,
            group_depth: 0,
            direct_match: row.is_some(),
            children: ChildPresence::None,
            expanded: false,
            keep: if row.is_some() {
                Keep::Yes
            } else {
                Keep::Unknown
            },
        }
    }

    fn tree(rank: ViewRank, node: VisibleTreeNode) -> Self {
        Self {
            rank,
            key: DisplayKey::Data(node.occurrence),
            row: Some(node.row),
            depth: node.depth,
            structural_depth: node.structural_depth,
            group_depth: node.group_depth,
            direct_match: node.direct_match,
            children: node.children,
            expanded: node.expanded,
            keep: node.keep,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirectMatch {
    pub occurrence: OccurrenceId,
    pub row: RowId,
}

impl DirectMatch {
    fn flat(row: RowId) -> Self {
        Self {
            occurrence: OccurrenceId::from_flat_row(row),
            row,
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
    Grouped(GroupedRows),
    RemoteTree(RemoteTreeRows),
}

#[derive(Debug)]
pub struct PreparedView {
    token: FrameToken,
    plan: ExecutionPlan,
    query: QuerySpec,
    data_coverage: DataCoverage,
    source_count: Count,
    snapshot_rev: u64,
    has_unknown_filter_matches: bool,
    direct_matches: Option<Vec<DirectMatch>>,
    direct_match_rows: Option<Vec<RowId>>,
    raw_row_count: u64,
    body: BodyMap,
    is_tree: bool,
    rows: PreparedRows,
}

impl PreparedView {
    pub const fn token(&self) -> FrameToken {
        self.token
    }

    /// Share the display-order contract across both hosts. Resource budgets and
    /// frame-only changes must not invalidate visual coordinates.
    pub(crate) fn reconcile_view_epoch(
        &mut self,
        previous: Option<&Self>,
        order_dirty: bool,
    ) -> u64 {
        let changed = order_dirty
            || previous.is_none_or(|prev| {
                let before = prev.token;
                let after = self.token;
                let data_changed = before.data_rev != after.data_rev
                    || before.topology_rev != after.topology_rev
                    || before.semantic_rev != after.semantic_rev
                    || before.membership_rev != after.membership_rev;
                before.source != after.source
                    || before.order_rev != after.order_rev
                    || (data_changed
                        && (after.order_rev.is_none()
                            || !self.query.sort.is_empty()
                            || self.query.filter.is_some()
                            || !self.query.group_by.is_empty()
                            || !self.body.top.is_empty()
                            || !self.body.bottom.is_empty()
                            || self.is_tree))
                    || prev.row_count() != self.row_count()
                    || self.pin_order_changed(prev)
                    || self.group_spans().map(GroupSpanIndex::spans_by_depth)
                        != prev.group_spans().map(GroupSpanIndex::spans_by_depth)
                    || self.paging_epoch() != prev.paging_epoch()
                    || !remote_tree_segments_equal(prev, self)
            });
        let epoch = previous.map_or(0, Self::view_epoch);
        self.token.view_epoch = epoch.saturating_add(u64::from(changed || epoch == 0));
        self.token.view_epoch
    }

    pub const fn plan(&self) -> ExecutionPlan {
        self.plan
    }

    pub const fn query(&self) -> &QuerySpec {
        &self.query
    }

    pub const fn query_epoch(&self) -> u64 {
        self.token.query_epoch
    }

    pub const fn paging_epoch(&self) -> u64 {
        self.token.paging_epoch
    }

    /// Returns the backend snapshot revision captured when this view was prepared.
    ///
    /// Pass this value (not `token().data_rev`) to [`PageKey::snapshot_rev`](crate::PageKey::snapshot_rev)
    /// and [`PageRequestTracker::accept`](crate::PageRequestTracker::accept) so page backfills within
    /// the same logical snapshot do not cancel sibling in-flight page requests.
    pub const fn snapshot_revision(&self) -> u64 {
        self.snapshot_rev
    }

    pub const fn view_epoch(&self) -> u64 {
        self.token.view_epoch
    }

    pub const fn data_coverage(&self) -> DataCoverage {
        self.data_coverage
    }

    pub(crate) fn raw_count(&self) -> Count {
        self.source_count
    }

    pub(crate) fn reconcile_epochs(&mut self, prev: Option<&Self>) {
        let Some(prev) = prev else { return };
        let membership_rev_changed = prev.token.membership_rev != self.token.membership_rev;
        let semantic_changed = prev.token.semantic_rev != self.token.semantic_rev;
        let topology_changed = prev.token.topology_rev != self.token.topology_rev;
        let order_changed = prev.token.order_rev != self.token.order_rev;
        let data_changed = prev.token.data_rev != self.token.data_rev;
        let source_changed = prev.token.source != self.token.source;
        let filter_changed = prev.query.filter != self.query.filter;
        let count_changed = count_proves_membership_change(prev.source_count, self.source_count);
        let membership_changed = match (&prev.direct_match_rows, &self.direct_match_rows) {
            (Some(before), Some(after)) => before != after,
            _ => {
                membership_rev_changed
                    || count_changed
                    || ((self.query.filter.is_some() || self.token.membership_rev.is_none())
                        && (data_changed || topology_changed || order_changed))
            }
        };
        let changed = source_changed
            || filter_changed
            || (semantic_changed
                && self
                    .query
                    .filter
                    .as_ref()
                    .is_some_and(|(_, filter)| FilterExpr::contains_custom(filter)))
            || membership_changed;
        self.token.query_epoch = prev.query_epoch().saturating_add(u64::from(changed));
        let paging_changed = source_changed
            || filter_changed
            || membership_rev_changed
            || count_changed
            || topology_changed
            || semantic_changed
            || order_changed
            || (prev.snapshot_rev != self.snapshot_rev
                && (prev.token.order_rev.is_none() || self.token.order_rev.is_none()))
            || self.remote_routes_changed(prev);
        self.token.paging_epoch = prev
            .paging_epoch()
            .saturating_add(u64::from(paging_changed));
    }

    fn remote_routes_changed(&self, prev: &Self) -> bool {
        use StageExecutor::Remote;
        self.plan.grouping != prev.plan.grouping
            || (self.plan.grouping == Remote
                && (self.query.group_by != prev.query.group_by
                    || self.query.group_sort != prev.query.group_sort
                    || self.query.group_key_mode != prev.query.group_key_mode))
            || self.plan.tree != prev.plan.tree
            || self.plan.filter != prev.plan.filter
            || self.plan.sort != prev.plan.sort
            || self.plan.seek != prev.plan.seek
            || (self.plan.seek == Remote && self.query.seek_ordinal != prev.query.seek_ordinal)
            || (self.plan.sort == Remote && self.query.sort != prev.query.sort)
            || (self.plan.tree == Remote
                && self.query.parent_match_policy != prev.query.parent_match_policy)
    }

    /// Materialized direct matches, independent of folding. For identity-flat views
    /// use the lease's rows; remote tree leases cannot represent the full match set.
    pub fn direct_matches(&self) -> Option<&[DirectMatch]> {
        self.direct_matches.as_deref()
    }

    /// Returns whether the row is confirmed as a direct match without a source lease.
    pub fn is_direct_match_row(&self, row: RowId) -> bool {
        self.row_membership(row) == MatchMembership::Matched
    }

    /// Reports membership in the committed direct-match set, independent of folding.
    /// Unmaterialized identity-flat rows and non-resident remote-tree rows return
    /// [`MatchMembership::Unknown`] rather than [`MatchMembership::NotMatched`].
    pub fn row_membership(&self, row: RowId) -> MatchMembership {
        if let PreparedRows::RemoteTree(tree) = &self.rows {
            if tree.direct_match_rows.binary_search(&row).is_ok()
                || self
                    .body
                    .top
                    .iter()
                    .chain(&self.body.bottom)
                    .any(|info| info.direct_match && info.row == Some(row))
            {
                return MatchMembership::Matched;
            }
            return if tree.resident_rows.binary_search(&row).is_ok()
                || self
                    .body
                    .top
                    .iter()
                    .chain(&self.body.bottom)
                    .any(|info| info.row == Some(row))
            {
                MatchMembership::NotMatched
            } else {
                MatchMembership::Unknown
            };
        }
        if let Some(rows) = self.direct_match_rows.as_deref() {
            return if rows.binary_search(&row).is_ok() {
                MatchMembership::Matched
            } else {
                MatchMembership::NotMatched
            };
        }
        if self
            .body
            .top
            .iter()
            .chain(&self.body.bottom)
            .any(|info| info.direct_match && info.row == Some(row))
        {
            MatchMembership::Matched
        } else {
            MatchMembership::Unknown
        }
    }

    pub(crate) fn has_complete_analytics_membership(&self) -> bool {
        self.data_coverage == DataCoverage::Complete
            && self.source_count.exact().is_some()
            && self.plan.tree != StageExecutor::Remote
            && !self.has_unknown_filter_matches
    }

    /// Group intervals in scrolling body coordinates, excluding rows moved into pins.
    pub fn group_spans(&self) -> Option<&GroupSpanIndex> {
        if let Some(spans) = &self.body.spans {
            return Some(spans);
        }
        match &self.rows {
            PreparedRows::Grouped(groups) => Some(&groups.spans),
            _ => None,
        }
    }

    pub fn group_node(&self, id: GroupId) -> Option<&GroupNode> {
        let PreparedRows::Grouped(groups) = &self.rows else {
            return None;
        };
        groups.nodes.get(&id).map(alloc::sync::Arc::as_ref)
    }

    pub fn group_path(&self, id: GroupId) -> Option<Vec<(FieldId, GroupValue)>> {
        group_path(id, |id| self.group_node(id))
    }

    pub fn group_direct_matches(&self, id: GroupId) -> Option<&[DirectMatch]> {
        let PreparedRows::Grouped(groups) = &self.rows else {
            return None;
        };
        let range = groups.member_ranges.get(&id)?;
        Some(&groups.members[range.clone()])
    }

    pub fn remote_tree_segments(&self) -> Option<&[RemoteTreeSegment]> {
        match &self.rows {
            PreparedRows::RemoteTree(rows) => Some(&rows.segments),
            _ => None,
        }
    }

    /// Number of rows in visual order: pinned top, scrolling body, pinned bottom.
    pub fn row_count(&self) -> u64 {
        self.body_count() + self.body.top.len() as u64 + self.body.bottom.len() as u64
    }

    pub fn body_count(&self) -> u64 {
        self.raw_row_count - self.body.excluded_ordinals.len() as u64
    }

    pub fn pinned_rows(&self, band: VerticalBand) -> &[PreparedRowInfo] {
        self.body.pins(band)
    }

    pub fn row_band(&self, rank: ViewRank) -> Option<VerticalBand> {
        (rank.0 < self.row_count()).then(|| {
            if rank.0 < self.body_start() {
                VerticalBand::PinnedTop
            } else if rank.0 < self.body_start() + self.body_count() {
                VerticalBand::Body
            } else {
                VerticalBand::PinnedBottom
            }
        })
    }

    pub(crate) fn body_start(&self) -> u64 {
        self.body.top.len() as u64
    }

    /// Maps a visual rank to the scrolling body axis, returning `None` for pinned rows.
    pub fn visual_to_body(&self, visual: ViewRank) -> Option<ViewRank> {
        let rank = visual.0.checked_sub(self.body_start())?;
        (rank < self.body_count()).then_some(ViewRank(rank))
    }

    /// Maps a scrolling body rank to the full visual row order.
    pub fn body_to_visual(&self, body: ViewRank) -> Option<ViewRank> {
        (body.0 < self.body_count()).then(|| ViewRank(self.body_start() + body.0))
    }

    pub(crate) fn source_ordinal(&self, visual: ViewRank) -> Option<u64> {
        self.is_identity_flat()
            .then(|| {
                self.visual_to_body(visual)
                    .map(|rank| self.body.body_to_raw(rank.0))
            })
            .flatten()
    }

    pub(crate) fn locate_identity_at_ordinal(
        &self,
        key: DisplayKey,
        ordinal: u64,
        source: &dyn DataSource,
    ) -> Option<ViewRank> {
        if !self.is_identity_flat() || !key.is_writable() || self.validate_lease(source).is_err() {
            return None;
        }
        let raw = ViewRank(ordinal);
        (self.raw_row_info(raw, Some(source))?.key == key)
            .then(|| self.body.visual_rank(key, || Some(raw)))
            .flatten()
    }

    pub(crate) fn install_pins(
        &mut self,
        source: &dyn DataSource,
        top: &[PinnedRowSpec],
        bottom: &[PinnedRowSpec],
    ) -> Result<(), GridError> {
        self.body = BodyMap::build(self, source, top, bottom)?;
        Ok(())
    }

    pub(crate) fn pin_order_changed(&self, previous: &Self) -> bool {
        fn keys(rows: &[PreparedRowInfo]) -> impl Iterator<Item = DisplayKey> + '_ {
            rows.iter().map(|row| row.key)
        }
        self.body.excluded_ordinals != previous.body.excluded_ordinals
            || !keys(&self.body.top).eq(keys(&previous.body.top))
            || !keys(&self.body.bottom).eq(keys(&previous.body.bottom))
    }

    pub const fn is_tree(&self) -> bool {
        self.is_tree
    }

    /// Returns `true` when this view is a zero-permutation identity-flat mapping over source ordinals.
    pub const fn is_identity_flat(&self) -> bool {
        matches!(self.rows, PreparedRows::IdentityFlat { .. })
    }

    /// Validates the lease's dataset identity and its data, order, membership, topology, and semantic revisions.
    pub fn validate_lease(&self, source: &dyn DataSource) -> Result<(), PlanError> {
        validate_frame_lease(self.token, source)
    }

    /// Reads identity-flat rows only through a lease matching this frame's source
    /// and revisions. Without a lease or a readable row, the rank is a gap.
    pub fn row_info(
        &self,
        rank: ViewRank,
        source: Option<&dyn DataSource>,
    ) -> Option<PreparedRowInfo> {
        if source.is_some_and(|source| self.validate_lease(source).is_err()) {
            return None;
        }
        self.row_info_validated(rank, source)
    }
    pub(crate) fn row_info_validated(
        &self,
        rank: ViewRank,
        source: Option<&dyn DataSource>,
    ) -> Option<PreparedRowInfo> {
        match self.row_band(rank)? {
            VerticalBand::PinnedTop => self.body.top.get(rank.0 as usize).copied(),
            VerticalBand::PinnedBottom => self
                .body
                .bottom
                .get((rank.0 - self.body_start() - self.body_count()) as usize)
                .copied(),
            VerticalBand::Body => {
                let raw = self.body.body_to_raw(rank.0 - self.body_start());
                self.raw_row_info(ViewRank(raw), source)
                    .map(|info| PreparedRowInfo { rank, ..info })
            }
            VerticalBand::Header => None,
        }
    }

    fn raw_row_info(
        &self,
        rank: ViewRank,
        source: Option<&dyn DataSource>,
    ) -> Option<PreparedRowInfo> {
        if rank.0 >= self.raw_row_count {
            return None;
        }
        match &self.rows {
            PreparedRows::IdentityFlat {
                source: expected, ..
            } => {
                let row = source
                    .filter(|_| rank.0 < self.source_count.known_floor())
                    .and_then(|source| source.row_at(rank.0).value());
                let key = row.map_or_else(
                    || DisplayKey::Gap {
                        source: *expected,
                        paging_epoch: self.paging_epoch(),
                        route: PageRoute::Flat,
                        ordinal: rank.0,
                    },
                    |row| DisplayKey::Data(OccurrenceId::from_flat_row(row)),
                );
                Some(PreparedRowInfo::flat(rank, key, row))
            }
            PreparedRows::MappedFlat { order, row_ids, .. } => {
                let row = row_ids[*order.get(rank.0 as usize)? as usize];
                let key = DisplayKey::Data(OccurrenceId::from_flat_row(row));
                Some(PreparedRowInfo::flat(rank, key, Some(row)))
            }
            PreparedRows::Tree { nodes, .. } => {
                let node = nodes.get(rank.0 as usize)?;
                Some(PreparedRowInfo::tree(rank, *node))
            }
            PreparedRows::Grouped(groups) => groups.rows.get(rank.0 as usize).copied(),
            PreparedRows::RemoteTree(rows) => {
                let (segment, offset) = rows.segment_at(rank)?;
                let (route, ordinal, depth) = match segment {
                    RemoteTreeSegment::Node(node) => {
                        return Some(PreparedRowInfo::tree(rank, node));
                    }
                    RemoteTreeSegment::GapRun {
                        route,
                        start_ordinal,
                        depth,
                        ..
                    } => (route, start_ordinal + offset, depth),
                    RemoteTreeSegment::UnknownTail {
                        route,
                        next_ordinal,
                        depth,
                    } => (route, next_ordinal, depth),
                };
                let mut info = PreparedRowInfo::flat(
                    rank,
                    DisplayKey::Gap {
                        source: self.token.source,
                        paging_epoch: self.paging_epoch(),
                        route,
                        ordinal,
                    },
                    None,
                );
                info.depth = depth;
                info.structural_depth = u32::from(depth);
                Some(info)
            }
        }
    }

    /// Identity-flat ranks have source-free gap keys, scoped by `paging_epoch`.
    pub fn display_key_at(&self, rank: ViewRank) -> Option<DisplayKey> {
        self.row_info(rank, None).map(|info| info.key)
    }

    /// A virtual paging slot has an ordinal but never a business identity.
    pub fn is_flat_placeholder_tail(&self, rank: ViewRank) -> bool {
        self.query.flat_tail_policy == crate::FlatTailPolicy::Placeholder
            && self.source_count.exact().is_none()
            && self.source_ordinal(rank) == Some(self.source_count.known_floor())
    }

    /// Ordinary identity-flat body slots defer identity resolution to a source lease.
    /// The synthetic tail always publishes its explicit paging gap.
    pub fn materialized_display_key_at(&self, rank: ViewRank) -> Option<DisplayKey> {
        (self.source_ordinal(rank).is_none() || self.is_flat_placeholder_tail(rank))
            .then(|| self.display_key_at(rank))
            .flatten()
    }

    pub fn locate_display_key_with_source(
        &self,
        source: &dyn DataSource,
        key: DisplayKey,
    ) -> Result<Option<ViewRank>, PlanError> {
        self.validate_lease(source)?;
        Ok(self.locate_key_with_source(key, Some(source)))
    }
    /// The raw ordinal of an identity-flat body slot, including the virtual tail.
    pub fn source_ordinal_at(&self, rank: ViewRank) -> Option<u64> {
        self.source_ordinal(rank)
    }
    pub fn next_page_hint(&self) -> Option<(PageRoute, u64)> {
        if self.is_identity_flat() && self.source_count.exact().is_none() {
            return Some((PageRoute::Flat, self.source_count.known_floor()));
        }
        self.remote_tree_segments()?
            .iter()
            .find_map(|segment| match *segment {
                RemoteTreeSegment::UnknownTail {
                    route,
                    next_ordinal,
                    ..
                } => Some((route, next_ordinal)),
                _ => None,
            })
    }
    pub(crate) fn active_groups(&self) -> usize {
        match &self.rows {
            PreparedRows::Grouped(groups) => groups.nodes.len(),
            _ => 0,
        }
    }
    /// Visible data slots, including data pins. Excludes summaries, group headers and virtual tails.
    pub fn data_row_count(&self) -> u64 {
        match &self.rows {
            PreparedRows::IdentityFlat { .. } => self.source_count.known_floor(),
            PreparedRows::Grouped(groups) => {
                groups.rows.len() as u64
                    - groups
                        .spans
                        .spans_by_depth()
                        .iter()
                        .map(|d| d.len() as u64)
                        .sum::<u64>()
            }
            PreparedRows::RemoteTree(rows) => rows.tree_nodes.len() as u64,
            _ => self.raw_row_count,
        }
    }
    /// Resolves a zero-based data ordinal in visual order, skipping synthetic rows.
    pub fn nth_data_rank(&self, mut ordinal: u64) -> Option<ViewRank> {
        if ordinal >= self.data_row_count() {
            return None;
        }
        for row in self.body.top.iter().filter(|r| r.key.is_writable()) {
            if ordinal == 0 {
                return Some(row.rank);
            }
            ordinal -= 1;
        }
        let body_data = self.data_row_count() - self.body.excluded_ordinals.len() as u64;
        if ordinal >= body_data {
            return self
                .body
                .bottom
                .iter()
                .filter(|r| r.key.is_writable())
                .nth((ordinal - body_data) as usize)
                .map(|r| r.rank);
        }
        if let PreparedRows::RemoteTree(rows) = &self.rows {
            return rows
                .tree_nodes
                .iter()
                .filter_map(|node| self.locate_display_key(DisplayKey::Data(node.occurrence)))
                .filter(|&rank| self.visual_to_body(rank).is_some())
                .nth(ordinal as usize);
        }
        if let Some(groups) = self.group_spans() {
            // Binary search the first body prefix containing ordinal + 1 data rows.
            let mut low = ordinal;
            let mut high = self.body_count();
            while low < high {
                let mid = low + (high - low) / 2;
                let headers = groups
                    .spans_by_depth()
                    .iter()
                    .map(|depth| depth.partition_point(|s| s.start_rank.0 <= mid) as u64)
                    .sum::<u64>();
                if mid + 1 - headers <= ordinal {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            ordinal = low;
        }
        self.body_to_visual(ViewRank(ordinal))
    }
    pub fn locate_display_key(&self, key: DisplayKey) -> Option<ViewRank> {
        self.locate_key_with_source(key, None)
    }

    pub(crate) fn locate_key_with_source(
        &self,
        key: DisplayKey,
        source: Option<&dyn DataSource>,
    ) -> Option<ViewRank> {
        self.body
            .visual_rank(key, || self.locate_raw_key(key, source))
    }

    pub(crate) fn resolve_loaded_gap(
        &self,
        gap: DisplayKey,
        source: &dyn DataSource,
    ) -> Option<(DisplayKey, ViewRank)> {
        if !matches!(gap, DisplayKey::Gap { .. }) {
            return None;
        }
        self.validate_lease(source).ok()?;
        let raw_rank = self.locate_raw_key(gap, None)?;
        let key = self.raw_row_info(raw_rank, Some(source))?.key;
        if !key.is_writable() {
            return None;
        }
        self.body
            .visual_rank(key, || Some(raw_rank))
            .map(|rank| (key, rank))
    }

    fn locate_raw_key(&self, key: DisplayKey, lease: Option<&dyn DataSource>) -> Option<ViewRank> {
        match (&self.rows, key) {
            (PreparedRows::IdentityFlat { .. }, DisplayKey::Data(occurrence)) => {
                let lease = lease?;
                let count = &self.source_count.known_floor();
                let row = RowId(occurrence.0);
                let ordinal = lease.locate_row(row).or_else(|| {
                    (row.0 < *count && lease.row_at(row.0).value() == Some(row)).then_some(row.0)
                })?;
                (ordinal < *count).then_some(ViewRank(ordinal))
            }
            (
                PreparedRows::IdentityFlat { source, count },
                DisplayKey::Gap {
                    source: key_source,
                    paging_epoch,
                    route: PageRoute::Flat,
                    ordinal,
                },
            ) if key_source == *source
                && paging_epoch == self.paging_epoch()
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
            (PreparedRows::Grouped(groups), key) => groups.ranks.get(&key).copied(),
            (PreparedRows::RemoteTree(rows), DisplayKey::Data(id)) => rows.locate_occurrence(id),
            (
                PreparedRows::RemoteTree(rows),
                DisplayKey::Gap {
                    source,
                    paging_epoch,
                    route,
                    ordinal,
                },
            ) if source == self.token.source && paging_epoch == self.paging_epoch() => {
                rows.locate_page(route, ordinal)
            }
            _ => None,
        }
    }

    /// Returns materialized row IDs. Identity-flat views require [`Self::row_info`]
    /// with a read lease instead.
    pub fn row_id_at(&self, rank: ViewRank) -> Option<RowId> {
        self.row_info(rank, None)?.row
    }

    /// Resolve by occurrence, since pins, group headers and remote gaps can all
    /// separate visual ranks from indices into the dense node slice.
    pub(crate) fn tree_parent(&self, occurrence: OccurrenceId) -> Option<OccurrenceId> {
        let rank = self.locate_raw_key(DisplayKey::Data(occurrence), None)?;
        match &self.rows {
            PreparedRows::Tree { nodes, .. } => nodes.get(rank.0 as usize)?.parent,
            PreparedRows::RemoteTree(rows) => match rows.segment_at(rank)?.0 {
                RemoteTreeSegment::Node(node) => node.parent,
                _ => None,
            },
            PreparedRows::Grouped(groups) => {
                let idx = groups
                    .tree_nodes
                    .binary_search_by_key(&rank, |node| {
                        groups.ranks[&DisplayKey::Data(node.occurrence)]
                    })
                    .ok()?;
                groups.tree_nodes[idx].parent
            }
            _ => None,
        }
    }

    pub fn tree_nodes(&self) -> &[VisibleTreeNode] {
        match &self.rows {
            PreparedRows::Tree { nodes, .. } => nodes,
            PreparedRows::Grouped(groups) => &groups.tree_nodes,
            PreparedRows::RemoteTree(rows) => &rows.tree_nodes,
            PreparedRows::IdentityFlat { .. } | PreparedRows::MappedFlat { .. } => &[],
        }
    }
}

fn count_proves_membership_change(before: Count, after: Count) -> bool {
    match (before, after) {
        (Count::Exact(before), Count::Exact(after)) => before != after,
        (Count::Exact(exact), estimate) | (estimate, Count::Exact(exact)) => {
            estimate.known_floor() > exact
        }
        _ => false,
    }
}

pub(crate) fn validate_frame_lease(
    token: FrameToken,
    source: &dyn DataSource,
) -> Result<(), PlanError> {
    let actual = source.source_id();
    if actual != token.source {
        return Err(PlanError::SourceMismatch {
            expected: token.source,
            actual,
        });
    }
    let topo_rev = source
        .topology()
        .map_or(0, TreeTopologySource::topology_revision);
    if source.revision() != token.data_rev
        || source.order_revision() != token.order_rev
        || source.membership_revision() != token.membership_rev
        || topo_rev != token.topology_rev
        || source.semantic_revision() != token.semantic_rev
    {
        return Err(PlanError::StaleFrameToken);
    }
    Ok(())
}

/// Materializes local row ordering and visibility without retaining source borrows.
/// Remote stages are served by the host's lease.
pub fn prepare_view(
    source: &dyn DataSource,
    query: &QuerySpec,
    tree_expansion: Option<&TreeExpansionState>,
    epochs: ViewEpochs,
) -> Result<PreparedView, GridError> {
    prepare_view_with_budgets(
        source,
        query,
        tree_expansion,
        epochs,
        RemoteTreeBudgets::default(),
    )
}

/// Materializes a standalone view with explicit remote topology limits.
pub fn prepare_view_with_budgets(
    source: &dyn DataSource,
    query: &QuerySpec,
    tree_expansion: Option<&TreeExpansionState>,
    epochs: ViewEpochs,
    remote_budgets: RemoteTreeBudgets,
) -> Result<PreparedView, GridError> {
    prepare_view_candidate(
        source,
        query,
        epochs,
        &mut CandidateExpansion {
            tree: &mut tree_expansion.cloned().unwrap_or_default(),
            groups: &mut GroupState::default(),
            remote_budgets,
        },
    )
}

pub(crate) struct CandidateExpansion<'a> {
    pub(crate) tree: &'a mut TreeExpansionState,
    pub(crate) groups: &'a mut GroupState,
    pub(crate) remote_budgets: RemoteTreeBudgets,
}

pub(crate) fn prepare_view_candidate(
    source: &dyn DataSource,
    query: &QuerySpec,
    epochs: ViewEpochs,
    expansion: &mut CandidateExpansion<'_>,
) -> Result<PreparedView, GridError> {
    let topology = source.topology();
    let count = source.count();
    let caps = source.capabilities();
    let plan = ExecutionPlan::negotiate_for_source(source, count, query)?;
    let token = FrameToken {
        instance_id: epochs.instance_id,
        source: source.source_id(),
        data_rev: source.revision(),
        order_rev: source.order_revision(),
        membership_rev: source.membership_revision(),
        topology_rev: topology.map_or(0, TreeTopologySource::topology_revision),
        semantic_rev: source.semantic_revision(),
        query_epoch: epochs.query_epoch,
        paging_epoch: epochs.paging_epoch,
        view_epoch: epochs.view_epoch,
        layout_epoch: epochs.layout_epoch,
        frame_id: epochs.frame_id,
    };

    let passthrough = query.projection_mode == crate::ProjectionMode::RemotePassthrough;
    expansion.tree.sync_filter(query.local_filter_id());
    if plan.grouping != StageExecutor::Local {
        let state = &mut *expansion.groups;
        state
            .interner
            .evict(state.interner.retention(&state.expansion)?);
    }
    let (rows, direct_matches, has_unknown_filter_matches) = match (topology, plan.tree) {
        (Some(topology), StageExecutor::Local) => {
            if passthrough {
                prepare_tree(
                    source,
                    topology,
                    &QuerySpec::default(),
                    expansion,
                    query.filter.is_some(),
                )?
            } else {
                prepare_tree(source, topology, query, expansion, false)?
            }
        }
        (Some(topology), StageExecutor::Remote) => (
            PreparedRows::RemoteTree(prepare_remote_tree(
                topology,
                expansion.tree,
                query.filter.is_some(),
                query.local_filter_id().is_some(),
                expansion.remote_budgets,
            )?),
            None,
            false,
        ),
        _ => prepare_flat(
            source,
            count
                .known_floor()
                .checked_add(u64::from(
                    count.exact().is_none()
                        && query.flat_tail_policy == crate::FlatTailPolicy::Placeholder,
                ))
                .ok_or(OverflowError::RowCountLimit)?,
            query,
            plan,
            token.source,
            expansion,
        )?,
    };
    let direct_match_rows = direct_matches.as_ref().map(|matches| {
        let mut rows: Vec<_> = matches.iter().map(|entry| entry.row).collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    });

    let row_count = match &rows {
        PreparedRows::IdentityFlat { count, .. } => *count,
        PreparedRows::MappedFlat { order, .. } => order.len() as u64,
        PreparedRows::Tree { nodes, .. } => nodes.len() as u64,
        PreparedRows::Grouped(groups) => groups.rows.len() as u64,
        PreparedRows::RemoteTree(rows) => rows.len(),
    };
    Ok(PreparedView {
        token,
        plan,
        query: query.clone(),
        data_coverage: caps.coverage,
        source_count: count,
        snapshot_rev: source.snapshot_revision(),
        has_unknown_filter_matches,
        direct_matches,
        direct_match_rows,
        raw_row_count: row_count,
        body: BodyMap::default(),
        is_tree: topology.is_some(),
        rows,
    })
}

type CandidateRows = (PreparedRows, Option<Vec<DirectMatch>>, bool);

fn prepare_flat(
    source: &dyn DataSource,
    count: u64,
    query: &QuerySpec,
    plan: ExecutionPlan,
    source_id: SourceId,
    expansion: &mut CandidateExpansion<'_>,
) -> Result<CandidateRows, GridError> {
    let local_filter = plan.filter == StageExecutor::Local;
    let local_sort = plan.sort == StageExecutor::Local;
    if !local_filter && !local_sort && plan.grouping != StageExecutor::Local {
        return Ok((
            PreparedRows::IdentityFlat {
                source: source_id,
                count,
            },
            None,
            false,
        ));
    }

    let mut filter = query
        .filter
        .as_ref()
        .filter(|_| local_filter)
        .map(|(_, expr)| CompiledFilter::new(expr));
    let count = u32::try_from(count).map_err(|_| OverflowError::RowCountLimit)?;
    let mut row_ids = Vec::new();
    let mut has_unknown = false;
    for ordinal in 0..u64::from(count) {
        let row = source
            .row_at(ordinal)
            .value()
            .ok_or(PlanError::IncompleteData)?;
        match filter
            .as_mut()
            .map_or(TriMatch::True, |filter| filter.evaluate(source, row))
        {
            TriMatch::True => row_ids.push(row),
            TriMatch::Unknown => has_unknown = true,
            TriMatch::False => {}
        }
    }
    let mut order = (0..row_ids.len() as u32).collect::<Vec<_>>();
    if local_sort && let Some(sort) = RowSort::new(source, &query.sort, row_ids.iter().copied()) {
        sort.sort_slots(&mut order, |slot| row_ids[slot as usize]);
    }
    let direct: Vec<_> = row_ids.iter().copied().map(DirectMatch::flat).collect();
    if plan.grouping == StageExecutor::Local {
        let ordered_matches: Vec<_> = order
            .iter()
            .map(|&slot| DirectMatch::flat(row_ids[slot as usize]))
            .collect();
        let roots = ordered_matches
            .iter()
            .enumerate()
            .map(|(slot, entry)| GroupRoot {
                row: entry.row,
                visible: slot..slot + 1,
                direct: slot..slot + 1,
            });
        let groups = group_rows(
            source,
            query,
            expansion.groups,
            roots,
            GroupInput::Flat(&ordered_matches),
            &ordered_matches,
        )?;
        return Ok((PreparedRows::Grouped(groups), Some(direct), has_unknown));
    }
    let mut row_to_rank = Vec::with_capacity(order.len());
    for (rank, &slot) in order.iter().enumerate() {
        row_to_rank.push((row_ids[slot as usize], ViewRank(rank as u64)));
    }
    row_to_rank.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((
        PreparedRows::MappedFlat {
            order,
            row_ids,
            row_to_rank,
        },
        Some(direct),
        has_unknown,
    ))
}

fn prepare_tree(
    source: &dyn DataSource,
    topology: &dyn TreeTopologySource,
    query: &QuerySpec,
    expansion: &mut CandidateExpansion<'_>,
    remote_filter: bool,
) -> Result<CandidateRows, GridError> {
    u32::try_from(topology.occurrence_count().known_floor())
        .map_err(|_| OverflowError::RowCountLimit)?;
    let index = TreeIndex::from_topology(topology)?;
    let matched = query.filter.as_ref().map(|(_, expr)| {
        let mut filter = CompiledFilter::new(expr);
        (0..index.len() as u32)
            .map(|slot| filter.evaluate(source, index.row_unchecked(Slot(slot))))
            .collect::<Vec<_>>()
    });
    let has_unknown = matched
        .as_ref()
        .is_some_and(|matches| matches.contains(&TriMatch::Unknown));
    let sibling_order =
        (!query.sort.is_empty()).then(|| tree_sibling_order(&index, source, &query.sort));
    expansion
        .tree
        .resolve_pending_toggles(&index, matched.as_deref(), query.parent_match_policy);
    let mut nodes = flatten_tree(
        &index,
        expansion.tree,
        matched.as_deref(),
        query.parent_match_policy,
        sibling_order.as_deref(),
    );
    // Only local matches influence closure and expansion. Read each remote flag
    // once, including occurrences hidden behind a collapsed ancestor.
    let remote_hits = remote_filter.then(|| {
        (0..index.len() as u32)
            .map(|slot| {
                topology.remote_direct_match(index.occurrence(Slot(slot)).expect("valid slot"))
            })
            .collect::<Vec<_>>()
    });
    if let Some(hits) = &remote_hits {
        for node in &mut nodes {
            node.direct_match = hits[node.slot.0 as usize];
        }
    }
    let direct: Vec<_> = (0..index.len() as u32)
        .filter(|&slot| {
            let index = slot as usize;
            remote_hits.as_ref().is_none_or(|hits| hits[index])
                && matched
                    .as_ref()
                    .is_none_or(|hits| hits[index] == TriMatch::True)
        })
        .map(|slot| DirectMatch {
            occurrence: index.occurrence(Slot(slot)).expect("valid slot"),
            row: index.row_unchecked(Slot(slot)),
        })
        .collect();
    if !query.group_by.is_empty() {
        let direct_slots: Vec<_> = direct
            .iter()
            .map(|entry| {
                index
                    .slot_of(entry.occurrence)
                    .expect("indexed occurrence")
                    .0
            })
            .collect();
        let mut start = 0;
        let roots = core::iter::from_fn(|| {
            let node = nodes.get(start)?;
            let end = start
                + 1
                + nodes[start + 1..]
                    .iter()
                    .take_while(|node| node.parent.is_some())
                    .count();
            let subtree_end = index.subtree_end(node.slot).expect("valid slot");
            let root = GroupRoot {
                row: node.row,
                visible: start..end,
                direct: direct_slots.partition_point(|&slot| slot < node.slot.0)
                    ..direct_slots.partition_point(|&slot| slot < subtree_end),
            };
            start = end;
            Some(root)
        });
        let groups = group_rows(
            source,
            query,
            expansion.groups,
            roots,
            GroupInput::Tree(&nodes),
            &direct,
        )?;
        return Ok((PreparedRows::Grouped(groups), Some(direct), has_unknown));
    }
    let mut occ_to_rank = Vec::with_capacity(nodes.len());
    for (rank, node) in nodes.iter().enumerate() {
        occ_to_rank.push((node.occurrence, ViewRank(rank as u64)));
    }
    occ_to_rank.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((
        PreparedRows::Tree { nodes, occ_to_rank },
        Some(direct),
        has_unknown,
    ))
}

fn lookup_sorted_rank<K: Ord + Copy>(entries: &[(K, ViewRank)], target: K) -> Option<ViewRank> {
    let idx = entries.partition_point(|(k, _)| *k <= target);
    let prev = idx.checked_sub(1)?;
    (entries[prev].0 == target).then_some(entries[prev].1)
}

type RowComparator = fn(&dyn DataSource, RowId, RowId, &SortKeySpec) -> Ordering;

struct RowSort<'a> {
    source: &'a dyn DataSource,
    primary: &'a SortKeySpec,
    primary_values: Option<Vec<Read<CellValue<'a>>>>,
    secondary: Vec<(RowComparator, &'a SortKeySpec)>,
}

impl<'a> RowSort<'a> {
    fn new(
        source: &'a dyn DataSource,
        sort: &'a SortSpec,
        rows: impl Iterator<Item = RowId>,
    ) -> Option<Self> {
        let (primary, rest) = sort.keys.split_first()?;
        let primary_values = (primary.compare_id == 0)
            .then(|| rows.map(|row| source.cell(row, primary.field)).collect());
        let secondary = rest
            .iter()
            .map(|key| {
                let compare: RowComparator = if key.compare_id == 0 {
                    compare_default_rows
                } else {
                    compare_host_rows
                };
                (compare, key)
            })
            .collect();
        Some(Self {
            source,
            primary,
            primary_values,
            secondary,
        })
    }

    fn sort_slots(&self, slots: &mut [u32], row_at: impl Fn(u32) -> RowId) {
        let compare_ties = |left: u32, right: u32| {
            if !self.secondary.is_empty() {
                let (a, b) = (row_at(left), row_at(right));
                for (compare, key) in &self.secondary {
                    let order = compare(self.source, a, b, key);
                    if !order.is_eq() {
                        return order;
                    }
                }
            }
            left.cmp(&right)
        };
        if let Some(values) = &self.primary_values {
            slots.sort_unstable_by(|&left, &right| {
                compare_read_cells(values[left as usize], values[right as usize], self.primary)
                    .then_with(|| compare_ties(left, right))
            });
        } else {
            slots.sort_unstable_by(|&left, &right| {
                compare_host_rows(self.source, row_at(left), row_at(right), self.primary)
                    .then_with(|| compare_ties(left, right))
            });
        }
    }
}

fn compare_default_rows(
    source: &dyn DataSource,
    a: RowId,
    b: RowId,
    key: &SortKeySpec,
) -> Ordering {
    compare_read_cells(source.cell(a, key.field), source.cell(b, key.field), key)
}

fn compare_host_rows(source: &dyn DataSource, a: RowId, b: RowId, key: &SortKeySpec) -> Ordering {
    source.compare_rows(key.compare_id, key.field, a, b, key)
}

fn tree_sibling_order(index: &TreeIndex, source: &dyn DataSource, sort: &SortSpec) -> Vec<u32> {
    let mut ranks = vec![0; index.len()];
    let row_at = |slot| index.row_unchecked(Slot(slot));
    let Some(sort) = RowSort::new(source, sort, (0..index.len() as u32).map(row_at)) else {
        return ranks;
    };
    let mut ordered = Vec::new();
    let sibling_lists = core::iter::once(index.roots())
        .chain((0..index.len() as u32).map(|parent| index.children_unchecked(Slot(parent))));
    for siblings in sibling_lists.filter(|siblings| siblings.len() > 1) {
        ordered.clear();
        ordered.extend_from_slice(siblings);
        sort.sort_slots(&mut ordered, row_at);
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
    use crate::id::{CustomFilterId, FieldId, FilterId, RecordVersion};
    use crate::plan::{FilterExpr, FilterOp, SortKeySpec, TextCollation};
    use crate::source::{CellValue, Count, Read, SourceCapabilities, TypedValueKey};
    use crate::tree::test_support::{TestTopology, node};
    use crate::units::SortDirection;

    const SOURCE: SourceId = SourceId(17);
    const HOST_COMPARE: u16 = 7;
    const HOST_FILTER: CustomFilterId = CustomFilterId(3);
    const EPOCHS: ViewEpochs = ViewEpochs {
        instance_id: 0,
        query_epoch: 13,
        paging_epoch: 17,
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

    struct Fixture<'a> {
        records: &'a [Record],
        topology: Option<&'a dyn TreeTopologySource>,
        caps: SourceCapabilities,
        count: Count,
        revision: u64,
        semantic_rev: u64,
        row_reads: Cell<u64>,
        cell_reads: Cell<u64>,
        comparator_checks: Cell<u64>,
        filter_checks: Cell<u64>,
        filter_calls: Cell<u64>,
    }

    impl<'a> Fixture<'a> {
        fn local(records: &'a [Record]) -> Self {
            Self {
                records,
                topology: None,
                caps: SourceCapabilities::local_complete(),
                count: Count::Exact(records.len() as u64),
                revision: 11,
                semantic_rev: 0,
                row_reads: Cell::new(0),
                cell_reads: Cell::new(0),
                comparator_checks: Cell::new(0),
                filter_checks: Cell::new(0),
                filter_calls: Cell::new(0),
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

        fn order_revision(&self) -> Option<u64> {
            Some(1)
        }

        fn semantic_revision(&self) -> u64 {
            self.semantic_rev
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
            Read::Value(RecordVersion(1))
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
        }

        fn supports_custom_comparator(&self, id: u16, field: FieldId) -> bool {
            self.comparator_checks.set(self.comparator_checks.get() + 1);
            id == HOST_COMPARE && field.0 <= 1
        }

        fn compare_rows(
            &self,
            id: u16,
            field: FieldId,
            a: RowId,
            b: RowId,
            spec: &SortKeySpec,
        ) -> Ordering {
            assert_eq!((id, field), (HOST_COMPARE, spec.field));
            let ascending = a.cmp(&b);
            if (self.semantic_rev == 0) ^ (spec.direction == SortDirection::Descending) {
                ascending.reverse()
            } else {
                ascending
            }
        }

        fn supports_custom_filter(&self, id: CustomFilterId, field: Option<FieldId>) -> bool {
            self.filter_checks.set(self.filter_checks.get() + 1);
            id == HOST_FILTER && field.is_none_or(|field| field == FieldId(2))
        }

        fn eval_custom_filter(
            &self,
            row: RowId,
            id: CustomFilterId,
            field: Option<FieldId>,
        ) -> TriMatch {
            assert_eq!(id, HOST_FILTER);
            assert!(field.is_none_or(|field| field == FieldId(2)));
            self.filter_calls.set(self.filter_calls.get() + 1);
            match row.0 {
                10 | 20 => TriMatch::True,
                30 => TriMatch::Unknown,
                _ => TriMatch::False,
            }
        }
    }

    const MATCH: Read<CellValue<'static>> = Read::Value(CellValue::Bool(true));
    const NO_MATCH: Read<CellValue<'static>> = Read::Value(CellValue::Bool(false));

    fn matching_rows() -> FilterExpr {
        FilterExpr::Predicate {
            field: FieldId(2),
            op: FilterOp::Equals(TypedValueKey::Bool(true)),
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
                    order_rev: Some(1),
                    membership_rev: None,
                    topology_rev: 0,
                    semantic_rev: 0,
                    query_epoch: EPOCHS.query_epoch,
                    paging_epoch: EPOCHS.paging_epoch,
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
                paging_epoch: EPOCHS.paging_epoch,
                route: PageRoute::Flat,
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
        for (source, paging_epoch, route) in [
            (SourceId(0), EPOCHS.paging_epoch, PageRoute::Flat),
            (SOURCE, EPOCHS.paging_epoch + 1, PageRoute::Flat),
            (SOURCE, EPOCHS.paging_epoch, PageRoute::TreeRoots),
        ] {
            assert_eq!(
                view.locate_display_key(DisplayKey::Gap {
                    source,
                    paging_epoch,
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
    fn case_insensitive_primary_ties_use_secondary_key_then_source_slot() {
        for (collation, upper, lower, needle) in [
            (TextCollation::AsciiCaseInsensitive, "ABC", "abc", "aB"),
            (
                TextCollation::UnicodeLowercaseInsensitive,
                "ÉCLAIR",
                "éclair",
                "ÉcL",
            ),
        ] {
            let records = [
                (30, upper, 2),
                (20, lower, 1),
                (10, upper, 1),
                (40, lower, 2),
            ]
            .map(|(id, text, secondary)| {
                let mut item = record(id, 0, secondary, MATCH);
                item.cells[0] = Read::Value(CellValue::Text(text));
                item
            });
            let source = Fixture::local(&records);
            let query = QuerySpec {
                sort: SortSpec {
                    keys: vec![
                        SortKeySpec {
                            collation,
                            direction: SortDirection::Descending,
                            ..SortKeySpec::default()
                        },
                        SortKeySpec {
                            field: FieldId(1),
                            ..SortKeySpec::default()
                        },
                    ],
                },
                filter: Some((
                    FilterId(1),
                    FilterExpr::Predicate {
                        field: FieldId(0),
                        op: FilterOp::ContainsUnicodeLowercase(needle.into()),
                    },
                )),
                ..QuerySpec::default()
            };
            let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
            assert_eq!(view.row_count(), 4);
            for (rank, id) in [20, 10, 30, 40].into_iter().enumerate() {
                assert_eq!(view.row_id_at(ViewRank(rank as u64)), Some(RowId(id)));
            }
        }
    }

    #[test]
    fn host_keys_drive_flat_primary_secondary_and_tree_sibling_sorts() {
        let records = [10, 20, 30].map(|id| record(id, 0, id as i64, MATCH));
        let topology = [
            node(1, 10, None, 0),
            node(2, 20, Some(1), 0),
            node(3, 30, Some(1), 1),
        ];
        let topology = TestTopology(&topology);
        let mut expansion = TreeExpansionState::default();
        expansion.set_expanded(OccurrenceId(1), true);
        let host = SortKeySpec {
            field: FieldId(1),
            compare_id: HOST_COMPARE,
            ..SortKeySpec::default()
        };
        for (keys, expected_reads) in [(vec![host], 0), (vec![SortKeySpec::default(), host], 3)] {
            let query = QuerySpec {
                sort: SortSpec { keys },
                ..QuerySpec::default()
            };
            let mut source = Fixture::local(&records);
            let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
            for (rank, id) in [30, 20, 10].into_iter().enumerate() {
                assert_eq!(view.row_id_at(ViewRank(rank as u64)), Some(RowId(id)));
            }
            assert_eq!(source.comparator_checks.replace(0), 1);
            assert_eq!(source.cell_reads.replace(0), expected_reads);
            source.topology = Some(&topology);
            let view = prepare_view(&source, &query, Some(&expansion), EPOCHS).unwrap();
            let occurrences: Vec<_> = view
                .tree_nodes()
                .iter()
                .map(|node| node.occurrence.0)
                .collect();
            assert_eq!(occurrences, [1, 3, 2]);
            assert_eq!(source.comparator_checks.get(), 1);
            assert_eq!(source.cell_reads.get(), expected_reads);
        }
    }

    #[test]
    fn negotiation_validates_every_custom_leaf_before_local_or_remote_execution() {
        let records = [10, 20, 30, 40].map(|id| record(id, 0, 0, MATCH));
        let mut source = Fixture::local(&records);
        let custom = FilterExpr::Custom {
            id: HOST_FILTER,
            field: Some(FieldId(2)),
        };
        let mut query = QuerySpec {
            sort: SortSpec::single(SortKeySpec {
                compare_id: HOST_COMPARE,
                ..SortKeySpec::default()
            }),
            filter: Some((
                FilterId(1),
                FilterExpr::And(vec![FilterExpr::Not(alloc::boxed::Box::new(
                    FilterExpr::Not(alloc::boxed::Box::new(custom.clone())),
                ))]),
            )),
            ..QuerySpec::default()
        };
        assert_eq!(custom, custom.clone());
        let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
        assert_eq!(view.row_count(), 2);
        assert_eq!(view.row_id_at(ViewRank(0)), Some(RowId(20)));
        assert_eq!(view.row_id_at(ViewRank(1)), Some(RowId(10)));
        assert_eq!(source.filter_checks.replace(0), 1);
        assert_eq!(source.filter_calls.replace(0), 4);
        source.row_reads.set(0);

        let unknown = CustomFilterId(99);
        query.filter = Some((
            FilterId(2),
            FilterExpr::Or(vec![
                FilterExpr::And(Vec::new()),
                FilterExpr::Custom {
                    id: unknown,
                    field: None,
                },
            ]),
        ));
        for caps in [
            SourceCapabilities::local_complete(),
            SourceCapabilities::remote_paged(),
        ] {
            source.caps = caps;
            assert_eq!(
                prepare_view(&source, &query, None, EPOCHS).unwrap_err(),
                GridError::Plan(PlanError::UnsupportedFilter(unknown))
            );
        }
        query.sort.keys.push(SortKeySpec {
            compare_id: 99,
            field: FieldId(1),
            ..SortKeySpec::default()
        });
        assert_eq!(
            prepare_view(&source, &query, None, EPOCHS).unwrap_err(),
            GridError::Plan(PlanError::UnsupportedComparator(99))
        );
        assert_eq!(source.filter_calls.get(), 0);
        assert_eq!(source.row_reads.get(), 0);
        assert_eq!(source.cell_reads.get(), 0);
    }

    #[test]
    fn semantic_revision_invalidates_frame_leases_and_reorders_without_data_edits() {
        use crate::{
            ColId, ColumnDef, ColumnFlags, EffectQueue, FrameBuffers, GridEngine, PinZone,
            SUBPX_PER_PX, WidthPolicy,
        };

        let records = [10, 20].map(|id| record(id, 0, 0, MATCH));
        let mut source = Fixture::local(&records);
        let columns = vec![ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 1,
            max_subpx: 100 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE,
            format_id: 0,
            compare_id: HOST_COMPARE,
            editor_id: None,
        }];
        let mut engine = GridEngine::new(columns, 24 * SUBPX_PER_PX).unwrap();
        engine.toggle_sort(ColId(1), false);
        assert_eq!(engine.query().sort.keys[0].compare_id, HOST_COMPARE);
        let mut effects = EffectQueue::new(8);
        let view = engine.prepare(&source, &mut effects).unwrap();
        assert_eq!(view.row_id_at(ViewRank(0)), Some(RowId(20)));
        let token = view.token();
        let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
        let snapshot = engine.project_into(&mut buffers).unwrap();
        let hit = engine.hit_test(&snapshot, 10, 35);
        assert_eq!(
            engine.resolve_hit(&source, hit).unwrap().unwrap().row_id,
            RowId(20)
        );
        source.semantic_rev += 1;
        assert_eq!(
            engine.resolve_hit(&source, hit),
            Err(PlanError::StaleFrameToken)
        );
        assert_eq!(
            engine.hit_hint_for(&source, &snapshot, 10, 35),
            Err(PlanError::StaleFrameToken)
        );

        let view = engine.prepare(&source, &mut effects).unwrap();
        assert_eq!(view.token().semantic_rev, 1);
        assert_eq!(view.token().data_rev, token.data_rev);
        assert!(view.token().view_epoch > token.view_epoch);
        assert_eq!(view.row_id_at(ViewRank(0)), Some(RowId(10)));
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
    fn grouping_respects_remote_grouping_capability() {
        let query = QuerySpec {
            group_by: vec![FieldId(1)],
            ..QuerySpec::default()
        };
        let local = Fixture::local(&[]);
        assert_eq!(
            prepare_view(&local, &query, None, EPOCHS)
                .unwrap()
                .plan()
                .grouping,
            StageExecutor::Local
        );
        for remote_grouping in [false, true] {
            let caps = SourceCapabilities {
                remote_grouping,
                ..SourceCapabilities::remote_paged()
            };
            let source = Fixture {
                caps,
                ..Fixture::local(&[])
            };
            if remote_grouping {
                let view = prepare_view(&source, &query, None, EPOCHS).unwrap();
                assert_eq!(view.plan().grouping, StageExecutor::Remote);
                assert!(view.is_identity_flat());
                continue;
            }
            assert_eq!(
                ExecutionPlan::negotiate(caps, source.count(), false, &query),
                Err(PlanError::UnsupportedGrouping)
            );
            assert_eq!(
                prepare_view(&source, &query, None, EPOCHS).unwrap_err(),
                GridError::Plan(PlanError::UnsupportedGrouping)
            );
        }
    }

    #[test]
    fn complete_cell_coverage_does_not_imply_complete_topology() {
        struct Incomplete;
        impl TreeTopologySource for Incomplete {
            fn topology_revision(&self) -> u64 {
                1
            }
            fn is_complete(&self) -> bool {
                false
            }
            fn occurrence_count(&self) -> Count {
                Count::Exact(1)
            }
            fn occurrence_at(&self, _: u32) -> Read<crate::TreeNodeMeta> {
                panic!("incomplete topology must be rejected before indexing")
            }
            fn root_count(&self) -> Count {
                Count::Exact(1)
            }
            fn root_at(&self, _: u64) -> Read<crate::TreeNodeMeta> {
                Read::Missing
            }
            fn child_count(&self, _: OccurrenceId) -> Count {
                Count::Unknown
            }
            fn child_at(&self, _: OccurrenceId, _: u64) -> Read<crate::TreeNodeMeta> {
                Read::Missing
            }
            fn node(&self, _: OccurrenceId) -> Read<crate::TreeNodeMeta> {
                Read::Missing
            }
        }
        let records = [record(10, 0, 0, MATCH)];
        let source = Fixture {
            topology: Some(&Incomplete),
            ..Fixture::local(&records)
        };
        assert_eq!(
            prepare_view(&source, &QuerySpec::default(), None, EPOCHS).unwrap_err(),
            GridError::Plan(PlanError::UnsupportedTreeClosure)
        );
        assert_eq!(source.row_reads.get(), 0);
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
        let topology = TestTopology(&topology);
        let source = Fixture {
            topology: Some(&topology),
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
