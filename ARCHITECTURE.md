# Gridloom Architecture

Gridloom is a pure-Rust (`#![no_std] + alloc`, `#![forbid(unsafe_code)]`), renderer-neutral, data-source-neutral **Headless Data Grid & TreeGrid engine**. It unifies Table data semantics (column trees, multi-level headers, sorting, filtering, TreeGrid, query planning) and Grid spatial/desktop interaction (dual-axis metrics, three-pane pinned geometry, watertight DPI snapping, hit-testing, range selection, gestures, transactional editing) inside a strictly layered, monomorphic core.

## Crate Boundaries

```text
  Host / UI Renderer (Fret, GPUI, egui, Dear ImGui, WASM Canvas)
         │  short read lease (&dyn DataSource) & normalized Input
         ▼
  gridloom (facade: no_std convenience sources, optional serde)
         │
         ▼
  gridloom-core (#![no_std] + alloc, #![forbid(unsafe_code)], 0 runtime deps)
     ├── Identity & Contracts   (id, units, error, source)
     ├── Table View Pipeline    (column, plan, tree, group, pipeline, analytics)
     ├── Axis & Geometry        (axis, geometry)
     ├── Interaction & Edits    (selection, edit, protocol, gesture, interaction, clipboard)
     └── State Machines & API   (layout_state, dataset, table_view, engine)
```

- `gridloom-testkit`: Linear reference oracles, pixel-by-pixel DPI oracle, `CountingAlloc` 0-alloc steady-state gate, deterministic dual-host trace replay harness, and `proptest` invariant suites.
- `gridloom-bench`: Criterion microbenchmarks (1M × 200 projection, hit-test, axis updates, sort, and tree filter).

## Data & Control Flow

1. **Prepare phase** (`prepare(source, ...)`): Borrows an immutable, non-blocking `&dyn DataSource` (and optional `&dyn TreeTopologySource`) for a single call. Negotiates `ExecutionPlan`, executes local sort/filter/tree flattening transactionally when capabilities allow, reconciles versioned row measurements, updates `RowAxis`, and publishes an immutable `PreparedView` tagged with `FrameToken` (including `topology_rev`).
2. **Project phase** (`project_into(buffers)`): Strictly read-only, zero `DataSource` access, zero heap allocation once `FrameBuffers` satisfy `FrameRequirements`. Emits `GridViewSnapshot` containing `RowBand`, `ColBand`, `HeaderFragment`, `StickyGroupFragment`, `SelectionFragment`, and `ResizeHandleRect` slices with watertight physical device-pixel edges.
3. **Hit & Resolve phase** (`hit_test(snapshot, point)` + optional `resolve_hit(source, hit)`): Tests exact published edges in layer order (`ResizeHandle > Header > PinnedTop > PinnedBottom > StickyGroup > BodyCell > Empty`; host-rendered editors intercept above the grid). Resolution checks the originating token before deciding whether a target is writable.
4. **Reduce phase** (`reduce(input, hit, effects)`): Pure, clock-free, strongly atomic state transition validating originating `FrameToken`s on every non-empty `HitHint`. On `CapacityError`, neither internal state nor `EffectQueue` mutates. Host executes emitted `Effect`s asynchronously (fetching pages, opening/initializing/parking edit overlays, writing bounded clipboard sinks, applying OCC-checked mutations) and enqueues stamped replies (`ValidationReply`, `WriteReply`) back into `reduce` / `prepare`.

## v0.1 Scope vs v0.2 Roadmap

- **Implemented in v0.1**: Flat tables (`IdentityFlat` 0 B permutation + `MappedFlat` local sort/filter), DAG-safe complete `TreeGrid` (`TreeIndex`, explicit boolean overrides, reversible filter scope), `Fixed` & `Chunked256` `RowAxis`, scroll anchoring, 3-pane `Left`/`Center`/`Right` geometry, watertight Q16.16 DPI snapping, multi-level headers, midpoint-split `RESIZABLE` handles, Body `SelectionFragment`s, low-level `StickyGroupFragment` projection, atomic `InteractionState` + OCC `UndoStack` (`HistoryOwner::Host` default), streaming RFC-4180 CSV/TSV codecs, and `gridloom` ergonomic sources + optional `serde` `LayoutSnapshot`.
- **v0.2 Wave 1** adds exact numeric ordering, Unicode lowercase filters, negotiated host comparators and predicates, and adaptive row heights for both resident and large remote views. Frame tokens stamp the host semantic revision. Identity-flat height overrides become effective when their row IDs can be located through the source lease.
- **v0.2 Wave 2** adds multi-level local grouping of flat rows or tree roots. Group identities live in a bounded trie committed with the prepared view; folding changes `view_epoch` but preserves `query_epoch` and all-matching selection. Group and footer aggregates use direct matches rather than visible scaffolding; footers deduplicate DAG rows. Column facets scan the complete raw dataset with eligible self-column conjuncts removed.
- The sticky stack shares its per-depth span lookup with scroll anchoring. Incomplete trees use bounded resident segments and tagged root/child gaps; pending pages never allocate one row per missing ordinal. Paged hosts enumerate resident slots through `TreeTopologySource::resident_occurrence_at`, independent of logical branch counts.
- **v0.2 Wave 3** mirrors only the center pane in RTL; selections, horizontal navigation, and clipboard coordinates share physical left-to-right column order. The committed vertical layout moves pinned data out of the body and gives external summaries their own band rows. Paste planning requires the originating frame token and an explicit policy for synthetic rows.

## v0.3 Host Ergonomics & Transaction Overhaul

- `GridEngine` and `TableView` share `ViewportLayoutKernel`. A `ColumnLayoutPatch` validates the final schema, solves widths and compiles headers once, then restores the horizontal anchor and clamps scroll. Hosts can draw logical headers even when the internal header height is zero.
- `QuerySpec` keeps sort, filter and grouping intent visible in `RemotePassthrough`. A source lease resolves row identities during preparation and measurement updates. Sticky-aware reveal helpers and allocation-free `display_rows()` use the same row geometry.
- Editor input carries a session ID. Verified `WriteSettlement`s feed host history, and `Effect::HistoryBarrier` marks a break in grid-owned history. Source changes retire data pins, residents and stale requests.
- With `serde`, `LayoutSnapshot` v6 stores portable preferences. `ViewStateSnapshot` v1 restores scroll and expansion for one source. See [ADR-0005](docs/adr/0005-v03-host-ergonomics-and-transactions.md) for the transaction boundaries.

## Non-Goals

- No Excel formula evaluation engine (use IronCalc or domain calculators).
- No general-purpose SQL/DataFrame execution engine (delegate analytics to SQLite / Arrow / Polars).
- No built-in GPU renderer, font shaper, text layout, async runtime, or OS clipboard I/O inside `gridloom-core`.
