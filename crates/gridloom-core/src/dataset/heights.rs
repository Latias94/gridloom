use super::SourceStagingTable;
use super::{
    AnchorMode, AnchorViewport, BTreeMap, BTreeSet, BoundDataset, BoundViewState, DataSource,
    GridError, GroupInterner, HeightMutationStatus, MeasureTarget, MeasurementKey, OverflowError,
    PreparedView, RowAxis, RowMeasurementStore, SubPx, Vec, VerticalBand, VerticalLayout, ViewRank,
};
use crate::axis::HeightEntry;
use crate::{
    MeasurementBatchResult, MeasurementRegistration, RowMeasurementUpdate, StaleHeightPolicy,
};
fn locate_height_rank(
    prepared: &PreparedView,
    source: Option<&dyn DataSource>,
    target: MeasureTarget,
) -> Option<ViewRank> {
    prepared.locate_key_with_source(target.into(), source)
}

type Axes = (RowAxis, [RowAxis; 2], BTreeMap<MeasureTarget, ViewRank>);
pub(super) fn build_axes_for_view(
    prepared: &PreparedView,
    source: Option<&dyn DataSource>,
    default_h: u32,
    active_heights: impl Iterator<Item = (MeasureTarget, u32)>,
) -> Result<Axes, OverflowError> {
    rebuild_axes(
        prepared,
        source,
        default_h,
        active_heights,
        None,
        &mut false,
    )
}
fn rebuild_axes(
    prepared: &PreparedView,
    source: Option<&dyn DataSource>,
    default_h: u32,
    active_heights: impl Iterator<Item = (MeasureTarget, u32)>,
    cached: Option<&BTreeMap<MeasureTarget, ViewRank>>,
    deferred: &mut bool,
) -> Result<Axes, OverflowError> {
    let mut ranks = BTreeMap::new();
    let mut overrides = [Vec::new(), Vec::new(), Vec::new()];
    for (target, height) in active_heights {
        let rank = locate_height_rank(prepared, source, target);
        *deferred |= rank.is_none();
        if let Some(rank) = rank.or_else(|| cached?.get(&target).copied()) {
            if prepared.is_identity_flat() {
                ranks.insert(target, rank);
            }
            if height == default_h {
                continue;
            }
            let (band, index) = band_index(prepared, rank);
            overrides[band]
                .try_reserve(1)
                .map_err(|_| OverflowError::RowCountLimit)?;
            overrides[band].push((index, height));
        }
    }
    let row_count = prepared.row_count();
    let build = |len, updates: &[(u64, u32)]| -> Result<RowAxis, OverflowError> {
        RowAxis::from_overrides(len, default_h, updates)
    };
    let row_axis = build(prepared.body_count(), &overrides[1])?;
    let pinned_axes = [
        build(prepared.body_start(), &overrides[0])?,
        build(
            row_count - prepared.body_start() - prepared.body_count(),
            &overrides[2],
        )?,
    ];
    Ok((row_axis, pinned_axes, ranks))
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
    ClearMeasurement {
        target: MeasureTarget,
    },
    RecordMeasurement {
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    },
}

pub(crate) struct HeightContext<'a> {
    pub(crate) staging: &'a mut SourceStagingTable,
    pub(crate) groups: Option<&'a GroupInterner>,
    pub(crate) mode: AnchorMode,
    pub(crate) layout: &'a mut VerticalLayout,
    pub(crate) depth: u8,
    pub(crate) scroll: &'a mut SubPx,
}
pub(crate) enum Retention<'a> {
    Measurements(&'a mut dyn FnMut(MeasureTarget, MeasurementKey) -> bool),
    Overrides(&'a mut dyn FnMut(MeasureTarget) -> bool),
}
impl BoundDataset {
    pub(crate) fn max_measured_entries(&self) -> Option<usize> {
        match self {
            Self::Unbound(u) => u.max_measured_entries,
            Self::Bound(b) => b.measurements.max_measured_entries(),
        }
    }
    pub(crate) fn measurement_keys(&self) -> impl Iterator<Item = MeasurementKey> + '_ {
        let store = match self {
            Self::Unbound(_) => None,
            Self::Bound(b) => Some(&b.measurements),
        };
        store
            .into_iter()
            .flat_map(RowMeasurementStore::measurement_keys)
    }
    pub(crate) fn row_height_override(&self, target: MeasureTarget) -> Option<u32> {
        match self {
            Self::Unbound(u) => u.pending_default_overrides.get(&target).copied(),
            Self::Bound(b) => b
                .measurements
                .override_height_for_source(b.source_id, target),
        }
    }
    pub(crate) fn set_max_measured_entries(
        &mut self,
        max: Option<usize>,
        staging: &mut SourceStagingTable,
    ) {
        match self {
            Self::Unbound(unbound) => {
                unbound.max_measured_entries = max;
                for (_, pending) in staging.heights_mut() {
                    pending.store.set_max_measured_entries(max);
                }
            }
            Self::Bound(b) => {
                b.height_reconcile_pending |=
                    max.is_some_and(|max| b.measurements.measurement_keys().nth(max).is_some());
                b.measurements.set_max_measured_entries(max);
            }
        }
    }

    pub(crate) fn mutate_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        op: RowHeightOp,
        ctx: HeightContext<'_>,
    ) -> Result<Option<HeightMutationStatus>, GridError> {
        if let RowHeightOp::RecordMeasurement {
            key,
            height_subpx,
            reported,
        } = op
        {
            let result = self.record_batch(
                source,
                &[RowMeasurementUpdate {
                    key,
                    height_subpx,
                    reported,
                    register_if_needed: false,
                }],
                ctx,
            )?;
            return Ok(if result.applied > 0 {
                Some(HeightMutationStatus::Applied)
            } else if result.pending_unlocated > 0 {
                Some(HeightMutationStatus::PendingUnlocated)
            } else {
                None
            });
        }
        match self {
            Self::Unbound(u) => match op {
                RowHeightOp::SetOverride {
                    target,
                    height_subpx,
                } => {
                    if height_subpx == 0 {
                        return Err(OverflowError::RowHeightZero.into());
                    }
                    if let Some(src) = source {
                        let src_id = src.source_id();
                        let pending = u
                            .pending(ctx.staging, src_id)
                            .ok_or(GridError::InvalidInput)?;
                        pending
                            .store
                            .set_override_for_source(src_id, target, height_subpx)?;
                        pending.cleared.remove(&target);
                    } else {
                        u.pending_default_overrides.insert(target, height_subpx);
                        for (_, pending) in ctx.staging.heights_mut() {
                            pending.cleared.remove(&target);
                        }
                    }
                    Ok(Some(HeightMutationStatus::PendingUnlocated))
                }
                RowHeightOp::ClearOverride { target } => {
                    if let Some(src) = source {
                        let src_id = src.source_id();
                        if u.pending_default_overrides.contains_key(&target) {
                            let pending = u
                                .pending(ctx.staging, src_id)
                                .ok_or(GridError::InvalidInput)?;
                            pending.cleared.insert(target);
                        }
                        if let Some(p) =
                            ctx.staging.get_mut(src_id).and_then(|s| s.heights.as_mut())
                        {
                            p.store.clear_override_for_source(src_id, target);
                        }
                    } else {
                        u.pending_default_overrides.remove(&target);
                        for (_, pending) in ctx.staging.heights_mut() {
                            pending.cleared.remove(&target);
                            pending.store.clear_override(target);
                        }
                    }
                    Ok(Some(HeightMutationStatus::PendingUnlocated))
                }
                RowHeightOp::ClearMeasurement { target } => {
                    if let Some(src) = source {
                        let src_id = src.source_id();
                        if let Some(pending) =
                            ctx.staging.get_mut(src_id).and_then(|s| s.heights.as_mut())
                        {
                            pending.store.clear_measurement_for_source(src_id, target);
                        }
                    } else {
                        for (_, pending) in ctx.staging.heights_mut() {
                            pending.store.clear_measurement(target);
                        }
                    }
                    Ok(Some(HeightMutationStatus::PendingUnlocated))
                }
                RowHeightOp::RecordMeasurement { .. } => unreachable!(),
            },
            Self::Bound(b) => {
                b.check_height_lease(source)?;
                let (RowHeightOp::SetOverride { target, .. }
                | RowHeightOp::ClearOverride { target }
                | RowHeightOp::ClearMeasurement { target }) = op
                else {
                    unreachable!()
                };
                let prior = b.measurements.snapshot(target);
                match op {
                    RowHeightOp::SetOverride { height_subpx, .. } => {
                        b.measurements.set_override_for_source(
                            b.source_id,
                            target,
                            height_subpx,
                        )?;
                    }
                    RowHeightOp::ClearOverride { .. } => {
                        b.measurements.clear_override(target);
                    }
                    RowHeightOp::ClearMeasurement { .. } => {
                        b.measurements.clear_measurement(target);
                    }
                    RowHeightOp::RecordMeasurement { .. } => unreachable!(),
                }
                let result = b.apply_axis_height_deltas(
                    source,
                    BTreeMap::from([(target, (prior, 1))]),
                    ctx,
                )?;
                Ok(Some(if result.applied > 0 {
                    HeightMutationStatus::Applied
                } else {
                    HeightMutationStatus::PendingUnlocated
                }))
            }
        }
    }

    pub(crate) fn register_measurement_key(
        &mut self,
        source: Option<&dyn DataSource>,
        key: MeasurementKey,
        policy: StaleHeightPolicy,
        ctx: HeightContext<'_>,
    ) -> Result<MeasurementRegistration, GridError> {
        use MeasurementRegistration::{Invalidated, Rejected};
        match self {
            Self::Unbound(u) => {
                if source.is_some_and(|s| s.source_id() != key.source) {
                    return Ok(Rejected);
                }
                if u.max_measured_entries == Some(0) {
                    return Ok(Rejected);
                }
                Ok(u.pending(ctx.staging, key.source)
                    .map_or(Rejected, |p| p.store.register(key)))
            }
            Self::Bound(b) => {
                b.check_height_lease(source)?;
                if !ctx.accepts(key.target) || b.source_id != key.source {
                    return Ok(Rejected);
                }
                let prior = b.measurements.snapshot(key.target);
                let result = b.measurements.register(key);
                if result == Invalidated {
                    if policy == StaleHeightPolicy::KeepUntilMeasured {
                        b.height_reconcile_pending = true;
                    } else {
                        b.apply_axis_height_deltas(
                            source,
                            BTreeMap::from([(key.target, (prior, 1))]),
                            ctx,
                        )?;
                    }
                }
                Ok(result)
            }
        }
    }
    pub(crate) fn record_batch(
        &mut self,
        source: Option<&dyn DataSource>,
        updates: &[RowMeasurementUpdate],
        ctx: HeightContext<'_>,
    ) -> Result<MeasurementBatchResult, GridError> {
        let mut result = MeasurementBatchResult::default();
        let mut journal = Journal::new();
        let id = match self {
            Self::Bound(b) => {
                b.check_height_lease(source)?;
                Some(b.source_id)
            }
            Self::Unbound(_) => source.map(DataSource::source_id),
        };
        for &RowMeasurementUpdate {
            key,
            height_subpx,
            reported,
            register_if_needed,
        } in updates
        {
            if id.is_some_and(|id| id != key.source)
                || height_subpx == 0
                || !ctx.accepts(key.target)
            {
                result.rejected += 1;
                continue;
            }
            let store = match self {
                Self::Bound(b) => &mut b.measurements,
                Self::Unbound(u) => {
                    if u.max_measured_entries == Some(0)
                        || (!register_if_needed
                            && ctx
                                .staging
                                .get(key.source)
                                .is_none_or(|s| s.heights.is_none()))
                    {
                        result.rejected += 1;
                        continue;
                    }
                    let Some(pending) = u.pending(ctx.staging, key.source) else {
                        result.rejected += 1;
                        continue;
                    };
                    &mut pending.store
                }
            };
            let prior = store.snapshot(key.target);
            if (register_if_needed && !store.set_current_key(key))
                || !store.insert_measurement(key, height_subpx, reported)
            {
                result.rejected += 1;
                continue;
            }
            if matches!(self, Self::Unbound(_)) {
                result.pending_unlocated += 1;
            } else {
                journal.entry(key.target).or_insert((prior, 0)).1 += 1;
            }
        }
        if let Self::Bound(b) = self {
            let applied = b.apply_axis_height_deltas(source, journal, ctx)?;
            result = MeasurementBatchResult {
                rejected: result.rejected,
                ..applied
            };
        }
        Ok(result)
    }
    pub(crate) fn retain_heights(
        &mut self,
        source: Option<&dyn DataSource>,
        mut retention: Retention<'_>,
        ctx: HeightContext<'_>,
    ) -> Result<usize, GridError> {
        match self {
            Self::Unbound(u) => {
                let id = source.map(DataSource::source_id);
                let mut n = 0;
                if let Retention::Overrides(keep) = &mut retention {
                    let mut targets: BTreeSet<_> = u
                        .pending_default_overrides
                        .keys()
                        .copied()
                        .filter(|target| {
                            !id.and_then(|id| ctx.staging.get(id)?.heights.as_ref())
                                .is_some_and(|p| p.cleared.contains(target))
                        })
                        .collect();
                    for (src, pending) in ctx.staging.heights_mut() {
                        if id.is_none_or(|id| src == id) {
                            targets.extend(pending.store.override_targets());
                        }
                    }
                    for target in targets.into_iter().filter(|&t| !keep(t)) {
                        if let Some(id) = id {
                            if u.pending_default_overrides.contains_key(&target) {
                                u.pending(ctx.staging, id)
                                    .ok_or(GridError::InvalidInput)?
                                    .cleared
                                    .insert(target);
                            }
                            if let Some(pending) =
                                ctx.staging.get_mut(id).and_then(|s| s.heights.as_mut())
                            {
                                pending.store.clear_override(target);
                            }
                        } else {
                            u.pending_default_overrides.remove(&target);
                            for (_, pending) in ctx.staging.heights_mut() {
                                pending.store.clear_override(target);
                                pending.cleared.remove(&target);
                            }
                        }
                        n += 1;
                    }
                } else {
                    for (src, pending) in ctx.staging.heights_mut() {
                        if id.is_none_or(|id| src == id) {
                            if let Some(journal) = retention.removals(&pending.store) {
                                retention.remove(&mut pending.store, &journal);
                                n += journal.len();
                            } else {
                                n += pending.store.clear_measurements();
                            }
                        }
                    }
                }
                Ok(n)
            }
            Self::Bound(b) => {
                b.check_height_lease(source)?;
                let Some(journal) = retention.removals(&b.measurements) else {
                    if b.measurements.measurement_count() == 0 && !b.height_reconcile_pending {
                        return Ok(0);
                    }
                    return b.reconcile_axes_from_store(
                        source,
                        b.default_row_height_subpx,
                        true,
                        ctx,
                    );
                };
                retention.remove(&mut b.measurements, &journal);
                let n = journal.len();
                b.apply_axis_height_deltas(source, journal, ctx)?;
                Ok(n)
            }
        }
    }
    pub(crate) fn set_default_row_height(
        &mut self,
        source: Option<&dyn DataSource>,
        height: u32,
        ctx: HeightContext<'_>,
    ) -> Result<bool, GridError> {
        Ok(self.reconcile_layout_heights(source, height, false, ctx)?.0)
    }

    /// Validate the final net extent of all bands before publishing any store changes.
    pub(crate) fn reconcile_layout_heights(
        &mut self,
        source: Option<&dyn DataSource>,
        height: u32,
        clear: bool,
        ctx: HeightContext<'_>,
    ) -> Result<(bool, usize), GridError> {
        let changed = self.default_row_height_subpx() != height;
        match self {
            Self::Unbound(u) => {
                let empty = RowAxis::fixed(0, height)?;
                let mut removed = 0;
                for (id, pending) in ctx.staging.heights_mut() {
                    let store = &mut pending.store;
                    store.set_default_height(height)?;
                    if clear && source.is_none_or(|src| src.source_id() == id) {
                        removed += store.clear_measurements();
                    }
                }
                u.default_row_height_subpx = height;
                u.empty_axis = empty;
                Ok((changed || removed > 0, removed))
            }
            Self::Bound(b) => {
                b.check_height_lease(source)?;
                let reconcile = b.height_reconcile_pending && (source.is_some() || clear);
                let has_measurements = clear && b.measurements.measurement_count() != 0;
                if !changed && !reconcile && !has_measurements {
                    return Ok((false, 0));
                }
                let removed = b.reconcile_axes_from_store(source, height, clear, ctx)?;
                Ok((true, removed))
            }
        }
    }
}

// Store only touched slots. The body axis commits atomically after both pin candidates succeed.
type Journal = BTreeMap<MeasureTarget, (HeightEntry, usize)>;
impl Retention<'_> {
    // None means the entire measurement store can be cleared using fixed axes.
    // Evaluate the predicate once per key, delaying journal allocation until a key survives.
    fn removals(&mut self, store: &RowMeasurementStore) -> Option<Journal> {
        let mut journal = Journal::new();
        match self {
            Self::Measurements(keep) => {
                let mut keys = store.measurement_keys();
                if !store.has_overrides() {
                    let prefix = keys.position(|key| keep(key.target, key))?;
                    for key in store.measurement_keys().take(prefix) {
                        journal.insert(key.target, (store.snapshot(key.target), 1));
                    }
                }
                for key in keys {
                    if !keep(key.target, key) {
                        journal.insert(key.target, (store.snapshot(key.target), 1));
                    }
                }
            }
            Self::Overrides(keep) => {
                for target in store.override_targets() {
                    if !keep(target) {
                        journal.insert(target, (store.snapshot(target), 1));
                    }
                }
            }
        }
        Some(journal)
    }
    fn remove(&self, store: &mut RowMeasurementStore, journal: &Journal) {
        for &target in journal.keys() {
            match self {
                Self::Measurements(_) => {
                    store.clear_measurement(target);
                }
                Self::Overrides(_) => {
                    store.clear_override(target);
                }
            }
        }
    }
}
impl HeightContext<'_> {
    fn accepts(&self, target: MeasureTarget) -> bool {
        match target {
            MeasureTarget::Group(id) => self.groups.is_none_or(|g| g.node(id).is_some()),
            _ => true,
        }
    }
}
impl BoundViewState {
    fn check_height_lease(&self, source: Option<&dyn DataSource>) -> Result<(), GridError> {
        if let Some(src) = source {
            self.prepared.validate_lease(src)?;
        }
        Ok(())
    }
    fn height_rank(
        &self,
        target: MeasureTarget,
        source: Option<&dyn DataSource>,
    ) -> Option<ViewRank> {
        self.height_ranks
            .get(&target)
            .copied()
            .or_else(|| locate_height_rank(&self.prepared, source, target))
    }
    fn apply_axis_height_deltas(
        &mut self,
        source: Option<&dyn DataSource>,
        journal: Journal,
        ctx: HeightContext<'_>,
    ) -> Result<MeasurementBatchResult, GridError> {
        let mut result = MeasurementBatchResult::default();
        let mut updates = [Vec::new(), Vec::new(), Vec::new()];
        let mut ranks = Vec::new();
        for (&target, &(_, count)) in &journal {
            let Some(rank) = self.height_rank(target, source) else {
                result.pending_unlocated += count;
                continue;
            };
            result.applied += count;
            if self.prepared.is_identity_flat() {
                ranks.push((target, rank));
            }
            let height = self.measurements.latest_height_for(target);
            let (band, index) = band_index(&self.prepared, rank);
            let axis = match band {
                0 => &self.pinned_axes[0],
                1 => &self.row_axis,
                _ => &self.pinned_axes[1],
            };
            if axis.height_at(index) != Some(height) {
                updates[band].push((index, height));
                result.effective_changed = true;
            }
        }
        if result.effective_changed
            && let Err(err) = self.commit_heights(source, ctx, |b| {
                let mut pins = b.pinned_axes.clone();
                pins[0].batch_set_heights(&updates[0])?;
                pins[1].batch_set_heights(&updates[2])?;
                b.row_axis.batch_set_heights(&updates[1])?;
                b.pinned_axes = pins;
                Ok(())
            })
        {
            for (target, (prior, _)) in journal {
                self.measurements.restore(target, prior);
            }
            return Err(err.into());
        }
        for (target, rank) in ranks {
            if self.measurements.has_override_for(target)
                || self
                    .measurements
                    .measured_height_for_source(self.source_id, target)
                    .is_some()
            {
                self.height_ranks.insert(target, rank);
            } else {
                self.height_ranks.remove(&target);
            }
        }
        if result.pending_unlocated > 0 && source.is_none() && self.prepared.is_identity_flat() {
            self.height_reconcile_pending = true;
        }
        Ok(result)
    }
    fn reconcile_axes_from_store(
        &mut self,
        source: Option<&dyn DataSource>,
        height: u32,
        clear: bool,
        ctx: HeightContext<'_>,
    ) -> Result<usize, GridError> {
        let identity = self.prepared.is_identity_flat();
        let mut deferred = false;
        let (body, pins, ranks) = if clear && !self.measurements.has_overrides() {
            let top = self.prepared.body_start();
            let body = self.prepared.body_count();
            let bottom = self.prepared.row_count() - top - body;
            (
                RowAxis::fixed(body, height)?,
                [
                    RowAxis::fixed(top, height)?,
                    RowAxis::fixed(bottom, height)?,
                ],
                BTreeMap::new(),
            )
        } else {
            rebuild_axes(
                &self.prepared,
                source,
                height,
                self.measurements.effective_heights(self.source_id, !clear),
                Some(&self.height_ranks),
                &mut deferred,
            )?
        };
        let mut removed = 0;
        self.commit_heights(source, ctx, |b| {
            b.measurements.set_default_height(height)?;
            if clear {
                removed = b.measurements.clear_measurements();
            }
            b.default_row_height_subpx = height;
            b.height_ranks = ranks;
            b.row_axis = body;
            b.pinned_axes = pins;
            b.height_reconcile_pending = identity && source.is_none() && deferred;
            Ok(())
        })?;
        Ok(removed)
    }
    fn commit_heights(
        &mut self,
        source: Option<&dyn DataSource>,
        ctx: HeightContext<'_>,
        apply: impl FnOnce(&mut Self) -> Result<(), OverflowError>,
    ) -> Result<(), OverflowError> {
        let HeightContext {
            mode,
            layout,
            depth,
            scroll,
            ..
        } = ctx;
        let mut viewport = AnchorViewport {
            body_height: layout.body_height(),
            max_sticky_depth: depth,
        };
        let raw = if mode == AnchorMode::ExplicitJump {
            None
        } else {
            self.pending_height_anchor
                .or_else(|| self.compute_scroll_anchor(viewport, *scroll, source))
        };
        // A height-only transaction never changes the prepared visual order.
        let anchor = raw.map(|a| (a.rank, a));
        apply(self)?;
        self.pending_height_anchor = if self.height_reconcile_pending && source.is_none() {
            raw
        } else {
            None
        };
        *layout = layout.with_pinned_extents(
            self.pinned_axes[0].total_extent().0,
            self.pinned_axes[1].total_extent().0,
        );
        viewport.body_height = layout.body_height();
        *scroll = viewport.restore(&self.prepared, &self.row_axis, *scroll, mode, anchor);
        self.capture_scroll_anchor(viewport, *scroll, source);
        Ok(())
    }
}
fn band_index(prepared: &PreparedView, rank: ViewRank) -> (usize, u64) {
    match prepared.row_band(rank).expect("located row") {
        VerticalBand::PinnedTop => (0, rank.0),
        VerticalBand::Body => (1, rank.0 - prepared.body_start()),
        VerticalBand::PinnedBottom => (2, rank.0 - prepared.body_start() - prepared.body_count()),
        VerticalBand::Header => unreachable!(),
    }
}
