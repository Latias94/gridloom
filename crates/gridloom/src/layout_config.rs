//! Optional `serde`-serializable layout configuration snapshots.
//!
//! Keeps serialization cleanly outside `gridloom-core` so the core kernel stays
//! zero-dependency.

use alloc::vec::Vec;
use serde::{Deserialize, Serialize};

use gridloom_core::{
    ColId, FieldId, GridEngine, GridError, PinZone, SortDirection, SortKeySpec, SortSpec,
};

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

/// Serializable state for a single column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnLayoutEntry {
    pub col_id: u32,
    pub visible: bool,
    pub pin: SerializedPinZone,
    pub width_subpx: Option<u32>,
}

/// Serializable state for a single sort key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortLayoutEntry {
    pub field_id: u32,
    pub descending: bool,
}

/// Persistent user-facing column and sort configuration snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub version: u32,
    pub columns: Vec<ColumnLayoutEntry>,
    pub sort: Vec<SortLayoutEntry>,
}

/// Captures the current column order, visibility, pin zones, widths, and sort keys from `engine`.
pub fn capture_layout(engine: &GridEngine) -> LayoutSnapshot {
    let solved = engine.solved_columns();
    let columns = engine
        .columns()
        .iter()
        .map(|col| {
            let width_subpx = solved
                .col_index_by_id(col.id)
                .map(|idx| solved.cols[idx].width_subpx);
            ColumnLayoutEntry {
                col_id: col.id.0,
                visible: col.visible,
                pin: col.pin.into(),
                width_subpx,
            }
        })
        .collect();
    let sort = engine
        .query()
        .sort
        .keys
        .iter()
        .map(|k| SortLayoutEntry {
            field_id: k.field.0,
            descending: k.direction == SortDirection::Descending,
        })
        .collect();
    LayoutSnapshot {
        version: 1,
        columns,
        sort,
    }
}

/// Applies a previously captured [`LayoutSnapshot`] to `engine`, ignoring unknown columns cleanly.
pub fn apply_layout(engine: &mut GridEngine, snapshot: &LayoutSnapshot) -> Result<(), GridError> {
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
        if let Some(width) = entry.width_subpx
            && width > 0
        {
            engine.set_column_width(col_id, width)?;
        }
    }
    let keys = snapshot
        .sort
        .iter()
        .map(|s| SortKeySpec {
            field: FieldId(s.field_id),
            direction: if s.descending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            },
            ..SortKeySpec::default()
        })
        .collect();
    engine.set_sort(SortSpec { keys });
    Ok(())
}
