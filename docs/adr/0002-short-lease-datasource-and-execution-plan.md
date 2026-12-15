# ADR-0002: Short-Lease DataSource and Multi-Stage ExecutionPlan

- **Status**: Accepted
- **Date**: 2026-12-14

## Context & Decision Drivers
- Game engines (ECS `&World`), columnar buffers (`RecordBatch`), and SQLite page caches cannot safely hand `'static` ownership or long-lived borrows into a persistent grid state.
- Storing business row generics `T` or per-column closures inside `GridState` infects commands, snapshots, undo entries, and every host adapter with lifetime and generic constraints.
- Running client-side sorting or global filtering on an incomplete windowed source (e.g. 3 cached pages out of 1M SQLite rows) silently corrupts sort order and totals.
- NaN floats or inconsistent SQL vs local collations violate strict weak ordering and cause unstable pagination or panics.

## Decision Outcome
- `GridEngine` / `GridState` is strictly monomorphic (`'static + Send + Sync`). Preparation, hit and focus resolution, clipboard operations, analytics, and lease-aware measurements and resident-row resolution can borrow `&dyn DataSource` for the duration of the call. Hot-path `project_into()` and `hit_test()` never call `DataSource`.
- `DataSource` represents an immutable, non-blocking read lease over materialized host state (e.g. bounded SQLite page cache or read-phase ECS world). It exposes `BatchSource` discovery via `fn batch_source(&self) -> Option<&dyn BatchSource>` while keeping the base trait dyn-compatible.
- `Read<T>` distinguishes `Value(T)`, `Missing` (not yet resident), and `Failed(u16)` from `CellValue::Null`.
- `ExecutionPlan` negotiates per-stage execution (`Local`, `Remote`, `Bypass`, `Unsupported`) across filter, sort, tree closure, grouping, seek, and export from `SourceCapabilities` and `Count::{Exact, LowerBound, Unknown}`.
- `SortSpec` compares signed integers, unsigned integers, and floats exactly in a shared numeric order. Null and unavailable-read placement stay independent of sort direction. Collation ties advance to the next sort key before the final source-slot tie-breaker. Plan negotiation validates host comparators and predicates through the source lease, whose semantic revision is stamped into the frame token.
- Paged requests use `PageKey { source, paging_epoch, snapshot_rev, route, projection_hash, start, limit, request_id }`. The paging epoch scopes remote ordinal order, independently of the membership `query_epoch` used by select-all. Backends must verify both the paging generation and snapshot revision and invalidate cached pages and checkpoints when either changes. Page fills can resolve old gaps only within the same paging generation; a data revision change advances `paging_epoch` when either lease lacks an independent order revision. Topology revisions must distinguish structural changes from residency-only updates. With a stable paging context, changes in visible remote tree segments still advance `view_epoch`.

## Consequences & Trade-offs
- **Gains**: Zero generic contagion, zero-copy compatibility with ECS/Arrow/SQLite, deterministic pagination, and safe refusal of invalid global operations on windowed sources.
- **Costs**: Host adapters must keep read leases non-blocking and perform async I/O outside `gridloom-core`.

## Considered Options
- **Monomorphic core + short `&dyn DataSource` lease + `ExecutionPlan` (Chosen)**: Unifies local slices, ECS, Arrow, and SQLite behind one testable contract.
- **Generic `Grid<T, D>` owning `Box<dyn DataSource>` (Rejected)**: Prevents borrowing transient ECS/Arrow views and forces `String` boxing or `T: Clone`.
