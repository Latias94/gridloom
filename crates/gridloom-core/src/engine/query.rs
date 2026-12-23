use alloc::vec::Vec;

use super::GridEngine;
use super::staging::StagedTreeIntent;

use crate::dataset::{CommitContext, PrepareContext};
use crate::edit::HistoryOwner;
use crate::error::{CapacityError, CapacityKind, GridError, PlanError};
use crate::group::{GroupExpansionState, GroupSortPolicy, MAX_GROUP_DEPTH};
use crate::id::{ColId, FieldId, FilterId, GroupId, OccurrenceId, SourceId};
use crate::interaction::EffectQueue;
use crate::layout_state::toggle_sort_in_query;
use crate::pipeline::{CandidateExpansion, PreparedView, RemoteTreeBudgets};
use crate::plan::{FilterExpr, ParentMatchPolicy, SortSpec};
use crate::source::{DataSource, GroupValue};
use crate::tree::{ExpandDepth, FilterExpandPolicy, TreeExpansionState};
use crate::units::SubPx;

use crate::{FlatTailPolicy, GroupCacheStats, GroupKeyMode, ProjectionMode, QuerySpec};
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PrepareDirty(u8);
impl PrepareDirty {
    pub(super) const ORDER: Self = Self(1);
    const POLICY: Self = Self(2);
    const RESOURCES: Self = Self(4);
    fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }
    pub(super) fn affects_order(self) -> bool {
        self.contains(Self::ORDER) || self.contains(Self::POLICY)
    }
}
impl core::ops::BitOrAssign for PrepareDirty {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
impl GridEngine {
    /// Replaces persisted base intent without writing into a temporary filter overlay.
    pub fn set_tree_base_overrides(
        &mut self,
        entries: impl IntoIterator<Item = (OccurrenceId, bool)>,
    ) {
        if self.tree_expansion.replace_base_overrides(entries) {
            self.dirty |= PrepareDirty::POLICY;
        }
    }

    /// Restores collapsed paths and absolute scroll for one source. Retry the offsets
    /// against the final row extent on the next successful prepare for that source.
    pub fn restore_view_position_for_source(
        &mut self,
        source: SourceId,
        paths: impl IntoIterator<Item = Vec<(FieldId, GroupValue)>>,
        x: SubPx,
        y: SubPx,
    ) {
        if self.dataset.source_id() == Some(source) {
            self.clear_group_expansion_overrides();
            self.scroll_to(x, y, crate::AnchorMode::Anchor);
            if self.max_staged_sources() == 0 {
                self.bound_scroll = Some((x, y));
                self.groups.pending = self.groups.restore_paths(paths);
                self.groups.pending_dirty = !self.groups.pending.is_empty();
                self.dirty |= PrepareDirty::ORDER;
                return;
            }
        }
        if let Some(saved) = self.staging.touch(source) {
            saved.group_paths = Some(self.groups.restore_paths(paths));
            saved.scroll = Some((x, y));
        }
    }

    /// Restore only base disclosure intent, inheriting portable policy at prepare time.
    pub fn restore_tree_base_for_source(
        &mut self,
        source: SourceId,
        entries: impl IntoIterator<Item = (OccurrenceId, bool)>,
    ) {
        if self.max_staged_sources() == 0 {
            if self.dataset.source_id() == Some(source) {
                self.set_tree_base_overrides(entries);
            }
            return;
        }
        let base: Vec<_> = entries.into_iter().collect();
        if self.dataset.source_id() == Some(source) {
            self.set_tree_base_overrides(base.iter().copied());
        }
        if let Some(saved) = self.staging.touch(source) {
            saved.tree = Some(StagedTreeIntent::BaseOverrides(base));
        }
    }

    pub(super) fn cancel_saved_scroll(&mut self) {
        self.bound_scroll = None;
        if let Some(prepared) = self.dataset.prepared()
            && let Some(saved) = self.staging.get_mut(prepared.token().source)
        {
            saved.scroll = None;
        }
    }

    fn sync_filter_scope(&mut self) {
        self.tree_expansion
            .sync_filter(self.query.local_filter_id());
        self.dirty |= PrepareDirty::POLICY;
    }
    pub fn set_query(&mut self, query: QuerySpec) -> Result<(), PlanError> {
        if query.group_by.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        if self.query != query {
            let policy = self.query.filter != query.filter
                || self.query.parent_match_policy != query.parent_match_policy
                || self.query.projection_mode != query.projection_mode;
            if let Some((id, _)) = &query.filter {
                self.last_filter_id = self.last_filter_id.max(id.0);
            }
            self.query = query;
            if policy {
                self.sync_filter_scope();
            }
            self.dirty |= PrepareDirty::ORDER;
        }
        Ok(())
    }
    pub fn set_seek_ordinal(&mut self, ordinal: Option<u64>) {
        if self.query.seek_ordinal != ordinal {
            self.query.seek_ordinal = ordinal;
            self.dirty |= PrepareDirty::ORDER;
        }
    }
    pub fn set_filter_expr(&mut self, expr: Option<FilterExpr>) -> Option<FilterId> {
        let filter = expr.map(|expr| {
            (
                crate::layout_state::allocate_filter_id(
                    &mut self.last_filter_id,
                    self.query.filter.as_ref().map(|(id, _)| *id),
                ),
                expr,
            )
        });
        self.set_filter(filter);
        self.query.filter.as_ref().map(|(id, _)| *id)
    }
    /// Replaces pending paths, reading at most the group budget (at least one entry).
    /// Unresolved paths remain until matched, replaced, cleared or a source switch.
    pub fn set_group_expansion_paths(
        &mut self,
        entries: impl IntoIterator<Item = (Vec<(FieldId, GroupValue)>, bool)>,
    ) {
        if let Some(saved) = self
            .dataset
            .source_id()
            .and_then(|id| self.staging.get_mut(id))
        {
            saved.group_paths = None;
        }
        self.groups.set_group_expansion_paths(entries);
        if self.groups.pending_dirty {
            self.dirty |= PrepareDirty::ORDER;
        }
    }
    pub fn find_group_by_path(&self, path: &[(FieldId, GroupValue)]) -> Option<GroupId> {
        self.groups.interner.find(path)
    }
    /// A snapshot can include both the interned nodes and a full batch of unresolved paths.
    pub fn max_collapsed_group_paths(&self) -> usize {
        self.groups.path_capacity()
    }

    /// Includes collapsed paths waiting for a filter or ancestor to reveal them.
    pub fn collapsed_group_paths(&self) -> Vec<Vec<(FieldId, GroupValue)>> {
        self.groups
            .expansion
            .collapsed
            .iter()
            .filter_map(|&id| self.group_path(id))
            .filter(|path| !self.groups.pending.contains_key(path))
            .chain(
                self.groups
                    .pending
                    .iter()
                    .filter(|(_, expanded)| !**expanded)
                    .map(|(path, _)| path.clone()),
            )
            .collect()
    }
    pub fn retain_group_expansion_overrides(
        &mut self,
        mut keep: impl FnMut(GroupId) -> bool,
    ) -> usize {
        let ids = &mut self.groups.expansion.collapsed;
        let before = ids.len();
        ids.retain(|&id| keep(id));
        let removed = before - ids.len();
        if removed > 0 {
            self.dirty |= PrepareDirty::ORDER;
        }
        removed
    }
    pub fn pinned_group_ids(&self) -> Vec<GroupId> {
        self.groups.interner.pinned.iter().copied().collect()
    }
    pub fn clear_group_pins(&mut self) -> usize {
        let pins = &mut self.groups.interner.pinned;
        let n = pins.len();
        pins.clear();
        n
    }
    pub fn group_cache_stats(&self) -> GroupCacheStats {
        self.groups
            .stats(self.prepared().map_or(0, PreparedView::active_groups))
    }
    pub fn tree_expand_depth(&self) -> ExpandDepth {
        self.tree_expansion.default_depth()
    }
    pub fn set_tree_expansion_for_source(&mut self, source: SourceId, state: TreeExpansionState) {
        if let Some(saved) = self.staging.touch(source) {
            saved.tree = Some(StagedTreeIntent::Full(state));
        }
    }
    pub fn retain_tree_expansion_overrides(
        &mut self,
        keep: impl FnMut(OccurrenceId) -> bool,
    ) -> usize {
        let n = self.tree_expansion.retain_overrides(keep);
        if n > 0 {
            self.dirty |= PrepareDirty::POLICY;
        }
        n
    }
    pub fn clear_tree_expansion_overrides(&mut self) -> bool {
        let changed = self.tree_expansion.clear_overrides();
        if changed {
            self.dirty |= PrepareDirty::POLICY;
        }
        changed
    }
    pub fn projection_mode(&self) -> ProjectionMode {
        self.query.projection_mode
    }
    #[must_use]
    pub fn with_projection_mode(mut self, value: ProjectionMode) -> Self {
        self.set_projection_mode(value);
        self
    }
    pub fn set_projection_mode(&mut self, value: ProjectionMode) {
        if self.query.projection_mode != value {
            self.query.projection_mode = value;
            self.dirty |= PrepareDirty::ORDER;
            self.sync_filter_scope();
        }
    }
    pub fn group_key_mode(&self) -> GroupKeyMode {
        self.query.group_key_mode
    }
    #[must_use]
    pub fn with_group_key_mode(mut self, value: GroupKeyMode) -> Self {
        self.set_group_key_mode(value);
        self
    }
    pub fn set_group_key_mode(&mut self, value: GroupKeyMode) {
        if self.query.group_key_mode != value {
            self.query.group_key_mode = value;
            self.dirty |= PrepareDirty::ORDER;
        }
    }
    pub fn flat_tail_policy(&self) -> FlatTailPolicy {
        self.query.flat_tail_policy
    }
    #[must_use]
    pub fn with_flat_tail_policy(mut self, value: FlatTailPolicy) -> Self {
        self.set_flat_tail_policy(value);
        self
    }
    pub fn set_flat_tail_policy(&mut self, value: FlatTailPolicy) {
        if self.query.flat_tail_policy != value {
            self.query.flat_tail_policy = value;
            self.dirty |= PrepareDirty::ORDER;
        }
    }
    /// Changes the number of retained group trie nodes allowed at the next prepare.
    pub fn set_group_budget(&mut self, max_nodes: usize) {
        if self.groups.interner.max_nodes != max_nodes {
            self.groups.interner.max_nodes = max_nodes;
            self.dirty |= PrepareDirty::RESOURCES;
        }
    }

    /// Changes the limits for the next remote tree preparation.
    pub fn set_remote_tree_budgets(&mut self, budgets: RemoteTreeBudgets) {
        if self.remote_tree_budgets != budgets {
            self.remote_tree_budgets = budgets;
            self.dirty |= PrepareDirty::RESOURCES;
        }
    }

    /// Groups sorted flat rows or tree roots by the ordered field path.
    pub fn set_group_by(&mut self, fields: Vec<FieldId>) -> Result<(), PlanError> {
        if fields.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        if self.query.group_by != fields {
            self.query.group_by = fields;
            self.dirty |= PrepareDirty::ORDER;
        }
        Ok(())
    }

    pub fn set_group_sort_policy(&mut self, policy: GroupSortPolicy) {
        if self.query.group_sort != policy {
            self.query.group_sort = policy;
            self.dirty |= PrepareDirty::ORDER;
        }
    }

    pub fn group_expansion(&self) -> &GroupExpansionState {
        &self.groups.expansion
    }

    pub fn group_path(&self, id: GroupId) -> Option<Vec<(FieldId, GroupValue)>> {
        self.groups.interner.path(id)
    }

    /// Keeps a known path resident even when it is neither active nor explicitly toggled.
    pub fn set_group_pinned(&mut self, id: GroupId, pinned: bool) -> bool {
        self.groups.interner.set_pinned(id, pinned)
    }

    fn update_group(&mut self, id: GroupId, expanded: bool) -> bool {
        let removed = self
            .dataset
            .source_id()
            .and_then(|id| self.staging.get_mut(id))
            .and_then(|state| state.group_paths.as_mut())
            .is_some_and(|paths| {
                self.groups
                    .interner
                    .path(id)
                    .is_some_and(|p| paths.remove(&p).is_some())
            });
        let changed = self.groups.set_expanded(id, expanded) || removed;
        if changed {
            self.dirty |= PrepareDirty::ORDER;
        }
        changed
    }
    /// Records explicit expansion intent for a group in the current source's trie.
    /// Returns false for unknown groups or a new collapse beyond the snapshot path budget.
    pub fn set_group_expanded(&mut self, id: GroupId, expanded: bool) -> bool {
        let staged = self
            .dataset
            .source_id()
            .and_then(|source| self.staging.get(source)?.group_paths.as_ref());
        if self.groups.interner.node(id).is_none()
            || (!expanded && !self.groups.can_collapse(id, staged))
        {
            return false;
        }
        self.update_group(id, expanded);
        true
    }

    pub fn toggle_group_expanded(&mut self, id: GroupId) -> bool {
        self.set_group_expanded(id, !self.groups.expansion.is_expanded(id))
    }

    /// Restores one group to its default expanded state on the next prepare.
    pub fn clear_group_expansion_override(&mut self, id: GroupId) -> bool {
        self.update_group(id, true)
    }

    /// Restores all groups to their default expanded state on the next prepare.
    pub fn clear_group_expansion_overrides(&mut self) -> bool {
        let staged = self
            .dataset
            .source_id()
            .and_then(|id| self.staging.get_mut(id))
            .and_then(|state| state.group_paths.take());
        let changed =
            self.groups.clear_overrides() || staged.is_some_and(|paths| !paths.is_empty());
        if changed {
            self.dirty |= PrepareDirty::ORDER;
        }
        changed
    }

    /// Replaces the active [`SortSpec`]. Call [`Self::prepare`] to materialize.
    pub fn set_sort(&mut self, sort: SortSpec) {
        if self.query.sort != sort {
            self.query.sort = sort;
            self.dirty |= PrepareDirty::ORDER;
        }
    }

    /// Toggles sorting on `col_id`, preserving custom sort options. Call [`Self::prepare`] to materialize.
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        if toggle_sort_in_query(
            self.view.columns.columns(),
            &mut self.query,
            col_id,
            additive,
        ) {
            self.dirty |= PrepareDirty::ORDER;
        }
    }

    /// Replaces or clears the active filter expression and syncs reversible tree filter scope.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        if self.query.filter == filter {
            return;
        }
        if let Some((id, _)) = &filter {
            self.last_filter_id = self.last_filter_id.max(id.0);
        }
        self.query.filter = filter;
        self.sync_filter_scope();
    }

    /// Sets how matching parent nodes behave during tree filtering.
    pub fn set_parent_match_policy(&mut self, policy: ParentMatchPolicy) {
        if self.query.parent_match_policy != policy {
            self.query.parent_match_policy = policy;
            self.dirty |= PrepareDirty::POLICY;
            self.dirty |= PrepareDirty::ORDER;
        }
    }

    /// Updates the configured default tree expansion depth while preserving the active filter
    /// scope and [`FilterExpandPolicy`].
    pub fn set_tree_expand_depth(&mut self, depth: ExpandDepth) {
        self.configured_expand_depth = depth;
        if self.tree_expand_depth() != depth {
            self.tree_expansion.set_default_depth(depth);
            self.dirty |= PrepareDirty::POLICY;
        }
    }
    pub fn reset_tree_expansion(&mut self, depth: ExpandDepth) {
        self.configured_expand_depth = depth;
        let policy = self.tree_expansion.filter_expand_policy();
        self.tree_expansion = TreeExpansionState::new(depth).with_filter_expand_policy(policy);
        self.tree_expansion
            .sync_filter(self.query.local_filter_id());
        self.dirty |= PrepareDirty::POLICY;
        self.dirty |= PrepareDirty::ORDER;
    }

    /// Returns the active filtered tree disclosure policy.
    pub fn filter_expand_policy(&self) -> FilterExpandPolicy {
        self.tree_expansion.filter_expand_policy()
    }

    /// Configures how tree node disclosure behaves while a filter is active.
    #[must_use]
    pub fn with_filter_expand_policy(mut self, policy: FilterExpandPolicy) -> Self {
        self.set_filter_expand_policy(policy);
        self
    }

    /// Updates how tree node disclosure behaves while a filter is active.
    pub fn set_filter_expand_policy(&mut self, policy: FilterExpandPolicy) {
        if self.tree_expansion.set_filter_expand_policy(policy) {
            self.dirty |= PrepareDirty::POLICY;
            self.dirty |= PrepareDirty::ORDER;
        }
    }

    /// Toggles explicit expansion state for one occurrence in the active scope.
    ///
    /// For currently visible nodes under the materialized policy, records `!node.expanded`
    /// immediately as an explicit boolean (immune to node remounts before the next `prepare`,
    /// per ADR-0004). When expansion policy or filtering changed since the last `prepare`,
    /// queues resolution against authoritative `u32` structural depth and live filter closure.
    pub fn toggle_expand(&mut self, occ: OccurrenceId) {
        if !self.dirty.contains(PrepareDirty::POLICY)
            && !self.tree_expansion.has_pending_toggle_in_active_scope(occ)
            && let Some(node) = self
                .dataset
                .prepared()
                .and_then(|p| p.tree_nodes().iter().find(|n| n.occurrence == occ))
        {
            let cur = self
                .tree_expansion
                .fresh_visible_override(occ)
                .unwrap_or(node.expanded);
            self.tree_expansion.set_expanded(occ, !cur);
            self.dirty |= PrepareDirty::ORDER;
            return;
        }
        self.tree_expansion.queue_toggle(occ);
        self.dirty |= PrepareDirty::ORDER;
    }

    /// Sets explicit expansion state for one occurrence in the active scope.
    pub fn set_expanded(&mut self, occ: OccurrenceId, expanded: bool) {
        if self.tree_expansion.current_override(occ) == Some(expanded)
            && !self.tree_expansion.has_pending_toggle_in_active_scope(occ)
        {
            return;
        }
        self.tree_expansion.set_expanded(occ, expanded);
        self.dirty |= PrepareDirty::ORDER;
    }

    /// Removes any recorded tree expansion override or pending toggle for `occ`.
    /// Useful when retiring deleted row identities on long-lived sources.
    pub fn clear_tree_expansion_override(&mut self, occ: OccurrenceId) -> bool {
        let removed = self.tree_expansion.clear_override(occ);
        if removed {
            self.dirty |= PrepareDirty::POLICY;
        }
        removed
    }

    /// Expands all nodes in the active scope without clobbering base intent while filtering.
    pub fn expand_all(&mut self) {
        self.tree_expansion.expand_all();
        self.dirty |= PrepareDirty::POLICY;
        self.dirty |= PrepareDirty::ORDER;
    }

    /// Collapses all nodes in the active scope (closing visible ancestors when filtering).
    pub fn collapse_all(&mut self) {
        let ancestors: Vec<OccurrenceId> = self
            .dataset
            .prepared()
            .map(|p| {
                p.tree_nodes()
                    .iter()
                    .filter(|n| n.has_children())
                    .map(|n| n.occurrence)
                    .collect()
            })
            .unwrap_or_default();
        self.tree_expansion.collapse_all(&ancestors);
        self.dirty |= PrepareDirty::POLICY;
        self.dirty |= PrepareDirty::ORDER;
    }

    /// Synchronizes source identity, materializes [`PreparedView`], updates [`RowAxis`](crate::RowAxis), and
    /// reconciles scroll anchoring **transactionally**: if preparation fails for any reason,
    /// the prior source's view, selection, history, and in-flight writes remain 100% intact.
    pub fn prepare(
        &mut self,
        source: &dyn DataSource,
        effects: &mut EffectQueue,
    ) -> Result<&PreparedView, GridError> {
        // Authoritative VersionScope safety gate: never allow Grid-owned UndoStack to rebase
        // under a scope conflicting with the source's declared OCC granularity.
        if let (HistoryOwner::Grid(budget), Some(src_scope)) =
            (self.interaction.history_owner(), source.version_scope())
            && budget.version_scope != src_scope
        {
            return Err(GridError::InvalidInput);
        }

        let source_changed = self.dataset.is_source_switch(source.source_id());
        if source_changed {
            let needed = self.interaction.required_source_change_effects();
            if effects.remaining() < needed {
                return Err(CapacityError {
                    kind: CapacityKind::Effects,
                    required: needed,
                    available: effects.remaining(),
                }
                .into());
            }
        }

        let id = source.source_id();
        let staged = self.staging.get(id);
        let tree = staged.and_then(|s| s.tree.as_ref());
        let mut candidate_expansion = match tree {
            Some(StagedTreeIntent::Full(state)) => state.clone(),
            _ if source_changed => TreeExpansionState::new(self.configured_expand_depth)
                .with_filter_expand_policy(self.tree_expansion.filter_expand_policy()),
            _ => self.tree_expansion.clone(),
        };
        let tree_dirty = match tree {
            Some(StagedTreeIntent::Full(_)) => true,
            // A bound restore already applied the base. Preserve any subsequent user changes.
            Some(StagedTreeIntent::BaseOverrides(base)) if self.dataset.source_id() != Some(id) => {
                candidate_expansion.replace_base_overrides(base.iter().copied())
            }
            _ => false,
        };
        let mut groups = self
            .groups
            .stage(source_changed, staged.and_then(|s| s.group_paths.as_ref()));
        let order_dirty = self.dirty.affects_order() || tree_dirty || groups.pending_dirty;
        let pins = self.pins.candidate(staged, source_changed);
        let next_frame_id = self.frame_id.saturating_add(1);
        let candidate = self.dataset.build_prepare_candidate(
            source,
            &mut PrepareContext {
                query: &self.query,
                expansion: CandidateExpansion {
                    tree: &mut candidate_expansion,
                    groups: &mut groups,
                    remote_budgets: self.remote_tree_budgets,
                },
                order_dirty,
                instance_id: self.instance_id,
                layout_epoch: self.view.columns.layout_epoch(),
                next_frame_id,
                scroll_y: self.view.viewport.scroll_y,
                viewport: self.anchor_viewport(),
                heights: staged.and_then(|s| s.heights.as_ref()),
                pinned_rows: [&pins[0], &pins[1]],
            },
        )?;

        // All fallible work succeeded — commit atomically!
        if source_changed {
            self.interaction.on_source_changed(effects)?;
            self.view
                .columns
                .discard_preview_on_source_switch(self.interaction.next_resize_id());
            self.driving_signature = self
                .driving_signature
                .map(|_| self.height_driving_width_signature());
            self.view.viewport.scroll_x = SubPx::ZERO;
            self.view.viewport.scroll_y = SubPx::ZERO;
        }
        groups.pending_dirty = false;
        self.groups = groups;
        let mut staged = self.staging.take(id).unwrap_or_default();
        if self.dataset.source_id().is_none() {
            self.staging.finish_binding();
        }
        let heights = staged.heights.take();
        let bound_scroll = self.bound_scroll.take();
        let restored = staged
            .scroll
            .or(if source_changed { None } else { bound_scroll });
        self.pins.commit(staged, source_changed);
        self.interaction
            .bind_source(source.source_id(), source.version_scope());
        candidate_expansion.clear_visible_toggle_cache();
        self.tree_expansion = candidate_expansion;

        self.frame_id = next_frame_id;
        self.dirty = PrepareDirty::default();
        self.view.vertical = candidate.vertical_layout(self.view.vertical);

        let viewport = self.anchor_viewport();
        if let Some((focus, rank)) = self.advance_focus(Some(source)) {
            self.install_resolved_focus(focus, rank);
        }
        let focus = self.interaction.selection.focus;
        let edit_info = self
            .interaction
            .edit
            .as_ref()
            .map(|e| (e.session_id, e.origin.occurrence));
        self.interaction.selection.focus = self.dataset.commit_prepared(
            candidate,
            heights,
            source,
            CommitContext {
                anchor_mode: self.anchor_mode,
                viewport,
                focus,
                edit: edit_info,
                groups: &self.groups.interner,
            },
            &mut self.view.viewport.scroll_y,
        );
        if let Some((x, y)) = restored {
            self.anchor_mode = crate::AnchorMode::Anchor;
            self.view.viewport.scroll_x = x;
            self.view.viewport.scroll_y = y;
        }
        self.clamp_scroll();
        if restored.is_some() {
            self.dataset.capture_scroll_anchor(
                self.anchor_viewport(),
                self.view.viewport.scroll_y,
                Some(source),
            );
        }
        self.refresh_resident_ranks(Some(source));
        let query_epoch = self.dataset.query_epoch();
        if self
            .interaction
            .selection
            .all_matching
            .as_ref()
            .is_some_and(|selection| selection.query_epoch != query_epoch)
        {
            self.interaction.selection.all_matching = None;
        }
        self.interaction.selection.on_view_or_columns_changed(
            self.dataset.view_epoch(),
            self.view.columns.col_order_epoch(),
            self.view.viewport.direction,
        );
        Ok(self.dataset.prepared().expect("just committed"))
    }
}
