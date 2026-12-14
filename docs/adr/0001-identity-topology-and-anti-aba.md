# ADR-0001: Identity, DAG Topology, and Anti-ABA Writes

- **Status**: Accepted
- **Date**: 2026-12-14

## Context & Decision Drivers
- Desktop workbenches and game-engine editors reuse entities across multiple views or tree paths (e.g. a mesh appearing under both `Level/Buildings` and `Favorites`). Keying expansion or focus only on `RowId` couples unrelated branches.
- SQLite `INTEGER PRIMARY KEY` (without `AUTOINCREMENT`), ECS entity slots, and switching datasets can reuse `(row_id, version)` pairs, enabling ABA write corruption where a stale edit or Undo overwrites a newly inserted entity.
- Using a whole-table revision for optimistic concurrency control (OCC) fails on 60 Hz streaming tables (such as profilers) where unrelated row updates invalidate active edits every frame.

## Decision Outcome
Gridloom separates identity into explicit, strongly typed domains:
- `SourceId(u64)`: Identifies a dataset instance; switching `SourceId` isolates history, selections, and in-flight transactions.
- `RowId(u64)`: Stable business entity identity that is never reused for a distinct entity within a `SourceId` lifetime. Combined with `RecordVersion(u64)` (per-record or per-field version), it forms `WriteTarget { source, row, field, expected_version }`.
- `OccurrenceId(u64)`: Identifies a specific appearance of a `RowId` along a tree path. Tree expansion, path focus, and local visual edits key on `OccurrenceId`. Flat sources with unique `RowId` map `OccurrenceId(row_id.0)` in O(1).
- `GroupId(u64)` and `DisplayKey::{Data(OccurrenceId), Group(GroupId), Gap { source, query_epoch, route, ordinal }}`: Disjoint namespaces for synthetic groups and unloaded remote placeholders (`Gap` is never writable).
- `ViewRank(u64)` and `FrameToken { source_id, data_rev, view_epoch, layout_epoch, frame_id }`: Display ordinals always pair with `FrameToken` so stale UI hits revalidate by `DisplayKey` before mutating state.
- Multi-occurrence and hierarchical topology enter through an optional `TreeTopologySource` read lease rather than forcing every flat `DataSource` to carry tree metadata.

## Consequences & Trade-offs
- **Gains**: Eliminates ABA overwrites, supports true DAG/multi-occurrence trees, keeps 60 Hz live tables editable without false OCC conflicts, and keeps flat tables zero-overhead.
- **Costs**: Hosts whose backing stores recycle primary keys must combine keys with a monotonic generation or map them to non-reusable `RowId`s.

## Considered Options
- **`RowId` + `OccurrenceId` + `RecordVersion` + optional `TreeTopologySource` (Chosen)**: Cleanly separates write authority from tree visual paths and scales to flat, tree, DAG, and streaming hosts.
- **Physical `u64` row index as identity (Rejected)**: Breaks post-sort editing, multi-occurrence trees, and ABA safety.
- **Whole-table revision as OCC token (Rejected)**: Breaks interactive editing whenever background rows stream or update.
