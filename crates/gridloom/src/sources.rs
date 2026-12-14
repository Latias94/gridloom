//! Ergonomic in-memory [`DataSource`] and [`TreeTopologySource`] adapters.
//!
//! - [`SliceSource`]: zero-copy read lease over any `&[T]` slice.
//! - [`OwnedTableSource`]: mutable anti-ABA table with per-row [`RecordVersion`] and atomic OCC [`apply_patches`](OwnedTableSource::apply_patches).
//! - [`OwnedTreeSource`]: mutable hierarchical / multi-occurrence DAG source separating entity rows from tree occurrences.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::fmt;

use gridloom_core::{
    CellPatch, CellValue, Count, DataSource, FieldId, OccurrenceId, OwnedValue, Read,
    RecordVersion, RowId, SourceCapabilities, SourceId, SubtreeCoverage, TreeNodeMeta,
    TreeTopologySource, WriteOutcome,
};

/// Zero-copy read lease over an existing slice `&[T]`.
///
/// Row identity defaults to `RowId(index as u64 + 1)`. For datasets with stable primary keys,
/// use [`SliceSource::with_row_id`].
pub struct SliceSource<'a, T, F, K = fn(&T, usize) -> RowId> {
    source_id: SourceId,
    revision: u64,
    rows: &'a [T],
    cell_fn: F,
    key_fn: K,
}

impl<T, F, K> fmt::Debug for SliceSource<'_, T, F, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SliceSource")
            .field("source_id", &self.source_id)
            .field("revision", &self.revision)
            .field("len", &self.rows.len())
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
    /// Creates a zero-copy read lease over `rows`.
    pub fn new(source_id: SourceId, revision: u64, rows: &'a [T], cell_fn: F) -> Self {
        Self {
            source_id,
            revision,
            rows,
            cell_fn,
            key_fn: default_slice_row_id::<T>,
        }
    }
}

impl<'a, T, F, K> SliceSource<'a, T, F, K>
where
    F: for<'r> Fn(&'r T, FieldId) -> CellValue<'r>,
    K: Fn(&T, usize) -> RowId,
{
    /// Replaces the row-ID extractor with a stable primary-key function.
    pub fn with_row_id<K2>(self, key_fn: K2) -> SliceSource<'a, T, F, K2>
    where
        K2: Fn(&T, usize) -> RowId,
    {
        SliceSource {
            source_id: self.source_id,
            revision: self.revision,
            rows: self.rows,
            cell_fn: self.cell_fn,
            key_fn,
        }
    }

    fn find_row(&self, row: RowId) -> Option<&'a T> {
        // Fast path for default 1-based ordinal RowIds; falls back to scan if key_fn differs.
        if let Some(idx) = row.0.checked_sub(1).and_then(|i| usize::try_from(i).ok())
            && let Some(item) = self.rows.get(idx)
            && (self.key_fn)(item, idx) == row
        {
            return Some(item);
        }
        self.rows
            .iter()
            .enumerate()
            .find_map(|(idx, item)| ((self.key_fn)(item, idx) == row).then_some(item))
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
            .map_or(Read::Missing, |item| Read::Value((self.key_fn)(item, idx)))
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if self.find_row(row).is_some() {
            Read::Value(RecordVersion(self.revision))
        } else {
            Read::Missing
        }
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        self.find_row(row).map_or(Read::Missing, |item| {
            Read::Value((self.cell_fn)(item, field))
        })
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        if let Some(idx) = row.0.checked_sub(1).and_then(|i| usize::try_from(i).ok())
            && let Some(item) = self.rows.get(idx)
            && (self.key_fn)(item, idx) == row
        {
            return Some(idx as u64);
        }
        self.rows
            .iter()
            .enumerate()
            .find_map(|(idx, item)| ((self.key_fn)(item, idx) == row).then_some(idx as u64))
    }
}

#[derive(Clone, Debug)]
struct OwnedRow {
    id: RowId,
    version: RecordVersion,
    cells: Vec<OwnedValue>,
}

/// Mutable in-memory flat table with strictly monotonic anti-ABA [`RowId`]s,
/// per-row [`RecordVersion`]s, and atomic OCC [`apply_patches`](Self::apply_patches).
#[derive(Clone, Debug)]
pub struct OwnedTableSource {
    source_id: SourceId,
    revision: u64,
    field_count: usize,
    next_row_id: u64,
    rows: Vec<OwnedRow>,
    row_index: BTreeMap<RowId, usize>,
}

impl OwnedTableSource {
    /// Creates an empty table with `field_count` dense fields (`FieldId(0..field_count)`).
    pub fn new(source_id: SourceId, field_count: usize) -> Self {
        Self {
            source_id,
            revision: 1,
            field_count,
            next_row_id: 1,
            rows: Vec::new(),
            row_index: BTreeMap::new(),
        }
    }

    /// Inserts a row and returns its unique, never-recycled [`RowId`].
    pub fn insert_row(&mut self, mut cells: Vec<OwnedValue>) -> RowId {
        cells.resize(self.field_count, OwnedValue::Null);
        let id = RowId(self.next_row_id);
        self.next_row_id = self
            .next_row_id
            .checked_add(1)
            .expect("RowId space exhausted");
        let idx = self.rows.len();
        self.rows.push(OwnedRow {
            id,
            version: RecordVersion(1),
            cells,
        });
        self.row_index.insert(id, idx);
        self.revision = self.revision.saturating_add(1);
        id
    }

    /// Removes a row by [`RowId`]. Its ID will never be recycled (anti-ABA guarantee).
    pub fn remove_row(&mut self, row_id: RowId) -> bool {
        let Some(idx) = self.row_index.remove(&row_id) else {
            return false;
        };
        self.rows.remove(idx);
        for (i, row) in self.rows.iter().enumerate().skip(idx) {
            self.row_index.insert(row.id, i);
        }
        self.revision = self.revision.saturating_add(1);
        true
    }

    /// Directly updates one cell (simulating an external/concurrent mutation) and bumps its [`RecordVersion`].
    pub fn set_cell_unchecked(
        &mut self,
        row_id: RowId,
        field: FieldId,
        value: OwnedValue,
    ) -> Option<RecordVersion> {
        let &idx = self.row_index.get(&row_id)?;
        let field_idx = field.0 as usize;
        if field_idx >= self.field_count {
            return None;
        }
        let row = &mut self.rows[idx];
        row.cells[field_idx] = value;
        row.version = RecordVersion(row.version.0.saturating_add(1));
        self.revision = self.revision.saturating_add(1);
        Some(row.version)
    }

    /// Returns the current [`RecordVersion`] of `row_id`, if resident.
    pub fn row_version(&self, row_id: RowId) -> Option<RecordVersion> {
        self.row_index
            .get(&row_id)
            .map(|&idx| self.rows[idx].version)
    }

    /// Applies OCC-guarded [`CellPatch`]es.
    ///
    /// When `atomic` is `true`, all patches are validated against `(SourceId, RowId, FieldId, RecordVersion)`
    /// before any cell is mutated; any mismatch returns [`WriteOutcome::Conflict`] with zero mutation.
    pub fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        if patches.is_empty() {
            return WriteOutcome::Committed {
                new_versions: Vec::new(),
            };
        }
        if atomic {
            for patch in patches {
                if patch.target.source != self.source_id {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: None,
                    };
                }
                let Some(&idx) = self.row_index.get(&patch.target.row) else {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: None,
                    };
                };
                if (patch.target.field.0 as usize) >= self.field_count {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: Some(self.rows[idx].version),
                    };
                }
                let actual = self.rows[idx].version;
                if actual != patch.target.expected_version {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: Some(actual),
                    };
                }
            }
        }

        let mut bumped_rows: BTreeMap<RowId, RecordVersion> = BTreeMap::new();
        let mut new_versions = Vec::with_capacity(patches.len());
        for patch in patches {
            if !atomic {
                if patch.target.source != self.source_id {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: None,
                    };
                }
                let Some(&idx) = self.row_index.get(&patch.target.row) else {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: None,
                    };
                };
                if (patch.target.field.0 as usize) >= self.field_count {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: Some(self.rows[idx].version),
                    };
                }
                let expected_now = bumped_rows
                    .get(&patch.target.row)
                    .copied()
                    .unwrap_or(self.rows[idx].version);
                if !bumped_rows.contains_key(&patch.target.row)
                    && expected_now != patch.target.expected_version
                {
                    return WriteOutcome::Conflict {
                        target: patch.target,
                        actual_version: Some(expected_now),
                    };
                }
            }
            let idx = self.row_index[&patch.target.row];
            let row = &mut self.rows[idx];
            row.cells[patch.target.field.0 as usize] = patch.after.clone();
            let ver = *bumped_rows.entry(patch.target.row).or_insert_with(|| {
                row.version = RecordVersion(row.version.0.saturating_add(1));
                row.version
            });
            new_versions.push((patch.target.row, patch.target.field, ver));
        }
        self.revision = self.revision.saturating_add(1);
        WriteOutcome::Committed { new_versions }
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
        self.row_index
            .get(&row)
            .map_or(Read::Missing, |&idx| Read::Value(self.rows[idx].version))
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>> {
        let Some(&idx) = self.row_index.get(&row) else {
            return Read::Missing;
        };
        self.rows[idx]
            .cells
            .get(field.0 as usize)
            .map_or(Read::Missing, |v| Read::Value(v.as_cell_value()))
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        self.row_index.get(&row).map(|&idx| idx as u64)
    }
}

/// Mutable in-memory hierarchical / multi-occurrence DAG `TreeGrid` source.
///
/// Entities live in an embedded [`OwnedTableSource`] (with anti-ABA [`RowId`]s and
/// per-row [`RecordVersion`]s), while tree placement is modeled separately through
/// unique [`OccurrenceId`]s. The same [`RowId`] may appear under multiple parents
/// simultaneously without ambiguous expand/collapse or corrupted OCC writes.
#[derive(Clone, Debug)]
pub struct OwnedTreeSource {
    entities: OwnedTableSource,
    topology_rev: u64,
    next_occurrence_id: u64,
    nodes: Vec<TreeNodeMeta>,
    occ_index: BTreeMap<OccurrenceId, usize>,
    roots: Vec<usize>,
    children: BTreeMap<OccurrenceId, Vec<usize>>,
}

impl OwnedTreeSource {
    /// Creates an empty hierarchical / DAG tree source with `field_count` fields per entity.
    pub fn new(source_id: SourceId, field_count: usize) -> Self {
        Self {
            entities: OwnedTableSource::new(source_id, field_count),
            topology_rev: 1,
            next_occurrence_id: 1,
            nodes: Vec::new(),
            occ_index: BTreeMap::new(),
            roots: Vec::new(),
            children: BTreeMap::new(),
        }
    }

    /// Inserts a new entity record and returns its stable anti-ABA [`RowId`].
    pub fn insert_entity(&mut self, cells: Vec<OwnedValue>) -> RowId {
        self.entities.insert_row(cells)
    }

    /// Attaches an entity [`RowId`] into the tree under `parent` (or as a root if `None`).
    ///
    /// Calling this multiple times with the same `row` creates distinct [`OccurrenceId`]s
    /// sharing the same underlying entity (DAG instance).
    pub fn attach_occurrence(
        &mut self,
        row: RowId,
        parent: Option<OccurrenceId>,
        sibling_rank: u32,
    ) -> OccurrenceId {
        let occ = OccurrenceId(self.next_occurrence_id);
        self.next_occurrence_id = self
            .next_occurrence_id
            .checked_add(1)
            .expect("OccurrenceId space exhausted");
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
            if let Some(&parent_idx) = self.occ_index.get(&parent_occ) {
                self.nodes[parent_idx].has_children = true;
            }
            self.children.entry(parent_occ).or_default().push(idx);
        } else {
            self.roots.push(idx);
        }
        self.topology_rev = self.topology_rev.saturating_add(1);
        occ
    }

    /// Marks an occurrence's `child_coverage` (e.g. [`SubtreeCoverage::Unknown`] for lazy branches).
    pub fn set_child_coverage(
        &mut self,
        occ: OccurrenceId,
        coverage: SubtreeCoverage,
        has_children: bool,
    ) {
        if let Some(&idx) = self.occ_index.get(&occ) {
            self.nodes[idx].child_coverage = coverage;
            self.nodes[idx].has_children = has_children;
            self.topology_rev = self.topology_rev.saturating_add(1);
        }
    }

    /// Applies OCC-guarded [`CellPatch`]es atomically against the backing entities.
    pub fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        self.entities.apply_patches(patches, atomic)
    }

    /// Borrows the underlying entity table.
    pub fn entities(&self) -> &OwnedTableSource {
        &self.entities
    }

    /// Mutably borrows the underlying entity table.
    pub fn entities_mut(&mut self) -> &mut OwnedTableSource {
        &mut self.entities
    }
}

impl TreeTopologySource for OwnedTreeSource {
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

    fn root_at(&self, index: u32) -> Read<TreeNodeMeta> {
        self.roots
            .get(index as usize)
            .and_then(|&slot| self.nodes.get(slot))
            .copied()
            .map_or(Read::Missing, Read::Value)
    }

    fn child_count(&self, parent: OccurrenceId) -> Count {
        let len = self.children.get(&parent).map_or(0, Vec::len);
        Count::Exact(len as u64)
    }

    fn child_at(&self, parent: OccurrenceId, index: u32) -> Read<TreeNodeMeta> {
        self.children
            .get(&parent)
            .and_then(|list| list.get(index as usize))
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
        self.entities.revision() ^ self.topology_rev.rotate_left(32)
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
