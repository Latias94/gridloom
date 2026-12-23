//! Mechanical zero-allocation and capacity gates for flat, grouped, and sparse huge views.
//!
//! - Self-tests `CountingAlloc` with a deliberate allocation so silent bypasses are impossible.
//! - Verifies exact `FrameRequirements` (zero manual headroom) with TWO simultaneously
//!   visible cross-pane selections AND an offscreen `pinned_resident` focused row on `IdentityFlat`.
//! - Verifies `CapacityError` non-mutation when each buffer kind is 1 slot short.
//! - Verifies strictly `0` heap allocations across 10,000 steady-state frames over all 5 DPI scales.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use gridloom::SliceSource;
use gridloom_core::{
    AnchorMode, CapacityError, CapacityKind, CellValue, ColId, Count, DataSource, DisplayKey,
    EffectQueue, FieldId, FocusTarget, FrameBuffers, FrameRequirements, GridEngine, GridError,
    HeightMutationStatus, HitTarget, LayoutDirection, MAX_RESIDENT_ROWS, MeasureTarget,
    MeasurementKey, OccurrenceId, PinZone, PinnedRowSpec, Read, RecordVersion, RowId,
    RowIdentityMode, SUBPX_PER_PX, ScaleQ16, SourceCapabilities, SourceId, SubPx, SummaryId,
    VerticalBand, ViewRank, Viewport,
};
use gridloom_testkit::oracle::{DPI_SCALES, assert_watertight_snapshot};
use gridloom_testkit::{sample_header_groups, standard_pinned_columns};

struct CountingAlloc;

thread_local! {
    static ALLOC_COUNT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn count_allocation() {
    let _ = ALLOC_COUNT.try_with(|counter| {
        if let Some(count) = counter.get() {
            counter.set(Some(count + 1));
        }
    });
}

#[allow(unsafe_code)]
// SAFETY: Delegates directly to `std::alloc::System` while incrementing an atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    assert!(ALLOC_COUNT.replace(Some(0)).is_none());
    let result = f();
    (result, ALLOC_COUNT.take().unwrap())
}

struct VirtualSource {
    count: u64,
    capabilities: SourceCapabilities,
    ordinal_reads: Cell<usize>,
}

impl DataSource for VirtualSource {
    fn source_id(&self) -> SourceId {
        SourceId(42)
    }

    fn revision(&self) -> u64 {
        1
    }

    fn capabilities(&self) -> SourceCapabilities {
        self.capabilities
    }

    fn count(&self) -> Count {
        Count::Exact(self.count)
    }

    fn row_at(&self, ordinal: u64) -> Read<RowId> {
        let reads = self.ordinal_reads.get() + 1;
        assert!(
            reads < 1_024,
            "virtual reads must never enumerate the source"
        );
        self.ordinal_reads.set(reads);
        if ordinal < self.count {
            Read::Value(RowId(ordinal + 1))
        } else {
            Read::Missing
        }
    }

    fn record_version(&self, row: RowId) -> Read<RecordVersion> {
        if (1..=self.count).contains(&row.0) {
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
        row.0.checked_sub(1).filter(|&ord| ord < self.count)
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
    let source = VirtualSource {
        count: 1_000_000,
        capabilities: SourceCapabilities::local_complete(),
        ordinal_reads: Cell::new(0),
    };
    engine.prepare(&source, &mut effects).unwrap();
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
        direction: LayoutDirection::Ltr,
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
            black_box(snap.display_rows().count());
            black_box(snap.columns_in_visual_order().rev().count());
            black_box(snap.content_point_subpx(180, 140));
            black_box(snap.column_by_visual_index(1));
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
}

#[test]
fn grouped_rtl_with_pins_stays_allocation_free_and_checks_every_buffer_atomically() {
    let rows: Vec<_> = (0_i64..512).collect();
    let source = SliceSource::new(SourceId(43), 1, &rows, |row, field| {
        CellValue::Int(if field == FieldId(0) {
            row / 32
        } else {
            row / 8
        })
    });
    let mut engine = GridEngine::new(standard_pinned_columns(3), 20 * SUBPX_PER_PX)
        .unwrap()
        .with_header_groups(sample_header_groups(3))
        .unwrap();
    engine.set_pinned_top_rows(vec![
        PinnedRowSpec::Data(OccurrenceId(1)),
        PinnedRowSpec::Summary(SummaryId(10)),
    ]);
    engine.set_pinned_bottom_rows(vec![
        PinnedRowSpec::Summary(SummaryId(20)),
        PinnedRowSpec::Data(OccurrenceId(512)),
    ]);
    let data_key = |id| DisplayKey::Data(OccurrenceId(id));
    let residents = [400, 201, 400, 80, 8];
    engine.set_resident_keys(residents.into_iter().map(data_key));
    engine.set_group_by(vec![FieldId(0), FieldId(1)]).unwrap();
    engine.prepare(&source, &mut EffectQueue::new(4)).unwrap();
    let measurement = measurement_key(source.source_id(), MeasureTarget::Data(OccurrenceId(6)));
    assert!(engine.register_measurement_key(measurement));
    assert_eq!(
        engine
            .record_row_measurement(measurement, 23 * SUBPX_PER_PX + 7, true)
            .unwrap(),
        Some(HeightMutationStatus::Applied)
    );
    assert!((1..128).contains(&engine.row_axis().logical_index_bytes()));
    engine
        .set_viewport(Viewport {
            width_subpx: 400 * SUBPX_PER_PX,
            height_subpx: 320 * SUBPX_PER_PX,
            header_row_height_subpx: 15 * SUBPX_PER_PX + 3,
            direction: LayoutDirection::Rtl,
            scroll_x: SubPx::from_px(18),
            scroll_y: SubPx::from_px(120),
            max_sticky_depth: 2,
            scale: ScaleQ16::try_from_f32(1.25).unwrap(),
            ..Viewport::default()
        })
        .unwrap();
    let last_row = engine.prepared().unwrap().row_count() - 1;
    assert!(engine.begin_selection_range(0, 0, false));
    assert!(engine.extend_selection_range(last_row, 4));
    let req = engine.frame_requirements().unwrap();
    assert_eq!(req.sticky, 2);
    assert_eq!(req.selections, 9);
    let mut buffers = FrameBuffers::with_requirements(req);
    let snapshot = engine.project_into(&mut buffers).unwrap();
    assert_eq!(snapshot.pinned_top_rows.len(), 2);
    assert_eq!(snapshot.pinned_bottom_rows.len(), 2);
    assert_eq!(snapshot.selections.len(), 9);
    assert_watertight_snapshot(&snapshot);
    let resident_rows: Vec<_> = snapshot
        .rows
        .iter()
        .filter(|row| row.pinned_resident)
        .collect();
    assert_eq!(
        resident_rows
            .iter()
            .map(|row| row.key.unwrap())
            .collect::<Vec<_>>(),
        [8, 80, 201, 400].map(data_key)
    );
    assert!(resident_rows[0].visible);
    assert!(resident_rows[1..].iter().all(|row| !row.visible));
    assert!(
        snapshot
            .rows
            .windows(2)
            .all(|pair| pair[0].rank < pair[1].rank)
    );
    check_capacity_atomicity(&engine, req, &buffers);
    let mut external_headers = Vec::new();
    engine.project_logical_headers_into(true, &mut external_headers);
    let ((), allocs) = measure_allocs(|| {
        for _ in 0..1_000 {
            let snapshot = engine.project_into(&mut buffers).unwrap();
            assert_eq!(snapshot.sticky.len(), 2);
            assert_eq!(
                snapshot
                    .display_rows()
                    .filter(|(_, sticky)| *sticky)
                    .count(),
                2
            );
            for column in snapshot.columns_in_visual_order() {
                assert_eq!(
                    snapshot.column_by_visual_index(column.visual_col),
                    Some(column)
                );
            }
            engine.project_logical_headers_into(true, &mut external_headers);
            black_box(&external_headers);
            assert!(snapshot.rows.iter().all(|row| row.key.is_some()));
            assert!(matches!(
                engine.hit_test(&snapshot, 40, snapshot.body_clip_y.0),
                HitTarget::StickyGroup { .. }
            ));
            for (band, y) in [
                (VerticalBand::PinnedTop, snapshot.pinned_top_clip_y.0),
                (VerticalBand::PinnedBottom, snapshot.pinned_bottom_clip_y.0),
            ] {
                assert!(
                    matches!(engine.hit_test(&snapshot, 40, y), HitTarget::BodyCell { band: actual, .. } if actual == band)
                );
            }
            black_box(snapshot);
        }
    });
    assert_eq!(allocs, 0);
}

fn check_capacity_atomicity(engine: &GridEngine, req: FrameRequirements, frame: &FrameBuffers) {
    macro_rules! buffer_matrix {
        ($($field:ident => $kind:ident),+ $(,)?) => {
            let cases: [(CapacityKind, usize, fn(&mut FrameRequirements)); 8] = [
                $((CapacityKind::$kind, req.$field, |short| short.$field -= 1)),+
            ];
            for (kind, required, shrink) in cases {
                assert!(required > 1, "{kind:?} requires a nonempty sentinel");
                let mut short = req;
                shrink(&mut short);
                let mut buffers = FrameBuffers::with_requirements(short);
                $(buffers.$field.resize(short.$field, *frame.$field.last().unwrap());)+
                let before = buffers.clone();
                let (error, allocs) = measure_allocs(|| engine.project_into(&mut buffers).unwrap_err());
                assert_eq!(error, GridError::Capacity(CapacityError { kind, required, available: required - 1 }));
                assert_eq!(buffers, before, "{kind:?} capacity failure changed buffers");
                assert_eq!(allocs, 0);
            }
        };
    }
    buffer_matrix! {
        rows => Rows,
        pinned_top_rows => PinnedTopRows,
        pinned_bottom_rows => PinnedBottomRows,
        cols => Cols,
        headers => Headers,
        sticky => Sticky,
        selections => Selections,
        handles => HitRegions,
    }
}

fn measurement_key(source: SourceId, target: MeasureTarget) -> MeasurementKey {
    MeasurementKey {
        source,
        target,
        content_rev: 1,
        width_sig: 10,
        indent_level: 0,
        font_rev: 1,
        wrap_mode: 0,
        scale_rev: 1,
        request_gen: 1,
    }
}

#[test]
fn huge_virtual_source_keeps_sparse_body_and_summary_footer_allocation_free() {
    const COUNT: u64 = 300_000_000;
    const ROW_HEIGHT: u32 = 24 * SUBPX_PER_PX;
    const TALL_ROW: u64 = COUNT - 2;
    const TALL_HEIGHT: u32 = 200 * SUBPX_PER_PX + 17;
    const FOOTER: SummaryId = SummaryId(900);
    assert!(std::hint::black_box(COUNT) > MAX_RESIDENT_ROWS as u64);
    let source = VirtualSource {
        count: COUNT,
        capabilities: SourceCapabilities {
            ordinal_seek: true,
            cursor_only: false,
            locate_by_id: true,
            ..SourceCapabilities::remote_paged()
        },
        ordinal_reads: Cell::new(0),
    };
    let mut engine = GridEngine::new(standard_pinned_columns(2), ROW_HEIGHT).unwrap();
    engine
        .set_viewport(Viewport {
            width_subpx: 400 * SUBPX_PER_PX,
            height_subpx: 200 * SUBPX_PER_PX,
            header_row_height_subpx: 19 * SUBPX_PER_PX,
            direction: LayoutDirection::Rtl,
            scale: ScaleQ16::try_from_f32(1.75).unwrap(),
            ..Viewport::default()
        })
        .unwrap();
    engine.set_pinned_top_rows(vec![
        PinnedRowSpec::Data(OccurrenceId(2)),
        PinnedRowSpec::Data(OccurrenceId(COUNT - 1)),
    ]);
    engine.set_pinned_bottom_rows(vec![
        PinnedRowSpec::Data(OccurrenceId(2)),
        PinnedRowSpec::Summary(FOOTER),
    ]);
    engine.set_resident_keys(vec![
        DisplayKey::Data(OccurrenceId(3)),
        DisplayKey::Data(OccurrenceId(TALL_ROW)),
    ]);
    let view = engine.prepare(&source, &mut EffectQueue::new(8)).unwrap();
    assert!(view.is_identity_flat());
    assert_eq!(
        (view.row_count(), view.body_count()),
        (COUNT + 1, COUNT - 2)
    );
    assert_eq!(
        view.pinned_rows(VerticalBand::PinnedBottom)[0].key,
        DisplayKey::Summary(FOOTER)
    );
    let footer_height = 29 * SUBPX_PER_PX + 11;
    for (target, height) in [
        (MeasureTarget::Data(OccurrenceId(3)), ROW_HEIGHT + 41),
        (MeasureTarget::Data(OccurrenceId(TALL_ROW)), TALL_HEIGHT),
        (MeasureTarget::Summary(FOOTER), footer_height),
    ] {
        let key = measurement_key(source.source_id(), target);
        assert!(engine.register_measurement_key(key));
        assert_eq!(
            engine
                .record_row_measurement_with_source(&source, key, height, true)
                .unwrap(),
            Some(HeightMutationStatus::Applied)
        );
    }
    let rank = TALL_ROW - 2;
    let start = SubPx(rank * u64::from(ROW_HEIGHT) + 41);
    assert_eq!(engine.row_axis().prefix(rank), Some(start));
    assert_eq!(engine.row_axis().height_at(rank), Some(TALL_HEIGHT));
    assert!((1..1_024).contains(&engine.row_axis().logical_index_bytes()));
    engine.scroll_to(SubPx::ZERO, SubPx(start.0 + 13), AnchorMode::ExplicitJump);
    let mut buffers = FrameBuffers::with_requirements(engine.frame_requirements().unwrap());
    let before = source.ordinal_reads.get();
    let ((data_hit, summary_hit), allocs) = measure_allocs(|| {
        let snapshot = engine.project_into(&mut buffers).unwrap();
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0].source_ordinal, Some(2));
        assert!(!snapshot.rows[0].visible && snapshot.rows[0].pinned_resident);
        assert_eq!(snapshot.rows[1].source_ordinal, Some(TALL_ROW - 1));
        assert!(snapshot.rows[1].visible && snapshot.rows[1].pinned_resident);
        assert_eq!(
            snapshot.pinned_bottom_rows[0].local_y1 - snapshot.pinned_bottom_rows[0].local_y0,
            i64::from(footer_height)
        );
        let hits = (
            engine.hit_test(&snapshot, 0, snapshot.body_clip_y.0),
            engine.hit_test(&snapshot, 0, snapshot.pinned_bottom_clip_y.0),
        );
        for _ in 0..1_000 {
            let snapshot = engine.project_into(&mut buffers).unwrap();
            assert_eq!(
                engine.hit_test(&snapshot, 0, snapshot.body_clip_y.0),
                hits.0
            );
            assert_eq!(
                engine.hit_test(&snapshot, 0, snapshot.pinned_bottom_clip_y.0),
                hits.1
            );
        }
        hits
    });
    assert_eq!(allocs, 0);
    assert_eq!(source.ordinal_reads.get(), before);
    assert!(matches!(
        data_hit,
        HitTarget::BodyCell {
            band: VerticalBand::Body,
            identity_mode: RowIdentityMode::IdentityFlat,
            ..
        }
    ));
    assert!(matches!(
        summary_hit,
        HitTarget::BodyCell {
            band: VerticalBand::PinnedBottom,
            key: Some(DisplayKey::Summary(FOOTER)),
            ..
        }
    ));
    let resolved = engine.resolve_hit(&source, data_hit).unwrap().unwrap();
    assert_eq!(
        (resolved.rank, resolved.row_id, resolved.band),
        (ViewRank(TALL_ROW), RowId(TALL_ROW), VerticalBand::Body)
    );
    assert_eq!(engine.resolve_hit(&source, summary_hit), Ok(None));
}
