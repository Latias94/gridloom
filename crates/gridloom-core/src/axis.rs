//! Fixed-point axis metric indices (`Fixed`, `Sparse`, `Chunked256`) and scroll anchoring.

use alloc::borrow::Cow;
use alloc::collections::{BTreeMap, btree_map::Entry};
use alloc::vec::Vec;
use core::{iter, mem::size_of};

use crate::error::OverflowError;
use crate::id::{DisplayKey, MeasureTarget, MeasurementKey, SourceId};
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
    count: u64,
}

impl Minimum {
    const EMPTY: Self = Self {
        height: u32::MAX,
        count: 0,
    };

    fn include(&mut self, height: u32, count: u64) {
        if count == 0 {
            return;
        }
        if height < self.height {
            *self = Self { height, count };
        } else if height == self.height {
            self.count += count;
        }
    }

    fn replace(&mut self, old: u32, new: u32) {
        if old == self.height {
            self.count -= 1;
        }
        self.include(new, 1);
    }
}

#[derive(Clone, Debug)]
struct SparseEntry {
    rank: u64,
    height: u32,
    cum_delta: i128,
}

impl SparseEntry {
    fn end(&self, default_height: u32) -> u64 {
        let end = i128::from(self.rank + 1) * i128::from(default_height) + self.cum_delta;
        // Positive heights bound every prefix by the validated total.
        end as u64
    }
}

#[derive(Clone, Debug)]
struct SparseRows {
    len: u64,
    default_height: u32,
    entries: Vec<SparseEntry>,
    minimum: Minimum,
    total: u64,
}

impl SparseRows {
    fn new(
        len: u64,
        default_height: u32,
        previous: impl Iterator<Item = (u64, u32)>,
        updates: &[(u64, u32)],
    ) -> Result<Self, OverflowError> {
        let mut previous = previous.peekable();
        let mut entries = Vec::new();
        let mut minimum = Minimum::EMPTY;
        let mut cum_delta = 0_i128;
        let mut push = |rank, height| {
            if height != default_height {
                entries
                    .try_reserve(1)
                    .map_err(|_| OverflowError::RowCountLimit)?;
                cum_delta += i128::from(height) - i128::from(default_height);
                entries.push(SparseEntry {
                    rank,
                    height,
                    cum_delta,
                });
                minimum.include(height, 1);
            }
            Ok::<(), OverflowError>(())
        };
        for (rank, height) in final_updates(updates) {
            while let Some((rank, height)) = previous.next_if(|entry| entry.0 < rank) {
                push(rank, height)?;
            }
            previous.next_if(|entry| entry.0 == rank);
            push(rank, height)?;
        }
        for (rank, height) in previous {
            push(rank, height)?;
        }
        let total = i128::from(len) * i128::from(default_height) + cum_delta;
        let total = u64::try_from(total).map_err(|_| OverflowError::TotalExtentOverflow)?;
        minimum.include(default_height, len - entries.len() as u64);
        Ok(Self {
            len,
            default_height,
            entries,
            minimum,
            total,
        })
    }

    fn height_at(&self, rank: u64) -> u32 {
        self.entries
            .binary_search_by_key(&rank, |entry| entry.rank)
            .map_or(self.default_height, |index| self.entries[index].height)
    }

    fn prefix(&self, end: u64) -> u64 {
        let position = self.entries.partition_point(|entry| entry.rank < end);
        let delta = position
            .checked_sub(1)
            .map_or(0, |index| self.entries[index].cum_delta);
        (i128::from(end) * i128::from(self.default_height) + delta) as u64
    }

    fn locate(&self, y: u64) -> (u64, SubPx) {
        let position = self
            .entries
            .partition_point(|entry| entry.end(self.default_height) <= y);
        if let Some(entry) = self.entries.get(position) {
            let start = entry.end(self.default_height) - u64::from(entry.height);
            if y >= start {
                return (entry.rank, SubPx(y - start));
            }
        }
        let (rank, start) = position.checked_sub(1).map_or((0, 0), |index| {
            let previous = &self.entries[index];
            (previous.rank + 1, previous.end(self.default_height))
        });
        let offset = y - start;
        let height = u64::from(self.default_height);
        (rank + offset / height, SubPx(offset % height))
    }

    fn try_promote(&self) -> Option<ChunkedRows> {
        let len = validate_resident_len(self.len).ok()?;
        if self.entries.len() < 4096
            || self.entries.len() < len.div_ceil(32)
            || (self.entries.len() < len && self.default_height > MAX_CHUNKED_ROW_HEIGHT_SUBPX)
            || self
                .entries
                .iter()
                .any(|entry| entry.height > MAX_CHUNKED_ROW_HEIGHT_SUBPX)
        {
            return None;
        }
        let mut entries = self.entries.iter().peekable();
        let heights = (0..len).map(|rank| {
            entries
                .next_if(|entry| entry.rank == rank as u64)
                .map_or(self.default_height, |entry| entry.height)
        });
        ChunkedRows::new(heights, self.default_height).ok()
    }
}

#[derive(Clone, Debug)]
struct ChunkedRows {
    ends: Vec<u32>,
    blocks: FenwickU64,
    minimum: Minimum,
    total: u64,
    default_height: u32,
    non_default_count: usize,
}

impl ChunkedRows {
    fn new(
        heights: impl ExactSizeIterator<Item = u32>,
        default_height: u32,
    ) -> Result<Self, OverflowError> {
        let len = validate_resident_len(heights.len() as u64)?;
        let mut ends = Vec::new();
        ends.try_reserve_exact(len)
            .map_err(|_| OverflowError::RowCountLimit)?;
        let mut minimum = Minimum::EMPTY;
        let mut end = 0_u32;
        let mut total = 0_u64;
        let mut non_default_count = 0;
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
            minimum.include(height, 1);
            non_default_count += usize::from(height != default_height);
            ends.push(end);
        }
        let blocks = FenwickU64::from_ends(&ends)?;
        Ok(Self {
            ends,
            blocks,
            minimum,
            total,
            default_height,
            non_default_count,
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

    fn update(&mut self, updates: &[(u64, u32)]) -> i128 {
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
                    if old_height == self.default_height {
                        self.non_default_count += 1;
                    } else if new_height == self.default_height {
                        self.non_default_count -= 1;
                    }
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
                    self.minimum.include(end - start, 1);
                    start = end;
                }
            }
        }
        i128::from(self.total) - i128::from(old_total)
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
    Sparse(SparseRows),
    Chunked256(ChunkedRows),
}

/// Global fixed-point row metrics. Uniform axes need no resident row storage.
#[derive(Clone, Debug)]
pub struct RowAxis(RowAxisRepr);

impl RowAxis {
    pub fn fixed(len: u64, height_subpx: u32) -> Result<Self, OverflowError> {
        validate_row_height(height_subpx)?;
        let total = u64::try_from(i128::from(len) * i128::from(height_subpx))
            .map_err(|_| OverflowError::TotalExtentOverflow)?;
        Ok(Self(RowAxisRepr::Fixed {
            len,
            height: height_subpx,
            total,
        }))
    }

    /// Builds an adaptive axis from sparse rank-height pairs, with the last height winning on ties.
    pub fn from_overrides(
        len: u64,
        default_height: u32,
        overrides: &[(u64, u32)],
    ) -> Result<Self, OverflowError> {
        if overrides.is_empty() {
            return Self::fixed(len, default_height);
        }
        validate_row_height(default_height)?;
        let sorted = sorted_updates(len, overrides)?;
        Ok(Self::adaptive(SparseRows::new(
            len,
            default_height,
            iter::empty(),
            &sorted,
        )?))
    }

    pub fn chunked_uniform(len: usize, height_subpx: u32) -> Result<Self, OverflowError> {
        validate_resident_len(len as u64)?;
        validate_chunked_height(height_subpx)?;
        Self::chunked(iter::repeat_n(height_subpx, len), height_subpx)
    }

    pub fn chunked_from_heights(heights: &[u32]) -> Result<Self, OverflowError> {
        Self::chunked(
            heights.iter().copied(),
            heights.first().copied().unwrap_or(1),
        )
    }

    fn chunked(
        heights: impl ExactSizeIterator<Item = u32>,
        default_height: u32,
    ) -> Result<Self, OverflowError> {
        Ok(Self(RowAxisRepr::Chunked256(ChunkedRows::new(
            heights,
            default_height,
        )?)))
    }

    fn adaptive(rows: SparseRows) -> Self {
        if rows.entries.is_empty() {
            Self(RowAxisRepr::Fixed {
                len: rows.len,
                height: rows.default_height,
                total: rows.total,
            })
        } else if let Some(chunked) = rows.try_promote() {
            Self(RowAxisRepr::Chunked256(chunked))
        } else {
            Self(RowAxisRepr::Sparse(rows))
        }
    }

    pub fn len(&self) -> u64 {
        match &self.0 {
            RowAxisRepr::Fixed { len, .. } => *len,
            RowAxisRepr::Sparse(rows) => rows.len,
            RowAxisRepr::Chunked256(rows) => rows.ends.len() as u64,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_extent(&self) -> SubPx {
        SubPx(match &self.0 {
            RowAxisRepr::Fixed { total, .. } => *total,
            RowAxisRepr::Sparse(rows) => rows.total,
            RowAxisRepr::Chunked256(rows) => rows.total,
        })
    }

    /// Returns zero when there are no rows.
    pub fn min_height_subpx(&self) -> u32 {
        if self.is_empty() {
            return 0;
        }
        match &self.0 {
            RowAxisRepr::Fixed { height, .. } => *height,
            RowAxisRepr::Sparse(rows) => rows.minimum.height,
            RowAxisRepr::Chunked256(rows) => rows.minimum.height,
        }
    }

    pub fn height_at(&self, index: u64) -> Option<u32> {
        match &self.0 {
            RowAxisRepr::Fixed { len, height, .. } => (index < *len).then_some(*height),
            RowAxisRepr::Sparse(rows) => (index < rows.len).then(|| rows.height_at(index)),
            RowAxisRepr::Chunked256(rows) => rows.height_at(usize::try_from(index).ok()?),
        }
    }

    /// Extent of the half-open rank interval `[0, end)`.
    pub fn prefix(&self, end: u64) -> Option<SubPx> {
        if end > self.len() {
            return None;
        }
        match &self.0 {
            RowAxisRepr::Fixed { height, .. } => end.checked_mul(u64::from(*height)).map(SubPx),
            RowAxisRepr::Sparse(rows) => Some(SubPx(rows.prefix(end))),
            RowAxisRepr::Chunked256(rows) => {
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
            RowAxisRepr::Sparse(rows) => Some(rows.locate(y.0)),
            RowAxisRepr::Chunked256(rows) => {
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
            RowAxisRepr::Sparse(rows) => rows.entries.len() * size_of::<SparseEntry>(),
            RowAxisRepr::Chunked256(rows) => {
                rows.ends.len() * size_of::<u32>() + rows.blocks.0.len() * size_of::<u64>()
            }
        }
    }

    pub fn set_height(&mut self, index: u64, height_subpx: u32) -> Result<i128, OverflowError> {
        self.batch_set_heights(&[(index, height_subpx)])
    }

    /// Rebuilds the axis with a new default height while preserving every rank currently
    /// diverging from the previous default height.
    pub(crate) fn with_default_height(&self, default_height: u32) -> Result<Self, OverflowError> {
        validate_row_height(default_height)?;
        match &self.0 {
            RowAxisRepr::Fixed { len, .. } => Self::fixed(*len, default_height),
            RowAxisRepr::Sparse(rows) => {
                let previous = rows.entries.iter().map(|entry| (entry.rank, entry.height));
                Ok(Self::adaptive(SparseRows::new(
                    rows.len,
                    default_height,
                    previous,
                    &[],
                )?))
            }
            RowAxisRepr::Chunked256(rows) => {
                let previous = (0..rows.ends.len()).filter_map(|rank| {
                    let height = rows.height_at(rank)?;
                    (height != rows.default_height).then_some((rank as u64, height))
                });
                Ok(Self::adaptive(SparseRows::new(
                    rows.ends.len() as u64,
                    default_height,
                    previous,
                    &[],
                )?))
            }
        }
    }

    /// Applies updates atomically and returns the change in total extent.
    /// When an index repeats, its last supplied height wins.
    pub fn batch_set_heights(&mut self, updates: &[(u64, u32)]) -> Result<i128, OverflowError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let len = self.len();
        let sorted = sorted_updates(len, updates)?;
        let before = i128::from(self.total_extent().0);
        let next = match &mut self.0 {
            RowAxisRepr::Fixed { height, .. } => {
                SparseRows::new(len, *height, iter::empty(), &sorted)?
            }
            RowAxisRepr::Sparse(rows) => {
                let previous = rows.entries.iter().map(|entry| (entry.rank, entry.height));
                SparseRows::new(len, rows.default_height, previous, &sorted)?
            }
            RowAxisRepr::Chunked256(rows) => {
                if final_updates(&sorted).all(|(_, height)| height <= MAX_CHUNKED_ROW_HEIGHT_SUBPX)
                {
                    let delta = rows.update(&sorted);
                    if rows.non_default_count == 0 {
                        self.0 = RowAxisRepr::Fixed {
                            len,
                            height: rows.default_height,
                            total: rows.total,
                        };
                    }
                    return Ok(delta);
                }
                let previous = (0..rows.ends.len()).filter_map(|rank| {
                    let height = rows.height_at(rank)?;
                    (height != rows.default_height).then_some((rank as u64, height))
                });
                SparseRows::new(len, rows.default_height, previous, &sorted)?
            }
        };
        let delta = i128::from(next.total) - before;
        *self = Self::adaptive(next);
        Ok(delta)
    }
}

fn final_updates(sorted: &[(u64, u32)]) -> impl Iterator<Item = (u64, u32)> + '_ {
    sorted
        .chunk_by(|left, right| left.0 == right.0)
        .map(|group| group[group.len() - 1])
}

fn sorted_updates(
    len: u64,
    updates: &[(u64, u32)],
) -> Result<Cow<'_, [(u64, u32)]>, OverflowError> {
    for &(index, height) in updates {
        if index >= len {
            return Err(OverflowError::RowCountLimit);
        }
        validate_row_height(height)?;
    }
    if updates.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
        return Ok(Cow::Borrowed(updates));
    }
    let mut sorted = updates.to_vec();
    sorted.sort_by_key(|entry| entry.0);
    Ok(Cow::Owned(sorted))
}

fn validate_resident_len(len: u64) -> Result<usize, OverflowError> {
    if len > MAX_RESIDENT_ROWS as u64 {
        return Err(OverflowError::RowCountLimit);
    }
    Ok(len as usize)
}

fn validate_chunked_height(height: u32) -> Result<(), OverflowError> {
    validate_row_height(height)?;
    if height > MAX_CHUNKED_ROW_HEIGHT_SUBPX {
        Err(OverflowError::RowHeightLimit)
    } else {
        Ok(())
    }
}

fn validate_row_height(height: u32) -> Result<(), OverflowError> {
    if height == 0 {
        Err(OverflowError::RowHeightZero)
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

    pub(crate) fn active_heights_for(
        &self,
        source: SourceId,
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
        overrides.chain(measured)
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

    /// Zero-clone fallback height computation for transactional `clear_measurement`.
    pub(crate) fn preview_clear_measurement(&self, source: SourceId, target: MeasureTarget) -> u32 {
        self.override_height_for_source(source, target)
            .unwrap_or(self.default_height_subpx)
    }

    /// Zero-clone validation helper for transactional `set_override`.
    pub(crate) fn preview_set_override(height_subpx: u32) -> Result<u32, OverflowError> {
        validate_row_height(height_subpx)?;
        Ok(height_subpx)
    }

    /// Zero-clone fallback height computation for transactional `clear_override`.
    pub(crate) fn preview_clear_override(&self, source: SourceId, target: MeasureTarget) -> u32 {
        self.measured_height_for_source(source, target)
            .unwrap_or(self.default_height_subpx)
    }

    /// Zero-clone validation and effective-height preview for transactional `insert_measurement`.
    pub(crate) fn preview_measurement(
        &self,
        key: MeasurementKey,
        height_subpx: u32,
        reported: bool,
    ) -> Option<u32> {
        if validate_row_height(height_subpx).is_err() {
            return None;
        }
        let slot = self.measured.get(&key.target)?;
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
            .get(&key.target)
            .filter(|e| e.source.is_none_or(|s| s == key.source))
            .map_or(effective_measured, |e| e.height_subpx);
        Some(effective)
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

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::id::{GroupId, OccurrenceId, SummaryId};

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
                    i128::from(before) + delta,
                    i128::from(axis.total_extent().0)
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
        assert_eq!(
            huge.set_height(0, 2),
            Err(OverflowError::TotalExtentOverflow)
        );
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
    fn sparse_boundaries_and_default_minimum_are_half_open() {
        let axis = RowAxis::from_overrides(3, 10, &[(1, 3)]).unwrap();
        assert!(matches!(axis.0, RowAxisRepr::Sparse(_)));
        assert_linear_oracle(&axis, &[10, 3, 10]);
        for (offset, expected) in [
            (0, Some((0, SubPx(0)))),
            (10, Some((1, SubPx(0)))),
            (13, Some((2, SubPx(0)))),
            (23, None),
        ] {
            assert_eq!(axis.locate(SubPx(offset)), expected);
        }

        let all = RowAxis::from_overrides(3, 1, &[(2, 13), (1, 11), (0, 12)]).unwrap();
        assert_linear_oracle(&all, &[12, 11, 13]);
        let len = (1_u64 << 32) + 17;
        let sparse = RowAxis::from_overrides(len, 1, &[(len - 1, 2)]).unwrap();
        let RowAxisRepr::Sparse(rows) = sparse.0 else {
            panic!("expected sparse axis")
        };
        assert_eq!(rows.minimum.height, 1);
        assert_eq!(rows.minimum.count, len - 1);
    }

    #[test]
    fn sparse_uses_wide_extent_deltas_and_commits_only_after_validation() {
        let len = i64::MAX as u64 - 1;
        let mut axis = RowAxis::fixed(len, 1).unwrap();
        assert_eq!(axis.batch_set_heights(&[(len - 1, 9)]), Ok(8_i128));
        assert_eq!(axis.total_extent(), SubPx(len + 8));
        assert_eq!(axis.prefix(len - 1), Some(SubPx(len - 1)));
        assert_eq!(axis.locate(SubPx(len + 7)), Some((len - 1, SubPx(8))));
        assert_eq!(axis.set_height(len - 1, 1), Ok(-8_i128));
        assert_eq!(axis.total_extent(), SubPx(len));

        let len = u64::MAX / 3 + 1;
        let mut axis = RowAxis::from_overrides(len, 3, &[(0, 1), (len - 1, 1)]).unwrap();
        assert_eq!(axis.total_extent(), SubPx(u64::MAX - 1));
        assert_eq!(
            axis.set_height(0, 3),
            Err(OverflowError::TotalExtentOverflow)
        );
        assert_eq!(axis.height_at(0), Some(1));
        assert_eq!(axis.total_extent(), SubPx(u64::MAX - 1));
        assert_eq!(axis.locate(SubPx(u64::MAX - 2)), Some((len - 1, SubPx(0))));
    }

    #[test]
    fn promotion_checks_density_and_caps_and_demotion_waits_for_a_uniform_axis() {
        const DENSE: u64 = 4096;
        let len = DENSE * 32;
        let mut overrides: Vec<_> = (0..DENSE).map(|rank| (rank, 2)).collect();
        let low_density = RowAxis::from_overrides(len + 1, 1, &overrides).unwrap();
        assert!(matches!(low_density.0, RowAxisRepr::Sparse(_)));
        let mut axis = RowAxis::from_overrides(len, 1, &overrides[..overrides.len() - 1]).unwrap();
        assert!(matches!(axis.0, RowAxisRepr::Sparse(_)));
        let tall = MAX_CHUNKED_ROW_HEIGHT_SUBPX + 1;
        assert_eq!(axis.set_height(DENSE - 1, tall), Ok(i128::from(tall - 1)));
        assert!(matches!(axis.0, RowAxisRepr::Sparse(_)));
        assert_eq!(axis.height_at(DENSE - 1), Some(tall));
        assert_eq!(axis.set_height(DENSE - 1, 2), Ok(2 - i128::from(tall)));
        assert!(matches!(axis.0, RowAxisRepr::Chunked256(_)));
        axis.set_height(0, tall).unwrap();
        assert!(matches!(axis.0, RowAxisRepr::Sparse(_)));
        assert_eq!(axis.height_at(0), Some(tall));
        axis.batch_set_heights(&[(0, tall), (0, 2)]).unwrap();
        assert!(matches!(axis.0, RowAxisRepr::Chunked256(_)));
        assert_eq!(axis.prefix(DENSE), Some(SubPx(DENSE * 2)));

        for (_, height) in &mut overrides {
            *height = 1;
        }
        axis.batch_set_heights(&overrides[1..]).unwrap();
        assert!(matches!(axis.0, RowAxisRepr::Chunked256(_)));
        assert_eq!(axis.set_height(0, 1), Ok(-1));
        assert_eq!(axis.logical_index_bytes(), 0);
        assert_eq!(axis.total_extent(), SubPx(len));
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

    fn measurement_key(target: MeasureTarget) -> MeasurementKey {
        MeasurementKey {
            source: crate::id::SourceId(1),
            target,
            content_rev: 1,
            width_sig: 2,
            indent_level: 3,
            font_rev: 4,
            wrap_mode: 5,
            scale_rev: 6,
            request_gen: 1,
        }
    }

    #[test]
    fn measurements_respect_precedence_and_reject_old_keys() {
        let mut store = RowMeasurementStore::new(64).unwrap();
        let key = measurement_key(MeasureTarget::Data(OccurrenceId(9)));
        assert_eq!(store.height_for(key), 64);
        // P1-17: Unregistered key must be rejected before set_current_key!
        assert!(!store.insert_measurement(key, 100, false));
        assert!(store.set_current_key(key));
        assert!(!store.has_resolved_heights());
        assert!(store.insert_measurement(key, 100, false));
        assert!(store.has_resolved_heights());
        assert_eq!(store.height_for(key), 100);
        assert!(!store.insert_measurement(key, 0, true));
        assert_eq!(store.height_for(key), 100);
        assert!(store.insert_measurement(key, 90, true));
        assert!(store.insert_measurement(key, 110, false));
        assert_eq!(store.height_for(key), 90);
        store.set_override(key.target, 70).unwrap();
        let resized = MeasurementKey {
            width_sig: 1,
            request_gen: 2,
            ..key
        };
        assert!(store.set_current_key(resized));
        assert!(!store.insert_measurement(key, 95, true));
        assert_eq!(store.height_for(resized), 70);
        assert_eq!(store.clear_override(key.target), Some(70));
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

    #[test]
    fn measurement_cap_keeps_targets_disjoint_and_preserves_overrides() {
        let mut store = RowMeasurementStore::new(64).unwrap();
        let data = measurement_key(MeasureTarget::Data(OccurrenceId(0)));
        let group = measurement_key(MeasureTarget::Group(GroupId(0)));
        let summary = measurement_key(MeasureTarget::Summary(SummaryId(0)));
        store.set_max_measured_entries(Some(2));
        assert!(store.set_current_key(data));
        assert!(store.set_current_key(group));
        assert!(!store.set_current_key(summary));
        assert!(store.insert_measurement(data, 90, true));
        assert!(store.insert_measurement(group, u32::MAX, true));
        assert_eq!(store.height_for(data), 90);
        assert_eq!(store.height_for(group), u32::MAX);
        store.set_override(summary.target, 70).unwrap();
        assert_eq!(store.height_for(summary), 70);
        store.set_max_measured_entries(Some(1));
        assert_eq!(store.height_for(group), 64);
        assert!(!store.insert_measurement(group, 50, true));
        assert!(store.set_current_key(MeasurementKey {
            request_gen: 2,
            ..data
        }));
        assert!(!store.insert_measurement(data, 90, true));
        store.set_max_measured_entries(Some(0));
        assert!(!store.set_current_key(summary));
        store.set_max_measured_entries(None);
        assert!(store.set_current_key(summary));
        assert!(store.insert_measurement(summary, 100, true));
        assert_eq!(store.height_for(summary), 70);
        assert_eq!(store.clear_override(summary.target), Some(70));
        assert_eq!(store.height_for(summary), 100);
        assert!(!DisplayKey::from(summary.target).is_writable());
    }
}
