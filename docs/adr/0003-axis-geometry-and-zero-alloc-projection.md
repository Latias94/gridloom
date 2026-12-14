# ADR-0003: Fixed-Point Axes, Three-Pane Geometry, and Zero-Alloc Projection

- **Status**: Accepted
- **Date**: 2026-12-14

## Context & Decision Drivers
- At 1,000,000 rows × 28 px (28M px), `f32` loses 1 px precision (`> 2^24`), causing drift in incremental prefix structures and hit-test misalignment.
- Fractional DPI scaling (`1.25x`, `1.5x`, `1.75x`) causes 1-device-pixel seams when row origins and row heights are rounded independently.
- Virtualizing 1M rows with a dense Fenwick tree plus `sizes`/`measured` arrays always allocates ~13 MB even when all rows share one fixed height, and slows random-jump projection due to cache misses.
- Maintaining separate 0-based virtual coordinate systems per pin zone breaks cross-pin range selection and auto-scroll.

## Decision Outcome
- Global row/column coordinates use unsigned 64-bit fixed-point subpixels (`SubPx`: `1 logical px = 64 subpx`) with `checked_*` and `u128` intermediate math, converting to signed local viewport offsets only after subtracting the pane origin.
- `AxisIndex` provides `Fixed` (0 B row array, O(1) seek) for uniform and unbounded remote axes, and `Chunked256` (256-row inclusive `u32` block prefixes + block-level `u64` Fenwick, ~4 MB at 1M rows, up to 262,143 px single-row height without overflow tables) for dense variable-height resident axes. Unbounded remote counts never allocate dense block directories.
- Horizontal space partitions into `PinnedLeft`, `Center` (`scroll_x`), and `PinnedRight`; vertical space into `HeaderBand`, `PinnedTop`, `Body` (`scroll_y`), and `PinnedBottom`. All selection and navigation operate in unified display coordinates and split into pane clip rectangles only during projection.
- Physical edges snap cumulatively via `E(i) = round((origin + edge_i) * scale)` and derive cell extents as `E(i+1) - E(i)`, skipping zero-area fragments. `Band` retains both unclipped origin bounds and clipped viewport bounds so partially clipped cells preserve text alignment.
- `FrameRequirements` computes exact pre-flight capacities (minimum row height, overscan, pin zones, split multi-level headers, sticky depth, selection fragments, and hit regions) before `project_into`. Once satisfied, `project_into` and `hit_test` perform `0` heap allocations and never publish a partial snapshot on `CapacityError`.
- Scroll anchoring tracks `(anchor_key: DisplayKey, sticky_ref_subpx, intra_offset_subpx)` per axis with mutually exclusive modes (`Anchor`, `ThumbDrag`, `FollowTail`, `ExplicitJump`) and versioned measurement keys.

## Consequences & Trade-offs
- **Gains**: Watertight rendering at any DPI, 0 B axis overhead for fixed-height tables, 3× faster variable-height jump projection than plain Fenwick, and deterministic 0-alloc rendering frames.
- **Costs**: Hosts must supply integer subpixel dimensions and avoid round-tripping global scroll offsets through `f32`.

## Considered Options
- **`Fixed` + `Chunked256` internal `AxisIndex` in `SubPx` (Chosen)**: Empirically verified in `GridLab` (4.03 MB vs 12 MB Fenwick, 469 ns vs 1,393 ns jump p95) and stays `Send + Sync` with 0 dependencies.
- **Runtime dependency on `virtualizer` 0.4 (Rejected)**: `virtualizer` targets 1D lists with `Arc<dyn Fn>` callbacks, `Cell` (`!Sync`), and permanent 13 MB fixed-height arrays. It remains an independent 1D library and benchmark baseline.
- **`u16` subpixel heights with overflow side-table (Rejected)**: Caps normal rows at 1023 px and adds branchy side-table indirection to save ~1.8 MB at 1M rows.
