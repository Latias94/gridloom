use alloc::vec::Vec;

use super::GridEngine;
use crate::axis::HeightMutationStatus;
use crate::dataset::{CommitContext, PrepareContext, RowHeightOp};
use crate::edit::HistoryOwner;
use crate::error::{CapacityError, CapacityKind, GridError, PlanError};
use crate::group::{GroupExpansionState, GroupSortPolicy, MAX_GROUP_DEPTH};
use crate::id::{ColId, FieldId, FilterId, GroupId, MeasureTarget, MeasurementKey, OccurrenceId};
use crate::interaction::EffectQueue;
use crate::layout_state::toggle_sort_in_query;
use crate::pipeline::{CandidateExpansion, PreparedView, RemoteTreeBudgets};
use crate::plan::{FilterExpr, ParentMatchPolicy, SortSpec};
use crate::source::{DataSource, GroupValue};
use crate::tree::{ExpandDepth, FilterExpandPolicy, TreeExpansionState};
use crate::units::SubPx;

impl GridEngine {
    /// Changes the number of retained group trie nodes allowed at the next prepare.
    pub fn set_group_budget(&mut self, max_nodes: usize) {
        if self.group_budget != max_nodes {
            self.group_budget = max_nodes;
            self.view_dirty = true;
        }
    }

    /// Changes the limits for the next remote tree preparation.
    pub fn set_remote_tree_budgets(&mut self, budgets: RemoteTreeBudgets) {
        if self.remote_tree_budgets != budgets {
            self.remote_tree_budgets = budgets;
            self.view_dirty = true;
        }
    }

    /// Groups sorted flat rows or tree roots by the ordered field path.
    pub fn set_group_by(&mut self, fields: Vec<FieldId>) -> Result<(), PlanError> {
        if fields.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        if self.query.group_by != fields {
            self.query.group_by = fields;
            self.view_dirty = true;
        }
        Ok(())
    }

    pub fn set_group_sort_policy(&mut self, policy: GroupSortPolicy) {
        if self.query.group_sort != policy {
            self.query.group_sort = policy;
            self.view_dirty = true;
        }
    }

    pub fn group_expansion(&self) -> &GroupExpansionState {
        &self.group_expansion
    }

    pub fn group_path(&self, id: GroupId) -> Option<Vec<(FieldId, GroupValue)>> {
        self.group_interner.path(id)
    }

    /// Keeps a known path resident even when it is neither active nor explicitly toggled.
    pub fn set_group_pinned(&mut self, id: GroupId, pinned: bool) -> bool {
        self.group_interner.set_pinned(id, pinned)
    }

    /// Records explicit expansion intent for a group in the current source's trie.
    pub fn set_group_expanded(&mut self, id: GroupId, expanded: bool) -> bool {
        if self.group_interner.node(id).is_none() {
            return false;
        }
        if self.group_expansion.set_expanded(id, expanded) {
            self.view_dirty = true;
        }
        true
    }

    pub fn toggle_group_expanded(&mut self, id: GroupId) -> bool {
        self.set_group_expanded(id, !self.group_expansion.is_expanded(id))
    }

    /// Restores one group to its default expanded state on the next prepare.
    pub fn clear_override(&mut self, id: GroupId) -> bool {
        let changed = self.group_expansion.clear_override(id);
        self.view_dirty |= changed;
        changed
    }

    /// Restores all groups to their default expanded state on the next prepare.
    pub fn clear_overrides(&mut self) -> bool {
        let changed = self.group_expansion.clear_overrides();
        self.view_dirty |= changed;
        changed
    }

    /// Replaces the active [`SortSpec`]. Call [`Self::prepare`] to materialize.
    pub fn set_sort(&mut self, sort: SortSpec) {
        if self.query.sort != sort {
            self.query.sort = sort;
            self.view_dirty = true;
        }
    }

    /// Toggles sorting on `col_id`, preserving custom sort options. Call [`Self::prepare`] to materialize.
    pub fn toggle_sort(&mut self, col_id: ColId, additive: bool) {
        if toggle_sort_in_query(self.layout.columns(), &mut self.query, col_id, additive) {
            self.view_dirty = true;
        }
    }

    /// Replaces or clears the active filter expression and syncs reversible tree filter scope.
    pub fn set_filter(&mut self, filter: Option<(FilterId, FilterExpr)>) {
        if self.query.filter == filter {
            return;
        }
        let filter_id = filter.as_ref().map(|(id, _)| *id);
        self.query.filter = filter;
        self.tree_expansion.sync_filter(filter_id);
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
    }

    /// Sets how matching parent nodes behave during tree filtering.
    pub fn set_parent_match_policy(&mut self, policy: ParentMatchPolicy) {
        if self.query.parent_match_policy != policy {
            self.query.parent_match_policy = policy;
            self.expansion_policy_dirty = true;
            self.view_dirty = true;
        }
    }

    /// Updates the configured default tree expansion depth while preserving the active filter
    /// scope and [`FilterExpandPolicy`].
    pub fn set_tree_expand_depth(&mut self, depth: ExpandDepth) {
        self.configured_expand_depth = depth;
        let policy = self.tree_expansion.filter_expand_policy();
        self.tree_expansion = TreeExpansionState::new(depth).with_filter_expand_policy(policy);
        self.tree_expansion
            .sync_filter(self.query.filter.as_ref().map(|(id, _)| *id));
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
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
            self.expansion_policy_dirty = true;
            self.view_dirty = true;
        }
    }

    /// Returns the configured default row height in subpixels.
    pub fn default_row_height_subpx(&self) -> u32 {
        self.dataset.default_row_height_subpx()
    }

    /// Updates the default row height transactionally, preserving explicit overrides,
    /// measurements, and scroll anchoring.
    pub fn set_default_row_height(&mut self, height_subpx: u32) -> Result<bool, GridError> {
        self.set_default_row_height_impl(None, height_subpx)
    }

    /// Updates the default row height under a validated read lease so `IdentityFlat` overrides
    /// and scroll anchors reconcile immediately without deferring to the next prepare.
    pub fn set_default_row_height_with_source(
        &mut self,
        source: &dyn DataSource,
        height_subpx: u32,
    ) -> Result<bool, GridError> {
        self.set_default_row_height_impl(Some(source), height_subpx)
    }

    fn set_default_row_height_impl(
        &mut self,
        source: Option<&dyn DataSource>,
        height_subpx: u32,
    ) -> Result<bool, GridError> {
        let changed = self.dataset.set_default_row_height(
            source,
            height_subpx,
            self.anchor_mode,
            &mut self.vertical_layout,
            self.viewport.sticky_depth(),
            &mut self.viewport.scroll_y,
        )?;
        if changed {
            self.layout.bump_layout_epoch();
            self.frame_id = self.frame_id.saturating_add(1);
            self.clamp_scroll();
        }
        Ok(changed)
    }

    /// Toggles explicit expansion state for one occurrence in the active scope.
    ///
    /// For currently visible nodes under the materialized policy, records `!node.expanded`
    /// immediately as an explicit boolean (immune to node remounts before the next `prepare`,
    /// per ADR-0004). When expansion policy or filtering changed since the last `prepare`,
    /// queues resolution against authoritative `u32` structural depth and live filter closure.
    pub fn toggle_expand(&mut self, occ: OccurrenceId) {
        if !self.expansion_policy_dirty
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
            self.view_dirty = true;
            return;
        }
        self.tree_expansion.queue_toggle(occ);
        self.view_dirty = true;
    }

    /// Sets explicit expansion state for one occurrence in the active scope.
    pub fn set_expanded(&mut self, occ: OccurrenceId, expanded: bool) {
        self.tree_expansion.set_expanded(occ, expanded);
        self.view_dirty = true;
    }

    /// Removes any recorded tree expansion override or pending toggle for `occ`.
    /// Useful when retiring deleted row identities on long-lived sources.
    pub fn clear_tree_expansion_override(&mut self, occ: OccurrenceId) -> bool {
        let removed = self.tree_expansion.clear_override(occ);
        self.view_dirty |= removed;
        removed
    }

    /// Expands all nodes in the active scope without clobbering base intent while filtering.
    pub fn expand_all(&mut self) {
        self.tree_expansion.expand_all();
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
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
        self.expansion_policy_dirty = true;
        self.view_dirty = true;
    }

    /// Sets an explicit height override. An unlocated row receives it during preparation.
    pub fn set_row_height_override(
        &mut self,
        target: impl Into<MeasureTarget>,
        height_subpx: u32,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            None,
            RowHeightOp::SetOverride {
                target: target.into(),
                height_subpx,
            },
        )
    }

    /// Sets an explicit user height override using a live read lease so `IdentityFlat` rows update immediately too.
    pub fn set_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        target: impl Into<MeasureTarget>,
        height_subpx: u32,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            Some(source),
            RowHeightOp::SetOverride {
                target: target.into(),
                height_subpx,
            },
        )
    }

    /// Clears an explicit user height override transactionally.
    pub fn clear_row_height_override(
        &mut self,
        target: impl Into<MeasureTarget>,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            None,
            RowHeightOp::ClearOverride {
                target: target.into(),
            },
        )
    }

    /// Clears an explicit user height override using a live read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically.
    pub fn clear_row_height_override_with_source(
        &mut self,
        source: &dyn DataSource,
        target: impl Into<MeasureTarget>,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            Some(source),
            RowHeightOp::ClearOverride {
                target: target.into(),
            },
        )
    }

    fn override_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
    ) -> Result<HeightMutationStatus, GridError> {
        Ok(self
            .mutate_row_height(source, op)?
            .expect("a valid override is always accepted"))
    }

    /// Clears any registered row measurement for `target` without affecting explicit overrides.
    /// Useful when retiring deleted row identities on long-lived sources.
    pub fn clear_row_measurement(
        &mut self,
        target: impl Into<MeasureTarget>,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            None,
            RowHeightOp::ClearMeasurement {
                target: target.into(),
            },
        )
    }

    /// Clears any registered row measurement for `target` under a validated read lease.
    pub fn clear_row_measurement_with_source(
        &mut self,
        source: &dyn DataSource,
        target: impl Into<MeasureTarget>,
    ) -> Result<HeightMutationStatus, GridError> {
        self.override_row_height(
            Some(source),
            RowHeightOp::ClearMeasurement {
                target: target.into(),
            },
        )
    }

    /// Registers the active layout key for a target prior to host row measurement.
    pub fn register_measurement_key(&mut self, key: MeasurementKey) -> bool {
        if let MeasureTarget::Group(id) = key.target
            && self.prepared().is_some()
            && self.group_interner.node(id).is_none()
        {
            return false;
        }
        self.dataset.register_measurement_key(key)
    }

    /// Limits registered row measurements per source, independently of explicit overrides.
    /// Heights evicted by a lower cap revert to their fallback on the next [`Self::prepare`].
    /// `None` leaves the cache unbounded; `Some(0)` disables measurement registration.
    pub fn set_max_measured_entries(&mut self, max: Option<usize>) {
        self.dataset.set_max_measured_entries(max);
    }

    /// Configures the row measurement cache limit, retained across source switches.
    #[must_use]
    pub fn with_max_measured_entries(mut self, max: Option<usize>) -> Self {
        self.set_max_measured_entries(max);
        self
    }

    /// Ingests a host row measurement. Returns `None` if the key is stale, unregistered,
    /// or the height is zero.
    pub fn record_row_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        self.mutate_row_height(
            None,
            RowHeightOp::RecordMeasurement {
                key,
                height_subpx,
                reported,
            },
        )
    }

    /// Ingests a host row measurement under a validated read lease so `IdentityFlat` rows and
    /// scroll anchors reconcile symmetrically.
    pub fn record_row_measurement_with_source(
        &mut self,
        source: &dyn DataSource,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        self.mutate_row_height(
            Some(source),
            RowHeightOp::RecordMeasurement {
                key,
                height_subpx,
                reported,
            },
        )
    }

    fn mutate_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        let status = self.dataset.mutate_row_height(
            source,
            op,
            self.anchor_mode,
            &mut self.vertical_layout,
            self.viewport.sticky_depth(),
            &mut self.viewport.scroll_y,
        )?;
        if status.is_some() {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(status)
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

        let mut candidate_expansion = if source_changed {
            TreeExpansionState::new(self.configured_expand_depth)
                .with_filter_expand_policy(self.tree_expansion.filter_expand_policy())
        } else {
            self.tree_expansion.clone()
        };
        let mut candidate_interner = self.group_interner.stage(source_changed, self.group_budget);
        let fresh_group_expansion = GroupExpansionState::default();
        let groups = if source_changed {
            &fresh_group_expansion
        } else {
            &self.group_expansion
        };

        let next_frame_id = self.frame_id.saturating_add(1);
        let candidate = self.dataset.build_prepare_candidate(
            source,
            &mut PrepareContext {
                query: &self.query,
                expansion: CandidateExpansion {
                    tree: &mut candidate_expansion,
                    groups,
                    interner: &mut candidate_interner,
                    remote_budgets: self.remote_tree_budgets,
                },
                view_dirty: self.view_dirty,
                instance_id: self.instance_id,
                layout_epoch: self.layout.layout_epoch(),
                next_frame_id,
                scroll_y: self.viewport.scroll_y,
                viewport: self.anchor_viewport(),
                pinned_rows: [&self.pinned_rows[0], &self.pinned_rows[1]],
            },
        )?;

        // All fallible work succeeded — commit atomically!
        if source_changed {
            self.interaction.on_source_changed(effects)?;
            self.layout
                .discard_preview_on_source_switch(self.interaction.next_resize_id());
            self.viewport.scroll_x = SubPx::ZERO;
            self.viewport.scroll_y = SubPx::ZERO;
            self.group_expansion = fresh_group_expansion;
        }
        self.group_interner = candidate_interner;
        self.interaction
            .bind_source(source.source_id(), source.version_scope());
        candidate_expansion.clear_visible_toggle_cache();
        self.tree_expansion = candidate_expansion;
        self.expansion_policy_dirty = false;
        self.frame_id = next_frame_id;
        self.view_dirty = false;
        self.vertical_layout = candidate.vertical_layout(self.vertical_layout);

        let viewport = self.anchor_viewport();
        let focus = self.interaction.selection.focus;
        let edit_info = self
            .interaction
            .edit
            .as_ref()
            .map(|e| (e.session_id, e.origin.occurrence));
        self.interaction.selection.focus = self.dataset.commit_prepared(
            candidate,
            source,
            CommitContext {
                anchor_mode: self.anchor_mode,
                viewport,
                focus,
                edit: edit_info,
                groups: &self.group_interner,
            },
            &mut self.viewport.scroll_y,
        );
        self.clamp_scroll();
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
            self.layout.col_order_epoch(),
            self.viewport.direction,
        );
        Ok(self.dataset.prepared().expect("just committed"))
    }
}
