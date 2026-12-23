//! Short-lease data source, optional DAG tree topology, and columnar batch traits.
//!
//! `GridState` / `GridEngine` never store business row generics or host borrows.
//! Instead, hosts pass an immutable, non-blocking `&dyn DataSource` lease during
//! `prepare`, `resolve_hit`, and `export` calls (ADR-0002).

use alloc::boxed::Box;
use core::cmp::Ordering;
use core::hash::{Hash, Hasher};
use core::mem::size_of;

use crate::id::{CustomFilterId, FieldId, OccurrenceId, RecordVersion, RowId, SourceId};
use crate::plan::{
    SortKeySpec, TextCollation, TriMatch, cmp_numeric, compare_values, split_float_integer_part,
};

/// Borrowed cell value valid only for the duration of a read lease.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CellValue<'a> {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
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
            Self::UInt(v) => OwnedValue::UInt(v),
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
    UInt(u64),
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
            Self::UInt(v) => CellValue::UInt(*v),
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
            Self::Null
            | Self::Bool(_)
            | Self::Int(_)
            | Self::UInt(_)
            | Self::Float(_)
            | Self::Custom(_) => 0,
        };
        size_of::<Self>() + heap
    }
}

/// IEEE 754 bits with a single zero and a single positive quiet NaN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CanonicalFloatBits(u64);

impl CanonicalFloatBits {
    pub const fn new(value: f64) -> Self {
        let bits = if value == 0.0 {
            0
        } else if value.is_nan() {
            0x7ff8_0000_0000_0000
        } else {
            value.to_bits()
        };
        Self(bits)
    }

    pub const fn to_bits(self) -> u64 {
        self.0
    }

    pub const fn as_f64(self) -> f64 {
        f64::from_bits(self.0)
    }
}

impl From<f64> for CanonicalFloatBits {
    fn from(value: f64) -> Self {
        Self::new(value)
    }
}

impl Ord for CanonicalFloatBits {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_f64().total_cmp(&other.as_f64())
    }
}

impl PartialOrd for CanonicalFloatBits {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A structural cell key for equality filters and facets. Numeric variants remain distinct.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypedValueKey {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(CanonicalFloatBits),
    Text(Box<str>),
    Bytes(Box<[u8]>),
    Custom(u64),
}

impl TypedValueKey {
    pub fn from_cell(value: CellValue<'_>) -> Self {
        match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(v) => Self::Bool(v),
            CellValue::Int(v) => Self::Int(v),
            CellValue::UInt(v) => Self::UInt(v),
            CellValue::Float(v) => Self::Float(v.into()),
            CellValue::Text(v) => Self::Text(v.into()),
            CellValue::Bytes(v) => Self::Bytes(v.into()),
            CellValue::Custom(v) => Self::Custom(v),
        }
    }

    pub fn as_cell_value(&self) -> CellValue<'_> {
        match self {
            Self::Null => CellValue::Null,
            Self::Bool(v) => CellValue::Bool(*v),
            Self::Int(v) => CellValue::Int(*v),
            Self::UInt(v) => CellValue::UInt(*v),
            Self::Float(v) => CellValue::Float(v.as_f64()),
            Self::Text(v) => CellValue::Text(v),
            Self::Bytes(v) => CellValue::Bytes(v),
            Self::Custom(v) => CellValue::Custom(*v),
        }
    }

    pub(crate) fn matches(&self, value: CellValue<'_>) -> bool {
        match value {
            CellValue::Float(v) => matches!(self, Self::Float(key) if *key == v.into()),
            _ => value == self.as_cell_value(),
        }
    }
}

/// An exact numeric endpoint. Ordering and equality compare mathematical values.
#[derive(Clone, Copy, Debug)]
pub enum NumericBound {
    Int(i64),
    UInt(u64),
    Float(CanonicalFloatBits),
}

impl NumericBound {
    pub const fn from_cell(value: CellValue<'_>) -> Option<Self> {
        match value {
            CellValue::Int(v) => Some(Self::Int(v)),
            CellValue::UInt(v) => Some(Self::UInt(v)),
            CellValue::Float(v) => Some(Self::Float(CanonicalFloatBits::new(v))),
            _ => None,
        }
    }

    pub const fn is_nan(self) -> bool {
        matches!(self, Self::Float(v) if v.as_f64().is_nan())
    }

    fn canonicalized(self) -> Self {
        let integer = match self {
            Self::Int(_) => return self,
            Self::UInt(v) => i128::from(v),
            Self::Float(v) => match split_float_integer_part(v.as_f64()) {
                Some((integer, Ordering::Equal)) => integer,
                _ => return self,
            },
        };
        // The checked conversions implement [-2^63, 2^63) followed by [2^63, 2^64).
        if let Ok(v) = i64::try_from(integer) {
            Self::Int(v)
        } else if let Ok(v) = u64::try_from(integer) {
            Self::UInt(v)
        } else {
            self
        }
    }
}

impl PartialEq for NumericBound {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for NumericBound {}

impl Ord for NumericBound {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_numeric(*self, *other)
    }
}

impl PartialOrd for NumericBound {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for NumericBound {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.canonicalized() {
            Self::Int(v) => (0_u8, v).hash(state),
            Self::UInt(v) => (1_u8, v).hash(state),
            Self::Float(v) => (2_u8, v).hash(state),
        }
    }
}

/// A grouping key. [`Self::from_cell`] coalesces equivalent numeric cells, while
/// [`Self::from_cell_typed_exact`] keeps numeric types and the sign of zero distinct.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GroupValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    /// Raw IEEE 754 bits, preserved across saved group paths.
    Float(u64),
    NaN,
    Text(Box<str>),
    Bytes(Box<[u8]>),
    Custom(u64),
}

impl GroupValue {
    /// Preserves numeric type and signed zero while canonicalizing NaNs.
    pub fn from_cell_typed_exact(value: CellValue<'_>) -> Self {
        match value {
            CellValue::UInt(v) => Self::UInt(v),
            CellValue::Float(v) if !v.is_nan() => Self::Float(v.to_bits()),
            _ => Self::from_cell(value),
        }
    }
    fn numeric_tie_break(&self) -> (u8, u64) {
        match self {
            Self::Int(_) => (0, 0),
            Self::UInt(_) => (1, 0),
            Self::Float(bits) => (2, *bits),
            _ => (3, 0),
        }
    }
    pub fn from_cell(value: CellValue<'_>) -> Self {
        if let Some(number) = NumericBound::from_cell(value) {
            return match number.canonicalized() {
                NumericBound::Int(v) => Self::Int(v),
                NumericBound::UInt(v) => Self::UInt(v),
                NumericBound::Float(v) if v.as_f64().is_nan() => Self::NaN,
                NumericBound::Float(v) => Self::Float(v.to_bits()),
            };
        }
        match value {
            CellValue::Null => Self::Null,
            CellValue::Bool(v) => Self::Bool(v),
            CellValue::Text(v) => Self::Text(v.into()),
            CellValue::Bytes(v) => Self::Bytes(v.into()),
            CellValue::Custom(v) => Self::Custom(v),
            CellValue::Int(_) | CellValue::UInt(_) | CellValue::Float(_) => unreachable!(),
        }
    }

    /// Borrows the canonical value for display or inspection.
    pub fn as_cell_value(&self) -> CellValue<'_> {
        match self {
            Self::Null => CellValue::Null,
            Self::Bool(v) => CellValue::Bool(*v),
            Self::Int(v) => CellValue::Int(*v),
            Self::UInt(v) => CellValue::UInt(*v),
            Self::Float(v) => CellValue::Float(f64::from_bits(*v)),
            Self::NaN => CellValue::Float(f64::NAN),
            Self::Text(v) => CellValue::Text(v),
            Self::Bytes(v) => CellValue::Bytes(v),
            Self::Custom(v) => CellValue::Custom(*v),
        }
    }
}

impl Ord for GroupValue {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_values(
            self.as_cell_value(),
            other.as_cell_value(),
            TextCollation::Binary,
        )
        .then_with(|| self.numeric_tie_break().cmp(&other.numeric_tie_break()))
    }
}

impl PartialOrd for GroupValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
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

/// Missing entries in an incomplete lease may have been evicted, not deleted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityPresence {
    Present,
    Absent,
    Unknown,
}

#[derive(Clone, Copy)]
pub(crate) enum IdentityProbe {
    Row(RowId),
    Target(crate::MeasureTarget),
}

pub(crate) fn identity_presence(
    source: &dyn DataSource,
    groups: &crate::group::GroupInterner,
    probe: IdentityProbe,
) -> Result<IdentityPresence, crate::PlanError> {
    use IdentityPresence::{Absent, Present, Unknown};
    fn classify<T: Copy>(
        read: Read<T>,
        complete: bool,
    ) -> Result<IdentityPresence, crate::PlanError> {
        match read {
            Read::Value(_) => Ok(Present),
            Read::Failed(_) => Err(crate::PlanError::ReadFailed),
            Read::Missing => Ok(if complete { Absent } else { Unknown }),
        }
    }
    let row = match probe {
        IdentityProbe::Row(row) => row,
        IdentityProbe::Target(crate::MeasureTarget::Data(occ)) => {
            if let Some(tree) = source.topology() {
                return classify(tree.node(occ), tree.is_complete());
            }
            RowId(occ.0)
        }
        IdentityProbe::Target(crate::MeasureTarget::Group(id)) => {
            return Ok(if groups.node(id).is_some() {
                Present
            } else {
                Absent
            });
        }
        IdentityProbe::Target(crate::MeasureTarget::Summary(_)) => return Ok(Present),
    };
    if source.locate_row(row).is_some() {
        return Ok(Present);
    }
    classify(
        source.record_version(row),
        source.capabilities().coverage == DataCoverage::Complete,
    )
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
    /// Enumerates *only* resident occurrences in an incomplete lease, in dense slots
    /// starting at 0 and ending at the first `None`. Includes cached children even if
    /// their branches are folded. The returned ordinal is in the root or child page
    /// identified by `node.parent`, not the dense resident slot.
    ///
    /// The default uses a dense readable prefix of `occurrence_at` and the node's
    /// `sibling_rank`. Override for ordinals above `u32::MAX` or a separate resident index.
    fn resident_occurrence_at(&self, slot: u32) -> Option<(u64, TreeNodeMeta)> {
        self.occurrence_at(slot)
            .value()
            .map(|node| (u64::from(node.sibling_rank), node))
    }
    /// Marks a direct hit (as opposed to path/scaffolding) in a remotely filtered lease.
    fn remote_direct_match(&self, _occurrence: OccurrenceId) -> bool {
        false
    }
    fn root_count(&self) -> Count;
    fn root_at(&self, index: u64) -> Read<TreeNodeMeta>;
    fn child_count(&self, parent: OccurrenceId) -> Count;
    fn child_at(&self, parent: OccurrenceId, index: u64) -> Read<TreeNodeMeta>;
    fn node(&self, occurrence: OccurrenceId) -> Read<TreeNodeMeta>;
    /// Whether the lease exposes the complete topology, independently of cell residency.
    fn is_complete(&self) -> bool {
        true
    }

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
    UInts {
        values: &'a [u64],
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

/// Optional bulk-read adapter hook for host caches and renderers, discovered
/// via [`DataSource::batch_source`]. Core `prepare` does not invoke this hook.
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

    /// Backend snapshot shared by sibling page requests. May stay stable during backfill.
    fn snapshot_revision(&self) -> u64 {
        self.revision()
    }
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

    /// Advances when host comparator or predicate semantics change independently of data.
    fn semantic_revision(&self) -> u64 {
        0
    }

    fn supports_custom_comparator(&self, _compare_id: u16, _field: FieldId) -> bool {
        false
    }

    /// Orders two rows for a supported host sort key using its direction and placement rules.
    /// The result must define a strict weak order. The grid breaks ties by source slot.
    fn compare_rows(
        &self,
        _compare_id: u16,
        _field: FieldId,
        _a: RowId,
        _b: RowId,
        _spec: &SortKeySpec,
    ) -> Ordering {
        Ordering::Equal
    }

    fn supports_custom_filter(&self, _id: CustomFilterId, _field: Option<FieldId>) -> bool {
        false
    }

    fn eval_custom_filter(
        &self,
        _row: RowId,
        _id: CustomFilterId,
        _field: Option<FieldId>,
    ) -> TriMatch {
        TriMatch::Unknown
    }

    /// Optional structural row-order revision.
    ///
    /// Sources that separate cell-value mutations from row insertions/removals/reorders
    /// can return `Some(order_rev)` so in-place cell edits preserve rank-based visual
    /// selections while structural order changes invalidate them. Returning `None`
    /// conservatively treats any [`Self::revision`] change as potentially reordering rows.
    fn order_revision(&self) -> Option<u64> {
        None
    }

    /// Optional revision of raw membership, independent of row order and page residency.
    /// Identity-flat and remote views cannot enumerate full membership; without
    /// this stamp, they conservatively invalidate implicit selections on data or structural drift.
    fn membership_revision(&self) -> Option<u64> {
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
