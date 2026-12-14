# ADR-0004: Atomic Reducer, Explicit Tree Overlays, and Single History Ownership

- **Status**: Accepted
- **Date**: 2026-12-14

## Context & Decision Drivers
- If `reduce()` mutates internal state or pushes half of a transition's `Effect`s before hitting `EffectQueue` capacity, replaying the input produces corrupt half-committed state (e.g. stuck pointer capture or committed state with no `ApplyPatch` effect).
- XOR-toggled tree expansion (`default_depth.expands(depth) ^ toggled`) flips user intent whenever a node moves across a `Levels(n)` depth boundary, and conflating filter auto-expansion with base expansion destroys user work when filters clear.
- Embedded grids inside hosts with document/scene Undo (such as Fret/Nara/Celadon) suffer split-brain double-undo bugs if the grid silently maintains a competing Undo stack.
- Aliased cells (multiple `OccurrenceId`s for one `RowId` or multiple `ColId`s for one `FieldId`) create ambiguous visual overlay anchors and conflicting batch pastes.

## Decision Outcome
- `reduce(&mut state, input, &mut effects) -> Result<Dirty, CapacityError>` guarantees strong atomicity: a `CapacityError` leaves state, `EffectQueue`, and input progress completely untouched. Hosts never re-enter `reduce` synchronously from an effect handler.
- Tree visibility uses three explicit layers: `ExpandDepth` default + `base_overrides: BTreeMap<OccurrenceId, bool>` (desired boolean, never XOR) + query-scoped `filter_overrides: BTreeMap<OccurrenceId, bool>`, plus explicit `ParentMatchPolicy::{PathOnly, IncludeSubtree}` and tri-state `Keep::{Yes, No, Unknown}`.
- `HistoryOwner` defaults to `HistoryOwner::Host` (or `Disabled` for read-only `TableView`), where committed edits emit versioned patch effects to the host's single Undo stack. Standalone grids opt into `HistoryOwner::Grid(HistoryBudget { max_entries, max_bytes })`.
- `EditSession` carries `session_id`, `WriteTarget` (for OCC mutation), `VisualOrigin { occurrence, col }` (for anchoring the single overlay widget from the published `GridViewSnapshot`), `draft_rev`, and `ime_composing` substate. Asynchronous validations match `(session_id, draft_rev, req_id)`; submitted writes live in an `InFlightWriteTable` independent of query/editor changes so late SQLite confirmations still settle history and invalidate caches.
- Batch paste deduplicates patches by canonical `(RowId, FieldId)` before write (rejecting or policy-resolving conflicting duplicate targets). System clipboard copy enforces an explicit byte ceiling separate from bounded streaming file export.
- Host adapters (e.g. Fret/GPUI/egui) treat `gridloom-core` as the single writer of order, selection, focus, and scroll rather than wrapping a second autonomous table widget.

## Consequences & Trade-offs
- **Gains**: Deterministic cross-host replay, zero dual-Undo bugs, safe CJK IME handling, reversible tree filtering, and clean crash-free error handling under bounded buffers.
- **Costs**: Staging effects before commit adds a small bounded scratch array per `reduce` step.

## Considered Options
- **Default `HistoryOwner::Host` + explicit opt-in `HistoryOwner::Grid` (Chosen)**: Fail-safe for embedded editors (`Fret`, `Nara`, `Celadon`) while keeping standalone Undo one builder call away.
- **Default `HistoryOwner::Grid` (Rejected)**: Risks silent dual-Undo corruption whenever embedded into a larger host application.
- **XOR tree toggle set (Rejected)**: Corrupted by node reparenting across `ExpandDepth::Levels(n)` and filter resets.
