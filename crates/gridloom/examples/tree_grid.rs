//! DAG-safe `TreeGrid` with shared entities (`RowId` vs `OccurrenceId`) and reversible filtering.

use gridloom::prelude::*;

fn main() -> Result<(), GridError> {
    let mut tree = OwnedTreeSource::new(SourceId(2), 2);

    // Distinct write entities (RowId); `shared_lib` is mounted under two independent paths.
    let root_app = tree.insert_entity(vec![
        OwnedValue::Text("app".into()),
        OwnedValue::Text("workspace".into()),
    ]);
    let dir_client = tree.insert_entity(vec![
        OwnedValue::Text("client".into()),
        OwnedValue::Text("crate".into()),
    ]);
    let dir_server = tree.insert_entity(vec![
        OwnedValue::Text("server".into()),
        OwnedValue::Text("crate".into()),
    ]);
    let shared_proto = tree.insert_entity(vec![
        OwnedValue::Text("protocol.rs".into()),
        OwnedValue::Text("shared".into()),
    ]);

    let occ_root = tree.attach_occurrence(root_app, None, 0);
    let occ_client = tree.attach_occurrence(dir_client, Some(occ_root), 0);
    let occ_server = tree.attach_occurrence(dir_server, Some(occ_root), 1);
    let occ_proto_client = tree.attach_occurrence(shared_proto, Some(occ_client), 0);
    let occ_proto_server = tree.attach_occurrence(shared_proto, Some(occ_server), 0);
    assert_ne!(occ_proto_client, occ_proto_server);

    let columns = vec![
        ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(220 * SUBPX_PER_PX),
            min_subpx: 120 * SUBPX_PER_PX,
            max_subpx: 500 * SUBPX_PER_PX,
            pin: PinZone::Left,
            visible: true,
            pin_priority: 10,
            flags: ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
        ColumnDef {
            id: ColId(2),
            field: FieldId(1),
            width: WidthPolicy::Flex { weight: 1 },
            min_subpx: 100 * SUBPX_PER_PX,
            max_subpx: 500 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::RESIZABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        },
    ];

    let mut engine =
        GridEngine::new(columns, 26 * SUBPX_PER_PX)?.with_tree_expand_depth(ExpandDepth::Levels(1));
    let mut effects = EffectQueue::new(32);

    // 1. Expand only `client`, leaving `server` collapsed.
    engine.prepare(&tree, &mut effects)?;
    engine.toggle_expand(occ_client);
    engine.prepare(&tree, &mut effects)?;
    println!("Base view (only `client` expanded):");
    print_tree(&engine, &tree);

    // 2. Filter for "protocol": auto-expands ancestors (`server` too!) without clobbering base intent.
    engine.set_parent_match_policy(ParentMatchPolicy::IncludeSubtree);
    engine.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(0),
            op: FilterOp::ContainsAsciiInsensitive("protocol".into()),
        },
    )));
    engine.prepare(&tree, &mut effects)?;
    println!("\nFiltered view (`protocol` matches both DAG occurrences):");
    print_tree(&engine, &tree);

    // 3. Clearing the filter restores exact base expansion (`client` expanded, `server` collapsed).
    engine.set_filter(None);
    engine.prepare(&tree, &mut effects)?;
    println!("\nRestored base view (filter is 100% reversible):");
    print_tree(&engine, &tree);

    Ok(())
}

fn print_tree(engine: &GridEngine, tree: &OwnedTreeSource) {
    for node in engine.prepared().expect("prepared tree").tree_nodes() {
        let indent = "  ".repeat(usize::from(node.depth));
        let glyph = if !node.has_children() {
            "-"
        } else if node.expanded {
            "v"
        } else {
            ">"
        };
        let label = match tree.cell(node.row, FieldId(0)).value() {
            Some(CellValue::Text(text)) => text,
            _ => "?",
        };
        println!(
            "  {indent}{glyph} {label} (row={}, occ={})",
            node.row.0, node.occurrence.0
        );
    }
}
