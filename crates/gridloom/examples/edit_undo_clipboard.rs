//! End-to-end interactive editing, Grid-owned OCC Undo/Redo, and TSV clipboard export/paste.

use gridloom::prelude::*;
use gridloom::{BoundedStringSink, parse_tsv};

fn main() -> Result<(), GridError> {
    let mut table = OwnedTableSource::new(SourceId(7), 2);
    let r1 = table.insert_row(vec![
        OwnedValue::Text("alpha".into()),
        OwnedValue::Text("100".into()),
    ]);
    let r2 = table.insert_row(vec![
        OwnedValue::Text("beta".into()),
        OwnedValue::Text("250".into()),
    ]);

    let columns = vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(140 * SUBPX_PER_PX),
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
            min_subpx: 60 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::EDITABLE | ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];

    let mut engine = GridEngine::new(columns, 28 * SUBPX_PER_PX)?.with_history_owner(
        HistoryOwner::Grid(HistoryBudget {
            max_entries: 64,
            max_bytes: 256 * 1024,
            version_scope: VersionScope::Row,
        }),
    );
    engine.set_viewport(Viewport {
        width_subpx: 400 * SUBPX_PER_PX,
        height_subpx: 200 * SUBPX_PER_PX,
        header_row_height_subpx: 28 * SUBPX_PER_PX,
        scale: ScaleQ16::ONE,
        ..Viewport::default()
    })?;

    let mut effects = EffectQueue::new(32);
    engine.prepare(&table, &mut effects)?;
    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements()?);
    let snapshot = engine.project_into(&mut buffers)?;

    // 1. Click cell (0, 0), navigate right with ArrowRight, and open edit overlay with F2.
    let cell00 = engine.hit_hint_for(&table, &snapshot, 20, 40)?;
    engine.reduce(
        Input::PointerDown {
            pointer: PointerId(1),
            x_subpx: 20 * i64::from(SUBPX_PER_PX),
            y_subpx: 40 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            click_count: 1,
            modifiers: Modifiers::NONE,
        },
        cell00,
        &mut effects,
    )?;
    engine.reduce(
        Input::PointerUp {
            pointer: PointerId(1),
            x_subpx: 20 * i64::from(SUBPX_PER_PX),
            y_subpx: 40 * i64::from(SUBPX_PER_PX),
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
        cell00,
        &mut effects,
    )?;
    engine.reduce(
        Input::KeyDown {
            key: KeyCode::ArrowRight,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )?;

    let nav_hit = engine.focus_hit_hint(&table)?;
    effects.clear();
    engine.reduce(
        Input::KeyDown {
            key: KeyCode::F2,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        nav_hit,
        &mut effects,
    )?;

    // Host initializes the edit overlay from the same read lease, types "175", and validates.
    let edit = engine.interaction().edit.as_ref().expect("open edit");
    let (session_id, target) = (edit.session_id, edit.target);
    let original = table
        .cell(target.row, target.field)
        .value()
        .expect("cell value")
        .to_owned_value();
    assert!(engine.initialize_edit(session_id, target, original));

    engine.reduce(
        Input::TextInput {
            session_id,
            text: "175",
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )?;
    effects.clear();
    engine.reduce(
        Input::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers::NONE,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )?;
    let (draft_rev, req_id) = effects
        .as_slice()
        .iter()
        .find_map(|effect| match *effect {
            Effect::RequestValidation {
                draft_rev, req_id, ..
            } => Some((draft_rev, req_id)),
            _ => None,
        })
        .expect("validation request");

    effects.clear();
    engine.reduce(
        Input::ValidationReply {
            session_id,
            draft_rev,
            req_id,
            valid: true,
        },
        HitHint::Empty,
        &mut effects,
    )?;
    settle_in_flight_writes(&mut engine, &mut table, &mut effects)?;
    println!("After edit: row 1 col 2 = {:?}", table.cell(r1, FieldId(1)));

    // 2. Ctrl+Z Undo and Ctrl+Y Redo through GridEngine's anti-ABA OCC history stack.
    effects.clear();
    engine.reduce(
        Input::KeyDown {
            key: KeyCode::Undo,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )?;
    settle_in_flight_writes(&mut engine, &mut table, &mut effects)?;
    println!("After Undo: row 1 col 2 = {:?}", table.cell(r1, FieldId(1)));

    effects.clear();
    engine.reduce(
        Input::KeyDown {
            key: KeyCode::Redo,
            modifiers: Modifiers::CTRL,
            ime_composing: false,
        },
        HitHint::Empty,
        &mut effects,
    )?;
    settle_in_flight_writes(&mut engine, &mut table, &mut effects)?;
    println!("After Redo: row 1 col 2 = {:?}", table.cell(r1, FieldId(1)));

    // 3. Export range as TSV, parse pasted block, and submit an atomic batch paste write.
    engine.prepare(&table, &mut effects)?;
    let mut tsv = BoundedStringSink::new(4096);
    engine.export_range_tsv(
        &table,
        engine.current_token(),
        CellRange::from_corners(0, 0, 1, 1),
        TsvDialect::Quoted,
        &mut tsv,
    )?;
    println!("Exported TSV:\n{}", tsv.as_str());

    let parsed = parse_tsv("gamma\t300\ndelta\t400", TsvDialect::Quoted, 64)?;
    let patches = engine.plan_paste_patches(
        &table,
        engine.current_token(),
        (ViewRank(0), 0),
        &parsed,
        DuplicateTargetPolicy::RejectConflict,
        SyntheticRowPastePolicy::Reject,
    )?;
    effects.clear();
    engine.submit_paste_write(patches, true, &mut effects)?;
    settle_in_flight_writes(&mut engine, &mut table, &mut effects)?;
    println!(
        "After atomic paste: r1=({:?}, {:?}), r2=({:?}, {:?})",
        table.cell(r1, FieldId(0)).value(),
        table.cell(r1, FieldId(1)).value(),
        table.cell(r2, FieldId(0)).value(),
        table.cell(r2, FieldId(1)).value(),
    );
    Ok(())
}

fn settle_in_flight_writes(
    engine: &mut GridEngine,
    table: &mut OwnedTableSource,
    effects: &mut EffectQueue,
) -> Result<(), GridError> {
    let apply_ops: Vec<(TxId, bool)> = effects
        .as_slice()
        .iter()
        .filter_map(|effect| match *effect {
            Effect::ApplyWrite { tx_id, atomic } => Some((tx_id, atomic)),
            _ => None,
        })
        .collect();
    for (tx_id, atomic) in apply_ops {
        let patches = engine
            .interaction()
            .in_flight
            .get(tx_id)
            .expect("in-flight write")
            .patches
            .clone();
        let outcome = table.apply_patches(&patches, atomic);
        effects.clear();
        engine.reduce(
            Input::WriteReply { tx_id, outcome },
            HitHint::Empty,
            effects,
        )?;
    }
    Ok(())
}
