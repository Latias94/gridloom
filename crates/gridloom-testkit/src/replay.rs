//! Deterministic dual-host trace replay harness.
//!
//! Replays identical normalized inputs, viewport updates, row measurements, and async
//! validation/write replies through two distinct simulated host adapters:
//! - [`SimHostMode::ImmediatePull`]: re-projects every frame unconditionally.
//! - [`SimHostMode::RetainedPush`]: only re-projects when `DirtyFlags` or `Effect::NeedsRedraw` demands it.
//!
//! Both hosts must emit bit-identical canonical [`FrameDigest`]s after every trace step.

use gridloom::{OwnedTableSource, OwnedTreeSource};
use gridloom_core::{
    CellPatch, ColId, ColumnDef, DataSource, DirtyFlags, EditSessionId, Effect, EffectQueue,
    FilterExpr, FilterId, FrameBuffers, GridEngine, GridViewSnapshot, HistoryOwner, HitHint, Input,
    KeyCode, Modifiers, OccurrenceId, OwnedValue, PointerButton, PointerId, RequestId, SortSpec,
    Viewport, WheelUnit, WriteOutcome,
};

/// Host adapter simulation strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimHostMode {
    /// Immediate-mode GUI host: re-projects every frame regardless of dirty flags.
    ImmediatePull,
    /// Retained-mode GUI host: caches previous snapshot digest and re-projects only on dirty/redraw.
    RetainedPush,
}

/// Canonical deterministic digest of a projected frame + engine state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDigest {
    pub hash: u64,
    pub visible_rows: usize,
    pub visible_cols: usize,
    pub selection_fragments: usize,
    pub scroll_x: u64,
    pub scroll_y: u64,
}

struct Fnv64(u64);

impl Fnv64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write_u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }

    fn write_i32(&mut self, value: i32) {
        self.write_u64(u64::from(value as u32));
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Computes a canonical platform-independent digest over a projected [`GridViewSnapshot`].
pub fn digest_snapshot(snapshot: &GridViewSnapshot<'_>) -> FrameDigest {
    let mut hasher = Fnv64::new();
    hasher.write_u64(snapshot.token.source.0);
    hasher.write_u64(snapshot.token.data_rev);
    hasher.write_u64(snapshot.token.view_epoch);
    hasher.write_u64(snapshot.token.layout_epoch);
    hasher.write_u64(snapshot.scroll.0.0);
    hasher.write_u64(snapshot.scroll.1.0);
    hasher.write_u64(snapshot.content_size.0.0);
    hasher.write_u64(snapshot.content_size.1.0);
    for clip in snapshot.pane_clips {
        hasher.write_i32(clip.x0);
        hasher.write_i32(clip.y0);
        hasher.write_i32(clip.x1);
        hasher.write_i32(clip.y1);
    }
    let mut visible_rows = 0;
    for r in snapshot.rows {
        hasher.write_u64(r.rank.0);
        hasher.write_i64(r.local_y0);
        hasher.write_i64(r.local_y1);
        hasher.write_i32(r.phys_y0);
        hasher.write_i32(r.phys_y1);
        hasher.write_u64(u64::from(r.visible));
        hasher.write_u64(u64::from(r.pinned_resident));
        if r.visible {
            visible_rows += 1;
        }
    }
    let mut visible_cols = 0;
    for c in snapshot.cols {
        hasher.write_u64(u64::from(c.display_col));
        hasher.write_u64(u64::from(c.col_id.0));
        hasher.write_i32(c.phys_x0);
        hasher.write_i32(c.phys_x1);
        hasher.write_u64(u64::from(c.visible));
        if c.visible {
            visible_cols += 1;
        }
    }
    for h in snapshot.headers {
        hasher.write_i32(h.phys_rect.x0);
        hasher.write_i32(h.phys_rect.y0);
        hasher.write_i32(h.phys_rect.x1);
        hasher.write_i32(h.phys_rect.y1);
        hasher.write_i64(h.sticky_label_x_subpx);
    }
    for sel in snapshot.selections {
        hasher.write_i32(sel.phys_rect.x0);
        hasher.write_i32(sel.phys_rect.y0);
        hasher.write_i32(sel.phys_rect.x1);
        hasher.write_i32(sel.phys_rect.y1);
        hasher.write_u64(u64::from(sel.borders.0));
    }
    FrameDigest {
        hash: hasher.finish(),
        visible_rows,
        visible_cols,
        selection_fragments: snapshot.selections.len(),
        scroll_x: snapshot.scroll.0.0,
        scroll_y: snapshot.scroll.1.0,
    }
}

/// Abstract mutable backing store used by the replay harness.
pub trait ReplayBackend: DataSource {
    fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome;
}

impl ReplayBackend for OwnedTableSource {
    fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        Self::apply_patches(self, patches, atomic)
    }
}

impl ReplayBackend for OwnedTreeSource {
    fn apply_patches(&mut self, patches: &[CellPatch], atomic: bool) -> WriteOutcome {
        Self::apply_patches(self, patches, atomic)
    }
}

/// One deterministic step in a dual-host replay script.
#[derive(Clone, Debug)]
pub enum TraceStep {
    SetViewport(Viewport),
    PointerDown {
        pointer: PointerId,
        phys_x: i32,
        phys_y: i32,
        button: PointerButton,
        click_count: u8,
        modifiers: Modifiers,
    },
    PointerMove {
        pointer: PointerId,
        phys_x: i32,
        phys_y: i32,
        modifiers: Modifiers,
    },
    PointerUp {
        pointer: PointerId,
        phys_x: i32,
        phys_y: i32,
        button: PointerButton,
        modifiers: Modifiers,
    },
    Wheel {
        dx_subpx: i64,
        dy_subpx: i64,
        unit: WheelUnit,
        modifiers: Modifiers,
    },
    KeyDown {
        key: KeyCode,
        modifiers: Modifiers,
        ime_composing: bool,
    },
    TextInput {
        text: String,
        ime_composing: bool,
    },
    ImeComposition {
        active: bool,
    },
    SetSort(SortSpec),
    SetFilter(Option<(FilterId, FilterExpr)>),
    ToggleExpand(OccurrenceId),
    SetRowHeightOverride {
        occurrence: OccurrenceId,
        height_subpx: u32,
    },
    ReorderColumn {
        col_id: ColId,
        new_index: usize,
    },
}

/// Simulated host wrapping a [`GridEngine`] and a [`ReplayBackend`].
#[derive(Debug)]
pub struct SimHost<B: ReplayBackend> {
    mode: SimHostMode,
    pub engine: GridEngine,
    pub backend: B,
    buffers: FrameBuffers,
    effects: EffectQueue,
    last_digest: Option<FrameDigest>,
    pending_validation: Option<(EditSessionId, u64, RequestId)>,
}

impl<B: ReplayBackend> SimHost<B> {
    pub fn new(
        mode: SimHostMode,
        columns: Vec<ColumnDef>,
        default_row_height_subpx: u32,
        history_owner: HistoryOwner,
        backend: B,
    ) -> Self {
        let mut engine = GridEngine::new(columns, default_row_height_subpx)
            .expect("valid columns")
            .with_history_owner(history_owner);
        let mut effects = EffectQueue::new(64);
        engine
            .prepare(&backend, &mut effects)
            .expect("initial prepare");
        effects.clear();
        let req = engine.frame_requirements().expect("requirements");
        let buffers = FrameBuffers::with_requirements(req);
        let mut host = Self {
            mode,
            engine,
            backend,
            buffers,
            effects,
            last_digest: None,
            pending_validation: None,
        };
        host.project_and_digest();
        host
    }

    fn project_and_digest(&mut self) -> FrameDigest {
        let req = self.engine.frame_requirements().expect("requirements");
        self.buffers.ensure_capacity(req);
        let snap = self
            .engine
            .project_into(&mut self.buffers)
            .expect("projection fits");
        let digest = digest_snapshot(&snap);
        self.last_digest = Some(digest);
        digest
    }

    fn hit_hint_at(&mut self, phys_x: i32, phys_y: i32) -> HitHint {
        let req = self.engine.frame_requirements().expect("requirements");
        self.buffers.ensure_capacity(req);
        let snap = self
            .engine
            .project_into(&mut self.buffers)
            .expect("projection fits");
        self.engine
            .hit_hint_for(&self.backend, &snap, phys_x, phys_y)
            .expect("hit_hint_for valid")
    }

    fn drain_effects(&mut self) -> bool {
        let mut needs_redraw = false;
        let mut needs_prepare = false;
        let queued: Vec<Effect> = self.effects.as_slice().to_vec();
        self.effects.clear();
        for effect in queued {
            if effect == Effect::NeedsRedraw {
                needs_redraw = true;
            }
            if matches!(
                effect,
                Effect::ToggleSort { .. } | Effect::ToggleExpand { .. }
            ) {
                needs_prepare = true;
            }
            if self
                .engine
                .apply_grid_effect(effect)
                .expect("grid effect ok")
            {
                needs_redraw = true;
                continue;
            }
            match effect {
                Effect::BeginEditOverlay { session_id, .. } => {
                    if let Some(edit) = self.engine.interaction().edit.as_ref()
                        && edit.session_id == session_id
                    {
                        let target = edit.target;
                        let original = self
                            .backend
                            .cell(target.row, target.field)
                            .value()
                            .map_or(OwnedValue::Null, gridloom_core::CellValue::to_owned_value);
                        self.engine
                            .interaction_mut()
                            .initialize_edit(session_id, target, original);
                    }
                    needs_redraw = true;
                }
                Effect::RequestValidation {
                    session_id,
                    draft_rev,
                    req_id,
                } => {
                    self.pending_validation = Some((session_id, draft_rev, req_id));
                }
                Effect::ApplyWrite { tx_id, atomic } => {
                    let patches = self
                        .engine
                        .interaction()
                        .in_flight
                        .get(tx_id)
                        .map(|w| w.patches.clone());
                    if let Some(patches) = patches {
                        let outcome = self.backend.apply_patches(&patches, atomic);
                        let mut reply_effects = EffectQueue::new(16);
                        let dirty = self
                            .engine
                            .reduce(
                                Input::WriteReply { tx_id, outcome },
                                HitHint::Empty,
                                &mut reply_effects,
                            )
                            .expect("write reply fits");
                        if dirty.contains(DirtyFlags::VIEW) {
                            needs_prepare = true;
                        }
                        if !dirty.is_empty() {
                            needs_redraw = true;
                        }
                    }
                }
                Effect::InvalidateSourceCache => {
                    needs_prepare = true;
                    needs_redraw = true;
                }
                _ => {}
            }
        }

        if let Some((session_id, draft_rev, req_id)) = self.pending_validation.take() {
            let dirty = self
                .engine
                .reduce(
                    Input::ValidationReply {
                        session_id,
                        draft_rev,
                        req_id,
                        valid: true,
                    },
                    HitHint::Empty,
                    &mut self.effects,
                )
                .expect("validation reply fits");
            if !dirty.is_empty() {
                needs_redraw = true;
            }
            if !self.effects.as_slice().is_empty() {
                needs_redraw |= self.drain_effects();
            }
        }

        if needs_prepare {
            self.engine
                .prepare(&self.backend, &mut self.effects)
                .expect("prepare after effect");
            self.effects.clear();
            needs_redraw = true;
        }
        needs_redraw
    }

    /// Executes one trace step and returns the canonical [`FrameDigest`].
    pub fn step(&mut self, step: &TraceStep) -> FrameDigest {
        let mut dirty_redraw = false;
        match step {
            TraceStep::SetViewport(vp) => {
                self.engine.set_viewport(*vp).expect("set_viewport");
                dirty_redraw = true;
            }
            TraceStep::PointerDown {
                pointer,
                phys_x,
                phys_y,
                button,
                click_count,
                modifiers,
            } => {
                let hit = self.hit_hint_at(*phys_x, *phys_y);
                let scale = self.engine.viewport().scale;
                let x_subpx = (i64::from(*phys_x) * (1_i64 << 22)) / i64::from(scale.0);
                let y_subpx = (i64::from(*phys_y) * (1_i64 << 22)) / i64::from(scale.0);
                let dirty = self
                    .engine
                    .reduce(
                        Input::PointerDown {
                            pointer: *pointer,
                            x_subpx,
                            y_subpx,
                            button: *button,
                            click_count: *click_count,
                            modifiers: *modifiers,
                        },
                        hit,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::PointerMove {
                pointer,
                phys_x,
                phys_y,
                modifiers,
            } => {
                let hit = self.hit_hint_at(*phys_x, *phys_y);
                let scale = self.engine.viewport().scale;
                let x_subpx = (i64::from(*phys_x) * (1_i64 << 22)) / i64::from(scale.0);
                let y_subpx = (i64::from(*phys_y) * (1_i64 << 22)) / i64::from(scale.0);
                let dirty = self
                    .engine
                    .reduce(
                        Input::PointerMove {
                            pointer: *pointer,
                            x_subpx,
                            y_subpx,
                            modifiers: *modifiers,
                        },
                        hit,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::PointerUp {
                pointer,
                phys_x,
                phys_y,
                button,
                modifiers,
            } => {
                let hit = self.hit_hint_at(*phys_x, *phys_y);
                let scale = self.engine.viewport().scale;
                let x_subpx = (i64::from(*phys_x) * (1_i64 << 22)) / i64::from(scale.0);
                let y_subpx = (i64::from(*phys_y) * (1_i64 << 22)) / i64::from(scale.0);
                let dirty = self
                    .engine
                    .reduce(
                        Input::PointerUp {
                            pointer: *pointer,
                            x_subpx,
                            y_subpx,
                            button: *button,
                            modifiers: *modifiers,
                        },
                        hit,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::Wheel {
                dx_subpx,
                dy_subpx,
                unit,
                modifiers,
            } => {
                let dirty = self
                    .engine
                    .reduce(
                        Input::Wheel {
                            dx_subpx: *dx_subpx,
                            dy_subpx: *dy_subpx,
                            unit: *unit,
                            modifiers: *modifiers,
                        },
                        HitHint::Empty,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::KeyDown {
                key,
                modifiers,
                ime_composing,
            } => {
                let dirty = self
                    .engine
                    .reduce(
                        Input::KeyDown {
                            key: *key,
                            modifiers: *modifiers,
                            ime_composing: *ime_composing,
                        },
                        HitHint::Empty,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::TextInput {
                text,
                ime_composing,
            } => {
                let dirty = self
                    .engine
                    .reduce(
                        Input::TextInput {
                            text,
                            ime_composing: *ime_composing,
                        },
                        HitHint::Empty,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::ImeComposition { active } => {
                let dirty = self
                    .engine
                    .reduce(
                        Input::ImeComposition { active: *active },
                        HitHint::Empty,
                        &mut self.effects,
                    )
                    .expect("reduce");
                dirty_redraw |= !dirty.is_empty() || self.drain_effects();
            }
            TraceStep::SetSort(sort) => {
                self.engine.set_sort(sort.clone());
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                self.effects.clear();
                dirty_redraw = true;
            }
            TraceStep::SetFilter(filter) => {
                self.engine.set_filter(filter.clone());
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                self.effects.clear();
                dirty_redraw = true;
            }
            TraceStep::ToggleExpand(occ) => {
                self.engine.toggle_expand(*occ);
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                self.effects.clear();
                dirty_redraw = true;
            }
            TraceStep::SetRowHeightOverride {
                occurrence,
                height_subpx,
            } => {
                self.engine
                    .set_row_height_override(*occurrence, *height_subpx)
                    .expect("set_row_height_override");
                dirty_redraw = true;
            }
            TraceStep::ReorderColumn { col_id, new_index } => {
                self.engine
                    .reorder_column(*col_id, *new_index)
                    .expect("reorder_column");
                dirty_redraw = true;
            }
        }

        match self.mode {
            SimHostMode::ImmediatePull => self.project_and_digest(),
            SimHostMode::RetainedPush => match self.last_digest {
                Some(digest) if !dirty_redraw => digest,
                _ => self.project_and_digest(),
            },
        }
    }
}

/// Replays `trace` through both [`SimHostMode::ImmediatePull`] and [`SimHostMode::RetainedPush`]
/// hosts and asserts bit-identical [`FrameDigest`]s at every single step.
pub fn run_dual_host_replay<B, F>(
    columns: &[ColumnDef],
    default_row_height_subpx: u32,
    history_owner: HistoryOwner,
    make_backend: F,
    trace: &[TraceStep],
) -> (SimHost<B>, SimHost<B>, Vec<FrameDigest>)
where
    B: ReplayBackend,
    F: Fn() -> B,
{
    let mut host_a = SimHost::new(
        SimHostMode::ImmediatePull,
        columns.to_vec(),
        default_row_height_subpx,
        history_owner,
        make_backend(),
    );
    let mut host_b = SimHost::new(
        SimHostMode::RetainedPush,
        columns.to_vec(),
        default_row_height_subpx,
        history_owner,
        make_backend(),
    );
    assert_eq!(host_a.last_digest, host_b.last_digest);
    let mut digests = Vec::with_capacity(trace.len());
    for (idx, step) in trace.iter().enumerate() {
        let da = host_a.step(step);
        let db = host_b.step(step);
        assert_eq!(
            da, db,
            "dual-host divergence at trace step {idx} ({step:?})"
        );
        digests.push(da);
    }
    (host_a, host_b, digests)
}
