//! Mechanical steady-state zero-allocation gate across 10,000 frames on a 1M x 200 grid.
//!
//! Installs a global [`CountingAlloc`], first self-tests that a deliberate heap allocation
//! increments the counter (preventing false passes), and then verifies strictly `0` heap
//! allocations across 10,000 `project_into` + `hit_test` steps over all 5 DPI scales.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gridloom_core::{
    CellRange, ColId, Count, DataSource, EffectQueue, FieldId, FocusTarget, FrameBuffers,
    GridEngine, HitTarget, OccurrenceId, PinZone, Read, RecordVersion, RowId, SUBPX_PER_PX,
    ScaleQ16, SourceCapabilities, SourceId, SubPx, Viewport,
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

    // 2. Build a 1,000,000-row x 200-column 3-pane grid with multi-level headers & active selections.
    let cols = standard_pinned_columns(198);
    let groups = sample_header_groups(198);
    let mut engine = GridEngine::new(cols, 24 * SUBPX_PER_PX)
        .unwrap()
        .with_header_groups(groups)
        .unwrap();
    let mut effects = EffectQueue::new(32);
    engine.prepare(&MillionRowSource, &mut effects).unwrap();
    assert_eq!(engine.row_axis().len(), 1_000_000);
    assert_eq!(
        engine.row_axis().logical_index_bytes(),
        0,
        "fixed 1M row axis must consume 0 bytes"
    );

    // Activate multi-pane visual selection & focus to stress selection projection too.
    let view_epoch = engine.epochs().view_epoch;
    let col_epoch = engine.col_order_epoch();
    engine.interaction_mut().selection.focus = FocusTarget::Cell {
        key: gridloom_core::DisplayKey::Data(OccurrenceId(10)),
        col: ColId(2),
    };
    engine
        .interaction_mut()
        .selection
        .ranges
        .begin(view_epoch, col_epoch, 5, 0, false);
    engine
        .interaction_mut()
        .selection
        .ranges
        .extend(view_epoch, col_epoch, 20, 199);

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

    // Size reusable FrameBuffers once with headroom for all 5 DPI scales and selection ranges.
    let mut max_req = engine.frame_requirements().unwrap();
    max_req.rows = max_req.rows.saturating_add(16);
    max_req.cols = max_req.cols.saturating_add(16);
    max_req.headers = max_req.headers.saturating_add(32);
    max_req.handles = max_req.handles.saturating_add(32);
    max_req.selections = max_req.selections.saturating_add(16);
    let mut buffers = FrameBuffers::with_requirements(max_req);

    // Warm one frame and verify watertightness + selection across panes before timing allocations.
    let warm = engine.project_into(&mut buffers).unwrap();
    assert_watertight_snapshot(&warm);
    assert!(
        warm.selections.len() >= 2,
        "expected selection split across pinned panes, got {}",
        warm.selections.len()
    );
    assert!(matches!(
        engine.hit_test(&warm, 200, 120),
        HitTarget::BodyCell {
            pin: PinZone::Center,
            ..
        }
    ));

    // 3. Steady-state loop: 10,000 frames across all 5 DPI scales + scroll jumps & hit tests!
    let (hits, allocs) = measure_allocs(|| {
        let mut hit_acc = 0_usize;
        for step in 0_u64..10_000 {
            let scale = ScaleQ16::try_from_f32(DPI_SCALES[(step as usize) % DPI_SCALES.len()])
                .expect("valid DPI scale");
            viewport.scale = scale;
            viewport.scroll_y =
                SubPx((step.wrapping_mul(1_973) % 900_000) * 24 * u64::from(SUBPX_PER_PX));
            viewport.scroll_x = SubPx((step.wrapping_mul(311) % 8_000) * u64::from(SUBPX_PER_PX));
            // Same width_subpx -> zero column re-solve, pure viewport update!
            engine.set_viewport(viewport).unwrap();
            let snap = engine.project_into(&mut buffers).unwrap();
            let target = engine.hit_test(&snap, 180, 140);
            if !matches!(target, HitTarget::Empty) {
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

    // Also verify zero-alloc when an additive second selection range is active.
    let r2 = CellRange::from_corners(100, 1, 105, 3);
    engine.interaction_mut().selection.ranges.stack.push(r2);
    let (_, extra_allocs) = measure_allocs(|| {
        let snap = engine.project_into(&mut buffers).unwrap();
        black_box(snap.selections.len())
    });
    assert_eq!(extra_allocs, 0);
}
