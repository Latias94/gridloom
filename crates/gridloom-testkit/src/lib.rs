#![forbid(unsafe_code)]
//! Reference oracles, deterministic dual-host replay harness, and fixture builders for `gridloom`.

pub mod oracle;
pub mod replay;

use gridloom_core::{
    ColId, ColumnDef, ColumnFlags, ColumnGroup, ColumnGroupChild, FieldId, HeaderId, PinZone,
    SUBPX_PER_PX, WidthPolicy,
};

/// Builds a standard 3-pane (Left + Center + Right) column fixture with sortable & editable fields.
pub fn standard_pinned_columns(center_count: u32) -> Vec<ColumnDef> {
    let mut cols = Vec::with_capacity(center_count as usize + 2);
    cols.push(ColumnDef {
        id: ColId(1),
        field: FieldId(0),
        width: WidthPolicy::Fixed(96 * SUBPX_PER_PX),
        min_subpx: 48 * SUBPX_PER_PX,
        max_subpx: 300 * SUBPX_PER_PX,
        pin: PinZone::Left,
        visible: true,
        pin_priority: 20,
        flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE | ColumnFlags::TREE_PRIMARY,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    });
    for i in 0..center_count {
        cols.push(ColumnDef {
            id: ColId(2 + i),
            field: FieldId(1 + i),
            width: if i == 0 {
                WidthPolicy::Flex { weight: 2 }
            } else {
                WidthPolicy::Fixed(110 * SUBPX_PER_PX)
            },
            min_subpx: 48 * SUBPX_PER_PX,
            max_subpx: 480 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE
                | ColumnFlags::FILTERABLE
                | ColumnFlags::EDITABLE
                | ColumnFlags::RESIZABLE
                | ColumnFlags::REORDERABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: Some(1),
        });
    }
    cols.push(ColumnDef {
        id: ColId(2 + center_count),
        field: FieldId(1 + center_count),
        width: WidthPolicy::Fixed(88 * SUBPX_PER_PX),
        min_subpx: 48 * SUBPX_PER_PX,
        max_subpx: 260 * SUBPX_PER_PX,
        pin: PinZone::Right,
        visible: true,
        pin_priority: 10,
        flags: ColumnFlags::SORTABLE | ColumnFlags::EDITABLE | ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: Some(1),
    });
    cols
}

/// Builds a two-level multi-zone header group matching [`standard_pinned_columns`].
pub fn sample_header_groups(center_count: u32) -> Vec<ColumnGroup> {
    let mut children = Vec::with_capacity(center_count as usize + 2);
    children.push(ColumnGroupChild::Leaf(ColId(1)));
    for i in 0..center_count {
        children.push(ColumnGroupChild::Leaf(ColId(2 + i)));
    }
    children.push(ColumnGroupChild::Leaf(ColId(2 + center_count)));
    vec![ColumnGroup {
        id: HeaderId(100),
        children,
    }]
}
