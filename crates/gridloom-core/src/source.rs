//! Short-lease data source, optional DAG tree topology, and columnar batch traits.
//!
//! `GridState` / `GridEngine` never store business row generics or host borrows.
//! Instead, hosts pass an immutable, non-blocking `&dyn DataSource` lease during
//! `prepare`, `resolve_hit`, and `export` calls (ADR-0002).

use alloc::boxed::Box;
use core::mem::size_of;

use crate::id::{FieldId, OccurrenceId, RecordVersion, RowId, SourceId};

/// Borrowed cell value valid only for the duration of a read lease.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CellValue<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
    /// Opaque host payload handle (icon, badge, sparkline, custom widget token).
    Custom(u64),
}

impl CellValue<'_> {
    /// Copies this borrowed cell value into an owned value for drafts, clipboard, or undo history.
    pub fn to_owned_value(self) -> OwnedValue {
        match self {
            Self::Null => OwnedValue::Null,
            Self::Bool(v) => OwnedValue::Bool(v),
            Self::Int(v) => OwnedValue::Int(v),
            Self::Float(v) => OwnedValue::Float(v),
            Self::Text(s) => OwnedValue::Text(Box::from(s)),
            Self::Bytes(b) => OwnedValue::Bytes(Box::from(b)),
            Self::Custom(id) => OwnedValue::Custom(id),
        }
    }
}

/// Owned cell value for edit drafts, validated patches, and undo/redo history.
#[derive(Clone, Debug, PartialEq)]
pub enum OwnedValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(Box<str>),
    Bytes(Box<[u8]>),
    Custom(u64),
}

impl OwnedValue {
    /// Borrows this owned value as a [`CellValue`].
    pub fn as_cell_value(&self) -> CellValue<'_> {
        match self {
            Self::Null => CellValue::Null,
            Self::Bool(v) => CellValue::Bool(*v),
            Self::Int(v) => CellValue::Int(*v),
            Self::Float(v) => CellValue::Float(*v),
            Self::Text(s) => CellValue::Text(s),
            Self::Bytes(b) => CellValue::Bytes(b),
            Self::Custom(id) => CellValue::Custom(*id),
        }
    }

    /// Approximate heap + stack byte footprint for bounded history accounting.
    pub fn estimated_bytes(&self) -> usize {
        let heap = match self {
            Self::Text(s) => s.len(),
            Self::Bytes(b) => b.len(),
            Self::Null | Self::Bool(_) | Self::Int(_) | Self::Float(_) | Self::Custom(_) => 0,
        };
        size_of::<Self>() + heap
    }
}

/// Explicit tri-state read outcome separating unloaded (`Missing`) and error (`Failed`)
/// from a legitimate [`CellValue::Null`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Read<T> {
    Value(T),
    Missing,
    Failed(u16),
}

impl<T> Read<T> {
    #[inline]
    pub fn value(self) -> Option<T> {
        match self {
            Self::Value(v) => Some(v),
            Self::Missing | Self::Failed(_) => None,
        }
    }

    #[inline]
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

/// Cardinality knowledge declared by a data source or tree branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Count {
    Exact(u64),
    LowerBound(u64),
    Unknown,
}

impl Count {
    #[inline]
    pub const fn exact(self) -> Option<u64> {
        match self {
            Self::Exact(n) => Some(n),
            Self::LowerBound(_) | Self::Unknown => None,
        }
    }

    #[inline]
    pub const fn known_floor(self) -> u64 {
        match self {
            Self::Exact(n) | Self::LowerBound(n) => n,
            Self::Unknown => 0,
        }
    }
}

/// Coverage of rows resident in the current read lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataCoverage {
    /// Every row in the logical dataset is readable synchronously without page faults.
    Complete,
    /// A contiguous prefix `[0, n)` is resident.
    Prefix(u64),
    /// Only bounded windows/pages are cached; arbitrary reads may return [`Read::Missing`].
    Windowed,
    /// Coverage is unknown or streaming.
    Unknown,
}

/// Completeness of a tree node's known descendants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubtreeCoverage {
    Complete,
    Partial,
    Unknown,
}

/// Combinable capabilities advertised by a [`DataSource`] for [`ExecutionPlan`](crate::plan::ExecutionPlan) negotiation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct SourceCapabilities {
    pub coverage: DataCoverage,
    pub ordinal_seek: bool,
    pub cursor_only: bool,
    pub locate_by_id: bool,
    pub remote_sort: bool,
    pub remote_filter: bool,
    pub remote_grouping: bool,
    pub child_pages: bool,
    pub ancestor_closure: bool,
    pub atomic_batch_write: bool,
    pub revisioned_write: bool,
}

impl SourceCapabilities {
    /// Preset for a complete, synchronous in-memory dataset (slices, ECS snapshot, Arrow batch).
    pub const fn local_complete() -> Self {
        Self {
            coverage: DataCoverage::Complete,
            ordinal_seek: true,
            cursor_only: false,
            locate_by_id: true,
            remote_sort: false,
            remote_filter: false,
            remote_grouping: false,
            child_pages: false,
            ancestor_closure: false,
            atomic_batch_write: true,
            revisioned_write: true,
        }
    }

    /// Preset for a windowed remote/SQLite source that pushes sort & filter to the backend.
    pub const fn remote_paged() -> Self {
        Self {
            coverage: DataCoverage::Windowed,
            ordinal_seek: false,
            cursor_only: true,
            locate_by_id: false,
            remote_sort: true,
            remote_filter: true,
            remote_grouping: false,
            child_pages: true,
            ancestor_closure: false,
            atomic_batch_write: true,
            revisioned_write: true,
        }
    }
}

/// Metadata describing one occurrence node in a [`TreeTopologySource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TreeNodeMeta {
    pub occurrence: OccurrenceId,
    pub row: RowId,
    pub parent: Option<OccurrenceId>,
    pub sibling_rank: u32,
    pub has_children: bool,
    pub child_coverage: SubtreeCoverage,
}

/// Optional read lease exposing hierarchical or multi-occurrence (DAG) tree topology.
///
/// Flat sources return `None` from [`DataSource::topology`] and pay zero per-row tree overhead.
pub trait TreeTopologySource {
    fn topology_revision(&self) -> u64;
    fn occurrence_count(&self) -> Count;
    /// Dense 0-based slot access (valid when `occurrence_count` is bounded and resident).
    fn occurrence_at(&self, slot: u32) -> Read<TreeNodeMeta>;
    fn root_count(&self) -> Count;
    fn root_at(&self, index: u32) -> Read<TreeNodeMeta>;
    fn child_count(&self, parent: OccurrenceId) -> Count;
    fn child_at(&self, parent: OccurrenceId, index: u32) -> Read<TreeNodeMeta>;
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta>;
    /// When `true`, `occurrence_at(0..n)` is guaranteed parent-before-child preorder.
    fn is_preorder_dense(&self) -> bool {
        false
    }
}

/// Typed contiguous column slice pushed to a [`BatchSink`] during zero-boxing columnar scans.
#[derive(Clone, Copy, Debug)]
pub enum ColumnSlice<'a> {
    Bools {
        values: &'a [bool],
        valid_bitmap: Option<&'a [u8]>,
    },
    Ints {
        values: &'a [i64],
        valid_bitmap: Option<&'a [u8]>,
    },
    Floats {
        values: &'a [f64],
        valid_bitmap: Option<&'a [u8]>,
    },
    Texts {
        values: &'a [&'a str],
        valid_bitmap: Option<&'a [u8]>,
    },
}

/// Object-safe consumer for columnar batch scans.
pub trait BatchSink {
    fn on_column(&mut self, field: FieldId, start_row: u64, slice: ColumnSlice<'_>);
}

/// Optional columnar scan extension discovered via [`DataSource::batch_source`].
pub trait BatchSource {
    fn scan_range(&self, start_row: u64, len: u32, fields: &[FieldId], sink: &mut dyn BatchSink);
}

/// Immutable, non-blocking read lease over host data.
///
/// Implementations must never block on I/O, spawn tasks, or re-enter Gridloom reducers
/// during read calls.
pub trait DataSource {
    fn source_id(&self) -> SourceId;
    fn revision(&self) -> u64;
    fn capabilities(&self) -> SourceCapabilities;
    fn count(&self) -> Count;
    fn row_at(&self, ordinal: u64) -> Read<RowId>;
    fn record_version(&self, row: RowId) -> Read<RecordVersion>;
    /// Optional per-field OCC version read for [`crate::VersionScope::Field`] sources.
    ///
    /// Defaults to [`Self::record_version`] for row-versioned sources.
    fn field_version(&self, row: RowId, _field: FieldId) -> Read<RecordVersion> {
        self.record_version(row)
    }

    /// Optional optimistic-concurrency version granularity advertised by this source.
    ///
    /// Returns `Some(VersionScope::Row)` for strictly row-versioned backends and
    /// `Some(VersionScope::Field)` for per-field-versioned backends. When `None`
    /// (the default), `HistoryOwner::Host` and `HistoryOwner::Disabled` accept any
    /// 1-to-1 per-cell receipt without forcing row-wide post-version equality.
    fn version_scope(&self) -> Option<crate::edit::VersionScope> {
        None
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<CellValue<'_>>;

    /// Optional structural row-order revision.
    ///
    /// Sources that separate cell-value mutations from row insertions/removals/reorders
    /// can return `Some(order_rev)` so in-place cell edits preserve rank-based visual
    /// selections while structural order changes invalidate them. Returning `None`
    /// conservatively treats any [`Self::revision`] change as potentially reordering rows.
    fn order_revision(&self) -> Option<u64> {
        None
    }

    /// Optional reverse lookup from stable [`RowId`] to current source ordinal.
    fn locate_row(&self, _row: RowId) -> Option<u64> {
        None
    }

    /// Optional tree / multi-occurrence DAG topology lease.
    fn topology(&self) -> Option<&dyn TreeTopologySource> {
        None
    }

    /// Optional columnar scan fast path (e.g. Arrow / Polars / ECS column arrays).
    fn batch_source(&self) -> Option<&dyn BatchSource> {
        None
    }
}
