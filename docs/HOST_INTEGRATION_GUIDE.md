# Gridloom Host Integration Guide (v0.3)

This guide is the practical integration manual for embedding **Gridloom** (`gridloom` / `gridloom-core` `0.3.0`) inside a desktop, web/WASM, or GPU UI host (GPUI, egui, iced, wgpu, Dear ImGui, or TUI).

Every core recipe in this guide is backed by compiled end-to-end tests in [crates/gridloom/tests/host_integration_guide.rs](../crates/gridloom/tests/host_integration_guide.rs).

---

## 1. Choosing an Entry Point & Ownership Model

| Entry Point | When to Use | What It Owns |
| :--- | :--- | :--- |
| **`TableView`** | Read-only tables, logs, inspectors, and dashboards with uniform row heights | Shared `ViewportLayoutKernel`, column layout/widths/pins/RTL, sorting, filtering, multi-level grouping, `RemotePassthrough`, sticky-safe scroll helpers, zero-alloc projection & hit-testing |
| **`GridEngine`** | Interactive desktop grids, editable tables, variable-height rows, `TreeGrid`, or paged remote views | Everything in `TableView`, plus variable `RowAxis` + measurement cache, scroll anchoring, pinned top/bottom rows, `TreeGrid` DAG expansion, capture-first gestures, keyboard navigation, 2D range selection, transactional editing, OCC history, `PageRequestTracker`, and bounded TSV/CSV codecs |

### Single-Authority Rule

`GridEngine` is the **sole writer** of display order, solved column widths, logical scroll (`scroll_x`, `scroll_y`), selection, focus, and edit session state. Your UI adapter should:
- Never mirror mutable sort/selection/scroll state in parallel fields that can drift from the engine.
- Pass `&dyn DataSource` as a **short-lived read lease** only during `prepare`, `hit_hint_for(_tree)`, `focus_hit_hint`, lease-aware scroll/measurement calls, clipboard export/paste planning, and analytics.
- Never call back into `DataSource` during `project_into` or `hit_test`.

### Choosing `HistoryOwner`

- **`HistoryOwner::Host` (default)**: Recommended whenever your application already has a document-wide Undo/Redo stack (editors, canvases, notebooks). Gridloom verifies every write receipt and records a `WriteSettlement` + `Effect::WriteSettled { tx_id }`; your host pulls the verified `CommittedPatch`es into its own Undo stack and handles `Effect::HostUndoRequest` / `Effect::HostRedoRequest`.
- **`HistoryOwner::Grid(HistoryBudget)`**: Recommended for standalone grids where the table itself owns `Ctrl+Z` / `Ctrl+Y`. Configure `version_scope` to match `DataSource::version_scope()`.
- **`HistoryOwner::Disabled`**: Read-only or append-only grids.

---

## 2. Implementing `DataSource` & `TreeTopologySource` Correctly

Gridloom separates **revisions** so unrelated mutations do not invalidate caches or cancel in-flight page requests:

| Method | Advance When... | Why It Matters |
| :--- | :--- | :--- |
| `source_id()` | Switching to a different dataset/table/query tab | Atomically isolates selection, edit sessions, settlements, in-flight writes, pins, residents, and group tries |
| `revision()` | Any cell value, row set, or cached page changes | Validates short read leases (`FrameToken::data_rev`) |
| `snapshot_revision()` | The **backend logical snapshot** changes (e.g., server re-query or write) — **keep stable during page backfill!** | `PageRequestTracker` fences stale replies by `snapshot_revision()`. Keeping it constant while pages load prevents backfilling page 1 from cancelling sibling in-flight page 2 |
| `order_revision()` | Row order changes (insert, remove, reorder) — keep stable on pure cell edits | Prevents unnecessary `view_epoch` bumps and selection invalidation on `IdentityFlat` cell edits |
| `membership_revision()` | Matching row membership changes | Preserves `SelectAll` exclusions across pure value edits when membership is unchanged |
| `semantic_revision()` | Host custom comparator (`compare_id`) or custom filter (`CustomFilterId`) semantics change | Invalidates cached sort/filter results when host-defined logic changes |
| `version_scope()` | Declare `Some(VersionScope::Row)` or `Some(VersionScope::Field)` | Prevents mismatched OCC receipt rebasing under `HistoryOwner::Grid` |

### `SliceSource` Safety Note

For read-only in-memory slices with custom business keys, prefer **`SliceSource::try_with_row_id_indexed`** over `with_row_id_indexed` so duplicate keys fail fast with `DuplicateRowIdError` instead of silently shadowing earlier rows:

```rust
let source = SliceSource::new(SourceId(1), rev, &rows, cell_fn)
    .try_with_row_id_indexed(|row, _| RowId(row.id))?;
```

---

## 3. The Canonical Host Frame & Event Loop

Keep a reusable `FrameBuffers` and `EffectQueue` on your host widget (never reallocate them every frame).

```rust
struct HostGrid {
    engine: GridEngine,
    buffers: FrameBuffers,
    effects: EffectQueue,
    logical_headers: Vec<LogicalHeaderCell>,
}
```

### Step-by-Step Cycle

1. **Flush deferred layout effects** (e.g., pointer releases from a prior `set_columns` or `set_direction` that interrupted a drag):
   ```rust
   self.engine.flush_layout_effects(&mut self.effects)?;
   ```
2. **Prepare against a short read lease** whenever source revisions, query, grouping, tree expansion, or pins changed:
   ```rust
   self.engine.prepare(source, &mut self.effects)?;
   ```
3. **Pre-flight capacities and project with 0 B steady-state allocations**:
   ```rust
   let req = self.engine.frame_requirements()?;
   self.buffers.ensure_capacity(req);
   let snapshot = self.engine.project_into(&mut self.buffers)?;
   // Render snapshot (Section 4) — snapshot borrows self.buffers, NOT source!
   ```
4. **Normalize pointer/keyboard input into `HitHint` + `Input` and reduce atomically**:
   - For pointer events on flat/grouped grids: `engine.hit_hint_for(source, &snapshot, phys_x, phys_y)?`
   - For pointer events on `TreeGrid`s: `engine.hit_hint_for_tree(source, &snapshot, phys_x, phys_y, disclosure_metrics)?`
   - For keyboard events (`F2`, `Space`, typing to edit): `engine.focus_hit_hint(source)?`
   - Feed into `engine.reduce(input, hit, &mut self.effects)?`.
5. **Drain and route every effect**. Borrow the queue and engine separately. Pass a callback that captures the host fields needed to handle overlays, clipboard requests and writes. Queue replies until the drain finishes.

```rust
impl HostGrid {
    fn route_effects(
        &mut self,
        mut handle_host: impl FnMut(&mut GridEngine, Effect) -> Result<(), GridError>,
    ) -> Result<(), GridError> {
        let Self {
            engine, effects, ..
        } = self;
        for effect in effects.drain() {
            match effect.owner() {
                EffectOwner::Engine => {
                    engine.apply_grid_effect(effect)?;
                }
                EffectOwner::Host => handle_host(engine, effect)?,
            }
        }
        Ok(())
    }
}
```

6. **Resolve pending keyboard focus** under a current lease before changing the view order.
   ```rust
   let _ = self.engine.resolve_pending_focus(source)?;
   ```
   After `resolve_pending_focus`, `engine.navigation_target()` gives the live visual `(ViewRank, visual_col)` for painting the focus ring.
7. **Re-`prepare` if any `Engine` effect mutated sort/expansion** (or mark your widget dirty for the next frame).

> **Capacity and retry.** `reduce` and `flush_layout_effects` return `Result<_, CapacityError>`. `prepare` and `apply_grid_effect` return `Result<_, GridError>`. A capacity failure from `prepare` is `GridError::Capacity(err)`. On a capacity failure the operation preserves the engine and queue. Drain prior effects, reserve at least `err.required` free slots and retry the same operation.

---

## 4. Zero-Allocation Rendering, Sticky Deduplication & External Headers

### Rendering Body Rows + Multi-Level Sticky Groups

Never iterate `snapshot.rows` and `snapshot.sticky` separately and deduplicate by hand. Use **`snapshot.display_rows()`**, which merges both slices in visual rank order with **zero heap allocation**, emitting each sticky group header exactly once with its clipped sticky geometry:

```rust
let (body_y0, body_y1) = snapshot.unoccluded_body_clip_y();

for (row, is_sticky) in snapshot.display_rows() {
    if !row.visible {
        continue;
    }
    // Paint sticky headers above the unoccluded body clip; clip regular rows to (body_y0, body_y1).
    let _clip_y = if is_sticky {
        (row.phys_y0, row.phys_y1)
    } else {
        (row.phys_y0.max(body_y0), row.phys_y1.min(body_y1))
    };
}
```

### Rendering Columns Across Left / Center / Right Panes (LTR & RTL)

- Iterate all projected columns in physical left-to-right paint order with **`snapshot.columns_in_visual_order()`** (a zero-allocation `DoubleEndedIterator`; reverses only the center pane in RTL).
- Use **`snapshot.columns_in_pane(PinZone::Left | Center | Right)`** when painting per-pane clip layers using `snapshot.pane_clips` (physical) or `snapshot.pane_clips_subpx` / `snapshot.center_clip_subpx()` (logical).
- Look up a column from a visual index in `O(1)` via **`snapshot.column_by_visual_index(visual_col)`**.
- Map a viewport-local point into scroll-independent content subpixels (for custom marquees or coordinate tools) via **`snapshot.content_point_subpx(local_x_subpx, local_y_subpx)`**.

### External Native Header Container (`header_row_height_subpx == 0`)

If your UI framework renders column headers in a dedicated outer widget rather than inside Gridloom's viewport:
1. Set `Viewport { header_row_height_subpx: 0, .. }`.
2. Reuse a `Vec<LogicalHeaderCell>` and call **`engine.project_logical_headers_into(include_overscan, &mut self.logical_headers)`** (also available on `TableView`).
3. Each `LogicalHeaderCell` provides `kind`, `pin`, `depth`, `col_start..col_end`, `row_span`, `local_x0..local_x1`, `clip_x0..clip_x1`, `sticky_label_x_subpx`, and `visible` — including RTL mirroring and split pinned group headers.

### Multi-Range Selections

Each `SelectionFragment` carries `range_index` (`0..stack.len()` for stacked ranges, `stack.len()` for the active range) and `active: bool`, plus `borders: BorderEdges` for crisp outer strokes without double-drawing interior borders.

---

## 5. Variable Row Heights & Automatic Column Widths

### Variable Row Heights (`RowMeasurementStore`)

1. **Always set a measurement cache budget** on large tables (e.g. `engine.set_max_measured_entries(Some(16_384))`) so scrolling through millions of rows never grows memory unboundedly.
2. **Never use `set_max_measured_entries(Some(0))` to clear measurements.** Use the dedicated invalidation APIs instead (they preserve your configured budget):
   - Font/DPI/theme change: `engine.clear_row_measurements_with_source(source)?` (O(1) fast path when no explicit overrides exist).
   - Width signature change: `engine.invalidate_row_measurements_except_width_sig_with_source(source, width_sig)?` — or opt into automatic invalidation via:
     ```rust
     engine.set_auto_invalidate_height_driving(true);
     ```
     Tag wrap-sensitive columns with `ColumnFlags::HEIGHT_DRIVING`. Whenever any column/viewport/patch/measured-width change alters `engine.height_driving_width_signature()`, Gridloom clears stale measurements transactionally inside the same layout commit.
   - Selective pruning: `engine.retain_row_measurements_with_source(source, |target, key| ...)` or `engine.reconcile_measurement_identities(source)?` (three-state safe: never retires evicted pages on `Windowed` remote sources!).
3. **Batch measurements per frame** using `record_row_measurements_with_source(source, &updates)` with `register_if_needed: true` so the engine validates the lease once, updates each band's `RowAxis` in one batch, and preserves the scroll anchor once.
4. **Choose stale-key behavior** via `register_measurement_key_with_source(source, key, StaleHeightPolicy::KeepUntilMeasured | RevertToFallback)`.

### `WidthPolicy::Auto` Without Polluting Persisted Layouts

Precedence for solved column width is strictly:
`live resize preview > manual_width > measured_column_width (Auto only) > WidthPolicy`.

- Call **`engine.set_measured_column_width(col_id, measured_subpx)`** (or `table.set_measured_column_width(...)`) for content-measured widths on `WidthPolicy::Auto` columns.
- Measured widths are **never** written into `LayoutSnapshot::columns[*].manual_width_subpx`, so auto-sized columns stay responsive across restarts, while user drags (`set_column_width` / `ColumnResizeCommit` / `ColumnLayoutPatch`) persist as explicit `manual_width` overrides.
- Clear them with `clear_measured_column_width(col_id)` or `clear_measured_column_widths()`.

---

## 6. Sticky-Safe Scrolling, Reveal & Horizontal Anchors

- **Scroll with a lease whenever possible** (`scroll_to_with_source`, `scroll_by_with_source`, `set_viewport_with_source`, `scroll_to_row_with_source`, or `capture_scroll_anchor_with_source`). On `IdentityFlat` views, this resolves the anchored row to its durable `RowId` immediately so inserts/reorders before the next `prepare` keep the exact row pinned on screen.
- **Jump to a rank without sticky-header occlusion**:
  ```rust
  let _moved = engine.scroll_to_row_with_source(source, target_rank, SubPx::ZERO)?;
  // Or compute the exact offset without mutating state (e.g., for smooth scroll animation):
  if let Some(target_y) = engine.scroll_offset_for_rank(
      target_rank,
      SubPx::ZERO,
      viewport.height_subpx,
      viewport.max_sticky_depth,
  ) {
      // animate toward target_y
  }
  ```
- **Minimal reveal** (scroll only if clipped by top/bottom edges or multi-level sticky headers):
  `engine.reveal_row_scroll_offset(rank, current_y, viewport.height_subpx, viewport.max_sticky_depth)` and `engine.reveal_column_scroll_offset(col_id, current_x, viewport.width_subpx)`.
- **Keep the user's horizontal reading position stable** across column resize/show/hide/pin/reorder/patch operations:
  ```rust
  engine.set_horizontal_anchor_mode(HorizontalAnchorMode::KeepLeadingCenterColumn);
  ```

---

## 7. Remote Paging & `ProjectionMode::RemotePassthrough`

### Server-Owned Sort / Filter / Grouping (`RemotePassthrough`)

When toggling between local and server-side query execution, **do not wipe `QuerySpec`** to bypass local execution. Switch `ProjectionMode` instead:

```rust
engine.set_projection_mode(ProjectionMode::RemotePassthrough);
```

- `engine.query()` retains `sort`, `filter`, and `group_by` so header sort indicators, filter badges, and `LayoutSnapshot` stay intact.
- `ExecutionPlan` routes non-empty sort/filter/grouping stages to `StageExecutor::Remote` and passes the server-ordered rows straight through.
- For server-filtered trees, implement `TreeTopologySource::remote_direct_match(occurrence)` so `SelectAll` and aggregates exclude pure path-scaffolding ancestors.

### Paged Loading & Virtual Tail Placeholders

1. Enable a trailing virtual loading slot when total row count is unknown or lower-bounded:
   ```rust
   engine.set_flat_tail_policy(FlatTailPolicy::Placeholder);
   ```
   The virtual tail renders as an explicit `DisplayKey::Gap` and is excluded from `data_row_count()`, `nth_data_rank()`, and `resolve_hit()`.
2. Drive fetches through `next_page_hint()` + `make_page_key()` + `PageRequestTracker`:
   ```rust
   if let Some((route, start)) = engine.prepared().and_then(PreparedView::next_page_hint) {
       if engine.page_tracker().pending(route, start).is_none()
           && engine.page_tracker().remaining() > 0
       {
           let req_id = next_request_id();
           if let Some(key) = engine.make_page_key(route, start, page_size, proj_hash, req_id) {
               engine.page_tracker_mut().register(key)?;
               spawn_async_fetch(key);
           }
       }
   }
   ```
3. Call `accept_page_reply` before changing the cache. It rejects old replies as soon as a pending query or policy change invalidates the prepared order, including the interval between `set_sort` and `prepare`. Register requests for the new query after preparation.
   ```rust
   if engine.accept_page_reply(reply_key) {
       cache.insert_page(reply_payload); // bump revision(), keep snapshot_revision() stable!
       engine.prepare(&cache, &mut effects)?;
   }
   ```

---

## 8. Editing, Typed Drafts, Paste & `HistoryOwner::Host` Undo

### Inline Edit Lifecycle

1. On `Effect::BeginEditOverlay { session_id, origin, seed_char }`:
   - Read the target from `engine.active_edit()` (or `origin`) under your read lease.
   - Call `engine.initialize_edit(session_id, target, original_value)`.
   - Open your UI editor widget bound to `session_id`.
2. Stream user edits with `session_id` (stale inputs from closed overlays are ignored automatically):
   - Text/IME editors: `Input::TextInput { session_id, text, ime_composing }` and `Input::ImeComposition { session_id, active }`.
   - Typed widgets (checkboxes, dropdowns, dates, numeric pickers): `Input::SetDraftValue { session_id, value, ime_composing: false }`.
3. Handle `Effect::RequestValidation { session_id, draft_rev, req_id }` -> reply with `Input::ValidationReply { session_id, draft_rev, req_id, valid }`.
4. Handle `Effect::ApplyWrite { tx_id, atomic }`:
   - Inspect patches via `engine.in_flight_write(tx_id)`.
   - Execute OCC-checked write against your store and reply via `Input::WriteReply { tx_id, outcome }`.
5. Handle `Effect::WriteSettled { tx_id }` (especially under `HistoryOwner::Host`):
   ```rust
   if let Some(settlement) = engine.take_write_settlement(tx_id) {
       if !settlement.committed.is_empty() {
           host_undo_stack.push(settlement);
       }
   }
   let dropped = engine.take_dropped_write_settlements();
   if dropped > 0 {
       host_undo_stack.insert_barrier(); // Log exceeded 256 undrained replies
   }
   ```
   Under `HistoryOwner::Grid`, listen for `Effect::HistoryBarrier { tx_id }` (emitted when an over-budget write clears older undo entries so `Ctrl+Z` can never skip across an unrecorded mutation) and `Effect::HistoryConflict(conflict)`.
6. **Active edit protection**: `set_columns`, `set_column_visible(_, false)`, `apply_column_layout`, and `apply_layout` return `Err(GridError::ActiveEditConflict)` with zero state mutation if they would hide, remove, or retype the actively edited column. Cancel/commit the edit before applying conflicting schema changes.

### Typed Clipboard Paste

Use **`engine.plan_paste_patches_with`** to parse clipboard TSV strings directly into typed `OwnedValue`s (returning `None` to skip unconvertible or read-only cells cleanly), then submit via `engine.submit_paste_write(patches, atomic, &mut effects)?`. Wire `Effect::RequestClipboardCopy`, `RequestClipboardPaste`, and `RequestClipboardCut` to your OS clipboard bridge.

---

## 9. `TreeGrid` Disclosure Hit-Testing & DAG Selection

- Mark the hierarchy column with `ColumnFlags::TREE_PRIMARY`.
- Paint the disclosure chevron using **`tree_disclosure_rect(&snapshot, &row, &col, depth, metrics)`** so paint coordinates and hit coordinates share one exact physical-pixel source of truth in both LTR and RTL.
- Resolve pointer hits via **`engine.hit_hint_for_tree(source, &snapshot, phys_x, phys_y, metrics)?`** — clicks inside the chevron return `HitHint::TreeChevron`, clicks elsewhere in the cell return `HitHint::Cell`.
- For multi-occurrence DAG trees, use `is_occurrence_selected`, `set_occurrence_selected`, `replace_selected_occurrences`, and `select_tree_subtree(source, root, SubtreeSelectionScope::VisibleOnly | AllInTopology, additive)` so selecting one occurrence does not conflate duplicate placements of the same `RowId`.

---

## 10. Atomic Column Updates, Persistence (`serde`) & Multi-Source Switching

### Batching Column Changes Atomically

Whenever restoring user preferences or applying multiple column changes at once, prefer **`ColumnLayoutPatch` + `apply_column_layout`** over chaining `reorder_column` / `set_column_visible` / `set_column_pin` / `set_column_width`. It runs one validation, one `ActiveEditConflict` check, one width solve, one header compile, and one epoch bump — and returns `Ok(false)` on exact no-ops without interrupting active gestures.

### Portable Layout vs Source-Scoped View State

Enable `gridloom = { version = "0.3", features = ["serde"] }`:

- **Portable across datasets (`LayoutSnapshot` v6)**: `capture_layout` / `apply_layout` (for `GridEngine`) and `capture_table_layout` / `apply_table_layout` (for `TableView`). Persists column order, visibility, pin zones, explicit manual widths, RTL direction, sort specs, grouping, presentation defaults, and portable tree defaults (`ExpandDepth`, `FilterExpandPolicy`).
- **Bound to one `SourceId` (`ViewStateSnapshot` v1)**: `capture_view_state` / `apply_view_state`. Persists absolute scroll offsets, lossless typed collapsed group paths (including nested paths under collapsed parents and paths temporarily hidden by filters), and base tree disclosure overrides. Rejects cross-source mismatches with `PlanError::SourceMismatch`.
- **Multi-tab cleanup**: Staged per-source intent lives in one bounded `SourceStagingTable` (default cap: 64 sources, configurable via `set_max_staged_sources`). Call `engine.clear_staged_source(closed_source_id)` when a tab/document closes.

---

## 11. Common Pitfalls & Anti-Patterns Checklist

| Anti-Pattern | What Breaks | Correct v0.3 Pattern |
| :--- | :--- | :--- |
| `set_max_measured_entries(Some(0))` then `None` | Wipes your configured cache cap | `clear_row_measurements(_with_source)` or `auto_invalidate_height_driving(true)` |
| Calling `FrameBuffers::with_requirements(req)` every frame | Reallocates all 8 frame vectors every frame | Keep one `FrameBuffers` and call `buffers.ensure_capacity(req)` |
| Iterating `snapshot.rows` and `snapshot.sticky` separately without dedup | Sticky group header mounts/paints twice | `for (row, is_sticky) in snapshot.display_rows()` |
| Clearing `QuerySpec` when switching to server sorting/filtering | Header sort arrows vanish and layout snapshots lose query state | `set_projection_mode(ProjectionMode::RemotePassthrough)` |
| Passing `token.data_rev` to `PageRequestTracker::accept` | Backfilling page 1 cancels sibling in-flight page 2 | Use `engine.make_page_key(...)` + `engine.accept_page_reply(key)` and keep `DataSource::snapshot_revision()` constant during backfill |
| Calling `set_column_width` for content-measured `Auto` columns | Freezes responsive columns into `LayoutSnapshot` as user overrides | Use `set_measured_column_width` (kept separate from `manual_widths`) |
| Calling `scroll_to` without source on `IdentityFlat` before data mutates | Anchor degrades to `Gap` when rows insert/reorder | Use `scroll_to_with_source` / `scroll_by_with_source` / `capture_scroll_anchor_with_source` |
| Forgetting `effects.drain()` / `flush_layout_effects()` | Replays stale effects or leaks pointer captures across schema changes | Call `flush_layout_effects` before `reduce`, and drain with `for effect in effects.drain()` + `effect.owner()` |
| Ignoring `Effect::WriteSettled` under `HistoryOwner::Host` | After 256 replies, older settlements evict FIFO | Drain via `take_write_settlement(tx_id)` and monitor `take_dropped_write_settlements()` |
| Assuming `nth_data_rank()` on a `Windowed` source is always loaded | Returns a valid logical rank that may still be an unloaded `Gap` | Check `row_info(rank, Some(source))` for `DisplayKey::Data` vs `DisplayKey::Gap` |

---

## 12. Desktop Tactile Feel & Rendering Craft

### Custom Keybindings via `Input::Action(GridAction)`

Use `Input::KeyDown` for desktop defaults. For custom bindings, translate each shortcut once and dispatch `Input::Action`. The host owns modes and multi-key sequences. The engine owns selection, focus, navigation geometry and edit transactions.

`InteractionConfig` groups the four interaction settings on both `GridEngine` and `InteractionState`. Supply it with `with_interaction_config` at construction, or update a copy at runtime to preserve the other settings.

```rust
engine.set_interaction_config(InteractionConfig {
    edit_commit_advance: EditCommitAdvance::Spreadsheet,
    tab_boundary: TabNavigationPolicy::ExitAtBoundary,
    ..engine.interaction_config()
});
```

This example reserves Enter outside the editor, moves down with `j` and edits with `e`. It uses `default_key_action` for other shortcuts. Run it after the host IME has declined the keystroke.

```rust
let editing = engine.active_edit().is_some();
let action = match (key, modifiers, editing) {
    (KeyCode::Char('j'), Modifiers::NONE, false) => Some(GridAction::Move {
        direction: GridMove::Down,
        extend: false,
        additive: false,
        tree_aware: false,
    }),
    (KeyCode::Char('e'), Modifiers::NONE, false) => Some(GridAction::BeginEdit { seed_char: None }),
    (KeyCode::Enter, _, false) => None,
    _ => default_key_action(key, modifiers, editing, engine.interaction_config().edit_commit_advance),
};
if let Some(action) = action {
    let hint = engine.focus_hit_hint(source)?;
    engine.reduce(Input::Action(action), hint, &mut effects)?;
}
```

- Bind `h`, `k` and `l` to `Left`, `Up` and `Right` with `tree_aware: false` for plain cell movement. Bind `zo` and `zc` to `SetFocusedExpanded(true)` and `SetFocusedExpanded(false)`. Pass a fresh focus hint for group headers, editing and row activation. Desktop Enter on a group header uses `ActivateFocus`. A custom map can request that action explicitly.
- Route `EnsureCellVisible` to the engine and call `resolve_pending_focus(source)` under a fresh lease before changing the view order. A pending rank belongs to the current view. Page moves use the body height and measured row positions.
- `edit_commit_advance` defaults to `None`. With `Spreadsheet`, Enter moves down and Tab steps forward in visual order across rows. Shift reverses each step. A direct `GridAction::CommitEdit { advance: Some(GridMove::Right) }` chooses the move for this draft alone. Use `advance: None` to stay put. Movement waits for a verified commit. The engine locates the edited occurrence and column again at settlement. Materialized destinations acquire stable identity immediately. For identity-flat rows, either `prepare` or `resolve_pending_focus` can run first after the write. Standalone reducers should supply `ReduceContext::edit_origin` at commit and settlement when the visual order changes. `tab_boundary` defaults to `Clamp`. With `ExitAtBoundary`, transfer focus on `FocusBoundaryExited { forward }`.
- Escape unwinds capture, editing and multi-selection one layer at a time. `Input::KeyDown` ignores keys during composition. A host cancel button can dispatch `CancelEdit` or `CancelOrClearSelection` even then. `ClearSelection` also clears a single selected cell and preserves focus when the editor is closed.
- `click_outside_edit` defaults to `Commit`. Finish IME composition before validating a changed draft. Clean or uninitialized drafts close on the same click. `Cancel` discards the draft and processes the click. Both policies wait for pending validation or writes. This applies to primary and secondary clicks. Right-clicking the edited cell opens the menu without moving focus or closing the editor. A dirty outside click under `Commit` requests validation only. Wait for settlement and a new click before opening the menu.
- `drag_scroll` sets the edge zone and maximum speed. `GridEngine` supplies it to the reducer. When driving `InteractionState` directly, pass `state.interaction_config().drag_scroll` in `ReduceContext::drag_scroll_config`.

### Pointer and Rendering Behavior

| Input | Engine behavior and host responsibility |
| --- | --- |
| Hover and resize | Apply `CursorChanged` even when dirty flags are empty. Hovering a handle shows `ColResize`. Drag beyond 2 px for a preview. Double-click requests `AutoFitColumn` without capture. Measure in the host and apply the width using the policy in §5. |
| Selection drag | Capture on press. Crossing a cell or moving more than 4 px starts dragging. Feed `AnimationTick` while requested. Each axis ramps independently near its edge and continues at full speed outside the center pane or unobscured body. |
| Right-click | Open `RequestContextMenu` at the supplied local subpixel coordinates. Read the resulting selection, which retains selected targets and replaces the selection for a new cell. |
| TreeGrid arrows | On `TREE_PRIMARY` (first display column by default), Right expands or descends and Left collapses or ascends. RTL reverses the keys. Forward `SetExpanded { source, view_epoch, occurrence, expanded }` unchanged and prepare again. A deferred effect from an earlier filter scope returns `Ok(false)`. |
| Wheel | Forward unscaled deltas and units. Lines use default row height and pages use body height. Shift routes a purely vertical wheel to horizontal scroll. Apply `ScrollBy` once. |

Keep frequent focus, selection and scroll updates at **0ms**. Use tabular figures (`tnum`) for changing numbers and concentric radii for nested surfaces (`outer = inner + padding + border`). For fractional-DPI parity, paint and hit-test the same snapped physical edges, deriving widths from adjacent edges. Keep the frame pump idle at rest. Stop drag ticks on `RequestTick(false)` and honor `reduced_motion` by removing decorative travel.
