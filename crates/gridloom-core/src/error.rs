//! Recoverable, `#![no_std]` error types for Gridloom.

use core::fmt;

use crate::id::{
    ColId, CustomFilterId, FieldId, GroupId, HeaderId, OccurrenceId, PageRoute, RecordVersion,
    RowId, SourceId, WriteTarget,
};

/// Identifies which bounded buffer or budget was exhausted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CapacityKind {
    Rows,
    PinnedTopRows,
    PinnedBottomRows,
    Cols,
    Headers,
    Sticky,
    Selections,
    HitRegions,
    Effects,
    ClipboardBytes,
    ClipboardCells,
    HistoryBytes,
    HistoryEntries,
    TreeNodes,
}

/// Returned when a caller-supplied buffer or configured budget is too small.
///
/// Operations returning `CapacityError` preserve strong atomicity: no partial
/// snapshot is published and no partial reducer state is committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CapacityError {
    pub kind: CapacityKind,
    pub required: usize,
    pub available: usize,
}

impl fmt::Display for CapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "capacity exhausted for {:?}: required {}, available {}",
            self.kind, self.required, self.available
        )
    }
}

impl core::error::Error for CapacityError {}

/// Arithmetic or coordinate limit violation in fixed-point axis/geometry calculations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OverflowError {
    RowCountLimit,
    RowHeightZero,
    RowHeightLimit,
    TotalExtentOverflow,
    ViewportOverflow,
    ScaleFactorInvalid,
}

impl fmt::Display for OverflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RowCountLimit => f.write_str("row count exceeds bounded resident axis limit"),
            Self::RowHeightZero => f.write_str("visible row or column extent must be positive"),
            Self::RowHeightLimit => {
                f.write_str("row height exceeds chunked block safe upper bound")
            }
            Self::TotalExtentOverflow => f.write_str("cumulative subpixel extent overflowed u64"),
            Self::ViewportOverflow => {
                f.write_str("viewport dimensions overflowed fixed-point bounds")
            }
            Self::ScaleFactorInvalid => {
                f.write_str("display scale factor must be finite and positive")
            }
        }
    }
}

impl core::error::Error for OverflowError {}

/// Structural error in column schema, header groups, or tree topology.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TopologyError {
    DuplicateOccurrence(OccurrenceId),
    MissingParent {
        occurrence: OccurrenceId,
        parent: OccurrenceId,
    },
    ParentCycle(OccurrenceId),
    NonPreorderParent {
        child_slot: u32,
        parent_slot: u32,
    },
    DuplicateColumn(ColId),
    InvalidColumnSize(ColId),
    DuplicateHeaderGroup(HeaderId),
    UnknownGroupLeaf(ColId),
    RepeatedGroupLeaf(ColId),
    OccurrenceCountLimit,
    IncompleteTopology,
    RemoteTreeSegmentLimit,
    RemoteTreeDepthLimit,
    InvalidPageOrdinal {
        route: PageRoute,
        ordinal: u64,
    },
}

impl fmt::Display for TopologyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateOccurrence(id) => write!(f, "duplicate tree occurrence {}", id.0),
            Self::MissingParent { occurrence, parent } => {
                write!(
                    f,
                    "occurrence {} refers to missing parent {}",
                    occurrence.0, parent.0
                )
            }
            Self::ParentCycle(id) => {
                write!(f, "parent cycle detected involving occurrence {}", id.0)
            }
            Self::NonPreorderParent {
                child_slot,
                parent_slot,
            } => write!(
                f,
                "non-preorder parent slot {parent_slot} >= child slot {child_slot}"
            ),
            Self::DuplicateColumn(id) => write!(f, "duplicate column id {}", id.0),
            Self::InvalidColumnSize(id) => {
                write!(f, "invalid width constraints for column {}", id.0)
            }
            Self::DuplicateHeaderGroup(id) => write!(f, "duplicate header group id {}", id.0),
            Self::UnknownGroupLeaf(id) => {
                write!(f, "header group references unknown column {}", id.0)
            }
            Self::RepeatedGroupLeaf(id) => {
                write!(f, "column {} appears in multiple header groups", id.0)
            }
            Self::OccurrenceCountLimit => {
                f.write_str("tree occurrence count exceeds dense u32 index limit")
            }
            Self::IncompleteTopology => {
                f.write_str("tree topology requires an exact dense set of readable occurrences")
            }
            Self::RemoteTreeSegmentLimit => f.write_str("remote tree exceeds its segment budget"),
            Self::RemoteTreeDepthLimit => f.write_str("remote tree exceeds its depth budget"),
            Self::InvalidPageOrdinal { route, ordinal } => {
                write!(
                    f,
                    "duplicate or out-of-range ordinal {ordinal} for {route:?}"
                )
            }
        }
    }
}

impl core::error::Error for TopologyError {}

/// Query negotiation, capability, or staleness error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PlanError {
    UnsupportedGlobalSort,
    UnsupportedGlobalFilter,
    UnsupportedExactSeek,
    UnsupportedTreeClosure,
    UnsupportedGrouping,
    GroupDepthLimit,
    GroupBudgetExceeded,
    InvalidGroupSpans,
    UnknownGroup(GroupId),
    AggregateOverflow,
    UnsupportedComparator(u16),
    UnsupportedFilter(CustomFilterId),
    UnsupportedAtomicBatchWrite,
    ReadFailed,
    IncompleteData,
    DirtyView,
    StaleFrameToken,
    SourceMismatch {
        expected: SourceId,
        actual: SourceId,
    },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedGlobalSort => {
                f.write_str("global client sort is unsupported on an incomplete data source")
            }
            Self::UnsupportedGlobalFilter => {
                f.write_str("global client filter is unsupported on an incomplete data source")
            }
            Self::UnsupportedExactSeek => f.write_str(
                "exact ordinal seek is unsupported on a cursor-only or unknown-count source",
            ),
            Self::UnsupportedTreeClosure => f.write_str(
                "tree ancestor closure cannot be evaluated without complete or remote support",
            ),
            Self::UnsupportedGrouping => f.write_str("grouping is unavailable for this query"),
            Self::GroupDepthLimit => f.write_str("grouping exceeds its depth limit"),
            Self::GroupBudgetExceeded => f.write_str("required groups exceed the interner budget"),
            Self::InvalidGroupSpans => {
                f.write_str("group spans must be sorted and disjoint per depth")
            }
            Self::UnknownGroup(id) => write!(f, "group {} is not in the prepared view", id.0),
            Self::AggregateOverflow => f.write_str("integer aggregate overflow"),
            Self::UnsupportedComparator(id) => write!(f, "unsupported host comparator {id}"),
            Self::UnsupportedFilter(id) => write!(f, "unsupported host filter {}", id.0),
            Self::UnsupportedAtomicBatchWrite => {
                f.write_str("data source does not advertise atomic batch write capability")
            }
            Self::ReadFailed => f.write_str("source identity read failed"),
            Self::IncompleteData => f.write_str("operation requires complete data coverage"),
            Self::DirtyView => f.write_str("operation requires preparing the current view"),
            Self::StaleFrameToken => {
                f.write_str("frame token no longer matches the current prepared view")
            }
            Self::SourceMismatch { expected, actual } => {
                write!(
                    f,
                    "source id mismatch: expected {}, got {}",
                    expected.0, actual.0
                )
            }
        }
    }
}

impl core::error::Error for PlanError {}

/// Top-level recoverable error returned by Gridloom operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GridError {
    Capacity(CapacityError),
    Overflow(OverflowError),
    Topology(TopologyError),
    Plan(PlanError),
    PinsDoNotFit,
    DuplicateWriteTarget {
        row: RowId,
        field: FieldId,
    },
    BatchVersionMismatch {
        row: RowId,
        field: FieldId,
    },
    Conflict {
        target: WriteTarget,
        actual_version: Option<RecordVersion>,
    },
    IncompleteRead,
    IdExhausted,
    InvalidInput,
    ActiveEditConflict,
}

impl From<CapacityError> for GridError {
    fn from(value: CapacityError) -> Self {
        Self::Capacity(value)
    }
}

impl From<OverflowError> for GridError {
    fn from(value: OverflowError) -> Self {
        Self::Overflow(value)
    }
}

impl From<TopologyError> for GridError {
    fn from(value: TopologyError) -> Self {
        Self::Topology(value)
    }
}

impl From<PlanError> for GridError {
    fn from(value: PlanError) -> Self {
        Self::Plan(value)
    }
}

impl fmt::Display for GridError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capacity(e) => fmt::Display::fmt(e, f),
            Self::Overflow(e) => fmt::Display::fmt(e, f),
            Self::Topology(e) => fmt::Display::fmt(e, f),
            Self::Plan(e) => fmt::Display::fmt(e, f),
            Self::PinsDoNotFit => {
                f.write_str("pinned column widths exceed available viewport width")
            }
            Self::DuplicateWriteTarget { row, field } => {
                write!(
                    f,
                    "conflicting batch write targeting row {} field {} multiple times",
                    row.0, field.0
                )
            }
            Self::BatchVersionMismatch { row, field } => {
                write!(
                    f,
                    "inconsistent expected version or baseline across duplicate batch patches for row {} field {}",
                    row.0, field.0
                )
            }
            Self::Conflict {
                target,
                actual_version,
            } => write!(
                f,
                "optimistic concurrency conflict on row {} field {}: expected v{}, actual {:?}",
                target.row.0, target.field.0, target.expected_version.0, actual_version
            ),
            Self::IncompleteRead => {
                f.write_str("target row, version, or cell is missing or failed to load")
            }
            Self::IdExhausted => f.write_str("monotonic identity or revision space exhausted"),
            Self::ActiveEditConflict => {
                f.write_str("column change would remove, hide, disable or rebind the active editor")
            }
            Self::InvalidInput => f.write_str("invalid grid input parameter"),
        }
    }
}

impl core::error::Error for GridError {}
