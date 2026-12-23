use super::validate_row_height;
use crate::{MeasureTarget, MeasurementKey, OverflowError, SourceId};
use alloc::collections::{BTreeMap, btree_map::Entry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleHeightPolicy {
    KeepUntilMeasured,
    RevertToFallback,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeasurementRegistration {
    Unchanged,
    Registered,
    Invalidated,
    Rejected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowMeasurementUpdate {
    pub key: MeasurementKey,
    pub height_subpx: u32,
    pub reported: bool,
    pub register_if_needed: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeasurementBatchResult {
    pub applied: usize,
    pub pending_unlocated: usize,
    pub rejected: usize,
    pub effective_changed: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct HeightEntry(Option<MeasurementSlot>, Option<OverrideEntry>);
#[derive(Clone, Copy, Debug)]
struct Measurement {
    height_subpx: u32,
    reported: bool,
}

#[derive(Clone, Copy, Debug)]
struct MeasurementSlot {
    key: MeasurementKey,
    value: Option<Measurement>,
}

#[derive(Clone, Copy, Debug)]
struct OverrideEntry {
    source: Option<SourceId>,
    height_subpx: u32,
}

/// Result of an accepted row-height mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeightMutationStatus {
    Applied,
    /// The height is retained for preparation when the target can be located.
    PendingUnlocated,
}

/// Stores current measurement keys and explicit height overrides independently.
#[derive(Clone, Debug)]
pub struct RowMeasurementStore {
    default_height_subpx: u32,
    override_height: BTreeMap<MeasureTarget, OverrideEntry>,
    measured: BTreeMap<MeasureTarget, MeasurementSlot>,
    max_measured_entries: Option<usize>,
}

impl RowMeasurementStore {
    pub fn new(default_height_subpx: u32) -> Result<Self, OverflowError> {
        validate_row_height(default_height_subpx)?;
        Ok(Self {
            default_height_subpx,
            override_height: BTreeMap::new(),
            measured: BTreeMap::new(),
            max_measured_entries: None,
        })
    }

    pub const fn default_height_subpx(&self) -> u32 {
        self.default_height_subpx
    }

    pub fn set_default_height(&mut self, height_subpx: u32) -> Result<bool, OverflowError> {
        validate_row_height(height_subpx)?;
        if self.default_height_subpx == height_subpx {
            return Ok(false);
        }
        self.default_height_subpx = height_subpx;
        Ok(true)
    }

    /// Caps active measurement registrations, including pending measurements.
    /// Lowering the cap drops the highest target keys first. Explicit overrides are independent.
    pub fn set_max_measured_entries(&mut self, max: Option<usize>) {
        self.max_measured_entries = max;
        if let Some(max) = max {
            while self.measured.len() > max {
                self.measured.pop_last();
            }
        }
    }

    pub(crate) const fn max_measured_entries(&self) -> Option<usize> {
        self.max_measured_entries
    }

    pub(crate) fn retain_groups(&mut self, keep: impl Fn(crate::id::GroupId) -> bool) {
        let retain = |target: &MeasureTarget| match *target {
            MeasureTarget::Group(id) => keep(id),
            _ => true,
        };
        self.measured.retain(|target, _| retain(target));
        self.override_height.retain(|target, _| retain(target));
    }

    pub(crate) fn has_override_for(&self, target: MeasureTarget) -> bool {
        self.override_height.contains_key(&target)
    }

    pub(crate) fn override_height_for_source(
        &self,
        source: SourceId,
        target: MeasureTarget,
    ) -> Option<u32> {
        self.override_height
            .get(&target)
            .filter(|e| e.source.is_none_or(|s| s == source))
            .map(|e| e.height_subpx)
    }

    pub(crate) fn measured_height_for_source(
        &self,
        source: SourceId,
        target: MeasureTarget,
    ) -> Option<u32> {
        self.measured
            .get(&target)
            .filter(|slot| slot.key.source == source)
            .and_then(|slot| slot.value.map(|m| m.height_subpx))
    }

    pub(crate) fn has_overrides(&self) -> bool {
        !self.override_height.is_empty()
    }
    pub(crate) fn measurement_count(&self) -> usize {
        self.measured.len()
    }

    pub(crate) fn clear_measurements(&mut self) -> usize {
        let count = self.measured.len();
        self.measured.clear();
        count
    }

    pub(crate) fn active_heights_for(
        &self,
        source: SourceId,
    ) -> impl Iterator<Item = (MeasureTarget, u32)> + '_ {
        self.effective_heights(source, true)
    }

    pub(crate) fn effective_heights(
        &self,
        source: SourceId,
        include_measurements: bool,
    ) -> impl Iterator<Item = (MeasureTarget, u32)> + '_ {
        let overrides = self
            .override_height
            .iter()
            .filter_map(move |(&target, entry)| {
                entry
                    .source
                    .is_none_or(|src| src == source)
                    .then_some((target, entry.height_subpx))
            });
        let measured = self.measured.iter().filter_map(move |(&target, slot)| {
            let value = slot.value?;
            (slot.key.source == source && self.override_height_for_source(source, target).is_none())
                .then_some((target, value.height_subpx))
        });
        overrides.chain(
            include_measurements
                .then_some(measured)
                .into_iter()
                .flatten(),
        )
    }

    pub fn set_override(
        &mut self,
        target: MeasureTarget,
        height_subpx: u32,
    ) -> Result<Option<u32>, OverflowError> {
        validate_row_height(height_subpx)?;
        Ok(self
            .override_height
            .insert(
                target,
                OverrideEntry {
                    source: None,
                    height_subpx,
                },
            )
            .map(|e| e.height_subpx))
    }

    /// Records a source-scoped override so pre-bind overrides for one source cannot leak
    /// into a different source on initial bind.
    pub(crate) fn set_override_for_source(
        &mut self,
        source: SourceId,
        target: MeasureTarget,
        height_subpx: u32,
    ) -> Result<Option<u32>, OverflowError> {
        validate_row_height(height_subpx)?;
        Ok(self
            .override_height
            .insert(
                target,
                OverrideEntry {
                    source: Some(source),
                    height_subpx,
                },
            )
            .map(|e| e.height_subpx))
    }

    pub fn clear_override(&mut self, target: MeasureTarget) -> Option<u32> {
        self.override_height.remove(&target).map(|e| e.height_subpx)
    }

    pub(crate) fn clear_override_for_source(
        &mut self,
        source: SourceId,
        target: MeasureTarget,
    ) -> Option<u32> {
        if self
            .override_height
            .get(&target)
            .is_some_and(|e| e.source.is_none_or(|s| s == source))
        {
            self.override_height.remove(&target).map(|e| e.height_subpx)
        } else {
            None
        }
    }

    pub fn clear_measurement(&mut self, target: MeasureTarget) -> bool {
        self.measured.remove(&target).is_some()
    }

    pub(crate) fn clear_measurement_for_source(
        &mut self,
        source: SourceId,
        target: MeasureTarget,
    ) -> bool {
        if self
            .measured
            .get(&target)
            .is_some_and(|slot| slot.key.source == source)
        {
            self.measured.remove(&target).is_some()
        } else {
            false
        }
    }

    pub(crate) fn measurement_keys(&self) -> impl Iterator<Item = MeasurementKey> + '_ {
        self.measured.values().map(|slot| slot.key)
    }
    pub(crate) fn override_targets(&self) -> impl Iterator<Item = MeasureTarget> + '_ {
        self.override_height.keys().copied()
    }
    pub(crate) fn register(&mut self, key: MeasurementKey) -> MeasurementRegistration {
        use MeasurementRegistration::{Invalidated, Registered, Rejected, Unchanged};
        let previous = self.measured.get(&key.target).copied();
        if !self.set_current_key(key) {
            return Rejected;
        }
        match previous {
            Some(slot) if slot.key == key => Unchanged,
            Some(slot) if slot.value.is_some() => Invalidated,
            _ => Registered,
        }
    }
    pub(crate) fn snapshot(&self, target: MeasureTarget) -> HeightEntry {
        HeightEntry(
            self.measured.get(&target).copied(),
            self.override_height.get(&target).copied(),
        )
    }
    pub(crate) fn restore(&mut self, target: MeasureTarget, entry: HeightEntry) {
        self.measured.remove(&target);
        self.override_height.remove(&target);
        if let Some(slot) = entry.0 {
            self.measured.insert(target, slot);
        }
        if let Some(height) = entry.1 {
            self.override_height.insert(target, height);
        }
    }
    /// Registers the expected key before measurements are requested. Older revisions
    /// or older request generations cannot replace it, and changes to layout signatures
    /// invalidate the old value. New targets are rejected while at capacity.
    pub fn set_current_key(&mut self, key: MeasurementKey) -> bool {
        let full = self
            .max_measured_entries
            .is_some_and(|max| self.measured.len() >= max);
        let slot = match self.measured.entry(key.target) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(_) if full => return false,
            Entry::Vacant(entry) => {
                entry.insert(MeasurementSlot { key, value: None });
                return true;
            }
        };
        if slot.key.source == key.source
            && (key.request_gen < slot.key.request_gen
                || key.content_rev < slot.key.content_rev
                || key.font_rev < slot.key.font_rev
                || key.scale_rev < slot.key.scale_rev)
        {
            return false;
        }
        if slot.key != key {
            *slot = MeasurementSlot { key, value: None };
        }
        true
    }

    /// Records a measurement strictly for a previously registered current key.
    ///
    /// Rejects unregistered keys (preventing stale cross-source replies after `clear()`),
    /// and zero heights. An already-reported height takes precedence over estimates for the same key.
    pub fn insert_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> bool {
        if validate_row_height(height_subpx).is_err() {
            return false;
        }
        let Some(slot) = self.measured.get_mut(&key.target) else {
            return false;
        };
        if slot.key != key {
            return false;
        }
        if reported || !slot.value.is_some_and(|value| value.reported) {
            slot.value = Some(Measurement {
                height_subpx,
                reported,
            });
        }
        true
    }

    pub fn height_for(&self, key: MeasurementKey) -> u32 {
        self.override_height
            .get(&key.target)
            .filter(|e| e.source.is_none_or(|s| s == key.source))
            .map(|e| e.height_subpx)
            .or_else(|| {
                let slot = self.measured.get(&key.target)?;
                (slot.key == key)
                    .then_some(slot.value?)
                    .map(|value| value.height_subpx)
            })
            .unwrap_or(self.default_height_subpx)
    }

    /// Returns the active height for a target using the latest registered key,
    /// falling back to the explicit override or default height.
    pub fn latest_height_for(&self, target: MeasureTarget) -> u32 {
        self.override_height
            .get(&target)
            .map(|e| e.height_subpx)
            .or_else(|| {
                self.measured
                    .get(&target)
                    .and_then(|slot| slot.value.map(|m| m.height_subpx))
            })
            .unwrap_or(self.default_height_subpx)
    }

    /// Returns the active height for a target scoped to `source`, falling back
    /// to an explicit override or default height.
    pub fn latest_height_for_source(&self, source: SourceId, target: MeasureTarget) -> u32 {
        self.override_height
            .get(&target)
            .filter(|e| e.source.is_none_or(|s| s == source))
            .map(|e| e.height_subpx)
            .or_else(|| {
                self.measured
                    .get(&target)
                    .filter(|slot| slot.key.source == source)
                    .and_then(|slot| slot.value.map(|m| m.height_subpx))
            })
            .unwrap_or(self.default_height_subpx)
    }

    /// Returns `true` when neither overrides nor measurements are recorded.
    pub fn is_empty(&self) -> bool {
        self.override_height.is_empty() && self.measured.is_empty()
    }

    /// Returns `true` only when at least one explicit override or concrete measured height exists.
    ///
    /// Pending [`MeasurementKey`] registrations have no height until a value is recorded.
    pub fn has_resolved_heights(&self) -> bool {
        !self.override_height.is_empty() || self.measured.values().any(|s| s.value.is_some())
    }

    /// Returns `true` when explicit overrides or concrete measured heights exist for `source`.
    pub fn has_resolved_heights_for(&self, source: SourceId) -> bool {
        self.override_height
            .values()
            .any(|e| e.source.is_none_or(|s| s == source))
            || self
                .measured
                .values()
                .any(|s| s.key.source == source && s.value.is_some())
    }

    /// Drops any recorded measurements and source-tagged overrides belonging to a different [`SourceId`].
    pub fn retain_source(&mut self, source: SourceId) {
        self.override_height
            .retain(|_, entry| entry.source.is_none_or(|s| s == source));
        self.measured.retain(|_, slot| slot.key.source == source);
    }

    /// Clears all overrides and recorded measurements (used when switching data sources).
    pub fn clear(&mut self) {
        self.override_height.clear();
        self.measured.clear();
    }
}
