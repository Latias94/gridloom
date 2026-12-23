use super::{
    ColumnFlags, DataSource, DisplayKey, FocusTarget, FrameToken, GridEngine, GridError,
    GridViewSnapshot, HeaderKind, HitHint, HitTarget, MatchMembership, OccurrenceId, PlanError,
    RowId, VerticalBand, ViewRank, raw_hit_test, validate_hit_against_prepared,
};
use crate::{Read, SubtreeSelectionScope, TreeDisclosureMetrics, tree_disclosure_rect};
use alloc::collections::BTreeSet;

use crate::source::{IdentityPresence, IdentityProbe, identity_presence};

impl GridEngine {
    /// Sets logical focus directly without bypassing engine interaction invariants.
    ///
    /// For materialized/tree views, synchronously refreshes the offscreen resident pin cache.
    /// On an already-prepared `IdentityFlat` view where the target row is offscreen, call
    /// [`Self::set_focus_with_source`] (or call [`Self::prepare`] afterward) so the offscreen
    /// resident rank is resolved against `DataSource::locate_row`.
    pub fn set_focus(&mut self, focus: FocusTarget) {
        self.interaction.selection.focus = focus;
        self.interaction.clear_pending_nav_focus();
        let _ = self.dataset.sync_focus_resident(None, focus);
    }

    /// Sets logical focus under a validated read lease so offscreen `IdentityFlat` targets are
    /// pinned immediately in [`Self::frame_requirements`] and [`Self::project_into`] without
    /// requiring a redundant [`Self::prepare`].
    pub fn set_focus_with_source(
        &mut self,
        source: &dyn DataSource,
        focus: FocusTarget,
    ) -> Result<(), PlanError> {
        self.dataset.sync_focus_resident(Some(source), focus)?;
        self.interaction.selection.focus = focus;
        self.interaction.clear_pending_nav_focus();
        Ok(())
    }

    /// Reports explicit row selection or confirmed membership in the committed select-all.
    /// Unmaterialized identities require a source lease to establish membership.
    pub fn is_row_selected(&self, row: RowId) -> bool {
        self.prepared().is_some_and(|view| {
            self.interaction.selection.is_row_selected(
                row,
                view.token().source,
                view.query_epoch(),
                view.is_direct_match_row(row),
            )
        })
    }

    /// Resolves selection for a display rank under the committed lease. This also works
    /// for identity-flat sources that do not provide a reverse lookup for business IDs.
    pub fn is_row_selected_at(
        &self,
        source: &dyn DataSource,
        rank: ViewRank,
    ) -> Result<bool, PlanError> {
        let Some(view) = self.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        Ok(view.row_info(rank, Some(source)).is_some_and(|info| {
            info.row.is_some_and(|row| {
                self.interaction.selection.is_row_selected(
                    row,
                    view.token().source,
                    view.query_epoch(),
                    info.direct_match || view.is_direct_match_row(row),
                )
            })
        }))
    }

    /// Toggles row-identity selection for `row` against the currently bound source.
    ///
    /// Returns `false` without changing selection if no source has been prepared or
    /// select-all is active and the row's membership is unknown. Use
    /// [`Self::toggle_row_selection_at`] to resolve an unmaterialized row with a lease.
    pub fn toggle_row_selection(&mut self, row: RowId) -> bool {
        let Some(view) = self.dataset.prepared() else {
            return false;
        };
        self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            view.row_membership(row),
        )
    }

    /// Toggles the row identity at `rank` under the committed read lease.
    /// With select-all active, a matching row is toggled in the exclusions instead.
    /// Returns `Ok(false)` if unbound or the rank has no loaded data row.
    pub fn toggle_row_selection_at(
        &mut self,
        source: &dyn DataSource,
        rank: ViewRank,
    ) -> Result<bool, GridError> {
        let Some(view) = self.dataset.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        let Some(info) = view.row_info(rank, Some(source)) else {
            return Ok(false);
        };
        let Some(row) = info.row else {
            return Ok(false);
        };
        let membership = if info.direct_match {
            MatchMembership::Matched
        } else {
            view.row_membership(row)
        };
        Ok(self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            membership,
        ))
    }

    /// Toggles selection by row identity under the committed read lease.
    /// For an unmaterialized identity-flat row, returns `Ok(false)` unless the lease can
    /// locate and read that identity. For a non-resident remote-tree row while select-all is
    /// active, returns `Ok(false)` without mutating selection. Use [`Self::toggle_row_selection_at`]
    /// if the rank is known.
    pub fn toggle_row_selection_with_source(
        &mut self,
        source: &dyn DataSource,
        row: RowId,
    ) -> Result<bool, GridError> {
        let Some(view) = self.dataset.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        let mut membership = view.row_membership(row);
        if membership == MatchMembership::Unknown {
            if view.is_identity_flat() {
                let key = DisplayKey::Data(OccurrenceId::from_flat_row(row));
                let info = view
                    .locate_key_with_source(key, Some(source))
                    .and_then(|rank| view.row_info(rank, Some(source)));
                if !info.is_some_and(|info| info.row == Some(row) && info.direct_match) {
                    return Ok(false);
                }
                membership = MatchMembership::Matched;
            } else if self
                .interaction
                .selection
                .has_active_all_matching(view.token().source, view.query_epoch())
            {
                return Ok(false);
            }
        }
        Ok(self.interaction.selection.toggle_row_membership(
            row,
            view.token().source,
            view.query_epoch(),
            membership,
        ))
    }

    /// Starts a visual cell range selection synchronously against the engine's **current**
    /// committed layout and authoritative view & column-order epochs.
    ///
    /// For UI-sourced or deferred visual coordinates, use [`Self::begin_selection_range_with_token`]
    /// or [`Self::reduce`] with a token-stamped [`HitHint`] so stale preview/sort coordinates are
    /// rejected per ADR-0001.
    ///
    /// Returns `false` if unbound, out of bounds, or while a live resize preview temporarily
    /// diverges from committed column display order.
    pub fn begin_selection_range(&mut self, row: u64, col: u32, additive: bool) -> bool {
        let Some(prepared) = self.dataset.prepared() else {
            return false;
        };
        if self.view.columns.preview_order_diverged()
            || row >= prepared.row_count()
            || col >= self.view.columns.solved_columns().cols.len() as u32
        {
            return false;
        }
        self.interaction.selection.ranges.begin(
            (
                self.dataset.view_epoch(),
                self.view.columns.col_order_epoch(),
                self.view.viewport.direction,
            ),
            row,
            col,
            additive,
        );
        self.interaction.clear_pending_nav_focus();
        true
    }

    /// Starts a visual cell range selection verified against its originating [`FrameToken`].
    ///
    /// Rejects stale tokens (such as coordinates captured during a now-cancelled resize preview,
    /// before a sort/filter update, or from another engine/source), out-of-bounds coordinates, or
    /// calls made while preview column order diverges.
    pub fn begin_selection_range_with_token(
        &mut self,
        token: FrameToken,
        row: u64,
        col: u32,
        additive: bool,
    ) -> bool {
        if token != self.current_token() {
            return false;
        }
        self.begin_selection_range(row, col, additive)
    }

    /// Extends the active visual cell range selection synchronously against the current committed layout.
    ///
    /// For UI-sourced or deferred coordinates, use [`Self::extend_selection_range_with_token`].
    ///
    /// Returns `false` if unbound, out of bounds, or while preview display order diverges.
    pub fn extend_selection_range(&mut self, row: u64, col: u32) -> bool {
        let Some(prepared) = self.dataset.prepared() else {
            return false;
        };
        if self.view.columns.preview_order_diverged()
            || row >= prepared.row_count()
            || col >= self.view.columns.solved_columns().cols.len() as u32
        {
            return false;
        }
        self.interaction.extend_navigation_range(
            (
                self.dataset.view_epoch(),
                self.view.columns.col_order_epoch(),
                self.view.viewport.direction,
            ),
            row,
            col,
        )
    }

    /// Extends the active visual cell range selection verified against its originating [`FrameToken`].
    ///
    /// Rejects stale tokens, out-of-bounds coordinates, or diverged preview column order.
    pub fn extend_selection_range_with_token(
        &mut self,
        token: FrameToken,
        row: u64,
        col: u32,
    ) -> bool {
        if token != self.current_token() {
            return false;
        }
        self.extend_selection_range(row, col)
    }

    /// Clears all visual ranges and identity row selections cleanly.
    pub fn clear_selection(&mut self) {
        self.clear_selection_preserving_focus();
        self.set_focus(FocusTarget::None);
    }

    /// Sets explicit membership, respecting exclusions from the current select-all.
    pub fn set_row_selected(&mut self, row: RowId, selected: bool) -> bool {
        let Some(view) = self.prepared() else {
            return false;
        };
        self.set_row_membership(row, selected, view.row_membership(row))
    }

    fn set_row_membership(
        &mut self,
        row: RowId,
        selected: bool,
        membership: MatchMembership,
    ) -> bool {
        let Some(view) = self.dataset.prepared() else {
            return false;
        };
        let selection = &mut self.interaction.selection;
        let source = view.token().source;
        let epoch = view.query_epoch();
        if selection.is_row_selected(row, source, epoch, membership == MatchMembership::Matched)
            == selected
        {
            return false;
        }
        selection.toggle_row_membership(row, source, epoch, membership)
    }

    /// Validates the identity before selecting it. Removed identities may still be deselected.
    pub fn set_row_selected_with_source(
        &mut self,
        source: &dyn DataSource,
        row: RowId,
        selected: bool,
    ) -> Result<bool, PlanError> {
        let Some(view) = self.prepared() else {
            return Ok(false);
        };
        view.validate_lease(source)?;
        let present = identity_presence(source, &self.groups.interner, IdentityProbe::Row(row))?
            == IdentityPresence::Present;
        if selected && !present {
            return Ok(false);
        }
        let membership = if !present {
            MatchMembership::NotMatched
        } else if view.is_identity_flat() {
            MatchMembership::Matched
        } else {
            view.row_membership(row)
        };
        Ok(self.set_row_membership(row, selected, membership))
    }

    /// Replaces row identities and any select-all rule. Occurrence selection is independent.
    pub fn replace_selected_rows(&mut self, rows: impl IntoIterator<Item = RowId>) -> bool {
        if self.prepared().is_none() {
            return false;
        }
        let rows = rows.into_iter().collect();
        let selection = &mut self.interaction.selection;
        let changed = selection.all_matching.take().is_some() || selection.selected_rows != rows;
        selection.selected_rows = rows;
        changed
    }

    pub fn is_occurrence_selected(&self, occurrence: OccurrenceId) -> bool {
        self.interaction
            .selection
            .selected_occurrences
            .contains(&occurrence)
    }

    pub fn set_occurrence_selected(&mut self, occurrence: OccurrenceId, selected: bool) -> bool {
        if self.prepared().is_none() {
            return false;
        }
        let set = &mut self.interaction.selection.selected_occurrences;
        if selected {
            set.insert(occurrence)
        } else {
            set.remove(&occurrence)
        }
    }

    pub fn replace_selected_occurrences(
        &mut self,
        occurrences: impl IntoIterator<Item = OccurrenceId>,
    ) -> bool {
        if self.prepared().is_none() {
            return false;
        }
        let next = occurrences.into_iter().collect();
        let set = &mut self.interaction.selection.selected_occurrences;
        if *set == next {
            return false;
        }
        *set = next;
        true
    }

    /// Clears identity and visual selection while preserving keyboard focus.
    pub fn clear_selection_preserving_focus(&mut self) -> bool {
        self.interaction.selection.clear_preserving_focus()
    }

    /// Counts retired selection identities, including exclusions. Focus does not count twice.
    pub fn retire_selection_identities(
        &mut self,
        source: &dyn DataSource,
    ) -> Result<usize, PlanError> {
        let Some(view) = self.prepared() else {
            return Ok(0);
        };
        view.validate_lease(source)?;
        let absent = |probe| {
            identity_presence(source, &self.groups.interner, probe)
                .map(|p| p == IdentityPresence::Absent)
        };
        let s = &self.interaction.selection;
        let mut rows = BTreeSet::new();
        let mut occurrences = BTreeSet::new();
        for &row in s
            .selected_rows
            .iter()
            .chain(s.all_matching.iter().flat_map(|all| &all.exclusions))
        {
            if absent(IdentityProbe::Row(row))? {
                rows.insert(row);
            }
        }
        for &occ in &s.selected_occurrences {
            if absent(IdentityProbe::Target(occ.into()))? {
                occurrences.insert(occ);
            }
        }
        let clear_focus = match s.focus.display_key() {
            Some(DisplayKey::Data(occ)) => absent(IdentityProbe::Target(occ.into()))?,
            Some(DisplayKey::Group(id)) => {
                absent(IdentityProbe::Target(crate::MeasureTarget::Group(id)))?
            }
            _ => false,
        };
        let s = &mut self.interaction.selection;
        let mut retired = occurrences.len();
        for occ in occurrences {
            s.selected_occurrences.remove(&occ);
        }
        for row in rows {
            retired += usize::from(s.selected_rows.remove(&row));
            if let Some(all) = &mut s.all_matching {
                retired += usize::from(all.exclusions.remove(&row));
            }
        }
        if clear_focus {
            self.set_focus(FocusTarget::None);
        }
        Ok(retired)
    }

    /// Selects the root and its descendants by occurrence, returning the size of the subtree selected.
    /// A failed topology read leaves the prior selection unchanged.
    pub fn select_tree_subtree(
        &mut self,
        source: &dyn DataSource,
        root: OccurrenceId,
        scope: SubtreeSelectionScope,
        additive: bool,
    ) -> Result<usize, PlanError> {
        let view = self.prepared().ok_or(PlanError::DirtyView)?;
        view.validate_lease(source)?;
        let tree = source.topology().ok_or(PlanError::UnsupportedTreeClosure)?;
        let mut selected = BTreeSet::new();
        match scope {
            SubtreeSelectionScope::VisibleOnly => {
                // Prepared tree nodes are parent-before-child, including in grouped projections.
                for node in view.tree_nodes() {
                    if node.occurrence == root
                        || node.parent.is_some_and(|parent| selected.contains(&parent))
                    {
                        selected.insert(node.occurrence);
                    }
                }
            }
            SubtreeSelectionScope::AllInTopology => {
                if !matches!(tree.node(root), Read::Value(_)) {
                    return Ok(0);
                }
                let mut stack = alloc::vec![root];
                while let Some(parent) = stack.pop() {
                    if !selected.insert(parent) {
                        continue;
                    }
                    let n = tree
                        .child_count(parent)
                        .exact()
                        .ok_or(PlanError::IncompleteData)?;
                    for i in 0..n {
                        let child = tree
                            .child_at(parent, i)
                            .value()
                            .ok_or(PlanError::IncompleteData)?;
                        stack.push(child.occurrence);
                    }
                }
            }
        }
        let count = selected.len();
        if count > 0 {
            if !additive {
                self.clear_selection_preserving_focus();
            }
            self.interaction
                .selection
                .selected_occurrences
                .extend(selected);
        }
        Ok(count)
    }

    /// Returns a chevron hint only for the painted disclosure control of an expandable tree cell.
    pub fn hit_hint_for_tree(
        &self,
        source: &dyn DataSource,
        snapshot: &GridViewSnapshot<'_>,
        phys_x: i32,
        phys_y: i32,
        metrics: TreeDisclosureMetrics,
    ) -> Result<HitHint, PlanError> {
        let hint = self.hit_hint_for(source, snapshot, phys_x, phys_y)?;
        if let HitHint::Cell {
            token,
            rank,
            key: DisplayKey::Data(occurrence),
            col_id,
            visual_col,
            band,
            ..
        } = hint
            && let Some(view) = self.prepared().filter(|v| v.is_tree())
            && self
                .columns()
                .iter()
                .any(|c| c.id == col_id && c.flags.contains(ColumnFlags::TREE_PRIMARY))
            && let Some(info) = view
                .row_info(rank, Some(source))
                .filter(crate::PreparedRowInfo::has_children)
            && let Some(col) = snapshot.column_by_visual_index(visual_col)
        {
            let rows = match band {
                VerticalBand::PinnedTop => snapshot.pinned_top_rows,
                VerticalBand::PinnedBottom => snapshot.pinned_bottom_rows,
                _ => snapshot.rows,
            };
            if let Some(row) = rows.iter().find(|r| r.rank == rank)
                && tree_disclosure_rect(snapshot, row, col, info.depth, metrics)
                    .is_some_and(|r| r.contains(phys_x, phys_y))
            {
                return Ok(HitHint::TreeChevron { token, occurrence });
            }
        }
        Ok(hint)
    }

    /// Translates a device-pixel coordinate into a token-stamped reducer [`HitHint`] under a short read lease.
    pub fn hit_hint_for(
        &self,
        source: &dyn DataSource,
        snapshot: &GridViewSnapshot<'_>,
        phys_x: i32,
        phys_y: i32,
    ) -> Result<HitHint, PlanError> {
        let current = self.current_token();
        if snapshot.token != current {
            return Err(PlanError::StaleFrameToken);
        }
        if let Some(prepared) = self.dataset.prepared() {
            prepared.validate_lease(source)?;
        }
        let target = raw_hit_test(snapshot, phys_x, phys_y);
        match target {
            HitTarget::Empty => Ok(HitHint::Empty),
            HitTarget::StickyGroup {
                token,
                group_id,
                rank,
                depth,
            }
            | HitTarget::InlineGroup {
                token,
                group_id,
                rank,
                depth,
            } => Ok(HitHint::GroupHeader {
                token,
                group_id,
                rank,
                depth,
                sticky: matches!(target, HitTarget::StickyGroup { .. }),
            }),
            HitTarget::ResizeHandle {
                token,
                col_id,
                pin,
                edge,
            } => {
                let solved = self.view.columns.solved_columns();
                let Some(idx) = solved.col_index_by_id(col_id) else {
                    return Ok(HitHint::Empty);
                };
                let solved_col = solved.cols[idx];
                if !solved_col.resizable {
                    return Ok(HitHint::Empty);
                }
                Ok(HitHint::ResizeHandle {
                    token,
                    col_id,
                    pin,
                    edge,
                    current_width_subpx: solved_col.width_subpx,
                })
            }
            HitTarget::Header {
                token, kind, pin, ..
            } => match kind {
                HeaderKind::Leaf(col_id) => {
                    let solved = self.view.columns.solved_columns();
                    let display_col = solved
                        .col_index_by_id(col_id)
                        .map_or(0, |idx| solved.cols[idx].display_index);
                    Ok(HitHint::Header {
                        token,
                        col_id,
                        pin,
                        display_col,
                    })
                }
                HeaderKind::Group(_) | HeaderKind::Placeholder(_) => Ok(HitHint::Empty),
            },
            HitTarget::BodyCell {
                rank, display_col, ..
            } => {
                validate_hit_against_prepared(
                    self.prepared(),
                    self.solved_columns(),
                    target,
                    current,
                    source,
                )?;
                Ok(self.row_hit_hint(source, rank, display_col as usize))
            }
        }
    }

    fn row_hit_hint(&self, source: &dyn DataSource, rank: ViewRank, display_col: usize) -> HitHint {
        let Some(view) = self.prepared() else {
            return HitHint::Empty;
        };
        let Some(info) = view.row_info(rank, Some(source)) else {
            return HitHint::Empty;
        };
        let token = self.current_token();
        if let DisplayKey::Group(group_id) = info.key {
            return HitHint::GroupHeader {
                token,
                group_id,
                rank,
                depth: info.group_depth,
                sticky: false,
            };
        }
        let solved = self.solved_columns();
        let Some(visual_col) = solved.display_to_visual(display_col, self.view.viewport.direction)
        else {
            return HitHint::Empty;
        };
        let col = solved.cols[display_col];
        let col_def = &self.columns()[col.schema_index];
        let version = info
            .row
            .and_then(|row| source.field_version(row, col.field).value());
        HitHint::Cell {
            token,
            band: view.row_band(rank).expect("rank in view"),
            rank,
            key: info.key,
            row: info.row,
            version,
            visual_col: visual_col as u32,
            col_id: col.col_id,
            field: col.field,
            editable: version.is_some()
                && col_def.flags.contains(ColumnFlags::EDITABLE)
                && source.capabilities().revisioned_write,
        }
    }

    /// Resolves the currently focused row/cell (or the active visual lead cell after keyboard
    /// navigation) into a token-stamped [`HitHint`] under a validated read lease so
    /// keyboard inputs (`F2`, type-to-edit, `Space` select) preserve full anti-ABA guarantees.
    pub fn focus_hit_hint(&self, source: &dyn DataSource) -> Result<HitHint, PlanError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(HitHint::Empty);
        };
        prepared.validate_lease(source)?;
        let solved = self.view.columns.solved_columns();
        let direction = self.view.viewport.direction;
        let focus = self.interaction.selection.focus;
        let locate = |key| self.dataset.focus_rank_with_source(focus, key, source);
        let position = match focus {
            FocusTarget::Cell { key, col } => locate(key).zip(solved.col_index_by_id(col)),
            FocusTarget::Row(key) => {
                locate(key).map(|rank| (rank, solved.visual_to_display(0, direction).unwrap_or(0)))
            }
            FocusTarget::None
                if self.interaction.has_pending_nav_focus()
                    && !self.view.columns.preview_order_diverged() =>
            {
                let Some((lead_row, lead_col)) = self.navigation_target() else {
                    return Ok(HitHint::Empty);
                };
                solved
                    .visual_to_display(lead_col as usize, direction)
                    .map(|display| (lead_row, display))
            }
            _ => None,
        };
        Ok(position.map_or(HitHint::Empty, |(rank, display)| {
            self.row_hit_hint(source, rank, display)
        }))
    }
}

impl GridEngine {
    pub(super) fn tree_nav_context(
        &self,
        rank: ViewRank,
        visual_col: u32,
    ) -> Option<crate::TreeNavContext> {
        let view = self.prepared().filter(|v| v.is_tree())?;
        let info = view.row_info(rank, None)?;
        let DisplayKey::Data(occurrence) = info.key else {
            return None;
        };
        let cols = self.solved_columns();
        let display = cols.visual_to_display(visual_col as usize, self.viewport().direction)?;
        let primary = |index: usize| {
            self.columns()[cols.cols[index].schema_index]
                .flags
                .contains(ColumnFlags::TREE_PRIMARY)
        };
        let on_tree_column =
            primary(display) || (display == 0 && !(0..cols.cols.len()).any(primary));
        let parent_rank = view
            .tree_parent(occurrence)
            .and_then(|id| view.locate_display_key(DisplayKey::Data(id)));
        let first_child_rank = if info.expanded {
            view.tree_nodes()
                .iter()
                .filter(|n| n.parent == Some(occurrence))
                .find_map(|n| view.locate_display_key(DisplayKey::Data(n.occurrence)))
        } else {
            None
        };
        Some(crate::TreeNavContext {
            occurrence,
            expanded: info.expanded,
            has_children: info.has_children(),
            parent_rank,
            first_child_rank,
            on_tree_column,
        })
    }

    pub(super) fn live_edit_origin(&self) -> Option<(ViewRank, u32)> {
        let edit = self.active_edit()?;
        if self.view.columns.preview_order_diverged() {
            return None;
        }
        let rank = self
            .dataset
            .edit_rank(edit.session_id, edit.origin.occurrence)?;
        let cols = self.solved_columns();
        let col = cols.display_to_visual(
            cols.col_index_by_id(edit.origin.col)?,
            self.viewport().direction,
        )?;
        Some((rank, col as u32))
    }

    // A verified write can change the revision before the host has a chance to
    // resolve the destination. Only identity-flat body slots need a fresh read.
    pub(super) fn advance_focus(
        &self,
        source: Option<&dyn DataSource>,
    ) -> Option<(FocusTarget, ViewRank)> {
        if !self.interaction.pending_post_commit() {
            return None;
        }
        let view = self.prepared()?;
        let (rank, visual) = self.navigation_target()?;
        let key = match view.materialized_display_key_at(rank) {
            Some(DisplayKey::Gap { .. }) => return None,
            Some(key) => key,
            None => {
                let source = source.filter(|s| {
                    s.source_id() == view.token().source
                        && s.order_revision() == view.token().order_rev
                })?;
                let row = source.row_at(view.source_ordinal_at(rank)?).value()?;
                DisplayKey::Data(OccurrenceId::from_flat_row(row))
            }
        };
        let cols = self.solved_columns();
        let display = cols.visual_to_display(visual as usize, self.viewport().direction)?;
        Some((
            FocusTarget::Cell {
                key,
                col: cols.cols[display].col_id,
            },
            rank,
        ))
    }

    /// The keyboard destination in current visual order, including pending rank-only focus.
    pub fn navigation_target(&self) -> Option<(ViewRank, u32)> {
        let view = self.prepared()?;
        let cols = self.solved_columns();
        if self.view.columns.preview_order_diverged() || cols.cols.is_empty() {
            return None;
        }
        let direction = self.viewport().direction;
        if self.interaction.has_pending_nav_focus() {
            return self
                .interaction
                .visual_lead_cell(
                    (self.dataset.view_epoch(), self.col_order_epoch(), direction),
                    view.row_count(),
                    cols.cols.len() as u32,
                )
                .map(|(r, c)| (ViewRank(r), c));
        }
        let focus = self.interaction.selection.focus;
        let rank = self.dataset.focus_rank(focus)?;
        let col = match focus {
            FocusTarget::Cell { col, .. } => {
                cols.display_to_visual(cols.col_index_by_id(col)?, direction)? as u32
            }
            FocusTarget::TreeChevron(_) => {
                let display = cols
                    .cols
                    .iter()
                    .position(|c| {
                        self.columns()[c.schema_index]
                            .flags
                            .contains(ColumnFlags::TREE_PRIMARY)
                    })
                    .unwrap_or(0);
                cols.display_to_visual(display, direction)? as u32
            }
            _ => 0,
        };
        Some((rank, col))
    }

    /// Resolve a pending visual cell without retaining the source. Unloaded gaps remain pending.
    pub fn resolve_pending_focus(&mut self, source: &dyn DataSource) -> Result<bool, PlanError> {
        let Some(view) = self.prepared() else {
            return Ok(false);
        };
        if !self.interaction.has_pending_nav_focus() {
            return Ok(false);
        }
        if let Some((focus, rank)) = self.advance_focus(Some(source)) {
            self.install_resolved_focus(focus, rank);
            return Ok(true);
        }
        view.validate_lease(source)?;
        let Some((rank, visual)) = self.navigation_target() else {
            return Ok(false);
        };
        let Some(info) = view.row_info(rank, Some(source)) else {
            return Ok(false);
        };
        let cols = self.solved_columns();
        let Some(index) = cols.visual_to_display(visual as usize, self.viewport().direction) else {
            return Ok(false);
        };
        let focus = match info.key {
            DisplayKey::Gap { .. } => return Ok(false),

            key => FocusTarget::Cell {
                key,
                col: cols.cols[index].col_id,
            },
        };
        self.install_resolved_focus(focus, rank);
        Ok(true)
    }
    pub(super) fn install_resolved_focus(&mut self, focus: FocusTarget, rank: ViewRank) {
        self.set_focus(focus);
        self.dataset.update_resident_caches_after_reduce(
            focus,
            true,
            Some(rank),
            self.interaction.active_edit().map(|e| e.session_id),
            false,
            None,
        );
    }
}
