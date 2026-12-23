use super::GridEngine;
use crate::dataset::{BoundDataset, HeightContext, Retention, RowHeightOp};
use crate::{
    ColumnFlags, MeasurementBatchResult, MeasurementRegistration, PlanError, Read, RowId,
    RowMeasurementUpdate, StaleHeightPolicy,
};
use crate::{DataSource, GridError, HeightMutationStatus, MeasureTarget, MeasurementKey};
impl GridEngine {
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
        let (dataset, ctx) = self.height_context();
        let changed = dataset.set_default_row_height(source, height_subpx, ctx)?;
        if changed {
            self.view.columns.bump_layout_epoch();
            self.frame_id = self.frame_id.saturating_add(1);
            self.clamp_scroll();
        }
        Ok(changed)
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
            && self.groups.interner.node(id).is_none()
        {
            return false;
        }
        let (dataset, ctx) = self.height_context();
        matches!(dataset.register_measurement_key(None,key,StaleHeightPolicy::KeepUntilMeasured,ctx),Ok(result) if result!=MeasurementRegistration::Rejected)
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
        let (dataset, ctx) = self.height_context();
        let status = dataset.mutate_row_height(source, op, ctx)?;
        if status.is_some() {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(status)
    }

    fn height_context(&mut self) -> (&mut BoundDataset, HeightContext<'_>) {
        let groups = self.dataset.prepared().map(|_| &self.groups.interner);
        (
            &mut self.dataset,
            HeightContext {
                groups,
                mode: self.anchor_mode,
                layout: &mut self.view.vertical,
                depth: self.view.viewport.sticky_depth(),
                scroll: &mut self.view.viewport.scroll_y,
            },
        )
    }
    pub fn max_measured_entries(&self) -> Option<usize> {
        self.dataset.max_measured_entries()
    }
    pub fn row_height_override(&self, target: impl Into<MeasureTarget>) -> Option<u32> {
        self.dataset.row_height_override(target.into())
    }
    pub fn register_measurement_key_with_source(
        &mut self,
        source: &dyn DataSource,
        key: MeasurementKey,
        stale_policy: StaleHeightPolicy,
    ) -> Result<MeasurementRegistration, GridError> {
        let (dataset, ctx) = self.height_context();
        let result = dataset.register_measurement_key(Some(source), key, stale_policy, ctx)?;
        if result == MeasurementRegistration::Invalidated
            && stale_policy == StaleHeightPolicy::RevertToFallback
        {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(result)
    }
    fn retain_heights(
        &mut self,
        source: Option<&dyn DataSource>,
        retention: Retention<'_>,
    ) -> Result<usize, GridError> {
        let (dataset, ctx) = self.height_context();
        let n = dataset.retain_heights(source, retention, ctx)?;
        if n != 0 {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(n)
    }
    pub fn reconcile_measurement_identities(
        &mut self,
        source: &dyn DataSource,
    ) -> Result<usize, GridError> {
        self.prepared().ok_or(PlanError::DirtyView)?;
        let (dataset, ctx) = self.height_context();
        let groups = ctx.groups;
        let n = dataset.retain_heights(
            Some(source),
            Retention::Measurements(&mut |target, _| match target {
                MeasureTarget::Data(occ) => {
                    if let Some(tree) = source.topology() {
                        matches!(tree.node(occ), Read::Value(_))
                    } else {
                        let row = RowId(occ.0);
                        source.locate_row(row).is_some()
                            || matches!(source.record_version(row), Read::Value(_))
                    }
                }
                MeasureTarget::Group(id) => groups.is_some_and(|g| g.node(id).is_some()),
                MeasureTarget::Summary(_) => true,
            }),
            ctx,
        )?;
        if n != 0 {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(n)
    }
    /// FNV-1a over little-endian column IDs and solved subpixel widths in display order.
    pub fn height_driving_width_signature(&self) -> u64 {
        Self::driving_width_signature(self.columns(), self.solved_columns())
    }
    pub(super) fn driving_width_signature(
        columns: &[crate::ColumnDef],
        solved: &crate::SolvedColumns,
    ) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for col in &solved.cols {
            if columns[col.schema_index]
                .flags
                .contains(ColumnFlags::HEIGHT_DRIVING)
            {
                for byte in col
                    .col_id
                    .0
                    .to_le_bytes()
                    .into_iter()
                    .chain(col.width_subpx.to_le_bytes())
                {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
                }
            }
        }
        hash
    }
    pub fn auto_invalidate_height_driving(&self) -> bool {
        self.driving_signature.is_some()
    }
    pub fn set_auto_invalidate_height_driving(&mut self, enabled: bool) {
        self.driving_signature = enabled.then(|| self.height_driving_width_signature());
    }
    #[must_use]
    pub fn with_auto_invalidate_height_driving(mut self, enabled: bool) -> Self {
        self.set_auto_invalidate_height_driving(enabled);
        self
    }
    pub(super) fn invalidate_driving_widths(&mut self) -> Result<(), GridError> {
        self.invalidate_driving_widths_with_lease(None)
    }
    pub(super) fn invalidate_driving_widths_with_lease(
        &mut self,
        source: Option<&dyn DataSource>,
    ) -> Result<(), GridError> {
        if self.driving_signature.is_some() {
            self.invalidate_for_signature(self.height_driving_width_signature(), source)?;
        }
        Ok(())
    }
    pub(super) fn invalidate_for_signature(
        &mut self,
        next: u64,
        source: Option<&dyn DataSource>,
    ) -> Result<(), GridError> {
        if self.driving_signature != Some(next) {
            let (dataset, ctx) = self.height_context();
            dataset.retain_heights(source, Retention::Measurements(&mut |_, _| false), ctx)?;
            self.driving_signature = Some(next);
        }
        Ok(())
    }
    pub fn clear_row_measurements(&mut self) -> Result<usize, GridError> {
        self.retain_row_measurements(|_, _| false)
    }
    pub fn retain_row_measurements(
        &mut self,
        mut keep: impl FnMut(MeasureTarget, MeasurementKey) -> bool,
    ) -> Result<usize, GridError> {
        self.retain_heights(None, Retention::Measurements(&mut keep))
    }
    pub fn clear_row_height_overrides(&mut self) -> Result<usize, GridError> {
        self.retain_row_height_overrides(|_| false)
    }
    pub fn retain_row_height_overrides(
        &mut self,
        mut keep: impl FnMut(MeasureTarget) -> bool,
    ) -> Result<usize, GridError> {
        self.retain_heights(None, Retention::Overrides(&mut keep))
    }
    pub fn invalidate_row_measurements_except_width_sig(
        &mut self,
        width_sig: u64,
    ) -> Result<usize, GridError> {
        self.retain_row_measurements(|_, key| key.width_sig == width_sig)
    }
    pub fn record_row_measurements(
        &mut self,
        updates: &[RowMeasurementUpdate],
    ) -> Result<MeasurementBatchResult, GridError> {
        let (dataset, ctx) = self.height_context();
        let result = dataset.record_batch(None, updates, ctx)?;
        if result.applied + result.pending_unlocated > 0 {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(result)
    }
    pub fn clear_row_measurements_with_source(
        &mut self,
        source: &dyn DataSource,
    ) -> Result<usize, GridError> {
        self.retain_row_measurements_with_source(source, |_, _| false)
    }
    pub fn retain_row_measurements_with_source(
        &mut self,
        source: &dyn DataSource,
        mut keep: impl FnMut(MeasureTarget, MeasurementKey) -> bool,
    ) -> Result<usize, GridError> {
        self.retain_heights(Some(source), Retention::Measurements(&mut keep))
    }
    pub fn clear_row_height_overrides_with_source(
        &mut self,
        source: &dyn DataSource,
    ) -> Result<usize, GridError> {
        self.retain_row_height_overrides_with_source(source, |_| false)
    }
    pub fn retain_row_height_overrides_with_source(
        &mut self,
        source: &dyn DataSource,
        mut keep: impl FnMut(MeasureTarget) -> bool,
    ) -> Result<usize, GridError> {
        self.retain_heights(Some(source), Retention::Overrides(&mut keep))
    }
    pub fn invalidate_row_measurements_except_width_sig_with_source(
        &mut self,
        source: &dyn DataSource,
        width_sig: u64,
    ) -> Result<usize, GridError> {
        self.retain_row_measurements_with_source(source, |_, key| key.width_sig == width_sig)
    }
    pub fn record_row_measurements_with_source(
        &mut self,
        source: &dyn DataSource,
        updates: &[RowMeasurementUpdate],
    ) -> Result<MeasurementBatchResult, GridError> {
        let (dataset, ctx) = self.height_context();
        let result = dataset.record_batch(Some(source), updates, ctx)?;
        if result.applied + result.pending_unlocated > 0 {
            self.frame_id = self.frame_id.saturating_add(1);
        }
        Ok(result)
    }
}
