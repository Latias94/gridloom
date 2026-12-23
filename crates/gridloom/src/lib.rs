#![no_std]
#![forbid(unsafe_code)]
//! Pure-Rust headless Data Grid & `TreeGrid` engine.
//!
//! `gridloom` unifies **Table** data semantics (column trees, multi-level headers, total-order
//! sorting, 3-valued filtering, DAG-safe `TreeGrid`, local and remote [`ExecutionPlan`]) and
//! **Grid** desktop spatial interaction (fixed-point `SubPx` axes, 3-pane horizontal pinning,
//! watertight fractional-DPI snapping, zero-allocation steady-state projection & hit-testing,
//! 2D range selection, transactional editing, anti-ABA OCC history, and TSV/CSV codecs).
//!
//! This facade crate re-exports the zero-dependency `#![no_std]` [`gridloom_core`] kernel and adds
//! ergonomic in-memory data sources ([`SliceSource`], [`OwnedTableSource`], [`OwnedTreeSource`])
//! plus optional `serde` layout snapshots (`layout_config`).
//!
//! # Feature Flags
//!
//! | Feature | Default | Description |
//! | :--- | :---: | :--- |
//! | `serde` | No | Enables versioned `LayoutSnapshot` serialization in the `layout_config` module. |
//!
//! # Choosing an Entry Point
//!
//! - [`TableView`]: Lightweight read-only table wrapper for sorted/filtered tables and zero-alloc
//!   projection (great for dashboards, logs, and read-only inspectors).
//! - [`GridEngine`]: Full single-authority engine adding column resizing previews, box selection,
//!   keyboard navigation, transactional cell editing, configurable [`HistoryOwner`], `TreeGrid`
//!   expansion/filtering, and TSV/CSV clipboard workflows.
//!
//! # Quick Start (`TableView` + `SliceSource`)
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
//!
//! # Interactive `TreeGrid` with Multi-Occurrence DAG Support
//!
//! ```rust
//! use gridloom::prelude::*;
//!
//! let mut tree = OwnedTreeSource::new(SourceId(10), 1);
//! let root_row = tree.insert_entity(vec![OwnedValue::Text("workspace".into())]);
//! let shared_row = tree.insert_entity(vec![OwnedValue::Text("shared.rs".into())]);
//! let root = tree.attach_occurrence(root_row, None, 0);
//! let occ_a = tree.attach_occurrence(shared_row, Some(root), 0);
//! let occ_b = tree.attach_occurrence(shared_row, Some(root), 1);
//! assert_ne!(occ_a, occ_b);
//!
//! let cols = vec![ColumnDef {
//!     id: ColId(1),
//!     field: FieldId(0),
//!     width: WidthPolicy::Flex { weight: 1 },
//!     min_subpx: 80 * SUBPX_PER_PX,
//!     max_subpx: 800 * SUBPX_PER_PX,
//!     pin: PinZone::Center,
//!     visible: true,
//!     pin_priority: 0,
//!     flags: ColumnFlags::RESIZABLE,
//!     format_id: 0,
//!     compare_id: 0,
//!     editor_id: None,
//! }];
//! let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX)
//!     .unwrap()
//!     .with_tree_expand_depth(ExpandDepth::All);
//! let mut effects = EffectQueue::new(16);
//! engine.prepare(&tree, &mut effects).unwrap();
//! assert_eq!(engine.prepared().unwrap().tree_nodes().len(), 3);
//! ```

extern crate alloc;

pub use gridloom_core::*;

#[cfg(feature = "serde")]
pub mod layout_config;
pub mod sources;

#[cfg(feature = "serde")]
pub use layout_config::{
    ColumnLayoutEntry, LAYOUT_SNAPSHOT_VERSION, LayoutSnapshot, SerializedGroupSortPolicy,
    SerializedLayoutDirection, SerializedMissingOrder, SerializedNullOrder, SerializedPinZone,
    SerializedSortDirection, SerializedTextCollation, SortLayoutEntry, apply_layout,
    capture_layout,
};
pub use sources::{OwnedTableSource, OwnedTreeSource, SliceSource};

/// Common types needed by most `gridloom` consumers.
pub mod prelude {
    pub use crate::sources::{OwnedTableSource, OwnedTreeSource, SliceSource};
    pub use gridloom_core::{
        Aggregation, AnchorMode, CellPatch, CellRange, CellValue, ChildPresence, ColId, ColumnDef,
        ColumnFacets, ColumnFlags, ColumnGroup, ColumnGroupChild, CommittedPatch, CustomFilterId,
        DataSource, DisplayKey, DragScrollConfig, DuplicateTargetPolicy, EditSessionId, Effect,
        EffectQueue, ExpandDepth, FacetOrder, FieldId, FilterExpandPolicy, FilterExpr, FilterId,
        FilterOp, FrameBuffers, GridEngine, GridError, GridViewSnapshot, GroupId, GroupSortPolicy,
        GroupValue, HeaderId, HeightMutationStatus, HistoryBudget, HistoryOwner,
        HistoryRecordOutcome, HitHint, HitTarget, Input, KeyCode, LayoutDirection, Modifiers,
        NumericBound, OccurrenceId, OwnedValue, ParentMatchPolicy, PinDemotionPolicy, PinZone,
        PinnedRowSpec, PointerButton, PointerId, QuerySpec, Read, RecordVersion, ResizeEdge, RowId,
        SUBPX_PER_PX, ScaleQ16, SettlementOutcome, SortDirection, SortKeySpec, SortSpec, SourceId,
        SubPx, SubtreeSelectionScope, SummaryId, SyntheticRowPastePolicy, TableView,
        TreeDisclosureMetrics, TreeTopologySource, TsvDialect, TxId, TypedValueKey, VersionScope,
        VerticalBand, VerticalLayout, ViewRank, Viewport, WidthPolicy, WriteOriginKind,
        WriteOutcome, WriteSettlement, compute_column_facets, tree_disclosure_rect,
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

        // P0-02 & P0-03 regression: non-atomic second patch to SAME row with stale version
        // MUST fail OCC, report PartialCommit for committed prefix, and bump table revision!
        let rev_before = table.revision();
        let non_atomic = table.apply_patches(
            &[
                CellPatch {
                    target: WriteTarget {
                        source: SourceId(1),
                        row: r2,
                        field: FieldId(0),
                        expected_version: RecordVersion(1),
                    },
                    before: OwnedValue::Int(2),
                    after: OwnedValue::Int(20),
                },
                CellPatch {
                    target: WriteTarget {
                        source: SourceId(1),
                        row: r2,
                        field: FieldId(1),
                        expected_version: RecordVersion(999),
                    },
                    before: OwnedValue::Text(Box::from("b")),
                    after: OwnedValue::Text(Box::from("bad")),
                },
            ],
            false,
        );
        assert!(matches!(
            non_atomic,
            WriteOutcome::PartialCommit { ref committed, .. } if committed.len() == 1
        ));
        assert!(table.revision() > rev_before);
        assert_eq!(table.cell(r2, FieldId(0)), Read::Value(CellValue::Int(20)));
        assert_eq!(
            table.cell(r2, FieldId(1)),
            Read::Value(CellValue::Text("b"))
        );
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

        // P1-34: dangling entity / dangling parent / removing referenced entity must fail!
        assert!(tree.try_attach_occurrence(RowId(999), None, 0).is_err());
        assert!(
            tree.try_attach_occurrence(shared_mesh, Some(OccurrenceId(999)), 0)
                .is_err()
        );
        assert!(tree.try_remove_entity(shared_mesh).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn layout_snapshot_preserves_flex_policy_full_sort_and_rejects_bad_version() {
        let cols = vec![
            ColumnDef {
                id: ColId(1),
                field: FieldId(0),
                width: WidthPolicy::Flex { weight: 1 },
                min_subpx: 40 * SUBPX_PER_PX,
                max_subpx: 800 * SUBPX_PER_PX,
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
        engine.set_sort(SortSpec::single(SortKeySpec {
            field: FieldId(1),
            direction: SortDirection::Descending,
            nulls: NullOrder::First,
            missing: MissingOrder::First,
            collation: TextCollation::UnicodeLowercaseInsensitive,
            compare_id: 7,
        }));
        engine.set_group_by(vec![FieldId(1), FieldId(0)]).unwrap();
        engine.set_group_sort_policy(GroupSortPolicy::ByGroupValue(SortDirection::Descending));
        engine.set_direction(LayoutDirection::Rtl);

        let snap = capture_layout(&engine);
        let encoded = serde_json::to_string(&snap).unwrap();
        let snap: LayoutSnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(snap.columns[1].manual_width_subpx, None);
        assert_eq!(snap.columns[0].manual_width_subpx, Some(180 * SUBPX_PER_PX));

        let mut restored = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
        restored
            .set_column_width(ColId(1), 222 * SUBPX_PER_PX)
            .unwrap();
        apply_layout(&mut restored, &snap).unwrap();
        assert_eq!(restored.columns()[0].id, ColId(2));
        assert_eq!(restored.manual_width(ColId(1)), None);
        let k = restored.query().sort.keys[0];
        assert_eq!(k.direction, SortDirection::Descending);
        assert_eq!(k.nulls, NullOrder::First);
        assert_eq!(k.missing, MissingOrder::First);
        assert_eq!(k.collation, TextCollation::UnicodeLowercaseInsensitive);
        assert_eq!(k.compare_id, 7);
        assert_eq!(restored.query().group_by, [FieldId(1), FieldId(0)]);
        assert_eq!(restored.viewport().direction, LayoutDirection::Rtl);
        assert_eq!(
            restored.query().group_sort,
            GroupSortPolicy::ByGroupValue(SortDirection::Descending)
        );

        let mut bad = snap;
        bad.version = 2;
        assert!(apply_layout(&mut restored, &bad).is_err());

        // P2-C & P1-H: empty OwnedTreeSource writes do NOT advance combined_rev, and
        // OwnedTableSource tracks order_revision separately from cell value patches.
        let mut tree = OwnedTreeSource::new(SourceId(55), 1);
        let rev_before = tree.revision();
        let outcome = tree.apply_patches(&[], true);
        assert_eq!(
            outcome,
            WriteOutcome::Committed {
                new_versions: alloc::vec::Vec::new()
            }
        );
        assert_eq!(tree.revision(), rev_before);

        let mut tbl = OwnedTableSource::new(SourceId(56), 1);
        let r1 = tbl.insert_row(alloc::vec![OwnedValue::Int(1)]);
        let r2 = tbl.insert_row(alloc::vec![OwnedValue::Int(2)]);
        let ord_before = tbl.order_revision();
        let _ = tbl.apply_patches(
            &[CellPatch {
                target: WriteTarget {
                    source: SourceId(56),
                    row: r1,
                    field: FieldId(0),
                    expected_version: RecordVersion(1),
                },
                before: OwnedValue::Int(1),
                after: OwnedValue::Int(9),
            }],
            true,
        );
        assert_eq!(tbl.order_revision(), ord_before);
        assert!(tbl.remove_row(r2));
        let _ = tbl.insert_row(alloc::vec![OwnedValue::Int(3)]);
        assert_ne!(tbl.order_revision(), ord_before);

        // P2-6: SliceSource defaults to conservative order_revision() == None (so same-length
        // reorders invalidate view_epoch), and allows explicit opt-in via with_order_revision().
        let rows_a = [(10_u64, "a"), (20_u64, "b")];
        let rows_b = [(20_u64, "b"), (10_u64, "a")];
        let s1 = SliceSource::new(SourceId(57), 1, &rows_a, |r, _| CellValue::Text(r.1))
            .with_row_id_indexed(|r, _| RowId(r.0));
        let s2 = SliceSource::new(SourceId(57), 2, &rows_b, |r, _| CellValue::Text(r.1))
            .with_row_id_indexed(|r, _| RowId(r.0));
        assert_eq!(s1.order_revision(), None);
        let mut effects = EffectQueue::new(16);
        let mut slice_eng = GridEngine::new(cols_for_slice_test(), 24 * SUBPX_PER_PX).unwrap();
        slice_eng.prepare(&s1, &mut effects).unwrap();
        let ve1 = slice_eng.epochs().view_epoch;
        slice_eng.prepare(&s2, &mut effects).unwrap();
        assert!(slice_eng.epochs().view_epoch > ve1);
        let s3 = SliceSource::new(SourceId(57), 3, &rows_b, |r, _| CellValue::Text(r.1))
            .with_order_revision(7)
            .with_row_id_indexed(|r, _| RowId(r.0));
        assert_eq!(s3.order_revision(), Some(7));
    }

    fn cols_for_slice_test() -> alloc::vec::Vec<ColumnDef> {
        alloc::vec![ColumnDef {
            id: ColId(1),
            field: FieldId(0),
            width: WidthPolicy::Fixed(100 * SUBPX_PER_PX),
            min_subpx: 40 * SUBPX_PER_PX,
            max_subpx: 400 * SUBPX_PER_PX,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::SORTABLE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        }]
    }
}
