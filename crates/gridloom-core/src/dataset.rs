//! Dataset-scoped view, row-axis, measurement, scroll-anchor, and paging state machine.
//!
//! Enforces strict separation between [`BoundDataset::Unbound`] and [`BoundDataset::Bound`]
//! so source switches are atomic full replacements, pre-binding measurements never leak
//! across sources, and all row-height mutations share one transactional reconciliation pipeline.

mod anchor;
mod heights;
use heights::build_axes_for_view;
pub(crate) use heights::{HeightContext, Retention, RowHeightOp};

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub(crate) use anchor::AnchorViewport;
use anchor::{CapturedAnchor, resolve_in_previous};

use crate::axis::{AnchorMode, HeightMutationStatus, RowAxis, RowMeasurementStore};
use crate::engine::staging::SourceStagingTable;
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::VerticalLayout;
use crate::group::GroupInterner;
use crate::id::{
    DisplayKey, EditSessionId, FrameToken, MeasureTarget, MeasurementKey, OccurrenceId, SourceId,
    ViewRank,
};
use crate::pipeline::{
    CandidateExpansion, PinnedRowSpec, PreparedView, ViewEpochs, prepare_view_candidate,
};
use crate::plan::{PageRequestTracker, QuerySpec};
use crate::selection::FocusTarget;
use crate::source::{DataSource, SourceCapabilities};
use crate::units::{SubPx, VerticalBand};

pub(crate) const DEFAULT_PAGE_IN_FLIGHT: usize = 16;

/// Pre-binding state before the first [`DataSource`] is prepared.
///
/// Generic overrides live here. The shared staging table owns per-source heights and
/// exclusions. Precedence is source override, generic override, measurement, default.
#[derive(Debug)]
pub(crate) struct UnboundDatasetState {
    default_row_height_subpx: u32,
    empty_axis: RowAxis,
    pending_default_overrides: BTreeMap<MeasureTarget, u32>,
    max_measured_entries: Option<usize>,
    page_tracker: PageRequestTracker,
}

#[derive(Debug)]
pub(crate) struct PendingHeights {
    store: RowMeasurementStore,
    cleared: BTreeSet<MeasureTarget>,
}
impl UnboundDatasetState {
    fn empty_heights(&self) -> PendingHeights {
        PendingHeights {
            store: measurement_store(self.default_row_height_subpx, self.max_measured_entries),
            cleared: BTreeSet::new(),
        }
    }
    // A rejected reply must neither create a slot nor promote an existing one.
    fn stage_measurement<T>(
        &self,
        staging: &mut SourceStagingTable,
        id: SourceId,
        apply: impl FnOnce(&mut RowMeasurementStore) -> Option<T>,
    ) -> Option<T> {
        if let Some(pending) = staging.get_mut(id).and_then(|s| s.heights.as_mut()) {
            let result = apply(&mut pending.store)?;
            staging.touch(id)?;
            Some(result)
        } else {
            let mut pending = self.empty_heights();
            let result = apply(&mut pending.store)?;
            staging.touch(id)?.heights = Some(pending);
            Some(result)
        }
    }
    fn pending<'a>(
        &self,
        staging: &'a mut SourceStagingTable,
        source: SourceId,
    ) -> Option<&'a mut PendingHeights> {
        let state = staging.touch(source)?;
        Some(state.heights.get_or_insert_with(|| self.empty_heights()))
    }
    fn active_heights_for<'a>(
        &'a self,
        source: SourceId,
        pending: Option<&'a PendingHeights>,
    ) -> impl Iterator<Item = (MeasureTarget, u32)> + 'a {
        let cleared = pending.map(|p| &p.cleared);
        let store = pending.map(|p| &p.store);
        let generic =
            self.pending_default_overrides
                .iter()
                .filter_map(move |(&target, &height)| {
                    (!cleared.is_some_and(|set| set.contains(&target))
                        && !store.is_some_and(|store| store.has_override_for(target)))
                    .then_some((target, height))
                });
        let scoped = store.into_iter().flat_map(move |store| {
            store.active_heights_for(source).filter(move |(target, _)| {
                store.has_override_for(*target)
                    || !self.pending_default_overrides.contains_key(target)
                    || cleared.is_some_and(|set| set.contains(target))
            })
        });
        scoped.chain(generic)
    }

    fn take_measurements_for(
        &mut self,
        source: SourceId,
        pending: Option<PendingHeights>,
    ) -> RowMeasurementStore {
        let PendingHeights { mut store, cleared } = pending.unwrap_or_else(|| self.empty_heights());
        for (target, height) in core::mem::take(&mut self.pending_default_overrides) {
            if !cleared.contains(&target) && !store.has_override_for(target) {
                let _ = store.set_override(target, height);
            }
        }
        store.retain_source(source);
        store
    }
}

fn measurement_store(default_height: u32, cap: Option<usize>) -> RowMeasurementStore {
    let mut store = RowMeasurementStore::new(default_height).expect("validated default row height");
    store.set_max_measured_entries(cap);
    store
}

/// Cohesive dataset-scoped state owned as one atomic unit once bound to a [`DataSource`].
#[derive(Debug)]
pub(crate) struct BoundViewState {
    default_row_height_subpx: u32,
    source_id: SourceId,
    prepared: PreparedView,
    capabilities: SourceCapabilities,
    row_axis: RowAxis,
    pinned_axes: [RowAxis; 2],
    height_ranks: BTreeMap<MeasureTarget, ViewRank>,
    measurements: RowMeasurementStore,
    scroll_anchor: Option<CapturedAnchor>,
    height_reconcile_pending: bool,
    pending_height_anchor: Option<CapturedAnchor>,
    cached_focus_rank: Option<(FocusTarget, ViewRank)>,
    cached_edit_rank: Option<(EditSessionId, ViewRank)>,
    page_tracker: PageRequestTracker,
    view_epoch: u64,
}

#[derive(Clone, Copy, Default)]
struct ResidentOrdinals {
    focus: Option<u64>,
    edit: Option<u64>,
}

impl BoundViewState {
    fn focus_rank_with_source(
        &self,
        focus: FocusTarget,
        key: DisplayKey,
        source: &dyn DataSource,
    ) -> Option<ViewRank> {
        self.cached_focus_rank
            .and_then(|(target, rank)| {
                (target == focus
                    && self.prepared.is_identity_flat()
                    && self
                        .prepared
                        .row_info(rank, Some(source))
                        .is_some_and(|info| info.key == key))
                .then_some(rank)
            })
            .or_else(|| self.prepared.locate_key_with_source(key, Some(source)))
    }

    fn compute_scroll_anchor(
        &self,
        viewport: AnchorViewport,
        scroll_y: SubPx,
        source: Option<&dyn DataSource>,
    ) -> Option<CapturedAnchor> {
        viewport.capture(
            &self.prepared,
            &self.row_axis,
            scroll_y,
            source,
            self.scroll_anchor,
        )
    }

    fn capture_scroll_anchor(
        &mut self,
        viewport: AnchorViewport,
        scroll_y: SubPx,
        source: Option<&dyn DataSource>,
    ) {
        self.scroll_anchor = self.compute_scroll_anchor(viewport, scroll_y, source);
        // A deferred height update takes precedence on the next prepare. Upgrade
        // its gap too, preserving the original pre-resize intra-row offset.
        if let Some(lease) = source
            && let Some(pending) = &mut self.pending_height_anchor
            && matches!(pending.key, crate::DisplayKey::Gap { .. })
            && self.prepared.is_identity_flat()
            && let Some(info) = self.prepared.row_info_validated(pending.rank, Some(lease))
        {
            pending.key = info.key;
        }
    }

    fn resident_ordinals(&self, ctx: CommitContext<'_>) -> ResidentOrdinals {
        ResidentOrdinals {
            focus: self.cached_focus_rank.and_then(|(target, rank)| {
                (target == ctx.focus)
                    .then(|| self.prepared.source_ordinal(rank))
                    .flatten()
            }),
            edit: self.cached_edit_rank.and_then(|(session_id, rank)| {
                (ctx.edit.is_some_and(|(active, _)| active == session_id))
                    .then(|| self.prepared.source_ordinal(rank))
                    .flatten()
            }),
        }
    }

    fn refresh_resident_caches(
        &mut self,
        source: &dyn DataSource,
        ctx: CommitContext<'_>,
        ordinals: ResidentOrdinals,
    ) -> FocusTarget {
        let locate = |key, ordinal: Option<u64>| {
            ordinal
                .and_then(|ordinal| {
                    self.prepared
                        .locate_identity_at_ordinal(key, ordinal, source)
                })
                .or_else(|| self.prepared.locate_key_with_source(key, Some(source)))
        };
        self.cached_edit_rank = ctx.edit.and_then(|(session_id, occurrence)| {
            locate(DisplayKey::Data(occurrence), ordinals.edit).map(|rank| (session_id, rank))
        });
        self.cached_focus_rank = match ctx.focus.display_key() {
            Some(gap @ DisplayKey::Gap { .. }) => self
                .prepared
                .resolve_loaded_gap(gap, source)
                .map(|(key, rank)| {
                    let focus = match ctx.focus {
                        FocusTarget::Cell { col, .. } => FocusTarget::Cell { key, col },
                        _ => FocusTarget::Row(key),
                    };
                    (focus, rank)
                }),
            Some(key @ DisplayKey::Data(_)) => {
                locate(key, ordinals.focus).map(|rank| (ctx.focus, rank))
            }
            _ => None,
        };
        self.cached_focus_rank.map_or(ctx.focus, |(focus, _)| focus)
    }
}

/// Bundled inputs for computing a [`PreparedCandidate`] transactionally.
pub(crate) struct PrepareContext<'a> {
    pub(crate) query: &'a QuerySpec,
    pub(crate) expansion: CandidateExpansion<'a>,
    pub(crate) order_dirty: bool,
    pub(crate) instance_id: u64,
    pub(crate) layout_epoch: u64,
    pub(crate) next_frame_id: u64,
    pub(crate) scroll_y: SubPx,
    pub(crate) viewport: AnchorViewport,
    pub(crate) heights: Option<&'a PendingHeights>,
    pub(crate) pinned_rows: [&'a [PinnedRowSpec]; 2],
}

/// Bundled reconciliation context for committing a [`PreparedCandidate`] atomically.
#[derive(Clone, Copy)]
pub(crate) struct CommitContext<'a> {
    pub(crate) anchor_mode: AnchorMode,
    pub(crate) viewport: AnchorViewport,
    pub(crate) focus: FocusTarget,
    pub(crate) edit: Option<(EditSessionId, OccurrenceId)>,
    pub(crate) groups: &'a GroupInterner,
}

/// Opaque candidate computed during [`GridEngine::prepare`](crate::engine::GridEngine::prepare)
/// before any state mutation occurs.
pub(crate) struct PreparedCandidate {
    source_changed: bool,
    incoming_source: SourceId,
    capabilities: SourceCapabilities,
    prepared: PreparedView,
    row_axis: RowAxis,
    pinned_axes: [RowAxis; 2],
    height_ranks: BTreeMap<MeasureTarget, ViewRank>,
    view_epoch: u64,
    anchor: Option<(ViewRank, CapturedAnchor)>,
}

impl PreparedCandidate {
    pub(crate) fn vertical_layout(&self, layout: VerticalLayout) -> VerticalLayout {
        layout.with_pinned_extents(
            self.pinned_axes[0].total_extent().0,
            self.pinned_axes[1].total_extent().0,
        )
    }
}

/// Single-authority dataset binding state machine (`Unbound` vs `Bound`).
#[derive(Debug)]
pub(crate) enum BoundDataset {
    Unbound(Box<UnboundDatasetState>),
    Bound(Box<BoundViewState>),
}

impl BoundDataset {
    pub(crate) fn new(default_row_height_subpx: u32) -> Result<Self, GridError> {
        let empty_axis = RowAxis::fixed(0, default_row_height_subpx)?;
        Ok(Self::Unbound(Box::new(UnboundDatasetState {
            default_row_height_subpx,
            empty_axis,
            pending_default_overrides: BTreeMap::new(),
            max_measured_entries: None,
            page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
        })))
    }

    pub(crate) fn default_row_height_subpx(&self) -> u32 {
        match self {
            Self::Unbound(u) => u.default_row_height_subpx,
            Self::Bound(b) => b.default_row_height_subpx,
        }
    }

    pub(crate) fn is_source_switch(&self, incoming: SourceId) -> bool {
        match self {
            Self::Unbound(_) => false,
            Self::Bound(b) => b.source_id != incoming,
        }
    }

    pub(crate) fn source_id(&self) -> Option<SourceId> {
        match self {
            Self::Unbound(_) => None,
            Self::Bound(b) => Some(b.source_id),
        }
    }

    pub(crate) fn prepared(&self) -> Option<&PreparedView> {
        match self {
            Self::Unbound(_) => None,
            Self::Bound(b) => Some(&b.prepared),
        }
    }

    pub(crate) fn focus_rank_with_source(
        &self,
        focus: FocusTarget,
        key: DisplayKey,
        source: &dyn DataSource,
    ) -> Option<ViewRank> {
        match self {
            Self::Bound(bound) => bound.focus_rank_with_source(focus, key, source),
            Self::Unbound(_) => None,
        }
    }

    pub(crate) fn capabilities(&self) -> Option<SourceCapabilities> {
        match self {
            Self::Unbound(_) => None,
            Self::Bound(b) => Some(b.capabilities),
        }
    }

    pub(crate) fn row_axis(&self) -> &RowAxis {
        match self {
            Self::Unbound(u) => &u.empty_axis,
            Self::Bound(b) => &b.row_axis,
        }
    }

    pub(crate) fn pinned_axes(&self) -> [Option<&RowAxis>; 2] {
        match self {
            Self::Unbound(_) => [None, None],
            Self::Bound(bound) => [Some(&bound.pinned_axes[0]), Some(&bound.pinned_axes[1])],
        }
    }

    pub(crate) fn pinned_extents(&self) -> [u64; 2] {
        self.pinned_axes()
            .map(|axis| axis.map_or(0, |axis| axis.total_extent().0))
    }

    pub(crate) fn page_tracker(&self) -> &PageRequestTracker {
        match self {
            Self::Unbound(u) => &u.page_tracker,
            Self::Bound(b) => &b.page_tracker,
        }
    }

    pub(crate) fn page_tracker_mut(&mut self) -> &mut PageRequestTracker {
        match self {
            Self::Unbound(u) => &mut u.page_tracker,
            Self::Bound(b) => &mut b.page_tracker,
        }
    }

    pub(crate) fn view_epoch(&self) -> u64 {
        match self {
            Self::Unbound(_) => 0,
            Self::Bound(b) => b.view_epoch,
        }
    }

    pub(crate) fn query_epoch(&self) -> u64 {
        self.prepared().map_or(0, PreparedView::query_epoch)
    }

    pub(crate) fn current_token(
        &self,
        instance_id: u64,
        layout_epoch: u64,
        frame_id: u64,
    ) -> FrameToken {
        match self {
            Self::Unbound(_) => FrameToken {
                instance_id,
                source: SourceId(0),
                data_rev: 0,
                order_rev: None,
                membership_rev: None,
                topology_rev: 0,
                semantic_rev: 0,
                query_epoch: 0,
                paging_epoch: 0,
                view_epoch: 0,
                layout_epoch,
                frame_id,
            },
            Self::Bound(b) => FrameToken {
                instance_id,
                layout_epoch,
                frame_id,
                ..b.prepared.token()
            },
        }
    }

    pub(crate) fn capture_scroll_anchor(
        &mut self,
        viewport: AnchorViewport,
        scroll_y: SubPx,
        source: Option<&dyn DataSource>,
    ) {
        if let Self::Bound(b) = self {
            b.capture_scroll_anchor(viewport, scroll_y, source);
        }
    }

    pub(crate) fn clear_pending_height_anchor(&mut self) {
        if let Self::Bound(b) = self {
            b.pending_height_anchor = None;
        }
    }

    /// Purely computes the full candidate view and row axis without mutating `self`.
    pub(crate) fn build_prepare_candidate(
        &self,
        source: &dyn DataSource,
        ctx: &mut PrepareContext<'_>,
    ) -> Result<PreparedCandidate, GridError> {
        let incoming_source = source.source_id();
        let source_changed = self.is_source_switch(incoming_source);
        let previous = self.prepared();
        let mut prepared = prepare_view_candidate(
            source,
            ctx.query,
            ViewEpochs {
                instance_id: ctx.instance_id,
                query_epoch: 1,
                paging_epoch: 1,
                view_epoch: self.view_epoch(),
                layout_epoch: ctx.layout_epoch,
                frame_id: ctx.next_frame_id,
            },
            &mut ctx.expansion,
        )?;
        prepared.reconcile_epochs(previous);
        prepared.install_pins(source, ctx.pinned_rows[0], ctx.pinned_rows[1])?;
        let final_view_epoch = prepared.reconcile_view_epoch(previous, ctx.order_dirty);

        let default_h = self.default_row_height_subpx();
        let (row_axis, pinned_axes, height_ranks) = if source_changed {
            build_axes_for_view(&prepared, Some(source), default_h, core::iter::empty())?
        } else {
            match self {
                Self::Unbound(u) => build_axes_for_view(
                    &prepared,
                    Some(source),
                    default_h,
                    u.active_heights_for(incoming_source, ctx.heights),
                )?,
                Self::Bound(b) => build_axes_for_view(
                    &prepared,
                    Some(source),
                    default_h,
                    b.measurements.active_heights_for(incoming_source),
                )?,
            }
        };
        let anchor = match self {
            Self::Bound(bound) if !source_changed => {
                let old = &bound.prepared;
                let lease = old.validate_lease(source).is_ok().then_some(source);
                bound
                    .pending_height_anchor
                    .or_else(|| bound.compute_scroll_anchor(ctx.viewport, ctx.scroll_y, lease))
                    .and_then(|anchor| resolve_in_previous(old, &prepared, source, anchor))
            }
            _ => None,
        };

        Ok(PreparedCandidate {
            source_changed,
            incoming_source,
            capabilities: source.capabilities(),
            prepared,
            row_axis,
            pinned_axes,
            height_ranks,
            view_epoch: final_view_epoch,
            anchor,
        })
    }

    /// Commits a pre-validated candidate, restores the scroll anchor, and returns reconciled focus.
    pub(crate) fn commit_prepared(
        &mut self,
        candidate: PreparedCandidate,
        heights: Option<PendingHeights>,
        source: &dyn DataSource,
        ctx: CommitContext<'_>,
        scroll_y: &mut SubPx,
    ) -> FocusTarget {
        let default_h = self.default_row_height_subpx();
        let ordinals = match self {
            Self::Bound(bound) if !candidate.source_changed => bound.resident_ordinals(ctx),
            _ => ResidentOrdinals::default(),
        };
        let bound = if candidate.source_changed {
            // Atomic full replacement: physically impossible to leak any old-source field.
            let Self::Bound(previous) = self else {
                unreachable!("source switch requires a bound dataset")
            };
            let fresh_measurements =
                measurement_store(default_h, previous.measurements.max_measured_entries());
            *self = Self::Bound(Box::new(BoundViewState {
                default_row_height_subpx: default_h,
                source_id: candidate.incoming_source,
                prepared: candidate.prepared,
                capabilities: candidate.capabilities,
                row_axis: candidate.row_axis,
                pinned_axes: candidate.pinned_axes,
                height_ranks: candidate.height_ranks,
                measurements: fresh_measurements,
                scroll_anchor: None,
                height_reconcile_pending: false,
                pending_height_anchor: None,
                cached_focus_rank: None,
                cached_edit_rank: None,
                page_tracker: PageRequestTracker::new(previous.page_tracker.capacity()),
                view_epoch: candidate.view_epoch,
            }));
            *scroll_y = SubPx::ZERO;
            match self {
                Self::Bound(b) => b,
                Self::Unbound(_) => unreachable!(),
            }
        } else {
            match self {
                Self::Bound(b) => {
                    b.page_tracker.invalidate_context(
                        candidate.incoming_source,
                        candidate.prepared.paging_epoch(),
                        source.snapshot_revision(),
                    );
                    b.source_id = candidate.incoming_source;
                    b.prepared = candidate.prepared;
                    b.capabilities = candidate.capabilities;
                    b.row_axis = candidate.row_axis;
                    b.pinned_axes = candidate.pinned_axes;
                    b.height_ranks = candidate.height_ranks;
                    b.height_reconcile_pending = false;
                    b.pending_height_anchor = None;
                    b.view_epoch = candidate.view_epoch;
                    b
                }
                Self::Unbound(unbound) => {
                    let measurements =
                        unbound.take_measurements_for(candidate.incoming_source, heights);
                    let mut page_tracker = core::mem::replace(
                        &mut unbound.page_tracker,
                        PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
                    );
                    page_tracker.invalidate_context(
                        candidate.incoming_source,
                        candidate.prepared.paging_epoch(),
                        source.snapshot_revision(),
                    );
                    *self = Self::Bound(Box::new(BoundViewState {
                        default_row_height_subpx: default_h,
                        source_id: candidate.incoming_source,
                        prepared: candidate.prepared,
                        capabilities: candidate.capabilities,
                        row_axis: candidate.row_axis,
                        pinned_axes: candidate.pinned_axes,
                        height_ranks: candidate.height_ranks,
                        measurements,
                        scroll_anchor: None,
                        height_reconcile_pending: false,
                        pending_height_anchor: None,
                        cached_focus_rank: None,
                        cached_edit_rank: None,
                        page_tracker,
                        view_epoch: candidate.view_epoch,
                    }));
                    match self {
                        Self::Bound(b) => b,
                        Self::Unbound(_) => unreachable!(),
                    }
                }
            }
        };
        bound
            .measurements
            .retain_groups(|id| ctx.groups.node(id).is_some());
        *scroll_y = ctx.viewport.restore(
            &bound.prepared,
            &bound.row_axis,
            *scroll_y,
            ctx.anchor_mode,
            candidate.anchor,
        );
        bound.capture_scroll_anchor(ctx.viewport, *scroll_y, Some(source));
        bound.refresh_resident_caches(source, ctx, ordinals)
    }

    pub(crate) fn focus_rank(&self, focus: FocusTarget) -> Option<ViewRank> {
        let Self::Bound(b) = self else {
            return None;
        };
        focus
            .display_key()
            .and_then(|key| b.prepared.locate_display_key(key))
            .or_else(|| {
                b.cached_focus_rank.and_then(|(cached_target, rank)| {
                    (cached_target == focus && rank.0 < b.prepared.row_count()).then_some(rank)
                })
            })
    }
    pub(crate) fn edit_rank(
        &self,
        session_id: EditSessionId,
        occurrence: OccurrenceId,
    ) -> Option<ViewRank> {
        let Self::Bound(b) = self else { return None };
        b.prepared
            .locate_display_key(DisplayKey::Data(occurrence))
            .or_else(|| {
                b.cached_edit_rank.and_then(|(sid, rank)| {
                    (sid == session_id && rank.0 < b.prepared.row_count()).then_some(rank)
                })
            })
    }
    /// Collects up to 2 pinned resident ranks (focused row + active edit row) on the stack
    /// with zero heap allocation (works on both materialized views and `IdentityFlat`).
    pub(crate) fn collect_pinned_residents(
        &self,
        focus: FocusTarget,
        edit: Option<(EditSessionId, OccurrenceId)>,
    ) -> ([ViewRank; 2], usize) {
        let mut buf = [ViewRank(0); 2];
        let mut len = 0;
        let Self::Bound(b) = self else {
            return (buf, 0);
        };
        let focus_rank = self.focus_rank(focus);
        if let Some(rank) = focus_rank.and_then(|rank| b.prepared.visual_to_body(rank)) {
            buf[len] = rank;
            len += 1;
        }
        if let Some((session_id, occurrence)) = edit {
            let edit_rank = self.edit_rank(session_id, occurrence);
            if let Some(rank) = edit_rank.and_then(|rank| b.prepared.visual_to_body(rank))
                && (len == 0 || buf[0] != rank)
            {
                buf[len] = rank;
                len += 1;
            }
        }
        buf[..len].sort_unstable();
        (buf, len)
    }

    pub(crate) fn sync_focus_resident(
        &mut self,
        source: Option<&dyn DataSource>,
        focus: FocusTarget,
    ) -> Result<(), PlanError> {
        let Self::Bound(b) = self else {
            return Ok(());
        };
        if let Some(src) = source {
            b.prepared.validate_lease(src)?;
        }
        b.cached_focus_rank = focus
            .display_key()
            .filter(|key| key.is_writable())
            .and_then(|key| b.prepared.locate_key_with_source(key, source))
            .map(|rank| (focus, rank));
        Ok(())
    }

    pub(crate) fn update_resident_caches_after_reduce(
        &mut self,
        focus: FocusTarget,
        focus_changed: bool,
        focus_hit_rank: Option<ViewRank>,
        edit: Option<EditSessionId>,
        edit_changed: bool,
        edit_hit_rank: Option<ViewRank>,
    ) {
        let Self::Bound(b) = self else {
            return;
        };
        if focus_changed {
            b.cached_focus_rank = focus_hit_rank.map(|rank| (focus, rank));
        }
        if let Some(sid) = edit {
            if edit_changed
                && let Some(rank) = edit_hit_rank
                && b.cached_edit_rank.is_none_or(|(cached, _)| cached != sid)
            {
                b.cached_edit_rank = Some((sid, rank));
            }
        } else {
            b.cached_edit_rank = None;
        }
    }
}
