//! Ergonomic in-memory [`DataSource`] and [`TreeTopologySource`] adapters.
//!
//! - [`SliceSource`]: zero-copy read-only lease over any `&[T]` slice (with optional indexed primary-key lookup).
//! - [`OwnedTableSource`]: mutable anti-ABA table with per-row [`RecordVersion`], checked ID/revision bounds,
//!   and atomic or honest `PartialCommit` OCC [`apply_patches`](OwnedTableSource::apply_patches).
//! - [`OwnedTreeSource`]: mutable hierarchical / multi-occurrence DAG source with referential integrity
//!   and a single collision-free monotonic revision counter.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;
use core::mem::size_of;

use gridloom_core::{
    CellPatch, CellValue, Count, DataSource, FieldId, GridError, OccurrenceId, OwnedValue, Read,
    RecordVersion, RowId, SourceCapabilities, SourceId, SubtreeCoverage, TreeNodeMeta,
    TreeTopologySource, VersionScope, WriteOutcome,
};

/// The first repeated key encountered while indexing a slice, with zero-based positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DuplicateRowIdError {
    pub row_id: RowId,
    pub first_index: usize,
    pub duplicate_index: usize,
}
impl fmt::Display for DuplicateRowIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "duplicate row ID {} at indices {} and {}",
            self.row_id.0, self.first_index, self.duplicate_index
        )
    }
}
impl core::error::Error for DuplicateRowIdError {}

/// Zero-copy **read-only** lease over an existing slice `&[T]`.
///
/// Row identity defaults to 1-based ordinal `RowId(index as u64 + 1)`. Because slices have no
/// per-record optimistic concurrency versions, `SliceSource` advertises
/// `revisioned_write = false` and `atomic_batch_write = false`.
///
/// For custom stable primary keys over large slices, use [`SliceSource::with_row_id_indexed`]
/// so lookups remain `O(log N)` instead of scanning linearly.
pub struct SliceSource<'a, T, F, K = fn(&T, usize) -> RowId> {
    source_id: SourceId,
    revision: u64,
    order_revision: Option<u64>,
    rows: &'a [T],
    cell_fn: F,
    key_fn: K,
    key_index: Option<BTreeMap<RowId, usize>>,
}

impl<T, F, K> fmt::Debug for SliceSource<'_, T, F, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SliceSource")
            .field("source_id", &self.source_id)
            .field("revision", &self.revision)
            .field("len", &self.rows.len())
            .field("indexed", &self.key_index.is_some())
            .finish_non_exhaustive()
    }
}

fn default_slice_row_id<T>(_: &T, index: usize) -> RowId {
    RowId(index as u64 + 1)
}

impl<'a, T, F> SliceSource<'a, T, F, fn(&T, usize) -> RowId>
where
    F: for<'r> Fn(&'r T, FieldId) -> CellValue<'r>,
{
    /// Creates a zero-copy read-only lease over `rows`.
    pub fn new(source_id: SourceId, revision: u64, rows: &'a [T], cell_fn: F) -> Self {
        Self {
            source_id,
            revision,
            order_revision: None,
            rows,
            cell_fn,
            key_fn: default_slice_row_id::<T>,
            key_index: None,
        }
    }
}

impl<'a, T, F, K> SliceSource<'a, T, F, K>
where
    F: for<'r> Fn(&'r T, FieldId) -> CellValue<'r>,
    K: Fn(&T, usize) -> RowId,
{
    /// Declares an explicit structural order revision when the host tracks row insertions,
    /// removals, and reorders independently from cell-value revisions.
    #[must_use]
    pub const fn with_order_revision(mut self, order_revision: u64) -> Self {
        self.order_revision = Some(order_revision);
        self
    }

    /// Replaces the row-ID extractor with a stable primary-key function (linear fallback on non-ordinal IDs).
    pub fn with_row_id<K2>(self, key_fn: K2) -> SliceSource<'a, T, F, K2>
    where
        K2: Fn(&T, usize) -> RowId,
    {
        SliceSource {
            source_id: self.source_id,
            revision: self.revision,
            order_revision: self.order_revision,
            rows: self.rows,
            cell_fn: self.cell_fn,
            key_fn,
            key_index: None,
        }
    }

    /// Replaces the row-ID extractor and pre-builds an `O(log N)` reverse index so sorting and
    /// point lookups never degrade to `O(N^2 log N)` on arbitrary business keys.
    pub fn with_row_id_indexed<K2>(self, key_fn: K2) -> SliceSource<'a, T, F, K2>
    where
        K2: Fn(&T, usize) -> RowId,
    {
        let mut index = BTreeMap::new();
        for (idx, item) in self.rows.iter().enumerate() {
            index.insert(key_fn(item, idx), idx);
        }
        SliceSource {
            source_id: self.source_id,
            revision: self.revision,
            order_revision: self.order_revision,
            rows: self.rows,
            cell_fn: self.cell_fn,
            key_fn,
            key_index: Some(index),
        }
    }

    /// Builds a reverse index, rejecting the first duplicate key.
    pub fn try_with_row_id_indexed<K2>(
        self,
        key_fn: K2,
    ) -> Result<SliceSource<'a, T, F, K2>, DuplicateRowIdError>
    where
        K2: Fn(&T, usize) -> RowId,
    {
        let mut index = BTreeMap::new();
        for (duplicate_index, item) in self.rows.iter().enumerate() {
            let row_id = key_fn(item, duplicate_index);
            if let Some(first_index) = index.insert(row_id, duplicate_index) {
                return Err(DuplicateRowIdError {
                    row_id,
                    first_index,
                    duplicate_index,
                });
            }
        }
        let mut source = self.with_row_id(key_fn);
        source.key_index = Some(index);
        Ok(source)
    }

    fn find_row_index(&self, row: RowId) -> Option<usize> {
        if let Some(index) = &self.key_index {
            return index.get(&row).copied();
        }
        if let Some(idx) = row.0.checked_sub(1).and_then(|i| usize::try_from(i).ok())
            && let Some(item) = self.rows.get(idx)
            && (self.key_fn)(item, idx) == row
        {
            return Some(idx);
        }
        self.rows
            .iter()
            .enumerate()
            .find_map(|(idx, item)| ((self.key_fn)(item, idx) == row).then_some(idx))
    }
}

impl<T, F, K> DataSource for SliceSource<'_, T, F, K>
where
    F: for<'r> Fn(&'r T, FieldId) -> CellValue<'r>,
    K: Fn(&T, usize) -> RowId,
{
    fn source_id(&self) -> SourceId {
        self.source_id
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn capabilities(&self) -> SourceCapabilities {
        // Honest read-only slice capabilities: no per-row OCC writes (P1-08).
        SourceCapabilities {
            atomic_batch_write: false,
            revisioned_write: false,
            ..SourceCapabilities::local_complete()
        }
    }

    fn count(&self) -> Count {
        Count::Exact(self.rows.len() as u64)
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        let Some(idx) = usize::try_from(ordinal).ok() else {
            return Read::Missing;
        };
        self.rows
            .get(idx)
            .map_or(Read::Missing, |item| Read::Value((self.key_fn)(item, idx)))
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if self.find_row_index(row).is_some() {
            Read::Value(RecordVersion(self.revision))
        } else {
            Read::Missing
        }
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.find_row_index(row).map_or(Read::Missing, |idx| {
            Read::Value((self.cell_fn)(&self.rows[idx], field))
        })
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.find_row_index(row).map(|idx| idx as u64)
    }

    fn order_revision(&self) -> Option<u64> {
        self.order_revision
    }
}

#[derive(Clone, Debug)]
struct OwnedRow {
    id: RowId,
    version: RecordVersion,
    cells: Vec<OwnedValue>,
}

/// Mutable in-memory flat table with strictly monotonic anti-ABA [`RowId`]s,
/// per-row [`RecordVersion`]s, and OCC [`apply_patches`](Self::apply_patches).
#[derive(Clone, Debug)]
pub struct OwnedTableSource {
    source_id: SourceId,
    revision: u64,
    order_rev: u64,
    field_count: usize,
    next_row_id: u64,
    rows: Vec<OwnedRow>,
}

impl OwnedTableSource {
    /// Creates an empty table with `field_count` dense fields (`FieldId(0..field_count)`),
    /// rejecting counts that exceed `FieldId` (`u32`) or addressable slice bounds.
    pub fn try_new(source_id: SourceId, field_count: usize) -> Result<Self, GridError> {
        if u32::try_from(field_count).is_err()
            || field_count > (isize::MAX as usize) / size_of::<OwnedValue>()
        {
            return Err(GridError::InvalidInput);
        }
        Ok(Self {
            source_id,
            revision: 1,
            order_rev: 1,
            field_count,
            next_row_id: 1,
            rows: Vec::new(),
        })
    }

    fn find_row_index(&self, row_id: RowId) -> Option<usize> {
        if let Some(guess) = row_id
            .0
            .checked_sub(1)
            .and_then(|v| usize::try_from(v).ok())
            && self.rows.get(guess).is_some_and(|r| r.id == row_id)
        {
            return Some(guess);
        }
        self.rows.binary_search_by_key(&row_id, |r| r.id).ok()
    }

    /// Creates an empty table with `field_count` dense fields (`FieldId(0..field_count)`).
    ///
    /// # Panics
    ///
    /// Panics if `field_count` exceeds addressable `FieldId` limits; prefer [`Self::try_new`]
    /// for untrusted dimensions.
    pub fn new(source_id: SourceId, field_count: usize) -> Self {
        Self::try_new(source_id, field_count).expect("valid field_count")
    }

    /// Inserts a row with checked ID/revision exhaustion and allocation guards.
    pub fn try_insert_row(&mut self, mut cells: Vec<OwnedValue>) -> Result<RowId, GridError> {
        let next_id = self
            .next_row_id
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;
        let next_rev = self.revision.checked_add(1).ok_or(GridError::IdExhausted)?;
        let next_order_rev = self
            .order_rev
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;
        if cells.len() < self.field_count {
            cells
                .try_reserve_exact(self.field_count - cells.len())
                .map_err(|_| GridError::InvalidInput)?;
        }
        cells.resize(self.field_count, OwnedValue::Null);
        let id = RowId(self.next_row_id);
        self.next_row_id = next_id;
        self.rows.push(OwnedRow {
            id,
            version: RecordVersion(1),
            cells,
        });
        self.revision = next_rev;
        self.order_rev = next_order_rev;
        Ok(id)
    }

    /// Inserts a row and returns its unique, never-recycled [`RowId`].
    pub fn insert_row(&mut self, cells: Vec<OwnedValue>) -> RowId {
        self.try_insert_row(cells)
            .expect("RowId/revision space or allocation available")
    }

    /// Removes a row by [`RowId`]. Its ID will never be recycled (anti-ABA guarantee).
    pub fn remove_row(&mut self, row_id: RowId) -> bool {
        let (Some(next_rev), Some(next_order_rev)) =
            (self.revision.checked_add(1), self.order_rev.checked_add(1))
        else {
            return false;
        };
        let Some(idx) = self.find_row_index(row_id) else {
            return false;
        };
        self.rows.remove(idx);
        self.revision = next_rev;
        self.order_rev = next_order_rev;
        true
    }

    /// Directly updates one cell (simulating an external/concurrent mutation) and bumps its [`RecordVersion`].
    pub fn set_cell_unchecked(
        &mut self,
        row_id: RowId,
        field: FieldId,
        value: OwnedValue,
    ) -> Option<RecordVersion> {
        let idx = self.find_row_index(row_id)?;
        let field_idx = field.0 as usize;
        if field_idx >= self.field_count {
            return None;
        }
        let next_ver = self.rows[idx].version.0.checked_add(1)?;
        let next_rev = self.revision.checked_add(1)?;
        let row = &mut self.rows[idx];
        row.cells[field_idx] = value;
        row.version = RecordVersion(next_ver);
        self.revision = next_rev;
        Some(row.version)
    }

    /// Returns the current [`RecordVersion`] of `row_id`, if resident.
    pub fn row_version(&self, row_id: RowId) -> Option<RecordVersion> {
        self.find_row_index(row_id)
            .map(|idx| self.rows[idx].version)
    }

    fn validate_patch_against_version(
        &self,
        patch: &CellPatch,
        pre_batch_version: Option<RecordVersion>,
    ) -> Result<usize, (Option<RecordVersion>,)> {
        if patch.target.source != self.source_id {
            return Err((None,));
        }
        let Some(idx) = self.find_row_index(patch.target.row) else {
            return Err((None,));
        };
        let baseline = pre_batch_version.unwrap_or(self.rows[idx].version);
        if (patch.target.field.0 as usize) >= self.field_count {
            return Err((Some(baseline),));
        }
        if baseline != patch.target.expected_version {
            return Err((Some(baseline),));
        }
        Ok(idx)
    }

    /// Applies OCC-guarded [`CellPatch`]es.
    ///
    /// - Every patch (in both atomic and non-atomic modes) validates against the row's
    ///   pre-batch [`RecordVersion`].
    /// - When `atomic` is `true`, all patches and version increments are checked upfront
    ///   before mutating any cell.
    /// - When `atomic` is `false` and a failure occurs after a non-empty prefix committed,
    ///   `self.revision` is still bumped and [`WriteOutcome::PartialCommit`] reports both
    ///   the committed prefix and the failing target.
    pub fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        if patches.is_empty() {
            return WriteOutcome::Committed {
                new_versions: Vec::new(),
            };
        }
        let Some(next_table_rev) = self.revision.checked_add(1) else {
            return WriteOutcome::CancelledByBackend;
        };

        if atomic {
            for patch in patches {
                match self.validate_patch_against_version(patch, None) {
                    Ok(idx) => {
                        if self.rows[idx].version.0.checked_add(1).is_none() {
                            return WriteOutcome::CancelledByBackend;
                        }
                    }
                    Err((actual_version,)) => {
                        return WriteOutcome::Conflict {
                            target: patch.target,
                            actual_version,
                        };
                    }
                }
            }
        }

        // Track pre-batch baseline version AND post-batch bumped version per touched row!
        let mut row_versions: BTreeMap<RowId, (RecordVersion, RecordVersion)> = BTreeMap::new();
        let mut committed = Vec::with_capacity(patches.len());

        for patch in patches {
            let pre_baseline = row_versions.get(&patch.target.row).map(|&(pre, _)| pre);
            let idx = match self.validate_patch_against_version(patch, pre_baseline) {
                Ok(idx) => idx,
                Err((actual_version,)) => {
                    if committed.is_empty() {
                        return WriteOutcome::Conflict {
                            target: patch.target,
                            actual_version,
                        };
                    }
                    self.revision = next_table_rev;
                    return WriteOutcome::PartialCommit {
                        committed,
                        failed_target: patch.target,
                        actual_version,
                    };
                }
            };

            let new_ver = if let Some(&(_, post)) = row_versions.get(&patch.target.row) {
                post
            } else {
                let pre = self.rows[idx].version;
                let Some(bumped) = pre.0.checked_add(1) else {
                    if !committed.is_empty() {
                        self.revision = next_table_rev;
                    }
                    return WriteOutcome::CancelledByBackend;
                };
                let post = RecordVersion(bumped);
                self.rows[idx].version = post;
                row_versions.insert(patch.target.row, (pre, post));
                post
            };

            self.rows[idx].cells[patch.target.field.0 as usize] = patch.after.clone();
            committed.push((patch.target.row, patch.target.field, new_ver));
        }

        self.revision = next_table_rev;
        WriteOutcome::Committed {
            new_versions: committed,
        }
    }
}

impl DataSource for OwnedTableSource {
    fn source_id(&self) -> SourceId {
        self.source_id
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }

    fn count(&self) -> Count {
        Count::Exact(self.rows.len() as u64)
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        let Some(idx) = usize::try_from(ordinal).ok() else {
            return Read::Missing;
        };
        self.rows
            .get(idx)
            .map_or(Read::Missing, |r| Read::Value(r.id))
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.find_row_index(row)
            .map_or(Read::Missing, |idx| Read::Value(self.rows[idx].version))
    }

    fn version_scope(&self) -> Option<VersionScope> {
        Some(VersionScope::Row)
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        let Some(idx) = self.find_row_index(row) else {
            return Read::Missing;
        };
        self.rows[idx]
            .cells
            .get(field.0 as usize)
            .map_or(Read::Missing, |v| Read::Value(v.as_cell_value()))
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.find_row_index(row).map(|idx| idx as u64)
    }

    fn order_revision(&self) -> Option<u64> {
        Some(self.order_rev)
    }

    fn membership_revision(&self) -> Option<u64> {
        Some(self.order_rev)
    }
}

/// Mutable in-memory hierarchical / multi-occurrence DAG `TreeGrid` source.
///
/// Enforces referential integrity (occurrences always reference existing entities and
/// existing parent occurrences) and exposes a single collision-free monotonic revision
/// alongside independent `topology_revision`.
#[derive(Clone, Debug)]
pub struct OwnedTreeSource {
    entities: OwnedTableSource,
    combined_rev: u64,
    topology_rev: u64,
    next_occurrence_id: u64,
    nodes: Vec<TreeNodeMeta>,
    occ_index: BTreeMap<OccurrenceId, usize>,
    roots: Vec<usize>,
    children: BTreeMap<OccurrenceId, Vec<usize>>,
}

impl OwnedTreeSource {
    /// Creates an empty hierarchical / DAG tree source with `field_count` fields per entity.
    pub fn try_new(source_id: SourceId, field_count: usize) -> Result<Self, GridError> {
        Ok(Self {
            entities: OwnedTableSource::try_new(source_id, field_count)?,
            combined_rev: 1,
            topology_rev: 1,
            next_occurrence_id: 1,
            nodes: Vec::new(),
            occ_index: BTreeMap::new(),
            roots: Vec::new(),
            children: BTreeMap::new(),
        })
    }

    /// Creates an empty hierarchical / DAG tree source with `field_count` fields per entity.
    pub fn new(source_id: SourceId, field_count: usize) -> Self {
        Self::try_new(source_id, field_count).expect("valid field_count")
    }

    /// Inserts a new entity record and returns its stable anti-ABA [`RowId`].
    pub fn insert_entity(&mut self, cells: Vec<OwnedValue>) -> RowId {
        let next_combined = self
            .combined_rev
            .checked_add(1)
            .expect("revision space exhausted");
        let id = self.entities.insert_row(cells);
        self.combined_rev = next_combined;
        id
    }

    /// Removes an entity ONLY if no tree occurrence currently references it.
    pub fn try_remove_entity(&mut self, row: RowId) -> Result<bool, GridError> {
        if self.nodes.iter().any(|n| n.row == row) {
            return Err(GridError::InvalidInput);
        }
        let next_combined = self
            .combined_rev
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;
        let removed = self.entities.remove_row(row);
        if removed {
            self.combined_rev = next_combined;
        }
        Ok(removed)
    }

    /// Directly updates an entity cell (simulating an external mutation) and bumps revisions.
    pub fn set_entity_cell_unchecked(
        &mut self,
        row: RowId,
        field: FieldId,
        value: OwnedValue,
    ) -> Option<RecordVersion> {
        let next_combined = self.combined_rev.checked_add(1)?;
        let ver = self.entities.set_cell_unchecked(row, field, value)?;
        self.combined_rev = next_combined;
        Some(ver)
    }

    /// Attaches an existing entity [`RowId`] under an existing `parent` (or as a root),
    /// rejecting dangling entity or parent references before allocating an [`OccurrenceId`].
    pub fn try_attach_occurrence(
        &mut self,
        row: RowId,
        parent: Option<OccurrenceId>,
        sibling_rank: u32,
    ) -> Result<OccurrenceId, GridError> {
        if self.entities.row_version(row).is_none() {
            return Err(GridError::InvalidInput);
        }
        if let Some(parent_occ) = parent
            && !self.occ_index.contains_key(&parent_occ)
        {
            return Err(GridError::InvalidInput);
        }
        let next_occ = self
            .next_occurrence_id
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;
        let next_topo = self
            .topology_rev
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;
        let next_combined = self
            .combined_rev
            .checked_add(1)
            .ok_or(GridError::IdExhausted)?;

        let occ = OccurrenceId(self.next_occurrence_id);
        self.next_occurrence_id = next_occ;
        let idx = self.nodes.len();
        self.nodes.push(TreeNodeMeta {
            occurrence: occ,
            row,
            parent,
            sibling_rank,
            has_children: false,
            child_coverage: SubtreeCoverage::Complete,
        });
        self.occ_index.insert(occ, idx);
        if let Some(parent_occ) = parent {
            let parent_idx = self.occ_index[&parent_occ];
            self.nodes[parent_idx].has_children = true;
            self.children.entry(parent_occ).or_default().push(idx);
        } else {
            self.roots.push(idx);
        }
        self.topology_rev = next_topo;
        self.combined_rev = next_combined;
        Ok(occ)
    }

    /// Attaches an existing entity [`RowId`] into the tree under an existing `parent`.
    ///
    /// # Panics
    ///
    /// Panics if `row` or `parent` does not exist; prefer [`Self::try_attach_occurrence`]
    /// for fallible callers.
    pub fn attach_occurrence(
        &mut self,
        row: RowId,
        parent: Option<OccurrenceId>,
        sibling_rank: u32,
    ) -> OccurrenceId {
        self.try_attach_occurrence(row, parent, sibling_rank)
            .expect("valid entity and parent occurrence")
    }

    /// Marks an occurrence's `child_coverage` (e.g. [`SubtreeCoverage::Unknown`] for lazy branches).
    pub fn set_child_coverage(
        &mut self,
        occ: OccurrenceId,
        coverage: SubtreeCoverage,
        has_children: bool,
    ) {
        if let Some(&idx) = self.occ_index.get(&occ)
            && let (Some(next_topo), Some(next_combined)) = (
                self.topology_rev.checked_add(1),
                self.combined_rev.checked_add(1),
            )
        {
            self.nodes[idx].child_coverage = coverage;
            self.nodes[idx].has_children = has_children;
            self.topology_rev = next_topo;
            self.combined_rev = next_combined;
        }
    }

    /// Applies OCC-guarded [`CellPatch`]es against the backing entities and advances revision
    /// only when a non-empty write actually mutated state.
    pub fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        if patches.is_empty() {
            return WriteOutcome::Committed {
                new_versions: Vec::new(),
            };
        }
        let Some(next_combined) = self.combined_rev.checked_add(1) else {
            return WriteOutcome::CancelledByBackend;
        };
        let outcome = self.entities.apply_patches(patches, atomic);
        if matches!(
            outcome,
            WriteOutcome::Committed { .. } | WriteOutcome::PartialCommit { .. }
        ) {
            self.combined_rev = next_combined;
        }
        outcome
    }

    /// Borrows the underlying entity table (read-only to preserve referential integrity).
    pub fn entities(&self) -> &OwnedTableSource {
        &self.entities
    }
}

impl TreeTopologySource for OwnedTreeSource {
    fn is_complete(&self) -> bool {
        self.nodes
            .iter()
            .all(|node| node.child_coverage == SubtreeCoverage::Complete)
    }

    fn topology_revision(&self) -> u64 {
        self.topology_rev
    }

    fn occurrence_count(&self) -> Count {
        Count::Exact(self.nodes.len() as u64)
    }

    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta> {
        self.nodes
            .get(slot as usize)
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn root_count(&self) -> Count {
        Count::Exact(self.roots.len() as u64)
    }

    fn root_at(&self, index: u64) -> Read<TreeNodeMeta> {
        let Ok(index) = usize::try_from(index) else {
            return Read::Missing;
        };
        self.roots
            .get(index)
            .and_then(|&slot| self.nodes.get(slot))
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn child_count(&self, parent: OccurrenceId) -> Count {
        let len = self.children.get(&parent).map_or(0, Vec::len);
        Count::Exact(len as u64)
    }

    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta> {
        let Ok(index) = usize::try_from(index) else {
            return Read::Missing;
        };
        self.children
            .get(&parent)
            .and_then(|list| list.get(index))
            .and_then(|&slot| self.nodes.get(slot))
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta> {
        self.occ_index
            .get(&occurrence)
            .and_then(|&slot| self.nodes.get(slot))
            .copied()
            .map_or(Read::Missing, Read::Value)
    }
}

impl DataSource for OwnedTreeSource {
    fn source_id(&self) -> SourceId {
        self.entities.source_id()
    }

    fn revision(&self) -> u64 {
        self.combined_rev
    }

    fn capabilities(&self) -> SourceCapabilities {
        self.entities.capabilities()
    }

    fn count(&self) -> Count {
        self.entities.count()
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        self.entities.row_at(ordinal)
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        self.entities.record_version(row)
    }

    fn version_scope(&self) -> Option<VersionScope> {
        Some(VersionScope::Row)
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.entities.cell(row, field)
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.entities.locate_row(row)
    }

    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        Some(self)
    }
}
