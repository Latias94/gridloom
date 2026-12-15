//! Strongly typed identity domains, frame tokens, and anti-ABA write targets.
//!
//! See ADR-0001 for the separation between business identity ([`RowId`]),
//! tree path occurrence ([`OccurrenceId`]), synthetic groups ([`GroupId`]),
//! and display ordinals ([`ViewRank`]).

/// Identifies a distinct dataset instance.
///
/// Switching [`SourceId`] isolates undo history, selections, cached pages,
/// and in-flight write transactions across datasets or world rebuilds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(pub u64);

/// Stable business entity identity within a [`SourceId`] lifetime.
///
/// Hosts must never reuse a [`RowId`] for a distinct entity within the same
/// [`SourceId`]; backends that recycle integer primary keys (such as SQLite
/// `INTEGER PRIMARY KEY` without `AUTOINCREMENT` or ECS slots) must combine the
/// key with a monotonic generation or map to a non-reusable ID.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId(pub u64);

/// Identifies one appearance of a [`RowId`] along a specific tree path or edge.
///
/// When the same business entity appears under multiple parents (a DAG), each
/// occurrence has its own [`OccurrenceId`] for independent expand/collapse,
/// focus, and visual anchoring, while edits target the shared [`RowId`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OccurrenceId(pub u64);

impl OccurrenceId {
    /// Identity mapping for flat datasets whose [`RowId`]s are unique.
    #[inline]
    pub const fn from_flat_row(row: RowId) -> Self {
        Self(row.0)
    }
}

/// Identifies a synthetic group header row (disjoint from [`RowId`] and [`OccurrenceId`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupId(pub u64);

/// Identifies a host-supplied synthetic summary row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SummaryId(pub u64);

/// Identifies a display column (multiple columns may project the same [`FieldId`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ColId(pub u32);

/// Identifies a logical data field on a [`DataSource`](crate::source::DataSource).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId(pub u32);

/// Identifies a logical multi-level header group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HeaderId(pub u32);

/// Per-record or per-field optimistic concurrency version.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecordVersion(pub u64);

/// Global 0-based visible row ordinal in a specific `view_epoch`.
///
/// Stored as `u64` so >4B remote datasets never truncate on `wasm32`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewRank(pub u64);

/// Dense 0-based slot valid only inside a bounded resident view/revision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(pub u32);

/// Normalized pointer or touch identifier used for capture-first gesture routing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PointerId(pub u64);

/// Unique identifier for an interactive editing session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EditSessionId(pub u64);

/// Unique idempotency token for a committed write transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TxId(pub u64);

/// Unique token for an outstanding asynchronous host request (page fetch, validation, auto-fit).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

/// Identifies the ordinal space of a remote page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PageRoute {
    #[default]
    Flat,
    TreeRoots,
    TreeChildren(OccurrenceId),
}

/// Identifies a filter configuration epoch to scope query-local tree overrides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FilterId(pub u64);

/// Identifies a host-implemented filter operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CustomFilterId(pub u32);

/// Presentation-layer row key used for scroll anchoring and focus recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DisplayKey {
    /// A real data row at a specific tree path occurrence.
    Data(OccurrenceId),
    /// A synthetic group summary row.
    Group(GroupId),
    /// A host-supplied synthetic summary row.
    Summary(SummaryId),
    /// An unloaded remote placeholder scoped to a source, paging order, and branch route.
    Gap {
        source: SourceId,
        paging_epoch: u64,
        route: PageRoute,
        ordinal: u64,
    },
}

impl DisplayKey {
    /// Returns `true` for real data rows only.
    #[inline]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Data(_))
    }

    /// Returns the [`OccurrenceId`] when this key represents a data row.
    #[inline]
    pub const fn occurrence(self) -> Option<OccurrenceId> {
        match self {
            Self::Data(occ) => Some(occ),
            Self::Group(_) | Self::Summary(_) | Self::Gap { .. } => None,
        }
    }
}

/// Stable identity of a measurable display row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MeasureTarget {
    Data(OccurrenceId),
    Group(GroupId),
    Summary(SummaryId),
}

impl From<OccurrenceId> for MeasureTarget {
    fn from(occurrence: OccurrenceId) -> Self {
        Self::Data(occurrence)
    }
}

impl From<MeasureTarget> for DisplayKey {
    fn from(target: MeasureTarget) -> Self {
        match target {
            MeasureTarget::Data(id) => Self::Data(id),
            MeasureTarget::Group(id) => Self::Group(id),
            MeasureTarget::Summary(id) => Self::Summary(id),
        }
    }
}

/// Immutable version stamp tying a published [`GridViewSnapshot`](crate::geometry::GridViewSnapshot)
/// to the exact engine instance, data, topology, query semantics, view, and layout state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FrameToken {
    /// Engine-instance discriminator preventing snapshots from one view/engine from being
    /// accepted by another engine reading the same [`SourceId`].
    pub instance_id: u64,
    pub source: SourceId,
    pub data_rev: u64,
    pub order_rev: Option<u64>,
    pub membership_rev: Option<u64>,
    pub topology_rev: u64,
    pub semantic_rev: u64,
    pub query_epoch: u64,
    pub paging_epoch: u64,
    pub view_epoch: u64,
    pub layout_epoch: u64,
    pub frame_id: u64,
}

/// Durable anti-ABA write target for edits, batch pastes, and undo/redo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WriteTarget {
    pub source: SourceId,
    pub row: RowId,
    pub field: FieldId,
    pub expected_version: RecordVersion,
}

/// Visual anchor locating a specific cell on screen even when a [`RowId`] or [`FieldId`]
/// appears multiple times in the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VisualOrigin {
    pub occurrence: OccurrenceId,
    pub col: ColId,
}

/// Canonical cache/invalidation key for host-reported row height measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MeasurementKey {
    pub source: SourceId,
    pub target: MeasureTarget,
    pub content_rev: u64,
    pub width_sig: u64,
    pub indent_level: u16,
    pub font_rev: u64,
    pub wrap_mode: u8,
    pub scale_rev: u64,
    pub request_gen: u64,
}
