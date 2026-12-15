//! Dataset-scoped view, row-axis, measurement, scroll-anchor, and paging state machine.
//!
//! Enforces strict separation between [`BoundDataset::Unbound`] and [`BoundDataset::Bound`]
//! so source switches are atomic full replacements, pre-binding measurements never leak
//! across sources, and all row-height mutations share one transactional reconciliation pipeline.

mod anchor;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

pub(crate) use anchor::AnchorViewport;
use anchor::{CapturedAnchor, resolve_for_height, resolve_in_previous};

use crate::axis::{AnchorMode, HeightMutationStatus, RowAxis, RowMeasurementStore};
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::VerticalLayout;
use crate::id::{
    DisplayKey, EditSessionId, FrameToken, MeasureTarget, MeasurementKey, OccurrenceId, SourceId,
    ViewRank,
};
use crate::pipeline::{
    CandidateExpansion, PinnedRowSpec, PreparedView, ViewEpochs, prepare_view_candidate,
};
use crate::plan::{PageRequestTracker, QuerySpec};
use crate::selection::FocusTarget;
use crate::source::{DataSource, SourceCapabilities, TreeTopologySource};
use crate::units::{SubPx, VerticalBand};

pub(crate) const DEFAULT_PAGE_IN_FLIGHT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderRevState {
    Unbound,
    Opaque,
    Tracked(u64),
}

/// Unified row-height mutation operations routed through one transactional pipeline.
#[derive(Clone, Copy)]
pub(crate) enum RowHeightOp {
    SetOverride {
        target: MeasureTarget,
        height_subpx: u32,
    },
    ClearOverride {
        target: MeasureTarget,
    },
    RecordMeasurement {
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    },
}

/// Pre-binding state before the first [`DataSource`] is prepared.
///
/// Partitions source-scoped overrides and measurement keys by [`SourceId`] so pre-bind
/// registrations for two different sources can never overwrite each other, while maintaining
/// exact precedence (`source override > generic override > source measurement > default`)
/// and per-source clearing of generic overrides.
#[derive(Debug)]
pub(crate) struct UnboundDatasetState {
    default_row_height_subpx: u32,
    empty_axis: RowAxis,
    pending_default_overrides: BTreeMap<MeasureTarget, u32>,
    cleared_default_overrides_by_source: BTreeMap<SourceId, BTreeSet<MeasureTarget>>,
    pending_by_source: BTreeMap<SourceId, RowMeasurementStore>,
    page_tracker: PageRequestTracker,
}

impl UnboundDatasetState {
    fn active_heights_for(
        &self,
        source: SourceId,
    ) -> impl Iterator<Item = (MeasureTarget, u32)> + '_ {
        let cleared = self.cleared_default_overrides_by_source.get(&source);
        let store = self.pending_by_source.get(&source);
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

    fn into_measurements_for(
        mut self,
        source: SourceId,
    ) -> (RowMeasurementStore, PageRequestTracker) {
        let default_h = self.default_row_height_subpx;
        let cleared = self.cleared_default_overrides_by_source.remove(&source);
        let mut store = self.pending_by_source.remove(&source).unwrap_or_else(|| {
            RowMeasurementStore::new(default_h).expect("validated default row height")
        });
        for (target, height) in self.pending_default_overrides {
            if !cleared.as_ref().is_some_and(|set| set.contains(&target))
                && !store.has_override_for(target)
            {
                let _ = store.set_override(target, height);
            }
        }
        store.retain_source(source);
        (store, self.page_tracker)
    }
}

fn locate_height_rank(
    prepared: &PreparedView,
    source: Option<&dyn DataSource>,
    target: MeasureTarget,
) -> Option<ViewRank> {
    prepared.locate_key_with_source(target.into(), source)
}

/// Cohesive dataset-scoped state owned as one atomic unit once bound to a [`DataSource`].
#[derive(Debug)]
pub(crate) struct BoundViewState {
    default_row_height_subpx: u32,
    source_id: SourceId,
    prepared: PreparedView,
    capabilities: SourceCapabilities,
    order_rev: OrderRevState,
    row_axis: RowAxis,
    pinned_axes: [RowAxis; 2],
    measurements: RowMeasurementStore,
    scroll_anchor: Option<CapturedAnchor>,
    cached_focus_rank: Option<(FocusTarget, ViewRank)>,
    cached_edit_rank: Option<(EditSessionId, ViewRank)>,
    page_tracker: PageRequestTracker,
    view_epoch: u64,
}

impl BoundViewState {
    fn locate_occurrence_rank(
        &self,
        source: Option<&dyn DataSource>,
        occurrence: OccurrenceId,
    ) -> Option<ViewRank> {
        locate_height_rank(&self.prepared, source, MeasureTarget::Data(occurrence))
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
    }

    fn refresh_resident_caches(
        &mut self,
        source: &dyn DataSource,
        focus: FocusTarget,
        edit: Option<(EditSessionId, OccurrenceId)>,
    ) {
        self.cached_focus_rank = None;
        self.cached_edit_rank = None;
        let focus_occ = match focus {
            FocusTarget::Row(DisplayKey::Data(occ))
            | FocusTarget::Cell {
                key: DisplayKey::Data(occ),
                ..
            }
            | FocusTarget::TreeChevron(occ) => Some(occ),
            _ => None,
        };
        if let Some(occ) = focus_occ
            && let Some(rank) = self.locate_occurrence_rank(Some(source), occ)
        {
            self.cached_focus_rank = Some((focus, rank));
        }
        if let Some((session_id, occ)) = edit
            && let Some(rank) = self.locate_occurrence_rank(Some(source), occ)
        {
            self.cached_edit_rank = Some((session_id, rank));
        }
    }
}

/// Bundled inputs for computing a [`PreparedCandidate`] transactionally.
pub(crate) struct PrepareContext<'a> {
    pub(crate) query: &'a QuerySpec,
    pub(crate) expansion: CandidateExpansion<'a>,
    pub(crate) view_dirty: bool,
    pub(crate) instance_id: u64,
    pub(crate) layout_epoch: u64,
    pub(crate) next_frame_id: u64,
    pub(crate) scroll_y: SubPx,
    pub(crate) viewport: AnchorViewport,
    pub(crate) pinned_rows: [&'a [PinnedRowSpec]; 2],
}

/// Bundled reconciliation context for committing a [`PreparedCandidate`] atomically.
#[derive(Clone, Copy)]
pub(crate) struct CommitContext {
    pub(crate) anchor_mode: AnchorMode,
    pub(crate) viewport: AnchorViewport,
    pub(crate) focus: FocusTarget,
    pub(crate) edit: Option<(EditSessionId, OccurrenceId)>,
}

/// Opaque candidate computed during [`GridEngine::prepare`](crate::engine::GridEngine::prepare)
/// before any state mutation occurs.
pub(crate) struct PreparedCandidate {
    source_changed: bool,
    data_changed: bool,
    incoming_source: SourceId,
    incoming_order_rev: OrderRevState,
    capabilities: SourceCapabilities,
    prepared: PreparedView,
    row_axis: RowAxis,
    pinned_axes: [RowAxis; 2],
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
    Unbound(UnboundDatasetState),
    Bound(Box<BoundViewState>),
}

impl BoundDataset {
    pub(crate) fn new(default_row_height_subpx: u32) -> Result<Self, GridError> {
        let empty_axis = RowAxis::fixed(0, default_row_height_subpx)?;
        Ok(Self::Unbound(UnboundDatasetState {
            default_row_height_subpx,
            empty_axis,
            pending_default_overrides: BTreeMap::new(),
            cleared_default_overrides_by_source: BTreeMap::new(),
            pending_by_source: BTreeMap::new(),
            page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
        }))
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
                topology_rev: 0,
                semantic_rev: 0,
                query_epoch: 0,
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

    pub(crate) fn register_measurement_key(&mut self, key: MeasurementKey) -> bool {
        match self {
            Self::Unbound(u) => {
                let default_h = u.default_row_height_subpx;
                u.pending_by_source
                    .entry(key.source)
                    .or_insert_with(|| {
                        RowMeasurementStore::new(default_h).expect("validated default row height")
                    })
                    .set_current_key(key)
            }
            Self::Bound(b) => {
                if b.source_id != key.source {
                    return false;
                }
                b.measurements.set_current_key(key)
            }
        }
    }

    /// Unified transactional row-height mutation pipeline for overrides, clears, and measurements.
    ///
    /// Returns `None` for a rejected measurement.
    pub(crate) fn mutate_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
        anchor_mode: AnchorMode,
        layout: &mut VerticalLayout,
        max_sticky_depth: u8,
        scroll_y: &mut SubPx,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        if let (Self::Bound(b), Some(src)) = (&*self, source) {
            b.prepared.validate_lease(src)?;
        }
        // Validate source identity before mutating measurements.
        match (&*self, &op) {
            (Self::Bound(b), RowHeightOp::RecordMeasurement { key, .. })
                if b.source_id != key.source =>
            {
                return Ok(None);
            }
            (_, RowHeightOp::RecordMeasurement { key, .. })
                if source.is_some_and(|src| src.source_id() != key.source) =>
            {
                return Ok(None);
            }
            _ => {}
        }

        match self {
            Self::Unbound(u) => match op {
                RowHeightOp::SetOverride {
                    target,
                    height_subpx,
                } => {
                    RowMeasurementStore::preview_set_override(height_subpx)?;
                    if let Some(src) = source {
                        let src_id = src.source_id();
                        let default_h = u.default_row_height_subpx;
                        let store = u.pending_by_source.entry(src_id).or_insert_with(|| {
                            RowMeasurementStore::new(default_h)
                                .expect("validated default row height")
                        });
                        store.set_override_for_source(src_id, target, height_subpx)?;
                        if let Some(cleared) =
                            u.cleared_default_overrides_by_source.get_mut(&src_id)
                        {
                            cleared.remove(&target);
                        }
                    } else {
                        u.pending_default_overrides.insert(target, height_subpx);
                        for cleared in u.cleared_default_overrides_by_source.values_mut() {
                            cleared.remove(&target);
                        }
                    }
                    Ok(Some(HeightMutationStatus::PendingUnlocated))
                }
                RowHeightOp::ClearOverride { target } => {
                    if let Some(src) = source {
                        let src_id = src.source_id();
                        if let Some(store) = u.pending_by_source.get_mut(&src_id) {
                            store.clear_override_for_source(src_id, target);
                        }
                        if u.pending_default_overrides.contains_key(&target) {
                            u.cleared_default_overrides_by_source
                                .entry(src_id)
                                .or_default()
                                .insert(target);
                        }
                    } else {
                        u.pending_default_overrides.remove(&target);
                        for cleared in u.cleared_default_overrides_by_source.values_mut() {
                            cleared.remove(&target);
                        }
                        for store in u.pending_by_source.values_mut() {
                            store.clear_override(target);
                        }
                    }
                    Ok(Some(HeightMutationStatus::PendingUnlocated))
                }
                RowHeightOp::RecordMeasurement {
                    key,
                    height_subpx,
                    reported,
                } => {
                    let Some(store) = u.pending_by_source.get_mut(&key.source) else {
                        return Ok(None);
                    };
                    Ok(store
                        .insert_measurement(key, height_subpx, reported)
                        .then_some(HeightMutationStatus::PendingUnlocated))
                }
            },
            Self::Bound(b) => {
                let (target, target_height) = match op {
                    RowHeightOp::SetOverride {
                        target,
                        height_subpx,
                    } => (
                        target,
                        RowMeasurementStore::preview_set_override(height_subpx)?,
                    ),
                    RowHeightOp::ClearOverride { target } => (
                        target,
                        b.measurements.preview_clear_override(b.source_id, target),
                    ),
                    RowHeightOp::RecordMeasurement {
                        key,
                        height_subpx,
                        reported,
                    } => {
                        let Some(effective) =
                            b.measurements
                                .preview_measurement(key, height_subpx, reported)
                        else {
                            return Ok(None);
                        };
                        (key.target, effective)
                    }
                };
                let status = if let Some(rank) = locate_height_rank(&b.prepared, source, target) {
                    let mut viewport = AnchorViewport {
                        body_height: layout.body_height(),
                        max_sticky_depth,
                    };
                    let anchor = b
                        .compute_scroll_anchor(viewport, *scroll_y, source)
                        .map(|anchor| resolve_for_height(&b.prepared, source, anchor));
                    match b.prepared.row_band(rank).expect("located row") {
                        VerticalBand::Body => {
                            b.row_axis
                                .set_height(rank.0 - b.prepared.body_start(), target_height)?;
                        }
                        band => {
                            let (axis, index) = if band == VerticalBand::PinnedTop {
                                (&mut b.pinned_axes[0], rank.0)
                            } else {
                                (
                                    &mut b.pinned_axes[1],
                                    rank.0 - b.prepared.body_start() - b.prepared.body_count(),
                                )
                            };
                            axis.set_height(index, target_height)?;
                            *layout = layout.with_pinned_extents(
                                b.pinned_axes[0].total_extent().0,
                                b.pinned_axes[1].total_extent().0,
                            );
                            viewport.body_height = layout.body_height();
                        }
                    }
                    *scroll_y =
                        viewport.restore(&b.prepared, &b.row_axis, *scroll_y, anchor_mode, anchor);
                    b.capture_scroll_anchor(viewport, *scroll_y, source);
                    HeightMutationStatus::Applied
                } else {
                    HeightMutationStatus::PendingUnlocated
                };
                match op {
                    RowHeightOp::SetOverride {
                        target,
                        height_subpx,
                    } => {
                        let _ = b.measurements.set_override_for_source(
                            b.source_id,
                            target,
                            height_subpx,
                        )?;
                    }
                    RowHeightOp::ClearOverride { target } => {
                        b.measurements.clear_override(target);
                    }
                    RowHeightOp::RecordMeasurement {
                        key,
                        height_subpx,
                        reported,
                    } => {
                        let applied =
                            b.measurements
                                .insert_measurement(key, height_subpx, reported);
                        debug_assert!(applied);
                    }
                }
                Ok(Some(status))
            }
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
        let topo_rev = source
            .topology()
            .map_or(0, TreeTopologySource::topology_revision);
        let (prev_view_epoch, prev_order_rev, data_changed, prev_row_count) = match self {
            Self::Unbound(_) => (0, OrderRevState::Unbound, true, None),
            Self::Bound(b) => {
                let changed = b.prepared.token().source != incoming_source
                    || b.prepared.token().data_rev != source.revision()
                    || b.prepared.token().topology_rev != topo_rev
                    || b.prepared.token().semantic_rev != source.semantic_revision();
                (
                    b.view_epoch,
                    b.order_rev,
                    changed,
                    Some(b.prepared.row_count()),
                )
            }
        };

        let incoming_order_rev = source
            .order_revision()
            .map_or(OrderRevState::Opaque, OrderRevState::Tracked);
        let order_rev_changed = match (prev_order_rev, incoming_order_rev) {
            (OrderRevState::Tracked(prev), OrderRevState::Tracked(curr)) => prev != curr,
            (_, OrderRevState::Opaque) => data_changed,
            (OrderRevState::Unbound | OrderRevState::Opaque, OrderRevState::Tracked(_)) => true,
            (_, OrderRevState::Unbound) => unreachable!("incoming_order_rev is never Unbound"),
        };
        let order_may_change = source_changed
            || ctx.view_dirty
            || order_rev_changed
            || (data_changed
                && (!ctx.query.sort.is_empty()
                    || ctx.query.filter.is_some()
                    || !ctx.query.group_by.is_empty()
                    || ctx.pinned_rows.iter().any(|pins| !pins.is_empty())
                    || source.topology().is_some()));

        let next_view_epoch = if order_may_change || prev_view_epoch == 0 {
            prev_view_epoch.saturating_add(1)
        } else {
            prev_view_epoch
        };

        let mut prepared = prepare_view_candidate(
            source,
            ctx.query,
            ViewEpochs {
                instance_id: ctx.instance_id,
                query_epoch: 1,
                view_epoch: next_view_epoch,
                layout_epoch: ctx.layout_epoch,
                frame_id: ctx.next_frame_id,
            },
            &mut ctx.expansion,
        )?;
        prepared.reconcile_query_epoch(self.prepared(), data_changed);
        prepared.install_pins(source, ctx.pinned_rows[0], ctx.pinned_rows[1])?;
        let row_count = prepared.row_count();
        let row_count_changed = prev_row_count.is_some_and(|prev| prev != row_count);
        let pins_changed = self
            .prepared()
            .is_some_and(|old| prepared.pin_order_changed(old));
        let final_view_epoch =
            if (row_count_changed || pins_changed) && next_view_epoch == prev_view_epoch {
                prev_view_epoch.saturating_add(1)
            } else {
                next_view_epoch
            };
        prepared.set_view_epoch(final_view_epoch);

        let default_h = self.default_row_height_subpx();
        let mut overrides = [Vec::new(), Vec::new(), Vec::new()];
        if !source_changed {
            let add_height = |(target, height)| {
                if height != default_h
                    && let Some(rank) = locate_height_rank(&prepared, Some(source), target)
                {
                    let (band, index) = match prepared.row_band(rank).expect("located row") {
                        VerticalBand::PinnedTop => (0, rank.0),
                        VerticalBand::Body => (1, rank.0 - prepared.body_start()),
                        VerticalBand::PinnedBottom => {
                            (2, rank.0 - prepared.body_start() - prepared.body_count())
                        }
                        VerticalBand::Header => unreachable!(),
                    };
                    overrides[band]
                        .try_reserve(1)
                        .map_err(|_| OverflowError::RowCountLimit)?;
                    overrides[band].push((index, height));
                }
                Ok::<(), OverflowError>(())
            };
            match self {
                Self::Unbound(u) => u
                    .active_heights_for(incoming_source)
                    .try_for_each(add_height)?,
                Self::Bound(b) => b
                    .measurements
                    .active_heights_for(incoming_source)
                    .try_for_each(add_height)?,
            }
        }
        let row_axis = RowAxis::from_overrides(prepared.body_count(), default_h, &overrides[1])?;
        let pinned_axes = [
            RowAxis::from_overrides(prepared.body_start(), default_h, &overrides[0])?,
            RowAxis::from_overrides(
                row_count - prepared.body_start() - prepared.body_count(),
                default_h,
                &overrides[2],
            )?,
        ];
        let anchor = match self {
            Self::Bound(bound) if !source_changed => {
                let old = &bound.prepared;
                let lease = old.validate_lease(source).is_ok().then_some(source);
                bound
                    .compute_scroll_anchor(ctx.viewport, ctx.scroll_y, lease)
                    .and_then(|anchor| resolve_in_previous(old, &prepared, source, anchor))
            }
            _ => None,
        };

        Ok(PreparedCandidate {
            source_changed,
            data_changed,
            incoming_source,
            incoming_order_rev,
            capabilities: source.capabilities(),
            prepared,
            row_axis,
            pinned_axes,
            view_epoch: final_view_epoch,
            anchor,
        })
    }

    /// Commits a pre-validated [`PreparedCandidate`] atomically and reconciles scroll anchoring.
    pub(crate) fn commit_prepared(
        &mut self,
        candidate: PreparedCandidate,
        source: &dyn DataSource,
        ctx: CommitContext,
        scroll_y: &mut SubPx,
    ) -> &PreparedView {
        let default_h = self.default_row_height_subpx();
        let bound = if candidate.source_changed {
            // Atomic full replacement: physically impossible to leak any old-source field.
            let fresh_measurements =
                RowMeasurementStore::new(default_h).expect("validated default row height");
            *self = Self::Bound(Box::new(BoundViewState {
                default_row_height_subpx: default_h,
                source_id: candidate.incoming_source,
                prepared: candidate.prepared,
                capabilities: candidate.capabilities,
                order_rev: candidate.incoming_order_rev,
                row_axis: candidate.row_axis,
                pinned_axes: candidate.pinned_axes,
                measurements: fresh_measurements,
                scroll_anchor: None,
                cached_focus_rank: None,
                cached_edit_rank: None,
                page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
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
                    b.measurements.retain_source(candidate.incoming_source);
                    if candidate.prepared.remote_routes_changed(&b.prepared) {
                        b.page_tracker.clear();
                    } else if candidate.data_changed
                        || candidate.prepared.query_epoch() != b.prepared.query_epoch()
                    {
                        b.page_tracker.invalidate_context(
                            candidate.incoming_source,
                            candidate.prepared.query_epoch(),
                            source.revision(),
                        );
                    }
                    b.source_id = candidate.incoming_source;
                    b.prepared = candidate.prepared;
                    b.capabilities = candidate.capabilities;
                    b.order_rev = candidate.incoming_order_rev;
                    b.row_axis = candidate.row_axis;
                    b.pinned_axes = candidate.pinned_axes;
                    b.view_epoch = candidate.view_epoch;
                    b
                }
                Self::Unbound(_) => {
                    let placeholder = RowAxis::fixed(0, default_h).expect("valid height");
                    let unbound = match core::mem::replace(
                        self,
                        Self::Unbound(UnboundDatasetState {
                            default_row_height_subpx: default_h,
                            empty_axis: placeholder,
                            pending_default_overrides: BTreeMap::new(),
                            cleared_default_overrides_by_source: BTreeMap::new(),
                            pending_by_source: BTreeMap::new(),
                            page_tracker: PageRequestTracker::new(DEFAULT_PAGE_IN_FLIGHT),
                        }),
                    ) {
                        Self::Unbound(u) => u,
                        Self::Bound(_) => unreachable!(),
                    };
                    let (measurements, mut page_tracker) =
                        unbound.into_measurements_for(candidate.incoming_source);
                    page_tracker.invalidate_context(
                        candidate.incoming_source,
                        candidate.prepared.query_epoch(),
                        source.revision(),
                    );
                    *self = Self::Bound(Box::new(BoundViewState {
                        default_row_height_subpx: default_h,
                        source_id: candidate.incoming_source,
                        prepared: candidate.prepared,
                        capabilities: candidate.capabilities,
                        order_rev: candidate.incoming_order_rev,
                        row_axis: candidate.row_axis,
                        pinned_axes: candidate.pinned_axes,
                        measurements,
                        scroll_anchor: None,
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
        *scroll_y = ctx.viewport.restore(
            &bound.prepared,
            &bound.row_axis,
            *scroll_y,
            ctx.anchor_mode,
            candidate.anchor,
        );
        bound.capture_scroll_anchor(ctx.viewport, *scroll_y, Some(source));
        bound.refresh_resident_caches(source, ctx.focus, ctx.edit);
        match self {
            Self::Bound(b) => &b.prepared,
            Self::Unbound(_) => unreachable!("just bound"),
        }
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
        let focus_key = match focus {
            FocusTarget::Row(key) | FocusTarget::Cell { key, .. } => Some(key),
            FocusTarget::TreeChevron(occ) => Some(DisplayKey::Data(occ)),
            FocusTarget::None | FocusTarget::Header(_) => None,
        };
        let focus_rank = focus_key
            .and_then(|key| b.prepared.locate_display_key(key))
            .or_else(|| {
                b.cached_focus_rank.and_then(|(cached_target, rank)| {
                    (cached_target == focus && rank.0 < b.prepared.row_count()).then_some(rank)
                })
            });
        if let Some(rank) = focus_rank.and_then(|rank| b.prepared.visual_to_body(rank)) {
            buf[len] = rank;
            len += 1;
        }
        if let Some((session_id, occurrence)) = edit {
            let edit_rank = b
                .prepared
                .locate_display_key(DisplayKey::Data(occurrence))
                .or_else(|| {
                    b.cached_edit_rank.and_then(|(sid, rank)| {
                        (sid == session_id && rank.0 < b.prepared.row_count()).then_some(rank)
                    })
                });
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
        b.cached_focus_rank = None;
        let focus_occ = match focus {
            FocusTarget::Row(DisplayKey::Data(occ))
            | FocusTarget::Cell {
                key: DisplayKey::Data(occ),
                ..
            }
            | FocusTarget::TreeChevron(occ) => Some(occ),
            _ => None,
        };
        if let Some(occ) = focus_occ
            && let Some(rank) = b.locate_occurrence_rank(source, occ)
        {
            b.cached_focus_rank = Some((focus, rank));
        }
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
