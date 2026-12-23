//! Versioned `serde` layout snapshot capture and lossless restoration (`--features serde`).

use gridloom::prelude::*;

fn main() -> Result<(), GridError> {
    let columns = vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 80 * SUBPX_PER_PX,
            max_subpx: 600 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(3),
            field: FieldId(2),
            width: WidthPolicy::Fixed(90 * SUBPX_PER_PX),
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 300 * SUBPX_PER_PX,
            pin: PinZone::Right,
            visible: true,
            pin_priority: 5,
            flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];

    let mut engine = GridEngine::new(columns, 24 * SUBPX_PER_PX)?;
    engine.set_viewport(Viewport {
        width_subpx: 640 * SUBPX_PER_PX,
        height_subpx: 300 * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    })?;

    // Customize column widths, visibility, and sort order; leave ColId(2) Flex policy untouched.
    engine.set_column_width(ColId(1), 180 * SUBPX_PER_PX)?;
    engine.set_column_visible(ColId(3), false)?;
    engine.set_sort(SortSpec {
        keys: vec![SortKeySpec {
            field: FieldId(1),
            collation: TextCollation::UnicodeLowercaseInsensitive,
            compare_id: 17,
            ..SortKeySpec::default()
        }],
    });
    engine.set_direction(LayoutDirection::Rtl);
    engine.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
    engine.set_group_key_mode(GroupKeyMode::TypedExact);
    engine.set_group_by(vec![FieldId(0), FieldId(2)])?;
    engine.set_group_sort_policy(GroupSortPolicy::ByGroupValue(SortDirection::Descending));

    let snapshot = capture_layout(&engine);
    let json = serde_json::to_string_pretty(&snapshot).expect("serialize layout snapshot");
    println!("Captured LayoutSnapshot JSON:\n{json}");

    // Mutate layout away from the saved state, then restore losslessly from JSON.
    engine.set_column_width(ColId(1), 90 * SUBPX_PER_PX)?;
    engine.set_column_width(ColId(2), 200 * SUBPX_PER_PX)?;
    engine.set_column_visible(ColId(3), true)?;
    engine.set_sort(SortSpec::default());
    engine.set_direction(LayoutDirection::Ltr);
    engine.set_group_by(Vec::new())?;
    engine.set_group_sort_policy(GroupSortPolicy::ByFirstMember);

    let parsed: LayoutSnapshot = serde_json::from_str(&json).expect("deserialize layout snapshot");
    apply_layout(&mut engine, &parsed)?;

    assert_eq!(engine.manual_width(ColId(1)), Some(180 * SUBPX_PER_PX));
    assert_eq!(
        engine.manual_width(ColId(2)),
        None,
        "responsive Flex policy must stay unpinned after restore"
    );
    assert_eq!(capture_layout(&engine), snapshot);
    let mut table = TableView::new(engine.columns().to_vec(), 20 * SUBPX_PER_PX)?;
    apply_table_layout(&mut table, &parsed)?;
    assert_eq!(
        capture_table_layout(&table).presentation,
        snapshot.presentation
    );
    println!("Restored responsive width, RTL direction, grouping, and the custom sort key.");
    Ok(())
}
