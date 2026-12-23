# gridloom-core

**Zero-dependency `#![no_std] + alloc`, `#![forbid(unsafe_code)]` headless Data Grid & `TreeGrid` kernel.**

[![CI status](https://github.com/Latias94/gridloom/actions/workflows/ci.yml/badge.svg)](https://github.com/Latias94/gridloom/actions/workflows/ci.yml)
[![gridloom-core on crates.io](https://img.shields.io/crates/v/gridloom-core.svg)](https://crates.io/crates/gridloom-core)
[![Rust API documentation](https://docs.rs/gridloom-core/badge.svg)](https://docs.rs/gridloom-core)
[![MSRV 1.88](https://img.shields.io/crates/msrv/gridloom-core.svg)](https://crates.io/crates/gridloom-core)
[![MIT or Apache 2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-59636e.svg)](#license)

`gridloom-core` provides the pure, strictly monomorphic (`Send + Sync`) Data Grid and `TreeGrid` state machines with **zero third-party runtime dependencies**.

For most applications, prefer the [`gridloom`](https://crates.io/crates/gridloom) facade crate, which re-exports all of `gridloom-core` and adds ergonomic in-memory sources (`SliceSource`, `OwnedTableSource`, `OwnedTreeSource`) and optional `serde` layout snapshots. Depend on `gridloom-core` directly when embedding inside custom `#![no_std]`, WASM, or minimal dependency closures.

## Highlights

- **Zero runtime dependencies**, `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, MSRV **1.88**, Edition **2024**.
- **Monomorphic `GridEngine` & `TableView`**: no row generics or retained host borrows. Short `&dyn DataSource` leases serve preparation, hit and focus resolution, clipboard workflows, analytics, and lease-aware measurements and resident-row resolution.
- **Fixed-point `SubPx` axes & 0-alloc `project_into` / `hit_test`**: 3-pane horizontal pinning, fractional-DPI snapping, multi-level header compilation, and variable-height chunked Fenwick row axes.
- **Unified query + DAG-safe `TreeGrid` pipeline**: total-order multi-key sort, 3-valued `FilterExpr`, iterative `TreeIndex` (100k+ depth), separate `RowId` / `OccurrenceId`, and reversible filter expansion state.
- **Atomic interaction & anti-ABA OCC**: bounded `EffectQueue`, capture-first gestures, token-verified `HitHint`s, single-authority `HistoryOwner`, and streaming bounded TSV/CSV codecs.

See the [repository README](https://github.com/Latias94/gridloom), [Host Integration Guide](https://github.com/Latias94/gridloom/blob/main/docs/HOST_INTEGRATION_GUIDE.md), and [API documentation](https://docs.rs/gridloom-core) for guides, examples, and benchmarks.

## License

Dual-licensed under [MIT](https://github.com/Latias94/gridloom/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/Latias94/gridloom/blob/main/LICENSE-APACHE), at your option.
