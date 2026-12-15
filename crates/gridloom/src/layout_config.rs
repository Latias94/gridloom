//! Optional `serde`-serializable layout configuration snapshots.
//!
//! Preserves committed manual width overrides (`Option<u32>`, never freezing responsive
//! `Flex` / `Auto` policies), center-pane direction, grouping, and full [`SortKeySpec`]
//! policies including the host comparator ID. Restoring a comparator ID does not register
//! the comparator; the source must support it when the restored query is prepared.
//!
//! # Example
//!
//! ```rust
//! use gridloom::{
//!     ColId, ColumnDef, ColumnFlags, FieldId, GridEngine, PinZone, SUBPX_PER_PX, WidthPolicy,
//!     apply_layout, capture_layout,
//! };
//!
//! let cols = vec![ColumnDef {
//!     id: ColId(1),
//!     field: FieldId(0),
//!     width: WidthPolicy::Flex { weight: 1 },
//!     min_subpx: 80 * SUBPX_PER_PX,
//!     max_subpx: 600 * SUBPX_PER_PX,
//!     pin: PinZone::Center,
//!     visible: true,
//!     pin_priority: 0,
//!     flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
//!     format_id: 0,
//!     compare_id: 0,
//!     editor_id: None,
//! }];
//! let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
//! engine.toggle_sort(ColId(1), false);
//! let snapshot = capture_layout(&engine);
//! let json = serde_json::to_string(&snapshot).unwrap();
//! let restored: gridloom::LayoutSnapshot = serde_json::from_str(&json).unwrap();
//! apply_layout(&mut engine, &restored).unwrap();
//! assert_eq!(engine.query().sort.keys.len(), 1);
//! ```

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

use gridloom_core::{
    ColId, FieldId, GridEngine, GridError, GroupSortPolicy, LayoutDirection, MAX_GROUP_DEPTH,
    MissingOrder, NullOrder, PinZone, SortDirection, SortKeySpec, SortSpec, TextCollation,
};

/// Current layout snapshot schema version.
pub const LAYOUT_SNAPSHOT_VERSION: u32 = 5;

/// Serializable physical direction of the center pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedLayoutDirection {
    #[default]
    Ltr,
    Rtl,
}

impl From<LayoutDirection> for SerializedLayoutDirection {
    fn from(direction: LayoutDirection) -> Self {
        match direction {
            LayoutDirection::Ltr => Self::Ltr,
            LayoutDirection::Rtl => Self::Rtl,
        }
    }
}

impl From<SerializedLayoutDirection> for LayoutDirection {
    fn from(direction: SerializedLayoutDirection) -> Self {
        match direction {
            SerializedLayoutDirection::Ltr => Self::Ltr,
            SerializedLayoutDirection::Rtl => Self::Rtl,
        }
    }
}

/// Serializable horizontal pin zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedPinZone {
    Left,
    Center,
    Right,
}

impl From<PinZone> for SerializedPinZone {
    fn from(value: PinZone) -> Self {
        match value {
            PinZone::Left => Self::Left,
            PinZone::Center => Self::Center,
            PinZone::Right => Self::Right,
        }
    }
}

impl From<SerializedPinZone> for PinZone {
    fn from(value: SerializedPinZone) -> Self {
        match value {
            SerializedPinZone::Left => Self::Left,
            SerializedPinZone::Center => Self::Center,
            SerializedPinZone::Right => Self::Right,
        }
    }
}

/// Serializable sort direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedSortDirection {
    #[default]
    Ascending,
    Descending,
}

impl From<SortDirection> for SerializedSortDirection {
    fn from(value: SortDirection) -> Self {
        match value {
            SortDirection::Ascending => Self::Ascending,
            SortDirection::Descending => Self::Descending,
        }
    }
}

impl From<SerializedSortDirection> for SortDirection {
    fn from(value: SerializedSortDirection) -> Self {
        match value {
            SerializedSortDirection::Ascending => Self::Ascending,
            SerializedSortDirection::Descending => Self::Descending,
        }
    }
}

/// Serializable null ordering policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedNullOrder {
    First,
    #[default]
    Last,
}

impl From<NullOrder> for SerializedNullOrder {
    fn from(value: NullOrder) -> Self {
        match value {
            NullOrder::First => Self::First,
            NullOrder::Last => Self::Last,
        }
    }
}

impl From<SerializedNullOrder> for NullOrder {
    fn from(value: SerializedNullOrder) -> Self {
        match value {
            SerializedNullOrder::First => Self::First,
            SerializedNullOrder::Last => Self::Last,
        }
    }
}

/// Serializable missing/failed read ordering policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedMissingOrder {
    First,
    #[default]
    Last,
}

impl From<MissingOrder> for SerializedMissingOrder {
    fn from(value: MissingOrder) -> Self {
        match value {
            MissingOrder::First => Self::First,
            MissingOrder::Last => Self::Last,
        }
    }
}

impl From<SerializedMissingOrder> for MissingOrder {
    fn from(value: SerializedMissingOrder) -> Self {
        match value {
            SerializedMissingOrder::First => Self::First,
            SerializedMissingOrder::Last => Self::Last,
        }
    }
}

/// Serializable text collation policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedTextCollation {
    #[default]
    Binary,
    AsciiCaseInsensitive,
    UnicodeLowercaseInsensitive,
}

impl From<TextCollation> for SerializedTextCollation {
    fn from(value: TextCollation) -> Self {
        match value {
            TextCollation::Binary => Self::Binary,
            TextCollation::AsciiCaseInsensitive => Self::AsciiCaseInsensitive,
            TextCollation::UnicodeLowercaseInsensitive => Self::UnicodeLowercaseInsensitive,
        }
    }
}

impl From<SerializedTextCollation> for TextCollation {
    fn from(value: SerializedTextCollation) -> Self {
        match value {
            SerializedTextCollation::Binary => Self::Binary,
            SerializedTextCollation::AsciiCaseInsensitive => Self::AsciiCaseInsensitive,
            SerializedTextCollation::UnicodeLowercaseInsensitive => {
                Self::UnicodeLowercaseInsensitive
            }
        }
    }
}

/// Serializable state for a single column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnLayoutEntry {
    pub col_id: u32,
    pub visible: bool,
    pub pin: SerializedPinZone,
    /// Committed manual width override in subpixels; `None` preserves the column's responsive `WidthPolicy`.
    pub manual_width_subpx: Option<u32>,
}

/// Serializable state for a single sort key (preserving full comparison semantics).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortLayoutEntry {
    pub field_id: u32,
    #[serde(default)]
    pub direction: SerializedSortDirection,
    #[serde(default)]
    pub nulls: SerializedNullOrder,
    #[serde(default)]
    pub missing: SerializedMissingOrder,
    #[serde(default)]
    pub collation: SerializedTextCollation,
    pub compare_id: u16,
}

/// Serializable order of sibling group headings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedGroupSortPolicy {
    #[default]
    ByFirstMember,
    ByGroupValue(SerializedSortDirection),
}

impl From<GroupSortPolicy> for SerializedGroupSortPolicy {
    fn from(value: GroupSortPolicy) -> Self {
        match value {
            GroupSortPolicy::ByFirstMember => Self::ByFirstMember,
            GroupSortPolicy::ByGroupValue(direction) => Self::ByGroupValue(direction.into()),
        }
    }
}

impl From<SerializedGroupSortPolicy> for GroupSortPolicy {
    fn from(value: SerializedGroupSortPolicy) -> Self {
        match value {
            SerializedGroupSortPolicy::ByFirstMember => Self::ByFirstMember,
            SerializedGroupSortPolicy::ByGroupValue(direction) => {
                Self::ByGroupValue(direction.into())
            }
        }
    }
}

/// Persistent user-facing column, sort, and grouping configuration snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub version: u32,
    pub direction: SerializedLayoutDirection,
    pub columns: Vec<ColumnLayoutEntry>,
    pub sort: Vec<SortLayoutEntry>,
    pub group_by: Vec<u32>,
    pub group_sort: SerializedGroupSortPolicy,
}

/// Captures column layout, direction, grouping, and full sort policies.
pub fn capture_layout(engine: &GridEngine) -> LayoutSnapshot {
    let columns = engine
        .columns()
        .iter()
        .map(|col| ColumnLayoutEntry {
            col_id: col.id.0,
            visible: col.visible,
            pin: col.pin.into(),
            manual_width_subpx: engine.manual_width(col.id),
        })
        .collect();
    let sort = engine
        .query()
        .sort
        .keys
        .iter()
        .map(|k| SortLayoutEntry {
            field_id: k.field.0,
            direction: k.direction.into(),
            nulls: k.nulls.into(),
            missing: k.missing.into(),
            collation: k.collation.into(),
            compare_id: k.compare_id,
        })
        .collect();
    LayoutSnapshot {
        version: LAYOUT_SNAPSHOT_VERSION,
        direction: engine.viewport().direction.into(),
        columns,
        sort,
        group_by: engine
            .query()
            .group_by
            .iter()
            .map(|field| field.0)
            .collect(),
        group_sort: engine.query().group_sort.into(),
    }
}

/// Validates and applies a previously captured [`LayoutSnapshot`] to `engine`.
///
/// Rejects unsupported schema versions, duplicate column IDs, and zero width overrides
/// before mutating `engine`.
pub fn apply_layout(engine: &mut GridEngine, snapshot: &LayoutSnapshot) -> Result<(), GridError> {
    if snapshot.version != LAYOUT_SNAPSHOT_VERSION {
        return Err(GridError::InvalidInput);
    }
    if snapshot.group_by.len() > MAX_GROUP_DEPTH {
        return Err(gridloom_core::PlanError::GroupDepthLimit.into());
    }
    let mut seen_cols = BTreeSet::new();
    for entry in &snapshot.columns {
        if !seen_cols.insert(entry.col_id) {
            return Err(GridError::InvalidInput);
        }
        if entry.manual_width_subpx == Some(0) {
            return Err(GridError::InvalidInput);
        }
    }

    let mut target_index = 0;
    for entry in &snapshot.columns {
        let col_id = ColId(entry.col_id);
        if !engine.columns().iter().any(|c| c.id == col_id) {
            continue;
        }
        engine.reorder_column(col_id, target_index)?;
        target_index += 1;
        engine.set_column_visible(col_id, entry.visible)?;
        engine.set_column_pin(col_id, entry.pin.into())?;
        if let Some(width) = entry.manual_width_subpx {
            engine.set_column_width(col_id, width)?;
        } else {
            engine.clear_column_width(col_id)?;
        }
    }
    let keys = snapshot
        .sort
        .iter()
        .map(|s| SortKeySpec {
            field: FieldId(s.field_id),
            direction: s.direction.into(),
            nulls: s.nulls.into(),
            missing: s.missing.into(),
            collation: s.collation.into(),
            compare_id: s.compare_id,
        })
        .collect();
    engine.set_sort(SortSpec { keys });
    engine.set_group_by(snapshot.group_by.iter().copied().map(FieldId).collect())?;
    engine.set_group_sort_policy(snapshot.group_sort.into());
    engine.set_direction(snapshot.direction.into());
    Ok(())
}
