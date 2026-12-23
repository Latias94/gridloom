# ADR-0005: v0.3 Host Ergonomics and Transactions

- **Status**: Accepted
- **Date**: 2026-12-23

## Context & Decision Drivers
- Restoring columns one setter at a time exposes intermediate pane orders. A late edit conflict can leave earlier widths and query settings applied.
- Wrapped content changes height when solved widths change. Independent host scroll calculations drift when a sticky group covers part of the body.
- Remote hosts need local header state even when the server owns sort, filter and grouping. Delayed input, writes and saved expansion paths can outlive an editor or a source binding.
- Hosts may bind the same grid operation to a key chord, a menu item or a toolbar button. Synthesizing desktop keystrokes couples those bindings to editor and tree behavior.

## Decision Outcome
- `ViewportLayoutKernel` owns columns, viewport, vertical bands and horizontal anchoring for `GridEngine` and `TableView`. A `ColumnLayoutPatch` validates IDs, widths and active edit compatibility against the complete candidate. A changed candidate requires one width solve and one header compilation. Publication preserves the leading center column when requested, clamps both axes and advances the frame once. Replaying the committed layout preserves epochs and gestures.
- A `MeasurementKey` identifies the content and geometry behind each measured height. Replacing a stale key can retain the current height until reconciliation or revert to the fallback immediately. Batched updates reconcile the affected bands under one anchor. Optional auto-invalidation clears measurements when the visible `HEIGHT_DRIVING` width signature changes, preserving overrides and the cache budget.
- `ProjectionMode::RemotePassthrough` preserves `QuerySpec` for controls and persistence while the source supplies the ordered rows. The execution plan assigns nonempty sort, filter and grouping stages to the remote executor. Seek still requires the corresponding source capability.
- Reveal and alignment account for pinned bands and sticky ancestors. `GridViewSnapshot::display_rows()` merges body and sticky rows in visual order without duplicates or allocation. Projection and hit testing use prepared geometry and caller-owned buffers.
- Typed drafts, text and IME updates target an `EditSessionId`. Hosts consume verified `WriteSettlement` records by transaction ID. When a grid-owned write exceeds the history budget, the engine clears both stacks and emits `Effect::HistoryBarrier` to prevent undo across the gap.
- Dataset effects carry the relevant source and revision or epoch. A source switch retires data pins and residents unless staged for the incoming source. Summary pins remain available across sources.
- The optional `serde` facade validates `LayoutSnapshot` v6 before applying one column patch, then restores query and presentation preferences. `TableView` uses the shared fields. `ViewStateSnapshot` v1 binds absolute scroll, typed collapsed group paths and base tree overrides to a `SourceId`. The next successful prepare resolves paths and clamps offsets against the final extent. Filter overlays stay transient.
- A live resize preview takes precedence over a manual width. For `WidthPolicy::Auto`, the next choice is the transient host measurement, then the clamped fallback. Schema changes discard measurements for removed or non-Auto columns. Layout v6 persists only manual widths. Measurement changes use the same anchor and height invalidation transaction as manual changes.
- `SourceStagingTable` groups pins, residents, scroll, group paths, tree intent and pre-bind heights by source. It retains up to 64 sources by default and evicts the least recently staged first. Zero disables staging. The latest tree request selects either full state or base overrides with the current portable policy. Successful preparation consumes the matching intent. Pre-bind heights for other sources expire at the first successful binding. Unresolved paths survive filtering and collapsed ancestors without repeatedly advancing the view epoch.
- `EffectOwner` routes layout, disclosure, sorting and reveal effects to the engine. The host handles UI and backend effects, including forwarding `ScrollBy` deltas to `GridEngine::scroll_by`. The settlement FIFO retains 256 undrained replies. `dropped_write_settlements` counts evictions until the host takes the count or switches sources.
- `InteractionState` owns one `InteractionConfig` for drag scrolling, outside clicks, Tab boundaries and the desktop edit advance. `GridEngine` forwards configuration and supplies current geometry. Hosts can replace the configuration as a value.
- `Input::KeyDown` translates through the pure `default_key_action` after IME handling, with group-header Enter mapped to `ActivateFocus`. `Input::Action` enters the same reducer directly. Both paths stage effects before changing state. `GridMove` describes both immediate movement and optional movement after a verified edit. Page advances use the current row axis at settlement.

## Consequences & Trade-offs
- **Gains**: Hosts can restore preferences without partial column changes, share navigation across table and grid views, and reject stale work at the boundary that owns its identity.
- **Costs**: Layout changes allocate temporary candidate storage. Restoring source state requires a matching prepare. Hosts must migrate older layout versions before applying them. Custom keymaps own chord recognition and IME routing. Explicit cancel commands remain available during composition.

## Considered Options
- **Shared kernel and separate portable and source-scoped snapshots (Chosen)**: One layout transaction keeps geometry consistent while source IDs protect occurrence and group intent.
- **Replay individual setters (Rejected)**: Repeated solves expose intermediate geometry and can cancel a valid edit or move the anchor multiple times.
- **Persist ranks and group IDs (Rejected)**: Both depend on the current materialization. Typed paths remain meaningful after a new group trie is built.
