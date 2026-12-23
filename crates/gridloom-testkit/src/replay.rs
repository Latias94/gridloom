//! Deterministic dual-host trace replay harness.
//!
//! Replays identical normalized inputs, viewport updates, row measurements, and async
//! validation/write replies through two distinct simulated host adapters:
//! - [`SimHostMode::ImmediatePull`]: re-projects every frame unconditionally.
//! - [`SimHostMode::RetainedPush`]: only re-projects when `DirtyFlags` or effects demand it.
//!
//! Unlike synchronous nested reducers, async replies (`ValidationReply`, `WriteReply`) are
//! queued in an explicit FIFO event queue and drained cleanly after each effect batch
//! (honoring ADR-0004).

use std::collections::VecDeque;

use gridloom::{OwnedTableSource, OwnedTreeSource};
use gridloom_core::{
    CellPatch, CellValue, ColId, ColumnDef, DataSource, DisplayKey, EditPhase, EditSessionId,
    Effect, EffectQueue, FilterExpr, FilterId, FocusTarget, FrameBuffers, GridEngine,
    GridViewSnapshot, HeaderKind, HistoryOwner, HitHint, Input, KeyCode, Modifiers, OccurrenceId,
    OwnedValue, PageRoute, PointerButton, PointerId, RequestId, RowBand, SortSpec, TxId, Viewport,
    WheelUnit, WriteOutcome,
};

/// Host adapter simulation strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimHostMode {
    /// Immediate-mode GUI host: re-projects every frame regardless of dirty flags.
    ImmediatePull,
    /// Retained-mode GUI host: caches previous snapshot digest and re-projects only on dirty/redraw.
    RetainedPush,
}

/// Canonical deterministic digest of a projected frame + interactive engine state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDigest {
    pub hash: u64,
    pub visible_rows: usize,
    pub visible_cols: usize,
    pub selection_fragments: usize,
    pub scroll_x: u64,
    pub scroll_y: u64,
    pub in_flight_writes: usize,
    pub undo_len: usize,
    pub redo_len: usize,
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

    fn write_optional_u64(&mut self, value: Option<u64>) {
        self.write_u64(u64::from(value.is_some()));
        if let Some(value) = value {
            self.write_u64(value);
        }
    }

    fn write_display_key(&mut self, key: Option<DisplayKey>) {
        match key {
            None => self.write_u64(0),
            Some(DisplayKey::Data(occ)) => {
                self.write_u64(1);
                self.write_u64(occ.0);
            }
            Some(DisplayKey::Group(gid)) => {
                self.write_u64(2);
                self.write_u64(gid.0);
            }
            Some(DisplayKey::Gap {
                source,
                paging_epoch,
                route,
                ordinal,
            }) => {
                self.write_u64(3);
                self.write_u64(source.0);
                self.write_u64(paging_epoch);
                match route {
                    PageRoute::Flat => self.write_u64(0),
                    PageRoute::TreeRoots => self.write_u64(1),
                    PageRoute::TreeChildren(occ) => {
                        self.write_u64(2);
                        self.write_u64(occ.0);
                    }
                }
                self.write_u64(ordinal);
            }
            Some(DisplayKey::Summary(id)) => {
                self.write_u64(4);
                self.write_u64(id.0);
            }
        }
    }

    fn finish(self) -> u64 {
        self.0
    }

    fn write_rows(&mut self, rows: &[RowBand]) -> usize {
        self.write_u64(rows.len() as u64);
        let mut visible = 0;
        for row in rows {
            self.write_u64(row.rank.0);
            self.write_display_key(row.key);
            self.write_u64(u64::from(row.group_depth));
            self.write_optional_u64(row.source_ordinal);
            self.write_i64(row.local_y0);
            self.write_i64(row.local_y1);
            self.write_i64(row.clip_y0);
            self.write_i64(row.clip_y1);
            self.write_i32(row.phys_y0);
            self.write_i32(row.phys_y1);
            self.write_u64(u64::from(row.visible));
            self.write_u64(u64::from(row.pinned_resident));
            visible += usize::from(row.visible);
        }
        visible
    }
}

/// Computes a canonical platform-independent digest over a projected snapshot and engine state.
pub fn digest_frame(engine: &GridEngine, snapshot: &GridViewSnapshot<'_>) -> FrameDigest {
    let mut hasher = Fnv64::new();
    hasher.write_u64(snapshot.token.source.0);
    hasher.write_u64(snapshot.token.data_rev);
    hasher.write_optional_u64(snapshot.token.order_rev);
    hasher.write_optional_u64(snapshot.token.membership_rev);
    hasher.write_u64(snapshot.token.topology_rev);
    hasher.write_u64(snapshot.token.semantic_rev);
    hasher.write_u64(snapshot.token.query_epoch);
    hasher.write_u64(snapshot.token.paging_epoch);
    hasher.write_u64(snapshot.token.view_epoch);
    hasher.write_u64(snapshot.token.layout_epoch);
    hasher.write_u64(snapshot.scroll.0.0);
    hasher.write_u64(snapshot.scroll.1.0);
    hasher.write_u64(snapshot.content_size.0.0);
    hasher.write_u64(snapshot.content_size.1.0);
    hasher.write_u64(u64::from(snapshot.scale.0));
    hasher.write_u64(snapshot.direction as u64);
    hasher.write_u64(snapshot.identity_mode as u64);
    for (start, end) in snapshot
        .pane_clips_subpx
        .into_iter()
        .chain([snapshot.body_clip_y_subpx])
    {
        hasher.write_i64(start);
        hasher.write_i64(end);
    }
    for clip in snapshot.pane_clips {
        hasher.write_i32(clip.x0);
        hasher.write_i32(clip.y0);
        hasher.write_i32(clip.x1);
        hasher.write_i32(clip.y1);
    }
    for (start, end) in [
        snapshot.header_clip_y,
        snapshot.pinned_top_clip_y,
        snapshot.body_clip_y,
        snapshot.pinned_bottom_clip_y,
    ] {
        hasher.write_i32(start);
        hasher.write_i32(end);
    }
    let visible_rows = hasher.write_rows(snapshot.pinned_top_rows)
        + hasher.write_rows(snapshot.rows)
        + hasher.write_rows(snapshot.pinned_bottom_rows);
    let mut visible_cols = 0;
    for split in snapshot.col_splits {
        hasher.write_u64(split as u64);
    }
    hasher.write_u64(snapshot.cols.len() as u64);
    for col in snapshot.cols {
        hasher.write_u64(u64::from(col.display_col));
        hasher.write_u64(u64::from(col.visual_col));
        hasher.write_u64(u64::from(col.col_id.0));
        hasher.write_u64(col.pin as u64);
        hasher.write_i32(col.phys_x0);
        hasher.write_i32(col.phys_x1);
        hasher.write_u64(u64::from(col.visible));
        if col.visible {
            visible_cols += 1;
        }
    }
    hasher.write_u64(snapshot.headers.len() as u64);
    for header in snapshot.headers {
        hasher.write_u64(u64::from(header.col_start));
        hasher.write_u64(u64::from(header.col_end));
        let (kind, id) = match header.kind {
            HeaderKind::Group(id) => (0, id.0),
            HeaderKind::Leaf(id) => (1, id.0),
            HeaderKind::Placeholder(id) => (2, id.0),
        };
        hasher.write_u64(kind);
        hasher.write_u64(u64::from(id));
        hasher.write_u64(u64::from(header.depth));
        hasher.write_u64(u64::from(header.row_span));
        hasher.write_i32(header.phys_rect.x0);
        hasher.write_i32(header.phys_rect.y0);
        hasher.write_i32(header.phys_rect.x1);
        hasher.write_i32(header.phys_rect.y1);
        hasher.write_i64(header.sticky_label_x_subpx);
    }
    hasher.write_u64(snapshot.handles.len() as u64);
    for handle in snapshot.handles {
        hasher.write_u64(u64::from(handle.col_id.0));
        hasher.write_u64(handle.edge as u64);
        hasher.write_i32(handle.phys_rect.x0);
        hasher.write_i32(handle.phys_rect.x1);
    }
    hasher.write_u64(snapshot.sticky.len() as u64);
    for sticky in snapshot.sticky {
        hasher.write_i64(sticky.clip_y0);
        hasher.write_i64(sticky.clip_y1);
        hasher.write_u64(sticky.group_id.0);
        hasher.write_u64(sticky.rank.0);
        hasher.write_u64(u64::from(sticky.depth));
        hasher.write_i32(sticky.phys_y0);
        hasher.write_i32(sticky.phys_y1);
    }
    hasher.write_u64(snapshot.selections.len() as u64);
    for sel in snapshot.selections {
        hasher.write_u64(sel.range_index as u64);
        hasher.write_u64(u64::from(sel.active));
        hasher.write_i32(sel.phys_rect.x0);
        hasher.write_i32(sel.phys_rect.y0);
        hasher.write_i32(sel.phys_rect.x1);
        hasher.write_i32(sel.phys_rect.y1);
        hasher.write_u64(u64::from(sel.borders.0));
        hasher.write_u64(sel.band as u64);
    }

    // Include interactive semantics (focus, edit phase, history counts, conflict)
    let selection = &engine.interaction().selection;
    hasher.write_u64(selection.selected_rows.len() as u64);
    for row in &selection.selected_rows {
        hasher.write_u64(row.0);
    }
    hasher.write_u64(selection.selected_occurrences.len() as u64);
    for occurrence in &selection.selected_occurrences {
        hasher.write_u64(occurrence.0);
    }
    hasher.write_u64(u64::from(selection.all_matching.is_some()));
    if let Some(all) = &selection.all_matching {
        hasher.write_u64(all.source.0);
        hasher.write_u64(all.query_epoch);
        hasher.write_u64(all.exclusions.len() as u64);
        for row in &all.exclusions {
            hasher.write_u64(row.0);
        }
    }
    match selection.focus {
        FocusTarget::None => hasher.write_u64(0),
        FocusTarget::Header(c) => {
            hasher.write_u64(1);
            hasher.write_u64(u64::from(c.0));
        }
        FocusTarget::Row(k) => {
            hasher.write_u64(2);
            hasher.write_display_key(Some(k));
        }
        FocusTarget::Cell { key, col } => {
            hasher.write_u64(3);
            hasher.write_display_key(Some(key));
            hasher.write_u64(u64::from(col.0));
        }
        FocusTarget::TreeChevron(occ) => {
            hasher.write_u64(4);
            hasher.write_u64(occ.0);
        }
    }
    let edit_tag = match engine.interaction().edit.as_ref().map(|e| e.phase) {
        None => 0,
        Some(EditPhase::AwaitingOriginal { composing: false }) => 1,
        Some(EditPhase::AwaitingOriginal { composing: true }) => 7,
        Some(EditPhase::Draft { composing: false }) => 2,
        Some(EditPhase::Draft { composing: true }) => 3,
        Some(EditPhase::Validating { .. }) => 4,
        Some(EditPhase::Committing { .. }) => 5,
        Some(EditPhase::Conflict { .. }) => 6,
    };
    hasher.write_u64(edit_tag);
    let in_flight_writes = engine.interaction().in_flight.len();
    let (undo_len, redo_len) = engine
        .interaction()
        .undo()
        .map_or((0, 0), |u| (u.undo_len(), u.redo_len()));
    hasher.write_u64(in_flight_writes as u64);
    hasher.write_u64(undo_len as u64);
    hasher.write_u64(redo_len as u64);
    hasher.write_u64(u64::from(
        engine.interaction().last_history_conflict().is_some(),
    ));

    FrameDigest {
        hash: hasher.finish(),
        visible_rows,
        visible_cols,
        selection_fragments: snapshot.selections.len(),
        scroll_x: snapshot.scroll.0.0,
        scroll_y: snapshot.scroll.1.0,
        in_flight_writes,
        undo_len,
        redo_len,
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

#[derive(Clone, Debug)]
enum QueuedReply {
    Validation {
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
        valid: bool,
    },
    Write {
        tx_id: TxId,
        outcome: WriteOutcome,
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
    reply_queue: VecDeque<QueuedReply>,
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
            reply_queue: VecDeque::new(),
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
        let digest = digest_frame(&self.engine, &snap);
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

    /// Central single-entry reducer dispatch: ALWAYS drains emitted effects unconditionally
    /// (fixes P0-13 short-circuit bug) and pumps queued async replies cleanly without nesting.
    fn dispatch_input(&mut self, input: Input<'_>, hit: HitHint) -> bool {
        let dirty = self
            .engine
            .reduce(input, hit, &mut self.effects)
            .expect("reduce fits effect queue");
        let mut needs_redraw = !dirty.is_empty();
        // Unconditionally drain effects AND any queued async replies until quiescent.
        loop {
            let drained = self.drain_effects();
            needs_redraw |= drained;
            let Some(reply) = self.reply_queue.pop_front() else {
                break;
            };
            let reply_input = match reply {
                QueuedReply::Validation {
                    session_id,
                    draft_rev,
                    req_id,
                    valid,
                } => Input::ValidationReply {
                    session_id,
                    draft_rev,
                    req_id,
                    valid,
                },
                QueuedReply::Write { tx_id, outcome } => Input::WriteReply { tx_id, outcome },
            };
            let reply_dirty = self
                .engine
                .reduce(reply_input, HitHint::Empty, &mut self.effects)
                .expect("reply reduce fits effect queue");
            needs_redraw |= !reply_dirty.is_empty();
        }
        needs_redraw
    }

    fn drain_effects(&mut self) -> bool {
        if self.effects.as_slice().is_empty() {
            return false;
        }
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
                Effect::ToggleSort { .. }
                    | Effect::ToggleExpand { .. }
                    | Effect::SetExpanded { .. }
                    | Effect::SetGroupExpanded { .. }
            ) {
                needs_prepare = true;
            }
            if effect.is_engine_effect()
                && self
                    .engine
                    .apply_grid_effect(effect)
                    .expect("grid effect ok")
            {
                needs_redraw = true;
                continue;
            }
            match effect {
                Effect::ScrollBy { dx_subpx, dy_subpx } => {
                    self.engine.scroll_by(dx_subpx, dy_subpx);
                    needs_redraw = true;
                }
                Effect::BeginEditOverlay { session_id, .. } => {
                    if let Some(edit) = self.engine.interaction().edit.as_ref()
                        && edit.session_id == session_id
                    {
                        let target = edit.target;
                        let original = self
                            .backend
                            .cell(target.row, target.field)
                            .value()
                            .map_or(OwnedValue::Null, CellValue::to_owned_value);
                        assert!(
                            self.engine.initialize_edit(session_id, target, original),
                            "initialize_edit must succeed for newly opened overlay"
                        );
                    }
                    needs_redraw = true;
                }
                Effect::RequestValidation {
                    session_id,
                    draft_rev,
                    req_id,
                } => {
                    self.reply_queue.push_back(QueuedReply::Validation {
                        session_id,
                        draft_rev,
                        req_id,
                        valid: true,
                    });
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
                        self.reply_queue
                            .push_back(QueuedReply::Write { tx_id, outcome });
                    }
                }
                Effect::InvalidateSourceCache => {
                    needs_prepare = true;
                    needs_redraw = true;
                }
                Effect::HistoryConflict(_) => {
                    needs_redraw = true;
                }
                _ => {}
            }
        }

        if needs_prepare {
            self.engine
                .prepare(&self.backend, &mut self.effects)
                .expect("prepare after effect");
            // Source didn't change, but drain any effects emitted by prepare.
            if !self.effects.as_slice().is_empty() {
                let _ = self.drain_effects();
            }
            needs_redraw = true;
        }
        needs_redraw
    }

    /// Executes one trace step and returns the canonical [`FrameDigest`].
    pub fn step(&mut self, step: &TraceStep) -> FrameDigest {
        let dirty_redraw = match step {
            TraceStep::SetViewport(vp) => {
                self.engine.set_viewport(*vp).expect("set_viewport");
                true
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
                self.dispatch_input(
                    Input::PointerDown {
                        pointer: *pointer,
                        x_subpx,
                        y_subpx,
                        button: *button,
                        click_count: *click_count,
                        modifiers: *modifiers,
                    },
                    hit,
                )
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
                self.dispatch_input(
                    Input::PointerMove {
                        pointer: *pointer,
                        x_subpx,
                        y_subpx,
                        modifiers: *modifiers,
                    },
                    hit,
                )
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
                self.dispatch_input(
                    Input::PointerUp {
                        pointer: *pointer,
                        x_subpx,
                        y_subpx,
                        button: *button,
                        modifiers: *modifiers,
                    },
                    hit,
                )
            }
            TraceStep::Wheel {
                dx_subpx,
                dy_subpx,
                unit,
                modifiers,
            } => self.dispatch_input(
                Input::Wheel {
                    dx_subpx: *dx_subpx,
                    dy_subpx: *dy_subpx,
                    unit: *unit,
                    modifiers: *modifiers,
                },
                HitHint::Empty,
            ),
            TraceStep::KeyDown {
                key,
                modifiers,
                ime_composing,
            } => {
                let hit = self
                    .engine
                    .focus_hit_hint(&self.backend)
                    .expect("focus_hit_hint valid");
                let changed = self.dispatch_input(
                    Input::KeyDown {
                        key: *key,
                        modifiers: *modifiers,
                        ime_composing: *ime_composing,
                    },
                    hit,
                );
                let resolved = self
                    .engine
                    .resolve_pending_focus(&self.backend)
                    .expect("keyboard lease");
                changed || resolved
            }
            TraceStep::TextInput {
                text,
                ime_composing,
            } => self
                .engine
                .interaction()
                .active_edit()
                .map(|edit| edit.session_id)
                .is_some_and(|session_id| {
                    self.dispatch_input(
                        Input::TextInput {
                            session_id,
                            text,
                            ime_composing: *ime_composing,
                        },
                        HitHint::Empty,
                    )
                }),
            TraceStep::ImeComposition { active } => self
                .engine
                .interaction()
                .active_edit()
                .map(|edit| edit.session_id)
                .is_some_and(|session_id| {
                    self.dispatch_input(
                        Input::ImeComposition {
                            session_id,
                            active: *active,
                        },
                        HitHint::Empty,
                    )
                }),
            TraceStep::SetSort(sort) => {
                self.engine.set_sort(sort.clone());
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                let _ = self.drain_effects();
                true
            }
            TraceStep::SetFilter(filter) => {
                self.engine.set_filter(filter.clone());
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                let _ = self.drain_effects();
                true
            }
            TraceStep::ToggleExpand(occ) => {
                self.engine.toggle_expand(*occ);
                self.engine
                    .prepare(&self.backend, &mut self.effects)
                    .expect("prepare");
                let _ = self.drain_effects();
                true
            }
            TraceStep::SetRowHeightOverride {
                occurrence,
                height_subpx,
            } => {
                self.engine
                    .set_row_height_override_with_source(&self.backend, *occurrence, *height_subpx)
                    .expect("set_row_height_override");
                true
            }
            TraceStep::ReorderColumn { col_id, new_index } => {
                self.engine
                    .reorder_column(*col_id, *new_index)
                    .expect("reorder_column");
                true
            }
        };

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
