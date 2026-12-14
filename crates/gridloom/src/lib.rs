#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
//! Pure-Rust headless Data Grid & `TreeGrid` engine.
//!
//! `gridloom` re-exports the zero-dependency `#![no_std]` [`gridloom_core`] kernel
//! and adds ergonomic in-memory data sources ([`SliceSource`], [`OwnedTableSource`],
//! [`OwnedTreeSource`]) plus optional `serde` layout configuration snapshots.
//!
//! # Quick Start
//!
//! ```rust
//! use gridloom::{
//!     CellValue, ColId, ColumnDef, ColumnFlags, FieldId, FrameBuffers, PinZone,
//!     SUBPX_PER_PX, SliceSource, SourceId, TableView, WidthPolicy,
//! };
//!
//! struct Item { id: i64, name: &'static str }
//! let items = [Item { id: 2, name: "beta" }, Item { id: 1, name: "alpha" }];
//! let source = SliceSource::new(SourceId(1), 1, &items, |row, field| match field.0 {
//!     0 => CellValue::Int(row.id),
//!     _ => CellValue::Text(row.name),
//! });
//!
//! let cols = vec![ColumnDef {
//!     id: ColId(1),
//!     field: FieldId(0),
//!     width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
//!     min_subpx: 40 * SUBPX_PER_PX,
//!     max_subpx: 400 * SUBPX_PER_PX,
//!     pin: PinZone::Center,
//!     visible: true,
//!     pin_priority: 0,
//!     flags: ColumnFlags::SORTABLE,
//!     format_id: 0,
//!     compare_id: 0,
//!     editor_id: None,
//! }];
//! let mut table = TableView::new(cols, 24 * SUBPX_PER_PX).unwrap();
//! table.toggle_sort(ColId(1), false);
//! table.prepare(&source).unwrap();
//! let mut buffers = FrameBuffers::with_requirements(table.frame_requirements().unwrap());
//! let snapshot = table.project_into(&mut buffers).unwrap();
//! assert_eq!(snapshot.rows.len(), 2);
//! ```

extern crate alloc;

pub use gridloom_core::*;

#[cfg(feature = "serde")]
pub mod layout_config;
pub mod sources;

#[cfg(feature = "serde")]
pub use layout_config::{
    ColumnLayoutEntry, LayoutSnapshot, SerializedPinZone, SortLayoutEntry, apply_layout,
    capture_layout,
};
pub use sources::{OwnedTableSource, OwnedTreeSource, SliceSource};

/// Common types needed by most `gridloom` consumers.
pub mod prelude {
    pub use crate::sources::{OwnedTableSource, OwnedTreeSource, SliceSource};
    pub use gridloom_core::{
        AnchorMode, CellPatch, CellRange, CellValue, ColId, ColumnDef, ColumnFlags, ColumnGroup,
        ColumnGroupChild, DataSource, DisplayKey, DuplicateTargetPolicy, Effect, EffectQueue,
        ExpandDepth, FieldId, FilterExpr, FilterId, FilterOp, FrameBuffers, GridEngine, GridError,
        GridViewSnapshot, HeaderId, HistoryBudget, HistoryOwner, HitHint, HitTarget, Input,
        KeyCode, Modifiers, OccurrenceId, OwnedValue, ParentMatchPolicy, PinZone, PointerButton,
        PointerId, QuerySpec, Read, RecordVersion, RowId, SUBPX_PER_PX, ScaleQ16, SortDirection,
        SortKeySpec, SortSpec, SourceId, SubPx, TableView, TreeTopologySource, TsvDialect,
        ViewRank, Viewport, WidthPolicy, WriteOutcome,
    };
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec};

    use super::*;

    #[test]
    fn owned_table_source_enforces_anti_aba_and_atomic_occ() {
        let mut table = OwnedTableSource::new(SourceId(1), 2);
        let r1 = table.insert_row(vec![OwnedValue::Int(1), OwnedValue::Text(Box::from("a"))]);
        let r2 = table.insert_row(vec![OwnedValue::Int(2), OwnedValue::Text(Box::from("b"))]);
        assert!(table.remove_row(r1));
        let r3 = table.insert_row(vec![OwnedValue::Int(3), OwnedValue::Text(Box::from("c"))]);
        assert_ne!(r1, r3, "deleted RowId must never be recycled");

        // Atomic batch: r2 succeeds, r1 is deleted -> entire batch must conflict with zero mutation!
        let outcome = table.apply_patches(
            &[
                CellPatch {
                    target: WriteTarget {
                        source: SourceId(1),
                        row: r2,
                        field: FieldId(1),
                        expected_version: RecordVersion(1),
                    },
                    before: OwnedValue::Text(Box::from("b")),
                    after: OwnedValue::Text(Box::from("mutated")),
                },
                CellPatch {
                    target: WriteTarget {
                        source: SourceId(1),
                        row: r1,
                        field: FieldId(1),
                        expected_version: RecordVersion(1),
                    },
                    before: OwnedValue::Text(Box::from("a")),
                    after: OwnedValue::Text(Box::from("ghost")),
                },
            ],
            true,
        );
        assert!(matches!(
            outcome,
            WriteOutcome::Conflict {
                target: WriteTarget { row, .. },
                actual_version: None,
            } if row == r1
        ));
        assert_eq!(
            table.cell(r2, FieldId(1)),
            Read::Value(CellValue::Text("b"))
        );
        assert_eq!(table.row_version(r2), Some(RecordVersion(1)));
    }

    #[test]
    fn owned_tree_source_supports_multi_occurrence_dag_and_shared_writes() {
        let mut tree = OwnedTreeSource::new(SourceId(9), 1);
        let first_root = tree.insert_entity(vec![OwnedValue::Text(Box::from("A"))]);
        let second_root = tree.insert_entity(vec![OwnedValue::Text(Box::from("B"))]);
        let shared_mesh = tree.insert_entity(vec![OwnedValue::Text(Box::from("Mesh42"))]);

        let occ_a = tree.attach_occurrence(first_root, None, 0);
        let occ_b = tree.attach_occurrence(second_root, None, 1);
        let occ_mesh_a = tree.attach_occurrence(shared_mesh, Some(occ_a), 0);
        let occ_mesh_b = tree.attach_occurrence(shared_mesh, Some(occ_b), 0);
        assert_ne!(occ_mesh_a, occ_mesh_b);

        let cols = vec![ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(160 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::TREE_PRIMARY | ColumnFlags::EDITABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: Some(1),
        }];
        let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
        engine.set_expanded(occ_a, true);
        let mut effects = EffectQueue::new(16);
        let view = engine.prepare(&tree, &mut effects).unwrap();
        // Only occ_a is expanded, so visible rows are: A, Mesh42(under A), B
        assert_eq!(view.row_count(), 3);
        assert_eq!(view.tree_nodes()[1].occurrence, occ_mesh_a);
        assert_eq!(view.tree_nodes()[1].row, shared_mesh);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn layout_snapshot_round_trips_columns_and_sort() {
        let cols = vec![
            ColumnDef {
                id: ColId(1),
                field: FieldId(0),
                width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 400 * SUBPX_PER_PX,
                pin: PinZone::Left,
                visible: true,
                pin_priority: 10,
                flags: ColumnFlags::SORTABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: None,
            },
            ColumnDef {
                id: ColId(2),
                field: FieldId(1),
                width: WidthPolicy::Fixed(120 * SUBPX_PER_PX),
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 400 * SUBPX_PER_PX,
                pin: PinZone::Center,
                visible: true,
                pin_priority: 0,
                flags: ColumnFlags::SORTABLE,
                format_id: 0,
                compare_id: 0,
                editor_id: None,
            },
        ];
        let mut engine = GridEngine::new(cols.clone(), 24 * SUBPX_PER_PX).unwrap();
        engine.reorder_column(ColId(2), 0).unwrap();
        engine
            .set_column_width(ColId(2), 180 * SUBPX_PER_PX)
            .unwrap();
        engine.toggle_sort(ColId(2), false);

        let snap = capture_layout(&engine);
        let mut restored = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
        apply_layout(&mut restored, &snap).unwrap();
        assert_eq!(restored.columns()[0].id, ColId(2));
        assert_eq!(restored.query().sort.keys.len(), 1);
        assert_eq!(restored.query().sort.keys[0].field, FieldId(1));
    }
}
