//! Grouped sales, sticky push-off, and an external aggregate footer in an RTL viewport.

use gridloom::prelude::*;

const PRODUCT: FieldId = FieldId(0);
const REVENUE: FieldId = FieldId(1);
const UNITS: FieldId = FieldId(2);
const REGION: FieldId = FieldId(3);
const FOOTER: SummaryId = SummaryId(1);

fn column(field: FieldId, pin: PinZone, width_px: u32) -> ColumnDef {
    ColumnDef {
        id: ColId(field.0 + 1),
        field,
        width: WidthPolicy::Fixed(width_px * SUBPX_PER_PX),
        min_subpx: 64 * SUBPX_PER_PX,
        max_subpx: 320 * SUBPX_PER_PX,
        pin,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    }
}

fn main() -> Result<(), GridError> {
    let sales = [
        ("North", "Bolts", 10, 2),
        ("North", "Washers", 20, 3),
        ("South", "Gears", 30, 4),
        ("South", "Springs", 40, 5),
        ("West", "Nuts", 50, 6),
        ("West", "Bearings", 60, 7),
    ];
    let source = SliceSource::new(SourceId(1), 1, &sales, |sale, field| match field {
        PRODUCT => CellValue::Text(sale.1),
        REVENUE => CellValue::Int(sale.2),
        UNITS => CellValue::Int(sale.3),
        REGION => CellValue::Text(sale.0),
        _ => CellValue::Null,
    });
    let mut engine = GridEngine::new(
        vec![
            column(PRODUCT, PinZone::Left, 100),
            column(REVENUE, PinZone::Center, 120),
            column(UNITS, PinZone::Center, 120),
            column(REGION, PinZone::Right, 80),
        ],
        24 * SUBPX_PER_PX,
    )?
    .with_direction(LayoutDirection::Rtl);
    engine.set_viewport(Viewport {
        width_subpx: 400 * SUBPX_PER_PX,
        height_subpx: 128 * SUBPX_PER_PX,
        header_row_height_subpx: 22 * SUBPX_PER_PX,
        scale: ScaleQ16::try_from_f32(1.25).expect("valid example scale"),
        max_sticky_depth: 1,
        ..engine.viewport()
    })?;
    engine.set_group_by(vec![REGION])?;
    engine.set_group_sort_policy(GroupSortPolicy::ByGroupValue(SortDirection::Ascending));
    engine.set_pinned_bottom_rows(vec![PinnedRowSpec::Summary(FOOTER)]);
    engine.prepare(&source, &mut EffectQueue::new(8))?;
    engine.set_row_height_override(gridloom::MeasureTarget::Summary(FOOTER), 28 * SUBPX_PER_PX)?;

    let requests = [
        (REVENUE, Aggregation::Sum),
        (PRODUCT, Aggregation::CountRows),
    ];
    let totals = engine.footer_aggregates(&source, &requests)?;
    assert_eq!(totals, [OwnedValue::Float(210.0), OwnedValue::UInt(6)]);
    let facets = engine.column_facets(&source, REGION)?;
    assert_eq!(facets.unique_counts.len(), 3);

    engine.scroll_to(SubPx::ZERO, SubPx::from_px(65), AnchorMode::ExplicitJump);
    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements()?);
    let frame = engine.project_into(&mut buffers)?;
    assert_eq!(frame.direction, LayoutDirection::Rtl);
    assert_eq!(frame.sticky_inset_subpx, 7 * i64::from(SUBPX_PER_PX));
    let HitHint::GroupHeader {
        group_id,
        sticky: true,
        ..
    } = engine.hit_hint_for(&source, &frame, 0, frame.body_clip_y.0)?
    else {
        panic!("the outgoing North group should still be hittable");
    };
    let group_totals = engine.group_aggregates(&source, group_id, &requests)?;
    assert_eq!(group_totals, [OwnedValue::Float(30.0), OwnedValue::UInt(2)]);
    assert_eq!(
        frame.pinned_bottom_rows[0].key,
        Some(DisplayKey::Summary(FOOTER))
    );
    let footer_hit = engine.hit_test(&frame, 0, frame.pinned_bottom_clip_y.0);
    assert!(engine.resolve_hit(&source, footer_hit)?.is_none());

    println!(
        "Outgoing group {:?}: {group_totals:?}; sticky height: {} device px",
        engine.group_path(group_id),
        frame.phys_sticky_inset
    );
    println!("Region facets: {:?}", facets.unique_counts);
    println!(
        "Pinned summary {FOOTER:?}: {totals:?} at pixels {:?}",
        frame.pinned_bottom_clip_y
    );
    Ok(())
}
