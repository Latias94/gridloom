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
    ColId, ColumnDef, ColumnLayoutItemPatch, ColumnLayoutPatch, ExpandDepth, FieldId,
    FilterExpandPolicy, GridEngine, GridError, GroupKeyMode, GroupSortPolicy, HorizontalAnchorMode,
    LayoutDirection, MAX_GROUP_DEPTH, MissingOrder, NullOrder, PinDemotionPolicy, PinZone,
    ProjectionMode, QuerySpec, SortDirection, SortKeySpec, SortSpec, TableView, TextCollation,
};

/// Current layout snapshot schema version.
pub const LAYOUT_SNAPSHOT_VERSION: u32 = 6;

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

mod view_state;
pub use view_state::*;

/// Serializable counterpart of [`PinDemotionPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedPinDemotionPolicy {
    PreserveCenter(u64),
    Never,
}
impl From<PinDemotionPolicy> for SerializedPinDemotionPolicy {
    fn from(value: PinDemotionPolicy) -> Self {
        match value {
            PinDemotionPolicy::PreserveCenter(n) => Self::PreserveCenter(n),
            PinDemotionPolicy::Never => Self::Never,
        }
    }
}
impl From<SerializedPinDemotionPolicy> for PinDemotionPolicy {
    fn from(value: SerializedPinDemotionPolicy) -> Self {
        match value {
            SerializedPinDemotionPolicy::PreserveCenter(n) => Self::PreserveCenter(n),
            SerializedPinDemotionPolicy::Never => Self::Never,
        }
    }
}
/// Serializable counterpart of [`HorizontalAnchorMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedHorizontalAnchorMode {
    ClampOnly,
    KeepLeadingCenterColumn,
}
impl From<HorizontalAnchorMode> for SerializedHorizontalAnchorMode {
    fn from(value: HorizontalAnchorMode) -> Self {
        match value {
            HorizontalAnchorMode::ClampOnly => Self::ClampOnly,
            HorizontalAnchorMode::KeepLeadingCenterColumn => Self::KeepLeadingCenterColumn,
        }
    }
}
impl From<SerializedHorizontalAnchorMode> for HorizontalAnchorMode {
    fn from(value: SerializedHorizontalAnchorMode) -> Self {
        match value {
            SerializedHorizontalAnchorMode::ClampOnly => Self::ClampOnly,
            SerializedHorizontalAnchorMode::KeepLeadingCenterColumn => {
                Self::KeepLeadingCenterColumn
            }
        }
    }
}
/// Serializable counterpart of [`ProjectionMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedProjectionMode {
    Local,
    RemotePassthrough,
}
impl From<ProjectionMode> for SerializedProjectionMode {
    fn from(value: ProjectionMode) -> Self {
        match value {
            ProjectionMode::Local => Self::Local,
            ProjectionMode::RemotePassthrough => Self::RemotePassthrough,
        }
    }
}
impl From<SerializedProjectionMode> for ProjectionMode {
    fn from(value: SerializedProjectionMode) -> Self {
        match value {
            SerializedProjectionMode::Local => Self::Local,
            SerializedProjectionMode::RemotePassthrough => Self::RemotePassthrough,
        }
    }
}
/// Serializable counterpart of [`GroupKeyMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedGroupKeyMode {
    NumericCoalesce,
    TypedExact,
}
impl From<GroupKeyMode> for SerializedGroupKeyMode {
    fn from(value: GroupKeyMode) -> Self {
        match value {
            GroupKeyMode::NumericCoalesce => Self::NumericCoalesce,
            GroupKeyMode::TypedExact => Self::TypedExact,
        }
    }
}
impl From<SerializedGroupKeyMode> for GroupKeyMode {
    fn from(value: SerializedGroupKeyMode) -> Self {
        match value {
            SerializedGroupKeyMode::NumericCoalesce => Self::NumericCoalesce,
            SerializedGroupKeyMode::TypedExact => Self::TypedExact,
        }
    }
}
/// Serializable counterpart of [`ExpandDepth`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedExpandDepth {
    None,
    All,
    Levels(u32),
}
impl From<ExpandDepth> for SerializedExpandDepth {
    fn from(value: ExpandDepth) -> Self {
        match value {
            ExpandDepth::None => Self::None,
            ExpandDepth::All => Self::All,
            ExpandDepth::Levels(n) => Self::Levels(n),
        }
    }
}
impl From<SerializedExpandDepth> for ExpandDepth {
    fn from(value: SerializedExpandDepth) -> Self {
        match value {
            SerializedExpandDepth::None => Self::None,
            SerializedExpandDepth::All => Self::All,
            SerializedExpandDepth::Levels(n) => Self::Levels(n),
        }
    }
}
/// Serializable counterpart of [`FilterExpandPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedFilterExpandPolicy {
    AutoExpandAncestors,
    PreserveExpansion,
}
impl From<FilterExpandPolicy> for SerializedFilterExpandPolicy {
    fn from(value: FilterExpandPolicy) -> Self {
        match value {
            FilterExpandPolicy::AutoExpandAncestors => Self::AutoExpandAncestors,
            FilterExpandPolicy::PreserveExpansion => Self::PreserveExpansion,
        }
    }
}
impl From<SerializedFilterExpandPolicy> for FilterExpandPolicy {
    fn from(value: SerializedFilterExpandPolicy) -> Self {
        match value {
            SerializedFilterExpandPolicy::AutoExpandAncestors => Self::AutoExpandAncestors,
            SerializedFilterExpandPolicy::PreserveExpansion => Self::PreserveExpansion,
        }
    }
}

/// Portable layout preferences shared by grids and fixed-height tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentationSnapshot {
    pub default_row_height_subpx: Option<u32>,
    pub pin_demotion_policy: SerializedPinDemotionPolicy,
    pub horizontal_anchor_mode: SerializedHorizontalAnchorMode,
    pub projection_mode: SerializedProjectionMode,
    pub group_key_mode: SerializedGroupKeyMode,
}

/// Tree defaults. Occurrence-specific disclosure belongs to the source's view state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeLayoutSnapshot {
    pub expand_depth: SerializedExpandDepth,
    pub filter_expand_policy: SerializedFilterExpandPolicy,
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
    #[serde(default)]
    pub presentation: Option<PresentationSnapshot>,
    #[serde(default)]
    pub tree: Option<TreeLayoutSnapshot>,
}

fn capture(
    columns: &[ColumnDef],
    manual_width: impl Fn(ColId) -> Option<u32>,
    query: &QuerySpec,
    direction: LayoutDirection,
    height: u32,
    policy: PinDemotionPolicy,
    anchor: HorizontalAnchorMode,
) -> LayoutSnapshot {
    let columns = columns
        .iter()
        .map(|col| ColumnLayoutEntry {
            col_id: col.id.0,
            visible: col.visible,
            pin: col.pin.into(),
            manual_width_subpx: manual_width(col.id),
        })
        .collect();
    let sort = query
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
        direction: direction.into(),
        columns,
        sort,
        group_by: query.group_by.iter().map(|field| field.0).collect(),
        group_sort: query.group_sort.into(),
        presentation: Some(PresentationSnapshot {
            default_row_height_subpx: Some(height),
            pin_demotion_policy: policy.into(),
            horizontal_anchor_mode: anchor.into(),
            projection_mode: query.projection_mode.into(),
            group_key_mode: query.group_key_mode.into(),
        }),
        tree: None,
    }
}

/// Captures the portable layout, including tree defaults.
pub fn capture_layout(engine: &GridEngine) -> LayoutSnapshot {
    let mut snapshot = capture(
        engine.columns(),
        |id| engine.manual_width(id),
        engine.query(),
        engine.viewport().direction,
        engine.default_row_height_subpx(),
        engine.pin_demotion_policy(),
        engine.horizontal_anchor_mode(),
    );
    snapshot.tree = Some(TreeLayoutSnapshot {
        expand_depth: engine.tree_expand_depth().into(),
        filter_expand_policy: engine.filter_expand_policy().into(),
    });
    snapshot
}

/// Captures a table layout without tree settings.
pub fn capture_table_layout(table: &TableView) -> LayoutSnapshot {
    capture(
        table.columns(),
        |id| table.manual_width(id),
        table.query(),
        table.viewport().direction,
        table.default_row_height_subpx(),
        table.pin_demotion_policy(),
        table.horizontal_anchor_mode(),
    )
}

impl LayoutSnapshot {
    fn validate(
        &self,
        columns: &[ColumnDef],
        query: &QuerySpec,
    ) -> Result<(ColumnLayoutPatch, QuerySpec), GridError> {
        if self.version != LAYOUT_SNAPSHOT_VERSION {
            return Err(GridError::InvalidInput);
        }
        if self.group_by.len() > MAX_GROUP_DEPTH {
            return Err(gridloom_core::PlanError::GroupDepthLimit.into());
        }
        if self.presentation.and_then(|p| p.default_row_height_subpx) == Some(0) {
            return Err(GridError::InvalidInput);
        }
        let existing: BTreeSet<_> = columns.iter().map(|c| c.id).collect();
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        for entry in &self.columns {
            let col_id = ColId(entry.col_id);
            if !seen.insert(col_id) || entry.manual_width_subpx == Some(0) {
                return Err(GridError::InvalidInput);
            }
            if existing.contains(&col_id) {
                items.push(ColumnLayoutItemPatch {
                    col_id,
                    visible: Some(entry.visible),
                    pin: Some(entry.pin.into()),
                    manual_width_subpx: Some(entry.manual_width_subpx),
                });
            }
        }
        let patch = ColumnLayoutPatch {
            order: Some(items.iter().map(|i| i.col_id).collect()),
            items,
            direction: Some(self.direction.into()),
            pin_demotion_policy: self.presentation.map(|p| p.pin_demotion_policy.into()),
        };
        let keys = self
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
        let mut next = QuerySpec {
            sort: SortSpec { keys },
            group_by: self.group_by.iter().copied().map(FieldId).collect(),
            group_sort: self.group_sort.into(),
            ..query.clone()
        };
        if let Some(p) = self.presentation {
            next.projection_mode = p.projection_mode.into();
            next.group_key_mode = p.group_key_mode.into();
        }
        Ok((patch, next))
    }
}

/// Validates all entries before applying known columns in one transaction.
/// A conflicting edit leaves the query and presentation untouched.
pub fn apply_layout(engine: &mut GridEngine, snapshot: &LayoutSnapshot) -> Result<(), GridError> {
    let (patch, query) = snapshot.validate(engine.columns(), engine.query())?;
    engine.apply_column_layout_with_default_height(
        &patch,
        snapshot
            .presentation
            .and_then(|p| p.default_row_height_subpx),
    )?;
    if let Some(p) = snapshot.presentation {
        engine.set_horizontal_anchor_mode(p.horizontal_anchor_mode.into());
    }
    engine.set_query(query)?;
    if let Some(tree) = snapshot.tree {
        engine.set_tree_expand_depth(tree.expand_depth.into());
        engine.set_filter_expand_policy(tree.filter_expand_policy.into());
    }
    Ok(())
}

/// Restores the shared portion of a layout, skipping tree defaults and unknown columns.
pub fn apply_table_layout(
    table: &mut TableView,
    snapshot: &LayoutSnapshot,
) -> Result<(), GridError> {
    let (patch, query) = snapshot.validate(table.columns(), table.query())?;
    if let Some(height) = snapshot
        .presentation
        .and_then(|p| p.default_row_height_subpx)
    {
        gridloom_core::RowAxis::from_overrides(table.row_axis().len(), height, &[])?;
    }
    table.apply_column_layout(&patch)?;
    if let Some(p) = snapshot.presentation {
        if let Some(height) = p.default_row_height_subpx {
            table.set_default_row_height(height)?;
        }
        table.set_horizontal_anchor_mode(p.horizontal_anchor_mode.into());
    }
    table.set_query(query)?;
    Ok(())
}
