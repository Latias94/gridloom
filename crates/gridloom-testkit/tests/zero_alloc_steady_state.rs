//! Mechanical steady-state zero-allocation gate across 10,000 frames on a 1M x 200 grid.
//!
//! - Self-tests `CountingAlloc` with a deliberate allocation so silent bypasses are impossible.
//! - Verifies exact `FrameRequirements` (zero manual headroom) with TWO simultaneously
//!   visible cross-pane selections AND an offscreen `pinned_resident` focused row on `IdentityFlat`.
//! - Verifies `CapacityError` non-mutation when each buffer kind is 1 slot short.
//! - Verifies strictly `0` heap allocations across 10,000 steady-state frames over all 5 DPI scales.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gridloom::SliceSource;
use gridloom_core::{
    CapacityError, CapacityKind, CellValue, ColId, Count, DataSource, DisplayKey, EffectQueue,
    FieldId, FocusTarget, FrameBuffers, FrameRequirements, GridEngine, GridError, HitTarget,
    OccurrenceId, PinZone, Read, RecordVersion, RowId, SUBPX_PER_PX, ScaleQ16, SourceCapabilities,
    SourceId, SubPx, ViewRank, Viewport,
};
use gridloom_testkit::oracle::{DPI_SCALES, assert_watertight_snapshot};
use gridloom_testkit::{sample_header_groups, standard_pinned_columns};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

#[allow(unsafe_code)]
// SAFETY: Delegates directly to `std::alloc::System` while incrementing an atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let result = f();
    TRACKING.store(false, Ordering::SeqCst);
    let count = ALLOC_COUNT.load(Ordering::SeqCst);
    (result, count)
}

/// Synthetic 1,000,000-row virtual source requiring 0 bytes of row storage.
struct MillionRowSource;

impl DataSource for MillionRowSource {
    fn source_id(&self) -> SourceId {
        SourceId(42)
    }

    fn revision(&self) -> u64 {
        1
    }

    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::local_complete()
    }

    fn count(&self) -> Count {
        Count::Exact(1_000_000)
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        if ordinal < 1_000_000 {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if row.0 >= 1 && row.0 <= 1_000_000 {
            Read::Value(RecordVersion(1))
        } else {
            Read::Missing
        }
    }

    fn cell(&self, row: RowId, field: FieldId) -> Read<gridloom_core::CellValue<'_>> {
        Read::Value(gridloom_core::CellValue::Int(
            (row.0 as i64).wrapping_add(i64::from(field.0)),
        ))
    }

    fn locate_row(&self, row: RowId) -> Option<u64> {
        row.0.checked_sub(1).filter(|&ord| ord < 1_000_000)
    }
}

#[test]
fn steady_state_projection_and_hit_test_allocate_zero_bytes_across_10000_frames() {
    // 1. Self-check: prove CountingAlloc catches a deliberate heap allocation.
    let (_, deliberate) = measure_allocs(|| {
        let mut v = Vec::with_capacity(8);
        v.push(black_box(123_u64));
        black_box(v)
    });
    assert!(
        deliberate >= 1,
        "CountingAlloc self-check failed: expected >= 1 alloc, got {deliberate}"
    );

    // 2. Build a 1,000,000-row x 200-column 3-pane grid with multi-level headers.
    let cols = standard_pinned_columns(198);
    let groups = sample_header_groups(198);
    let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX)
        .unwrap()
        .with_header_groups(groups)
        .unwrap();
    let mut effects = EffectQueue::new(32);
    // Set focus on RowId(500) BEFORE prepare so IdentityFlat caches its resident rank (P1-15)!
    engine.set_focus(FocusTarget::Cell {
        key: DisplayKey::Data(OccurrenceId(500)),
        col: ColId(2),
    });
    engine.prepare(&MillionRowSource, &mut effects).unwrap();
    assert_eq!(engine.row_axis().len(), 1_000_000);
    assert_eq!(engine.row_axis().logical_index_bytes(), 0);

    // 3. Configure TWO simultaneously visible cross-pane selections (P2-15) with ZERO manual headroom!
    assert!(engine.begin_selection_range(2, 0, false));
    assert!(engine.extend_selection_range(6, 199));
    assert!(engine.begin_selection_range(10, 0, true));
    assert!(engine.extend_selection_range(14, 199));

    let mut viewport = Viewport {
        width_subpx: 1280 * SUBPX_PER_PX,
        height_subpx: 720 * SUBPX_PER_PX,
        header_row_height_subpx: 26 * SUBPX_PER_PX,
        pinned_top_height_subpx: 0,
        pinned_bottom_height_subpx: 0,
        scroll_x: SubPx::ZERO,
        scroll_y: SubPx::ZERO,
        scale: ScaleQ16::ONE,
        overscan_rows: 4,
        overscan_cols: 2,
        max_sticky_depth: 2,
    };
    engine.set_viewport(viewport).unwrap();

    // Size reusable FrameBuffers strictly from `frame_requirements()` (ZERO manual headroom!).
    let exact_req = engine.frame_requirements().unwrap();
    let mut exact_buffers = FrameBuffers::with_requirements(exact_req);
    let (sel_count, exact_allocs) = measure_allocs(|| {
        let snap = engine.project_into(&mut exact_buffers).unwrap();
        // P1-15: offscreen focused RowId(500) -> rank 499 must be emitted as pinned_resident!
        assert!(
            snap.rows
                .iter()
                .any(|r| r.rank == ViewRank(499) && r.pinned_resident && !r.visible),
            "offscreen focused row must stay pinned_resident on IdentityFlat"
        );
        snap.selections.len()
    });
    assert_eq!(
        exact_allocs, 0,
        "exact FrameRequirements must allocate 0 bytes"
    );
    // Run the watertightness oracle outside `measure_allocs` since the oracle builds helper Vecs.
    let verified_snap = engine.project_into(&mut exact_buffers).unwrap();
    assert_watertight_snapshot(&verified_snap);
    assert!(
        sel_count >= 4,
        "two cross-pane visible ranges must emit >= 4 selection fragments, got {sel_count}"
    );

    // Verify CapacityError reports exact kind/required/available AND preserves pre-filled buffer
    // contents byte-for-byte when 1 slot short in rows/cols/headers/selections/handles (P2-J).
    let sentinel_rows = verified_snap.rows.to_vec();
    let sentinel_cols = verified_snap.cols.to_vec();
    let sentinel_headers = verified_snap.headers.to_vec();
    let sentinel_selections = verified_snap.selections.to_vec();
    let sentinel_handles = verified_snap.handles.to_vec();
    for shrink in 0..5 {
        let mut short_req = exact_req;
        let (expected_kind, expected_required, expected_available) = match shrink {
            0 if short_req.rows > 0 => {
                short_req.rows -= 1;
                (CapacityKind::Rows, exact_req.rows, short_req.rows)
            }
            1 if short_req.cols > 0 => {
                short_req.cols -= 1;
                (CapacityKind::Cols, exact_req.cols, short_req.cols)
            }
            2 if short_req.headers > 0 => {
                short_req.headers -= 1;
                (CapacityKind::Headers, exact_req.headers, short_req.headers)
            }
            3 if short_req.selections > 0 => {
                short_req.selections -= 1;
                (
                    CapacityKind::Selections,
                    exact_req.selections,
                    short_req.selections,
                )
            }
            4 if short_req.handles > 0 => {
                short_req.handles -= 1;
                (
                    CapacityKind::HitRegions,
                    exact_req.handles,
                    short_req.handles,
                )
            }
            _ => continue,
        };
        let mut short_bufs = FrameBuffers::with_requirements(short_req);
        // Pre-populate each buffer within its exact capacity with distinguishable sentinel items.
        let r_n = short_req.rows.min(sentinel_rows.len());
        let c_n = short_req.cols.min(sentinel_cols.len());
        let h_n = short_req.headers.min(sentinel_headers.len());
        let s_n = short_req.selections.min(sentinel_selections.len());
        let k_n = short_req.handles.min(sentinel_handles.len());
        short_bufs.rows.extend_from_slice(&sentinel_rows[..r_n]);
        short_bufs.cols.extend_from_slice(&sentinel_cols[..c_n]);
        short_bufs
            .headers
            .extend_from_slice(&sentinel_headers[..h_n]);
        short_bufs
            .selections
            .extend_from_slice(&sentinel_selections[..s_n]);
        short_bufs
            .handles
            .extend_from_slice(&sentinel_handles[..k_n]);

        let err = engine.project_into(&mut short_bufs);
        assert_eq!(
            err.unwrap_err(),
            GridError::Capacity(CapacityError {
                kind: expected_kind,
                required: expected_required,
                available: expected_available,
            }),
            "shrink={shrink} must report exact CapacityError"
        );
        // Existing contents must be 100% preserved (never cleared or partially overwritten).
        assert_eq!(short_bufs.rows, sentinel_rows[..r_n]);
        assert_eq!(short_bufs.cols, sentinel_cols[..c_n]);
        assert_eq!(short_bufs.headers, sentinel_headers[..h_n]);
        assert_eq!(short_bufs.selections, sentinel_selections[..s_n]);
        assert_eq!(short_bufs.handles, sentinel_handles[..k_n]);
    }

    // 4. Compute exact steady-state high-water requirements across all 5 DPI scales
    // (sampling both origin and mid-scroll fractional offsets so two-sided overscan is included,
    // with ZERO manual headroom constants!), then run 10,000 frames at 0 allocs!
    let sample_scrolls = [
        (SubPx::ZERO, SubPx::ZERO),
        (
            SubPx(500 * u64::from(SUBPX_PER_PX) + 7),
            SubPx(10_000 * 24 * u64::from(SUBPX_PER_PX) + 11),
        ),
    ];
    let mut max_req = FrameRequirements::default();
    for &s in &DPI_SCALES {
        viewport.scale = ScaleQ16::try_from_f32(s).unwrap();
        for &(sx, sy) in &sample_scrolls {
            viewport.scroll_x = sx;
            viewport.scroll_y = sy;
            engine.set_viewport(viewport).unwrap();
            let r = engine.frame_requirements().unwrap();
            max_req.rows = max_req.rows.max(r.rows);
            max_req.cols = max_req.cols.max(r.cols);
            max_req.headers = max_req.headers.max(r.headers);
            max_req.sticky = max_req.sticky.max(r.sticky);
            max_req.selections = max_req.selections.max(r.selections);
            max_req.handles = max_req.handles.max(r.handles);
        }
    }
    let mut buffers = FrameBuffers::with_requirements(max_req);

    let (hits, allocs) = measure_allocs(|| {
        let mut hit_acc = 0_usize;
        for step in 0_u64..10_000 {
            let scale = ScaleQ16::try_from_f32(DPI_SCALES[(step as usize) % DPI_SCALES.len()])
                .expect("valid DPI scale");
            viewport.scale = scale;
            // Alternate between top (both selections visible!) and deep 1M jumps
            viewport.scroll_y = if step.is_multiple_of(8) {
                SubPx::ZERO
            } else {
                SubPx((step.wrapping_mul(1_973) % 900_000) * 24 * u64::from(SUBPX_PER_PX))
            };
            viewport.scroll_x = SubPx((step.wrapping_mul(311) % 8_000) * u64::from(SUBPX_PER_PX));
            engine.set_viewport(viewport).unwrap();
            let snap = engine.project_into(&mut buffers).unwrap();
            let target = engine.hit_test(&snap, 180, 140);
            if matches!(
                target,
                HitTarget::BodyCell {
                    pin: PinZone::Center,
                    ..
                }
            ) {
                hit_acc += 1;
            }
            black_box(snap.rows.len());
            black_box(snap.selections.len());
        }
        hit_acc
    });

    assert!(hits > 0, "expected body cell hits during 10k sweep");
    assert_eq!(
        allocs, 0,
        "steady-state project_into + hit_test performed {allocs} heap allocations across 10,000 frames"
    );

    // Extra check: ensure an extra additive range also stays 0-alloc when buffer covers its exact req.
    assert!(engine.begin_selection_range(0, 0, true));
    assert!(engine.extend_selection_range(1, 2));
    viewport.scroll_y = SubPx::ZERO;
    engine.set_viewport(viewport).unwrap();
    buffers.ensure_capacity(engine.frame_requirements().unwrap());
    let (final_sels, extra_allocs) = measure_allocs(|| {
        let snap = engine.project_into(&mut buffers).unwrap();
        snap.selections.len()
    });
    assert!(final_sels >= 5);
    assert_eq!(extra_allocs, 0);
    verify_grouped_sticky_projection();
}

fn verify_grouped_sticky_projection() {
    let rows: Vec<_> = (0_i64..512).collect();
    let source = SliceSource::new(SourceId(43), 1, &rows, |row, field| {
        CellValue::Int(if field == FieldId(0) {
            row / 32
        } else {
            row / 8
        })
    });
    let mut engine = GridEngine::new(standard_pinned_columns(3), 20 * SUBPX_PER_PX).unwrap();
    engine.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
    engine.prepare(&source, &mut EffectQueue::new(4)).unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 640 * SUBPX_PER_PX,
            height_subpx: 320 * SUBPX_PER_PX,
            scroll_y: SubPx::from_px(120),
            max_sticky_depth: 2,
            scale: ScaleQ16::try_from_f32(1.25).unwrap(),
            ..Viewport::default()
        })
        .unwrap();
    let req = engine.frame_requirements().unwrap();
    assert_eq!(req.sticky, 2);
    let mut buffers = FrameBuffers::with_requirements(req);
    let ((), allocs) = measure_allocs(|| {
        for _ in 0..1_000 {
            let snapshot = engine.project_into(&mut buffers).unwrap();
            assert_eq!(snapshot.sticky.len(), 2);
            assert!(snapshot.rows.iter().all(|row| row.key.is_some()));
            assert!(matches!(
                engine.hit_test(&snapshot, 40, 10),
                HitTarget::StickyGroup { .. }
            ));
            black_box(snapshot);
        }
    });
    assert_eq!(allocs, 0);
}
