//! Fixed-point axis metric indices (`Fixed`, `Chunked256`) and scroll anchoring.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::{iter, mem::size_of};

use crate::error::OverflowError;
use crate::id::{DisplayKey, MeasurementKey, OccurrenceId, SourceId};
use crate::units::SubPx;

pub const BLOCK_LEN: usize = 256;
pub const MAX_CHUNKED_ROW_HEIGHT_SUBPX: u32 = u32::MAX / (BLOCK_LEN as u32);
pub const MAX_RESIDENT_ROWS: usize = 1 << 28;

#[derive(Clone, Debug)]
struct FenwickU64(Vec<u64>);

impl FenwickU64 {
    fn from_ends(ends: &[u32]) -> Result<Self, OverflowError> {
        let block_count = ends.len().div_ceil(BLOCK_LEN);
        let mut nodes = Vec::new();
        nodes
            .try_reserve_exact(block_count)
            .map_err(|_| OverflowError::RowCountLimit)?;
        for block in ends.chunks(BLOCK_LEN) {
            nodes.push(u64::from(block[block.len() - 1]));
        }
        for index in 0..nodes.len() {
            let parent = index | (index + 1);
            if parent < nodes.len() {
                nodes[parent] = nodes[parent]
                    .checked_add(nodes[index])
                    .ok_or(OverflowError::TotalExtentOverflow)?;
            }
        }
        Ok(Self(nodes))
    }

    fn prefix(&self, mut count: usize) -> Option<u64> {
        let mut sum = 0_u64;
        while count > 0 {
            sum = sum.checked_add(self.0[count - 1])?;
            count &= count - 1;
        }
        Some(sum)
    }

    fn locate(&self, mut offset: u64) -> (usize, u64) {
        let mut count = 0;
        let mut step = self.0.len().next_power_of_two();
        while step != 0 {
            let next = count + step;
            if let Some(&sum) = self.0.get(next - 1)
                && sum <= offset
            {
                count = next;
                offset -= sum;
            }
            step >>= 1;
        }
        (count, offset)
    }

    fn add(&mut self, mut index: usize, delta: i64) {
        while index < self.0.len() {
            self.0[index] = self.0[index]
                .checked_add_signed(delta)
                .expect("bounded block extents fit u64");
            index |= index + 1;
        }
    }
}

#[derive(Clone, Debug)]
struct Minimum {
    height: u32,
    count: usize,
}

impl Minimum {
    const EMPTY: Self = Self {
        height: u32::MAX,
        count: 0,
    };

    fn include(&mut self, height: u32) {
        if height < self.height {
            *self = Self { height, count: 1 };
        } else if height == self.height {
            self.count += 1;
        }
    }

    fn replace(&mut self, old: u32, new: u32) {
        if old == self.height {
            self.count -= 1;
        }
        self.include(new);
    }
}

#[derive(Clone, Debug)]
struct ChunkedRows {
    ends: Vec<u32>,
    blocks: FenwickU64,
    minimum: Minimum,
    total: u64,
}

impl ChunkedRows {
    fn new(heights: impl ExactSizeIterator<Item = u32>) -> Result<Self, OverflowError> {
        let len = validate_resident_len(heights.len() as u64)?;
        let mut ends = Vec::new();
        ends.try_reserve_exact(len)
            .map_err(|_| OverflowError::RowCountLimit)?;
        let mut minimum = Minimum::EMPTY;
        let mut end = 0_u32;
        let mut total = 0_u64;
        for (index, height) in heights.enumerate() {
            validate_chunked_height(height)?;
            if index.is_multiple_of(BLOCK_LEN) {
                end = 0;
            }
            end = end
                .checked_add(height)
                .ok_or(OverflowError::TotalExtentOverflow)?;
            total = total
                .checked_add(u64::from(height))
                .ok_or(OverflowError::TotalExtentOverflow)?;
            minimum.include(height);
            ends.push(end);
        }
        let blocks = FenwickU64::from_ends(&ends)?;
        Ok(Self {
            ends,
            blocks,
            minimum,
            total,
        })
    }

    fn height_at(&self, index: usize) -> Option<u32> {
        let end = *self.ends.get(index)?;
        let start = if index.is_multiple_of(BLOCK_LEN) {
            0
        } else {
            self.ends[index - 1]
        };
        Some(end - start)
    }

    fn update(&mut self, updates: &[(u64, u32)]) -> i64 {
        let old_total = self.total;
        for updates in
            updates.chunk_by(|left, right| left.0 / BLOCK_LEN as u64 == right.0 / BLOCK_LEN as u64)
        {
            let block = updates[0].0 as usize / BLOCK_LEN;
            let start = block * BLOCK_LEN;
            let stop = (start + BLOCK_LEN).min(self.ends.len());
            let old_total = self.ends[stop - 1];
            let mut old_start = 0;
            let mut new_end = 0_u32;
            let mut pending = updates.iter().peekable();
            for (offset, end) in self.ends[start..stop].iter_mut().enumerate() {
                let old_height = *end - old_start;
                old_start = *end;
                let new_height =
                    take_updated_height(&mut pending, (start + offset) as u64, old_height);
                if new_height != old_height {
                    self.minimum.replace(old_height, new_height);
                }
                new_end += new_height;
                *end = new_end;
            }
            let delta = i64::from(new_end) - i64::from(old_total);
            self.blocks.add(block, delta);
            self.total = self
                .total
                .checked_add_signed(delta)
                .expect("bounded row extents fit u64");
        }
        if self.minimum.count == 0 {
            self.minimum = Minimum::EMPTY;
            for block in self.ends.chunks(BLOCK_LEN) {
                let mut start = 0;
                for &end in block {
                    self.minimum.include(end - start);
                    start = end;
                }
            }
        }
        self.total as i64 - old_total as i64
    }
}

fn take_updated_height(
    pending: &mut iter::Peekable<core::slice::Iter<'_, (u64, u32)>>,
    index: u64,
    mut height: u32,
) -> u32 {
    while let Some(&(_, updated)) = pending.next_if(|entry| entry.0 == index) {
        height = updated;
    }
    height
}

#[derive(Clone, Debug)]
enum RowAxisRepr {
    Fixed { len: u64, height: u32, total: u64 },
    Chunked(ChunkedRows),
}

/// Global fixed-point row metrics. Uniform axes need no resident row storage.
#[derive(Clone, Debug)]
pub struct RowAxis(RowAxisRepr);

impl RowAxis {
    pub fn fixed(len: u64, height_subpx: u32) -> Result<Self, OverflowError> {
        if height_subpx == 0 {
            return Err(OverflowError::RowHeightZero);
        }
        let total = u64::try_from(u128::from(len) * u128::from(height_subpx))
            .map_err(|_| OverflowError::TotalExtentOverflow)?;
        Ok(Self(RowAxisRepr::Fixed {
            len,
            height: height_subpx,
            total,
        }))
    }

    pub fn chunked_uniform(len: usize, height_subpx: u32) -> Result<Self, OverflowError> {
        validate_resident_len(len as u64)?;
        validate_chunked_height(height_subpx)?;
        Self::chunked(iter::repeat_n(height_subpx, len))
    }

    pub fn chunked_from_heights(heights: &[u32]) -> Result<Self, OverflowError> {
        Self::chunked(heights.iter().copied())
    }

    fn chunked(heights: impl ExactSizeIterator<Item = u32>) -> Result<Self, OverflowError> {
        Ok(Self(RowAxisRepr::Chunked(ChunkedRows::new(heights)?)))
    }

    pub fn len(&self) -> u64 {
        match &self.0 {
            RowAxisRepr::Fixed { len, .. } => *len,
            RowAxisRepr::Chunked(rows) => rows.ends.len() as u64,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_extent(&self) -> SubPx {
        SubPx(match &self.0 {
            RowAxisRepr::Fixed { total, .. } => *total,
            RowAxisRepr::Chunked(rows) => rows.total,
        })
    }

    /// Returns zero when there are no rows.
    pub fn min_height_subpx(&self) -> u32 {
        if self.is_empty() {
            return 0;
        }
        match &self.0 {
            RowAxisRepr::Fixed { height, .. } => *height,
            RowAxisRepr::Chunked(rows) => rows.minimum.height,
        }
    }

    pub fn height_at(&self, index: u64) -> Option<u32> {
        match &self.0 {
            RowAxisRepr::Fixed { len, height, .. } => (index < *len).then_some(*height),
            RowAxisRepr::Chunked(rows) => rows.height_at(usize::try_from(index).ok()?),
        }
    }

    /// Extent of the half-open rank interval `[0, end)`.
    pub fn prefix(&self, end: u64) -> Option<SubPx> {
        if end > self.len() {
            return None;
        }
        match &self.0 {
            RowAxisRepr::Fixed { height, .. } => end.checked_mul(u64::from(*height)).map(SubPx),
            RowAxisRepr::Chunked(rows) => {
                let end = usize::try_from(end).ok()?;
                let partial = if end.is_multiple_of(BLOCK_LEN) {
                    0
                } else {
                    rows.ends[end - 1]
                };
                rows.blocks
                    .prefix(end / BLOCK_LEN)?
                    .checked_add(u64::from(partial))
                    .map(SubPx)
            }
        }
    }

    /// Returns the containing rank and the offset from that row's leading edge.
    pub fn locate(&self, y: SubPx) -> Option<(u64, SubPx)> {
        if y >= self.total_extent() {
            return None;
        }
        match &self.0 {
            RowAxisRepr::Fixed { height, .. } => {
                let height = u64::from(*height);
                Some((y.0 / height, SubPx(y.0 % height)))
            }
            RowAxisRepr::Chunked(rows) => {
                let (block, offset) = rows.blocks.locate(y.0);
                let start = block * BLOCK_LEN;
                let ends = &rows.ends[start..(start + BLOCK_LEN).min(rows.ends.len())];
                let within = ends.partition_point(|&end| u64::from(end) <= offset);
                let row_start = if within == 0 { 0 } else { ends[within - 1] };
                Some((
                    (start + within) as u64,
                    SubPx(offset - u64::from(row_start)),
                ))
            }
        }
    }

    /// Bytes occupied by the row prefixes and the block directory (not allocator capacity).
    pub fn logical_index_bytes(&self) -> usize {
        match &self.0 {
            RowAxisRepr::Fixed { .. } => 0,
            RowAxisRepr::Chunked(rows) => {
                rows.ends.len() * size_of::<u32>() + rows.blocks.0.len() * size_of::<u64>()
            }
        }
    }

    pub fn set_height(&mut self, index: u64, height_subpx: u32) -> Result<i64, OverflowError> {
        self.batch_set_heights(&[(index, height_subpx)])
    }

    /// Applies updates atomically and returns the change in total extent.
    /// When an index repeats, its last supplied height wins.
    pub fn batch_set_heights(&mut self, updates: &[(u64, u32)]) -> Result<i64, OverflowError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let len = self.len();
        let resident_len = validate_resident_len(len)?;
        for &(index, height) in updates {
            if index >= len {
                return Err(OverflowError::RowCountLimit);
            }
            validate_chunked_height(height)?;
        }
        if updates.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
            return self.apply_sorted(updates, resident_len);
        }
        let mut sorted = updates.to_vec();
        sorted.sort_by_key(|entry| entry.0);
        self.apply_sorted(&sorted, resident_len)
    }

    fn apply_sorted(&mut self, updates: &[(u64, u32)], len: usize) -> Result<i64, OverflowError> {
        match &mut self.0 {
            RowAxisRepr::Chunked(rows) => Ok(rows.update(updates)),
            RowAxisRepr::Fixed { height, total, .. } => {
                if *height > MAX_CHUNKED_ROW_HEIGHT_SUBPX
                    && updates.chunk_by(|left, right| left.0 == right.0).count() != len
                {
                    return Err(OverflowError::RowHeightLimit);
                }
                let mut pending = updates.iter().peekable();
                let previous_height = *height;
                let next = ChunkedRows::new((0..len).map(|index| {
                    take_updated_height(&mut pending, index as u64, previous_height)
                }))?;
                let delta = next.total as i64 - *total as i64;
                self.0 = RowAxisRepr::Chunked(next);
                Ok(delta)
            }
        }
    }
}

fn validate_resident_len(len: u64) -> Result<usize, OverflowError> {
    if len > MAX_RESIDENT_ROWS as u64 {
        return Err(OverflowError::RowCountLimit);
    }
    Ok(len as usize)
}

fn validate_chunked_height(height: u32) -> Result<(), OverflowError> {
    if height == 0 {
        Err(OverflowError::RowHeightZero)
    } else if height > MAX_CHUNKED_ROW_HEIGHT_SUBPX {
        Err(OverflowError::RowHeightLimit)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnchorMode {
    #[default]
    Anchor,
    ThumbDrag,
    FollowTail,
    ExplicitJump,
}

/// `intra_offset_subpx` is the offset of the point under `sticky_ref_subpx` at capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollAnchorState {
    pub key: DisplayKey,
    pub sticky_ref_subpx: u64,
    pub intra_offset_subpx: u64,
}

/// Places the captured row point under the new sticky reference using its current rank.
pub fn reconcile_scroll_anchor(
    axis: &RowAxis,
    viewport_body_subpx: u64,
    current_scroll: SubPx,
    mode: AnchorMode,
    anchor: Option<(u64, ScrollAnchorState)>,
    new_sticky_ref_subpx: u64,
) -> SubPx {
    let maximum = axis.total_extent().0.saturating_sub(viewport_body_subpx);
    let current = current_scroll.0.min(maximum);
    let desired = match mode {
        AnchorMode::FollowTail => maximum,
        AnchorMode::ThumbDrag | AnchorMode::ExplicitJump => current,
        AnchorMode::Anchor => anchor
            .and_then(|(index, state)| {
                let start = axis.prefix(index)?.0;
                let intra = state
                    .intra_offset_subpx
                    .min(u64::from(axis.height_at(index)? - 1));
                let offset = i128::from(start)
                    .checked_add(i128::from(intra))?
                    .checked_sub(i128::from(new_sticky_ref_subpx))?;
                u64::try_from(offset.clamp(0, i128::from(maximum))).ok()
            })
            .unwrap_or(current),
    };
    SubPx(desired)
}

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

/// Keeps only the current measurement key per occurrence, separate from user overrides.
#[derive(Clone, Debug)]
pub struct RowMeasurementStore {
    default_height_subpx: u32,
    override_height: BTreeMap<OccurrenceId, OverrideEntry>,
    measured: BTreeMap<OccurrenceId, MeasurementSlot>,
}

impl RowMeasurementStore {
    pub fn new(default_height_subpx: u32) -> Result<Self, OverflowError> {
        validate_chunked_height(default_height_subpx)?;
        Ok(Self {
            default_height_subpx,
            override_height: BTreeMap::new(),
            measured: BTreeMap::new(),
        })
    }

    pub(crate) fn has_override_for(&self, occurrence: OccurrenceId) -> bool {
        self.override_height.contains_key(&occurrence)
    }

    pub(crate) fn override_height_for_source(
        &self,
        source: SourceId,
        occurrence: OccurrenceId,
    ) -> Option<u32> {
        self.override_height
            .get(&occurrence)
            .filter(|e| e.source.is_none_or(|s| s == source))
            .map(|e| e.height_subpx)
    }

    pub(crate) fn measured_height_for_source(
        &self,
        source: SourceId,
        occurrence: OccurrenceId,
    ) -> Option<u32> {
        self.measured
            .get(&occurrence)
            .filter(|slot| slot.key.source == source)
            .and_then(|slot| slot.value.map(|m| m.height_subpx))
    }

    pub fn set_override(
        &mut self,
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<Option<u32>, OverflowError> {
        validate_chunked_height(height_subpx)?;
        Ok(self
            .override_height
            .insert(
                occurrence,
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
        occurrence: OccurrenceId,
        height_subpx: u32,
    ) -> Result<Option<u32>, OverflowError> {
        validate_chunked_height(height_subpx)?;
        Ok(self
            .override_height
            .insert(
                occurrence,
                OverrideEntry {
                    source: Some(source),
                    height_subpx,
                },
            )
            .map(|e| e.height_subpx))
    }

    pub fn clear_override(&mut self, occurrence: OccurrenceId) -> Option<u32> {
        self.override_height
            .remove(&occurrence)
            .map(|e| e.height_subpx)
    }

    pub(crate) fn clear_override_for_source(
        &mut self,
        source: SourceId,
        occurrence: OccurrenceId,
    ) -> Option<u32> {
        if self
            .override_height
            .get(&occurrence)
            .is_some_and(|e| e.source.is_none_or(|s| s == source))
        {
            self.override_height
                .remove(&occurrence)
                .map(|e| e.height_subpx)
        } else {
            None
        }
    }

    /// Zero-clone validation helper for transactional `set_override`.
    pub(crate) fn preview_set_override(height_subpx: u32) -> Result<u32, OverflowError> {
        validate_chunked_height(height_subpx)?;
        Ok(height_subpx)
    }

    /// Zero-clone fallback height computation for transactional `clear_override`.
    pub(crate) fn preview_clear_override(
        &self,
        source: Option<SourceId>,
        occurrence: OccurrenceId,
    ) -> u32 {
        match source {
            Some(src) => self
                .measured
                .get(&occurrence)
                .filter(|slot| slot.key.source == src)
                .and_then(|slot| slot.value.map(|m| m.height_subpx))
                .unwrap_or(self.default_height_subpx),
            None => self
                .measured
                .get(&occurrence)
                .and_then(|slot| slot.value.map(|m| m.height_subpx))
                .unwrap_or(self.default_height_subpx),
        }
    }

    /// Zero-clone validation and effective-height preview for transactional `insert_measurement`.
    pub(crate) fn preview_measurement(
        &self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Option<u32> {
        if validate_chunked_height(height_subpx).is_err() {
            return None;
        }
        let slot = self.measured.get(&key.occurrence)?;
        if slot.key != key {
            return None;
        }
        let effective_measured = if reported || !slot.value.is_some_and(|v| v.reported) {
            height_subpx
        } else {
            slot.value
                .map_or(self.default_height_subpx, |v| v.height_subpx)
        };
        let effective = self
            .override_height
            .get(&key.occurrence)
            .filter(|e| e.source.is_none_or(|s| s == key.source))
            .map_or(effective_measured, |e| e.height_subpx);
        Some(effective)
    }

    /// Registers the expected key before measurements are requested. Older revisions
    /// or older request generations cannot replace it, and changes to layout signatures
    /// invalidate the old value.
    pub fn set_current_key(&mut self, key: MeasurementKey) -> bool {
        let slot = self
            .measured
            .entry(key.occurrence)
            .or_insert(MeasurementSlot { key, value: None });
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
    /// out-of-range heights (`0` or `> MAX_CHUNKED_ROW_HEIGHT_SUBPX`), and partial updates
    /// that would downgrade an already-reported height for the same key.
    pub fn insert_measurement(
        &mut self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> bool {
        if validate_chunked_height(height_subpx).is_err() {
            return false;
        }
        let Some(slot) = self.measured.get_mut(&key.occurrence) else {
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
            .get(&key.occurrence)
            .filter(|e| e.source.is_none_or(|s| s == key.source))
            .map(|e| e.height_subpx)
            .or_else(|| {
                let slot = self.measured.get(&key.occurrence)?;
                (slot.key == key)
                    .then_some(slot.value?)
                    .map(|value| value.height_subpx)
            })
            .unwrap_or(self.default_height_subpx)
    }

    /// Returns the active height for an occurrence using the latest registered key,
    /// falling back to the explicit override or default height.
    pub fn latest_height_for(&self, occurrence: OccurrenceId) -> u32 {
        self.override_height
            .get(&occurrence)
            .map(|e| e.height_subpx)
            .or_else(|| {
                self.measured
                    .get(&occurrence)
                    .and_then(|slot| slot.value.map(|m| m.height_subpx))
            })
            .unwrap_or(self.default_height_subpx)
    }

    /// Returns the active height for an occurrence scoped to `source`, falling back
    /// to an explicit override or default height.
    pub fn latest_height_for_source(&self, source: SourceId, occurrence: OccurrenceId) -> u32 {
        self.override_height
            .get(&occurrence)
            .filter(|e| e.source.is_none_or(|s| s == source))
            .map(|e| e.height_subpx)
            .or_else(|| {
                self.measured
                    .get(&occurrence)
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
    /// Merely registering a pending [`MeasurementKey`] does not force dense row-axis allocation.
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

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn assert_linear_oracle(axis: &RowAxis, heights: &[u32]) {
        assert_eq!(axis.len(), heights.len() as u64);
        assert_eq!(axis.is_empty(), heights.is_empty());
        assert_eq!(
            axis.min_height_subpx(),
            heights.iter().copied().min().unwrap_or(0)
        );
        let mut prefix = 0;
        for (index, &height) in heights.iter().enumerate() {
            assert_eq!(axis.height_at(index as u64), Some(height));
            assert_eq!(axis.prefix(index as u64), Some(SubPx(prefix)));
            for offset in 0..u64::from(height) {
                assert_eq!(
                    axis.locate(SubPx(prefix + offset)),
                    Some((index as u64, SubPx(offset)))
                );
            }
            prefix += u64::from(height);
        }
        assert_eq!(axis.total_extent(), SubPx(prefix));
        assert_eq!(axis.prefix(heights.len() as u64), Some(SubPx(prefix)));
        assert_eq!(axis.prefix(heights.len() as u64 + 1), None);
        assert_eq!(axis.height_at(heights.len() as u64), None);
        assert_eq!(axis.locate(SubPx(prefix)), None);
    }

    #[test]
    fn row_axes_match_linear_oracle() {
        for len in [0_usize, 1, 2, 255, 256, 257, 513, 2049] {
            let uniform = vec![7; len];
            let fixed = RowAxis::fixed(len as u64, 7).unwrap();
            assert_eq!(fixed.logical_index_bytes(), 0);
            assert_linear_oracle(&fixed, &uniform);
            let chunked = RowAxis::chunked_uniform(len, 7).unwrap();
            assert_eq!(
                chunked.logical_index_bytes(),
                4 * len + 8 * len.div_ceil(BLOCK_LEN)
            );
            assert_linear_oracle(&chunked, &uniform);
            let mut heights: Vec<_> = (0..len).map(|index| 1 + (index * 7 % 31) as u32).collect();
            let mut axis = RowAxis::chunked_from_heights(&heights).unwrap();
            assert_linear_oracle(&axis, &heights);
            if len != 0 {
                let updates = [((len - 1) as u64, 2), (0, 42), ((len - 1) as u64, 9)];
                let before = axis.total_extent().0;
                let delta = axis.batch_set_heights(&updates).unwrap();
                for (index, height) in updates {
                    heights[index as usize] = height;
                }
                assert_eq!(
                    before.checked_add_signed(delta),
                    Some(axis.total_extent().0)
                );
                assert_linear_oracle(&axis, &heights);
            }
        }
    }

    #[test]
    fn validates_sizes_and_preserves_state_when_updates_fail() {
        assert_eq!(
            RowAxis::fixed(0, 0).unwrap_err(),
            OverflowError::RowHeightZero
        );
        assert_eq!(
            RowAxis::fixed(u64::MAX, 2).unwrap_err(),
            OverflowError::TotalExtentOverflow
        );
        let mut huge = RowAxis::fixed(u64::MAX, 1).unwrap();
        assert_eq!(
            huge.locate(SubPx(u64::MAX - 1)),
            Some((u64::MAX - 1, SubPx::ZERO))
        );
        assert_eq!(huge.set_height(0, 2), Err(OverflowError::RowCountLimit));
        assert_eq!(huge.logical_index_bytes(), 0);
        assert_eq!(
            RowAxis::chunked_uniform(MAX_RESIDENT_ROWS + 1, 1).unwrap_err(),
            OverflowError::RowCountLimit
        );
        assert_eq!(
            RowAxis::chunked_from_heights(&[1, 0]).unwrap_err(),
            OverflowError::RowHeightZero
        );
        assert_eq!(
            RowAxis::chunked_uniform(1, MAX_CHUNKED_ROW_HEIGHT_SUBPX + 1).unwrap_err(),
            OverflowError::RowHeightLimit
        );
        let max_block =
            RowAxis::chunked_uniform(BLOCK_LEN + 1, MAX_CHUNKED_ROW_HEIGHT_SUBPX).unwrap();
        let boundary = SubPx(BLOCK_LEN as u64 * u64::from(MAX_CHUNKED_ROW_HEIGHT_SUBPX));
        assert_eq!(max_block.prefix(BLOCK_LEN as u64), Some(boundary));
        assert_eq!(
            max_block.locate(boundary),
            Some((BLOCK_LEN as u64, SubPx::ZERO))
        );
        let mut axis = RowAxis::fixed(3, 4).unwrap();
        assert_eq!(
            axis.batch_set_heights(&[(0, 5), (3, 7)]),
            Err(OverflowError::RowCountLimit)
        );
        assert_eq!(axis.logical_index_bytes(), 0);
        assert_eq!(axis.set_height(1, 1), Ok(-3));
        assert_eq!(
            axis.batch_set_heights(&[(2, 3), (0, 0)]),
            Err(OverflowError::RowHeightZero)
        );
        assert_eq!(axis.set_height(1, 7), Ok(6));
        assert_linear_oracle(&axis, &[4, 7, 4]);
    }

    #[test]
    fn anchoring_preserves_the_point_under_the_sticky_reference() {
        let mut axis = RowAxis::chunked_from_heights(&[64, 80, 96, 128]).unwrap();
        let anchor = ScrollAnchorState {
            key: DisplayKey::Data(OccurrenceId(2)),
            sticky_ref_subpx: 24,
            intra_offset_subpx: 10,
        };
        let before = SubPx(50);
        assert_eq!(
            reconcile_scroll_anchor(
                &axis,
                100,
                before,
                AnchorMode::Anchor,
                Some((1, anchor)),
                24
            ),
            before
        );
        axis.batch_set_heights(&[(0, 90), (1, 6)]).unwrap();
        let after = reconcile_scroll_anchor(
            &axis,
            100,
            before,
            AnchorMode::Anchor,
            Some((1, anchor)),
            31,
        );
        assert_eq!(after, SubPx(64));
        assert_eq!(axis.locate(SubPx(after.0 + 31)), Some((1, SubPx(5))));
        for mode in [AnchorMode::ThumbDrag, AnchorMode::ExplicitJump] {
            assert_eq!(
                reconcile_scroll_anchor(&axis, 100, before, mode, Some((1, anchor)), 31),
                before
            );
        }
        assert_eq!(
            reconcile_scroll_anchor(&axis, 100, before, AnchorMode::FollowTail, None, 0),
            SubPx(220)
        );
        assert_eq!(
            reconcile_scroll_anchor(
                &axis,
                100,
                before,
                AnchorMode::Anchor,
                Some((1, anchor)),
                u64::MAX
            ),
            SubPx::ZERO
        );
    }

    #[test]
    fn measurements_respect_precedence_and_reject_old_keys() {
        let mut store = RowMeasurementStore::new(64).unwrap();
        let key = MeasurementKey {
            source: crate::id::SourceId(1),
            occurrence: OccurrenceId(9),
            content_rev: 1,
            width_sig: 2,
            indent_level: 3,
            font_rev: 4,
            wrap_mode: 5,
            scale_rev: 6,
            request_gen: 1,
        };
        assert_eq!(store.height_for(key), 64);
        // P1-17: Unregistered key must be rejected before set_current_key!
        assert!(!store.insert_measurement(key, 100, false));
        assert!(store.set_current_key(key));
        assert!(!store.has_resolved_heights());
        assert!(store.insert_measurement(key, 100, false));
        assert!(store.has_resolved_heights());
        assert_eq!(store.height_for(key), 100);
        // P1-16: Out-of-bounds height must be rejected without mutating stored value!
        assert!(!store.insert_measurement(key, MAX_CHUNKED_ROW_HEIGHT_SUBPX + 1, true));
        assert!(store.insert_measurement(key, 90, true));
        assert!(store.insert_measurement(key, 110, false));
        assert_eq!(store.height_for(key), 90);
        store.set_override(key.occurrence, 70).unwrap();
        let resized = MeasurementKey {
            width_sig: 1,
            request_gen: 2,
            ..key
        };
        assert!(store.set_current_key(resized));
        assert!(!store.insert_measurement(key, 95, true));
        assert_eq!(store.height_for(resized), 70);
        assert_eq!(store.clear_override(key.occurrence), Some(70));
        assert_eq!(store.height_for(resized), 64);
        let revised = MeasurementKey {
            content_rev: 2,
            scale_rev: 7,
            request_gen: 3,
            ..resized
        };
        assert!(store.set_current_key(revised));
        assert!(!store.set_current_key(resized));
        assert!(!store.insert_measurement(resized, 120, true));
        assert!(store.insert_measurement(revised, 80, false));
        assert_eq!(store.height_for(revised), 80);
    }
}
