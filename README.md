# Gridloom

**Pure-Rust headless Data Grid & TreeGrid engine (`#![no_std] + alloc`, `#![forbid(unsafe_code)]`).**

Gridloom unifies **Table** data semantics (column trees, multi-level headers, total-order sorting, 3-valued filtering, DAG-safe `TreeGrid`, local and remote `ExecutionPlan`) and **Grid** desktop spatial interaction (fixed-point `SubPx` axes, 3-pane horizontal pinning, watertight fractional-DPI snapping, zero-allocation steady-state projection & hit-testing, 2D range selection, capture-first gestures, transactional editing, single-authority OCC history, and bounded TSV/CSV codecs).

Bring your own renderer (GPUI, egui, iced, wgpu, web/WASM, or TUI) — Gridloom owns the state machines and geometry without borrowing your domain data or coupling to any UI framework.

[![CI status](https://github.com/Latias94/gridloom/actions/workflows/ci.yml/badge.svg)](https://github.com/Latias94/gridloom/actions/workflows/ci.yml)
[![gridloom on crates.io](https://img.shields.io/crates/v/gridloom.svg)](https://crates.io/crates/gridloom)
[![Rust API documentation](https://docs.rs/gridloom/badge.svg)](https://docs.rs/gridloom)
[![MSRV 1.88](https://img.shields.io/crates/msrv/gridloom.svg)](https://crates.io/crates/gridloom)
[![MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-59636e.svg)](#license)
[![no_std + alloc](https://img.shields.io/badge/no__std-alloc-informational.svg)](#feature-flags)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](#crates)

[Quick start](#quick-start) · [Host integration guide](docs/HOST_INTEGRATION_GUIDE.md) · [Design pillars](#design-pillars) · [Examples](#examples) · [Benchmarks](#benchmarks) · [Crates](#crates) · [Architecture](ARCHITECTURE.md) · [Changelog](CHANGELOG.md)

## Design pillars

- **Monomorphic core + short read leases:** `GridEngine` and `TableView` have no row generics or retained host borrows (`Send + Sync`). Pass `&dyn DataSource` for preparation, hit and focus resolution, clipboard operations, analytics, and lease-aware measurements and resident-row resolution. Projection and geometric hit-testing never need a lease.
- **Zero-allocation steady-state frames:** `FrameRequirements` pre-flights exact buffer capacities once; `project_into()` and `hit_test()` never call back into `DataSource` and allocate **0 bytes** across 10,000+ scrolled frames (enforced by a `GlobalAlloc` counting gate).
- **Watertight fixed-point geometry:** Coordinates use fixed-point `SubPx` (`1 px = 64 SubPx`) and `ScaleQ16` fractional-DPI snapping with 3-pane horizontal pinning (`Left` / `Center` / `Right`), priority-ordered pin demotion, and multi-level header compilation.
- **First-class DAG-safe `TreeGrid`:** Separates `RowId` (write entity) from `OccurrenceId` (tree path appearance), builds an iterative stack-safe `TreeIndex` (verified to 100,000+ depth), records explicit boolean expansion overrides (immune to node remounts), and keeps filtered expansion views 100% reversible.
- **Anti-ABA durable writes & OCC history:** Edits, batch pastes, and `UndoStack` bind `(SourceId, RowId, FieldId, RecordVersion)` — never `ViewRank` or whole-table revisions — with authoritative `VersionScope` (`Row` vs `Field`), receipt bijection checks, and configurable `HistoryOwner` (`Host` by default, or `Grid` / `Disabled`).
- **Sealed, atomic interaction reducer:** `GridEngine::reduce()` stages every effect into a caller-bounded `EffectQueue` before mutating state (strong atomicity on `CapacityError`), enforces token-stamped `HitHint`s, and isolates live resize previews from committed layout.

## Quick start

With Rust **1.88** or later, add `gridloom` to your `Cargo.toml`:

```toml
[dependencies]
gridloom = "0.3"
```

Both crates use `#![no_std] + alloc`. Enable `serde` to persist portable layout snapshots (`LayoutSnapshot` v6) and source-scoped view state (`ViewStateSnapshot` v1).

```toml
[dependencies]
gridloom = { version = "0.3", features = ["serde"] }
```

### Minimal `TableView` over a slice

```rust
use gridloom::prelude::*;

struct Item {
    id: u64,
    name: &'static str,
    score: i64,
}

let items = [
    Item { id: 1, name: "beta", score: 42 },
    Item { id: 2, name: "alpha", score: 95 },
];
let source = SliceSource::new(SourceId(1), 1, &items, |row, field| match field.0 {
    0 => CellValue::Text(row.name),
    _ => CellValue::Int(row.score),
})
.with_row_id_indexed(|row, _| RowId(row.id));

let columns = vec![
    ColumnDef {
        id: ColId(1),
        field: FieldId(0),
        width: WidthPolicy::Fixed(140 * SUBPX_PER_PX),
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
        max_subpx: 400 * SUBPX_PER_PX,
        pin: PinZone::Center,
        visible: true,
        pin_priority: 0,
        flags: ColumnFlags::SORTABLE | ColumnFlags::RESIZABLE,
        format_id: 0,
        compare_id: 0,
        editor_id: None,
    },
];

let mut table = TableView::new(columns, 28 * SUBPX_PER_PX).unwrap();
table.toggle_sort(ColId(2), false);
table.prepare(&source).unwrap();

let mut buffers = FrameBuffers::with_requirements(table.frame_requirements().unwrap());
let snapshot = table.project_into(&mut buffers).unwrap();
assert_eq!(snapshot.rows.len(), 2);
```

For full desktop interactions (keyboard navigation, column resize previews, box selection, inline editing, OCC Undo/Redo, DAG `TreeGrid`, and TSV/CSV clipboard), use `GridEngine` — see the runnable examples below.

## Feature flags

| Crate | Feature | Default | Description |
| :--- | :--- | :---: | :--- |
| `gridloom-core` | *(none)* | — | Zero third-party dependencies, always `#![no_std] + alloc`, `#![forbid(unsafe_code)]`. |
| `gridloom` | `serde` | No | Versioned `LayoutSnapshot` serialization (`capture_layout` / `apply_layout`). |

## Examples

Run any example from the repository root:

| Example | Command | Demonstrates |
| :--- | :--- | :--- |
| `flat_table` | `cargo run -p gridloom --example flat_table` | `TableView` + `SliceSource`, 3-pane pinning, sorting, filtering, 0-alloc projection, hit-testing |
| `tree_grid` | `cargo run -p gridloom --example tree_grid` | `GridEngine` + `OwnedTreeSource`, multi-occurrence DAG, independent expansion, reversible filtering |
| `edit_undo_clipboard` | `cargo run -p gridloom --example edit_undo_clipboard` | Keyboard navigation, `F2` edit lifecycle, OCC `Ctrl+Z` / `Ctrl+Y`, TSV export & atomic batch paste |
| `layout_snapshot` | `cargo run -p gridloom --features serde --example layout_snapshot` | JSON round-trip preserving responsive widths, direction, grouping, and sort specs |
| `grouped_rtl_pinned` | `cargo run -p gridloom --example grouped_rtl_pinned` | RTL group headers with sticky push-off, facets, and a pinned aggregate footer |

## Benchmarks

Measured with `cargo bench -p gridloom-bench --bench gridloom_bench` on an Intel Core i7-11700 (8C/16T, Windows 11, Rust 1.100, release profile):

| Workload | Median time | Notes |
| :--- | :---: | :--- |
| `project_1m_x_200_fixed_jump` | **2.10 µs** | 1,000,000 × 200 3-pane grid jump + projection (`0 B` steady-state alloc) |
| `project_1m_x_200_chunked_jump` | **2.62 µs** | 1,000,000 × 200 variable-height chunked Fenwick axis jump + projection |
| `hit_test_1m_x_200` | **14.9 ns** | Exact physical device-pixel hit-test on projected snapshot |
| `axis_point_height_update_1m` | **239.5 ns** | Single row height update in 1M-row chunked axis |
| `axis_batch_64_height_update_1m` | **1.69 µs** | 64-row height update burst in 1M-row chunked axis |
| `prepare_flat_sort_20k` | **3.18 ms** | 20,000-row total-order sort with Schwartzian key prefetch |
| `prepare_tree_filter_10k` | **1.88 ms** | 10,000-node TreeGrid ancestor-preserving filter pass |

## Crates

| Crate | Published | Description |
| :--- | :---: | :--- |
| [`gridloom-core`](crates/gridloom-core/README.md) | Yes | Zero-dependency `#![no_std] + alloc`, `#![forbid(unsafe_code)]` headless Data Grid & `TreeGrid` kernel (`Send + Sync`, MSRV 1.88). |
| `gridloom` | Yes | Ergonomic facade re-exporting `gridloom-core` with `SliceSource`, `OwnedTableSource`, `OwnedTreeSource`, `prelude`, and optional `serde` layout snapshots. |
| `gridloom-testkit` | Workspace only | Linear & pixel-by-pixel DPI reference oracles, counting allocator (10,000-frame 0-alloc gate), deterministic dual-host replay harness, and `proptest` invariants. |
| `gridloom-bench` | Workspace only | Criterion microbenchmarks for 1M × 200 projection, hit-testing, variable-height axes, sorting, and TreeGrid filtering. |

## Architecture, Guides & ADRs

- [docs/HOST_INTEGRATION_GUIDE.md](docs/HOST_INTEGRATION_GUIDE.md) — End-to-end host integration best practices (frame loop, `EffectOwner` routing, `display_rows()`, variable heights, `Auto` widths, `RemotePassthrough`, `WriteSettlement` Host Undo, persistence, and anti-patterns).
- [ARCHITECTURE.md](ARCHITECTURE.md) — Module topology, data flow, and hard invariants.
- [ADR-0001](docs/adr/0001-identity-topology-and-anti-aba.md) — Identity, DAG topology, and anti-ABA writes.
- [ADR-0002](docs/adr/0002-short-lease-datasource-and-execution-plan.md) — Short-lease `DataSource` and multi-stage execution plan.
- [ADR-0003](docs/adr/0003-axis-geometry-and-zero-alloc-projection.md) — Fixed-point axes, three-pane geometry, and zero-allocation projection.
- [ADR-0004](docs/adr/0004-atomic-reducer-and-single-history-ownership.md) — Atomic reducer, explicit tree overlays, and single history ownership.
- [ADR-0005](docs/adr/0005-v03-host-ergonomics-and-transactions.md) — v0.3 host ergonomics, transactional layouts, and source-scoped protocols.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
