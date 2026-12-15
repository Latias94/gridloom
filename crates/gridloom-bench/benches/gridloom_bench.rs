use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use gridloom::{OwnedTableSource, OwnedTreeSource};
use gridloom_core::{
    EffectQueue, FieldId, FilterExpr, FilterId, FilterOp, FrameBuffers, FrameToken, GridEngine,
    OwnedValue, ProjectionInput, RowAxis, SUBPX_PER_PX, ScaleQ16, SortDirection, SortKeySpec,
    SortSpec, SourceId, SubPx, Viewport, compute_frame_requirements, hit_test, project_into,
    solve_column_widths,
};
use gridloom_testkit::{sample_header_groups, standard_pinned_columns};

fn bench_projection_and_hit_1m_x_200(c: &mut Criterion) {
    let cols = standard_pinned_columns(198);
    let groups = sample_header_groups(198);
    let solved = solve_column_widths(
        &cols,
        u64::from(1280 * SUBPX_PER_PX),
        120 * u64::from(SUBPX_PER_PX),
        &[],
    )
    .unwrap();
    let leaves: Vec<_> = solved
        .cols
        .iter()
        .map(|col| (col.col_id, col.effective_pin))
        .collect();
    let compiled_headers = gridloom_core::compile_headers(&leaves, &groups).unwrap();
    let fixed_1m = RowAxis::fixed(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    let chunked_1m = RowAxis::chunked_uniform(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    let token = FrameToken {
        instance_id: 0,
        source: SourceId(1),
        data_rev: 1,
        order_rev: None,
        membership_rev: None,
        topology_rev: 0,
        semantic_rev: 0,
        query_epoch: 1,
        paging_epoch: 1,
        view_epoch: 1,
        layout_epoch: 1,
        frame_id: 1,
    };

    let mut vp = Viewport {
        width_subpx: 1280 * SUBPX_PER_PX,
        height_subpx: 720 * SUBPX_PER_PX,
        header_row_height_subpx: 26 * SUBPX_PER_PX,
        scale: ScaleQ16::try_from_f32(1.5).unwrap(),
        overscan_rows: 4,
        overscan_cols: 2,
        ..Viewport::default()
    };

    let base_input = ProjectionInput {
        token,
        rows: &fixed_1m,
        columns: &solved,
        headers: Some(&compiled_headers),
        viewport: vp,
        vertical_layout: gridloom_core::VerticalLayout::new(
            vp.height_subpx,
            u64::from(compiled_headers.depth) * u64::from(vp.header_row_height_subpx),
            0,
            0,
        ),
        pinned_top_axis: None,
        pinned_bottom_axis: None,
        interaction_residents: &[],
        pinned_resident_ranks: &[],
        group_spans: None,
        resize_handle_half_width_subpx: 4 * SUBPX_PER_PX,
    };
    let mut req = compute_frame_requirements(&base_input, 0).unwrap();
    req.rows += 16;
    req.cols += 16;
    req.headers += 32;
    req.handles += 32;
    let mut buffers = FrameBuffers::with_requirements(req);

    c.bench_function("project_1m_x_200_fixed_jump", |b| {
        let mut step = 0_u64;
        b.iter(|| {
            step = step.wrapping_add(1);
            vp.scroll_y =
                SubPx((step.wrapping_mul(13_997) % 950_000) * 24 * u64::from(SUBPX_PER_PX));
            let input = ProjectionInput {
                viewport: vp,
                ..base_input
            };
            let snap = project_into(black_box(&input), &mut buffers).unwrap();
            black_box(snap.rows.len())
        });
    });

    c.bench_function("project_1m_x_200_chunked_jump", |b| {
        let mut step = 0_u64;
        b.iter(|| {
            step = step.wrapping_add(1);
            vp.scroll_y =
                SubPx((step.wrapping_mul(13_997) % 950_000) * 24 * u64::from(SUBPX_PER_PX));
            let input = ProjectionInput {
                rows: &chunked_1m,
                viewport: vp,
                ..base_input
            };
            let snap = project_into(black_box(&input), &mut buffers).unwrap();
            black_box(snap.rows.len())
        });
    });

    let snap = project_into(&base_input, &mut buffers).unwrap();
    c.bench_function("hit_test_1m_x_200", |b| {
        let mut px = 120_i32;
        b.iter(|| {
            px = if px > 1200 { 40 } else { px + 17 };
            black_box(hit_test(black_box(&snap), px, 200))
        });
    });
}

fn bench_axis_updates_1m(c: &mut Criterion) {
    // P2-18: separate fresh axes + alternating height pairs so EVERY iteration mutates non-zero delta!
    let mut point_axis = RowAxis::chunked_uniform(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    c.bench_function("axis_point_height_update_1m", |b| {
        let mut idx = 0_u64;
        let mut flip = false;
        b.iter(|| {
            idx = (idx + 7_919) % 1_000_000;
            let cur = point_axis.height_at(idx).unwrap();
            let next = if cur == 24 * SUBPX_PER_PX {
                if flip {
                    36 * SUBPX_PER_PX
                } else {
                    28 * SUBPX_PER_PX
                }
            } else {
                24 * SUBPX_PER_PX
            };
            flip = !flip;
            let delta = point_axis.set_height(black_box(idx), next).unwrap();
            debug_assert_ne!(delta, 0);
            black_box(delta)
        });
    });

    let mut batch_axis = RowAxis::chunked_uniform(1_000_000, 24 * SUBPX_PER_PX).unwrap();
    let batch_a: Vec<(u64, u32)> = (0..64_u64)
        .map(|i| (100_000 + i * 17, 32 * SUBPX_PER_PX))
        .collect();
    let batch_b: Vec<(u64, u32)> = (0..64_u64)
        .map(|i| (100_000 + i * 17, 24 * SUBPX_PER_PX))
        .collect();
    c.bench_function("axis_batch_64_height_update_1m", |b| {
        let mut toggle = false;
        b.iter(|| {
            let batch = if toggle { &batch_b } else { &batch_a };
            toggle = !toggle;
            let delta = batch_axis.batch_set_heights(black_box(batch)).unwrap();
            debug_assert_ne!(delta, 0);
            black_box(delta)
        });
    });
}

fn bench_pipeline_sort_and_tree_filter(c: &mut Criterion) {
    let mut table = OwnedTableSource::new(SourceId(1), 3);
    for i in 0..20_000_i64 {
        table.insert_row(vec![
            OwnedValue::Int((i * 7_919) % 100_000),
            OwnedValue::Text(Box::from("row")),
            OwnedValue::Float(i as f64),
        ]);
    }
    let cols = standard_pinned_columns(1);
    let mut engine = GridEngine::new(cols.clone(), 24 * SUBPX_PER_PX).unwrap();
    engine.set_sort(SortSpec::single(SortKeySpec {
        field: FieldId(0),
        direction: SortDirection::Ascending,
        ..SortKeySpec::default()
    }));
    let mut effects = EffectQueue::new(16);
    c.bench_function("prepare_flat_sort_20k", |b| {
        b.iter(|| {
            effects.clear();
            let view = engine.prepare(black_box(&table), &mut effects).unwrap();
            black_box(view.row_count())
        });
    });

    let mut tree = OwnedTreeSource::new(SourceId(2), 3);
    let mut roots = Vec::new();
    for r in 0..50_i64 {
        let row = tree.insert_entity(vec![
            OwnedValue::Int(r),
            OwnedValue::Text(Box::from("group")),
            OwnedValue::Int(0),
        ]);
        roots.push(tree.attach_occurrence(row, None, r as u32));
    }
    for i in 0..10_000_i64 {
        let label = if i % 100 == 0 { "target" } else { "leaf" };
        let row = tree.insert_entity(vec![
            OwnedValue::Int(i),
            OwnedValue::Text(Box::from(label)),
            OwnedValue::Int(i),
        ]);
        let parent = roots[(i as usize) % roots.len()];
        tree.attach_occurrence(row, Some(parent), i as u32);
    }
    let mut tree_engine = GridEngine::new(cols, 24 * SUBPX_PER_PX).unwrap();
    tree_engine.set_filter(Some((
        FilterId(1),
        FilterExpr::Predicate {
            field: FieldId(1),
            op: FilterOp::Contains(Box::from("target")),
        },
    )));
    c.bench_function("prepare_tree_filter_10k", |b| {
        b.iter(|| {
            effects.clear();
            let view = tree_engine.prepare(black_box(&tree), &mut effects).unwrap();
            black_box(view.row_count())
        });
    });
}

criterion_group!(
    benches,
    bench_projection_and_hit_1m_x_200,
    bench_axis_updates_1m,
    bench_pipeline_sort_and_tree_filter
);
criterion_main!(benches);
