# Gridloom Architecture

Gridloom is a pure-Rust (`#![no_std] + alloc`, `#![forbid(unsafe_code)]`), renderer-neutral, data-source-neutral **Headless Data Grid & TreeGrid engine**. It unifies Table data semantics (column trees, multi-level headers, sorting, filtering, TreeGrid, query planning) and Grid spatial/desktop interaction (dual-axis metrics, three-pane pinned geometry, watertight DPI snapping, hit-testing, range selection, gestures, transactional editing) inside a strictly layered, monomorphic core.

## Crate Boundaries

```text
  Host / UI Renderer (Fret, GPUI, egui, Dear ImGui, WASM Canvas)
         │  short read lease (&dyn DataSource) & normalized Input
         ▼
  gridloom (facade: std convenience sources, optional serde)
         │
         ▼
  gridloom-core (#![no_std] + alloc, #![forbid(unsafe_code)], 0 runtime deps)
     ├── Identity & Contracts   (id, error, source)
     ├── Table View Pipeline    (column, plan, tree, pipeline)
     ├── Axis & Geometry        (axis, geometry)
     ├── Interaction & Edits    (selection, edit, interaction, clipboard)
     └── Entry Points           (table_view: lightweight TableView & full GridEngine)
```

- `gridloom-testkit`: Linear reference oracles, pixel-by-pixel DPI oracle, counting allocator (0-alloc proof), deterministic trace replay harness, and `proptest` generators.
- `gridloom-bench`: Criterion microbenchmarks and steady-state allocation regression checks.

## Data & Control Flow

1. **Prepare phase** (`prepare(source, ...)`): Borrows an immutable, non-blocking `&dyn DataSource` (and optional `&dyn TreeTopologySource` / `&dyn BatchSource`) for a single call. Negotiates `ExecutionPlan`, executes local sort/filter/tree flattening when capabilities allow, ingests versioned row measurements, solves column widths, compiles multi-level headers, updates `AxisIndex`, and publishes an immutable `PreparedView` tagged with `FrameToken`.
2. **Project phase** (`project_into(viewport, buffers)`): Strictly read-only, zero `DataSource` access, zero heap allocation once `FrameBuffers` satisfy `FrameRequirements`. Emits `GridViewSnapshot` containing `RowBand`, `ColBand`, `HeaderFragment`, `StickyFragment`, `SelectionFragment`, and `HitRegion` slices with watertight physical device-pixel edges.
3. **Hit & Resolve phase** (`hit_test(snapshot, point)` + optional `resolve_hit(source, hit)`): Resolves pointer coordinates against the exact published snapshot edges in strict layer order (`EditOverlay > ResizeHandle/Capture > Header > StickyGroup > Body > Empty`).
4. **Reduce phase** (`reduce(input, effects)`): Pure, clock-free, strongly atomic state transition. On `CapacityError`, neither internal state nor `EffectQueue` mutates. Host executes emitted `Effect`s (fetching pages, opening/parking edit overlays, writing clipboard/export sinks, applying versioned mutations) and feeds stamped replies back into `reduce` / `prepare`.

## Non-Goals

- No Excel formula evaluation engine (use IronCalc or domain calculators).
- No general-purpose SQL/DataFrame execution engine (delegate analytics to SQLite / Arrow / Polars).
- No built-in GPU renderer, font shaper, text layout, async runtime, or OS clipboard I/O inside `gridloom-core`.
