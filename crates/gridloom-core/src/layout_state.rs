//! Transactional column layout & live drag-resize preview state machine.
//!
//! Shared by both [`TableView`](crate::table_view::TableView) and
//! [`GridEngine`](crate::engine::GridEngine) so width solving, pin demotion,
//! header compilation, and preview isolation have one single source of truth.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

#[cfg(not(target_has_atomic = "64"))]
use core::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;

use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, PinDemotionPolicy, SolvedColumns,
    compile_headers_for_schema, prune_header_groups, solve_column_widths_with_policy,
};
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::{
    HitTarget, LogicalHeaderCell, ProjectionInput, RowIdentityMode, VerticalLayout, Viewport,
};
use crate::id::{ColId, FieldId};
use crate::pipeline::{PreparedView, validate_frame_lease};
use crate::plan::{QuerySpec, SortKeySpec};
use crate::source::DataSource;
use crate::units::{LayoutDirection, PinZone, SortDirection, SubPx, VerticalBand};

mod patch;
pub use patch::{ColumnLayoutItemPatch, ColumnLayoutPatch};

pub(crate) const DEFAULT_MIN_CENTER_SUBPX: u64 = 120 * crate::units::SUBPX_PER_PX as u64;

/// Assigns a process-unique non-zero instance ID for [`FrameToken`](crate::id::FrameToken).
pub(crate) fn next_view_instance_id() -> u64 {
    #[cfg(target_has_atomic = "64")]
    {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
    #[cfg(not(target_has_atomic = "64"))]
    {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        u64::from(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Cross-verifies a body-cell [`HitTarget`] against the active [`PreparedView`].
pub(crate) fn validate_hit_against_prepared(
    prepared: Option<&PreparedView>,
    columns: &SolvedColumns,
    hit: HitTarget,
    current: crate::id::FrameToken,
    source: &dyn DataSource,
) -> Result<Option<FieldId>, PlanError> {
    if let Some(token) = hit.token() {
        if token != current {
            return Err(PlanError::StaleFrameToken);
        }
        validate_frame_lease(token, source)?;
    }
    let HitTarget::BodyCell {
        identity_mode,
        band,
        rank,
        key,
        source_ordinal,
        display_col,
        col_id,
        pin,
        ..
    } = hit
    else {
        return Ok(None);
    };
    let Some(view) = prepared else {
        return Err(PlanError::StaleFrameToken);
    };
    let expected_mode = if view.is_identity_flat() && band == VerticalBand::Body {
        RowIdentityMode::IdentityFlat
    } else {
        RowIdentityMode::Materialized
    };
    if identity_mode != expected_mode
        || view.row_band(rank) != Some(band)
        || view.source_ordinal(rank) != source_ordinal
        || view.materialized_display_key_at(rank) != key
    {
        return Err(PlanError::StaleFrameToken);
    }
    let field = columns
        .cols
        .get(display_col as usize)
        .filter(|col| col.col_id == col_id && col.effective_pin == pin)
        .ok_or(PlanError::StaleFrameToken)?
        .field;
    Ok(Some(field))
}

/// Toggles sorting on `col_id` inside `query`, preserving existing sort options.
pub(crate) fn toggle_sort_in_query(
    columns: &[ColumnDef],
    query: &mut QuerySpec,
    col_id: ColId,
    additive: bool,
) -> bool {
    let Some(col) = columns.iter().find(|c| c.id == col_id) else {
        return false;
    };
    if !col.flags.contains(ColumnFlags::SORTABLE) {
        return false;
    }
    let field = col.field;
    if let Some(pos) = query.sort.keys.iter().position(|k| k.field == field) {
        let existing = query.sort.keys[pos];
        if additive {
            match existing.direction {
                SortDirection::Ascending => {
                    query.sort.keys[pos].direction = SortDirection::Descending;
                }
                SortDirection::Descending => {
                    query.sort.keys.remove(pos);
                }
            }
        } else {
            let next = match existing.direction {
                SortDirection::Ascending => Some(SortKeySpec {
                    direction: SortDirection::Descending,
                    ..existing
                }),
                SortDirection::Descending => None,
            };
            query.sort.keys.clear();
            if let Some(spec) = next {
                query.sort.keys.push(spec);
            }
        }
    } else {
        if !additive {
            query.sort.keys.clear();
        }
        query.sort.keys.push(SortKeySpec {
            field,
            direction: SortDirection::Ascending,
            compare_id: col.compare_id,
            ..SortKeySpec::default()
        });
    }
    true
}

/// Active live column-resize preview isolated from committed `manual_widths`, committed layout, and epochs.
#[derive(Clone, Debug)]
struct ResizePreviewState {
    gesture_id: Option<u64>,
    col_id: ColId,
    width_subpx: u32,
    saved_scroll_x: SubPx,
    anchor: Option<(ColId, u64)>,
    solved_columns: SolvedColumns,
    compiled_headers: CompiledHeaders,
    order_diverged: bool,
}

/// Policy for horizontal scroll when the column layout changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HorizontalAnchorMode {
    #[default]
    ClampOnly,
    /// Preserve the column at the center pane's leading edge (right in RTL)
    /// and its intra-column offset. Falls back to clamping if it leaves the pane.
    KeepLeadingCenterColumn,
}

#[derive(Clone, Debug)]
pub(crate) struct ViewportLayoutKernel {
    pub(crate) columns: ColumnLayoutState,
    pub(crate) viewport: Viewport,
    pub(crate) vertical: VerticalLayout,
    pub(crate) horizontal_anchor_mode: HorizontalAnchorMode,
}

impl ViewportLayoutKernel {
    pub(crate) fn new(columns: Vec<ColumnDef>, viewport: Viewport) -> Result<Self, GridError> {
        let columns =
            ColumnLayoutState::new(columns, viewport.width_subpx, DEFAULT_MIN_CENTER_SUBPX)?;
        let mut kernel = Self {
            columns,
            viewport,
            vertical: VerticalLayout::default(),
            horizontal_anchor_mode: HorizontalAnchorMode::default(),
        };
        kernel.vertical = kernel.vertical_layout(viewport.height_subpx, [0, 0]);
        Ok(kernel)
    }

    pub(crate) fn vertical_layout(&self, height: u32, [top, bottom]: [u64; 2]) -> VerticalLayout {
        let header = u64::from(self.columns.compiled_headers().depth)
            * u64::from(self.viewport.header_row_height_subpx);
        VerticalLayout::new(height, header, top, bottom)
    }

    pub(crate) fn clamp_scroll(&mut self, extent: SubPx) {
        let cols = self.columns.solved_columns();
        let vp = &mut self.viewport;
        let width = cols.center_window(vp.width_subpx);
        vp.scroll_x.0 = vp.scroll_x.0.min(cols.center_width.0.saturating_sub(width));
        vp.scroll_y.0 = vp
            .scroll_y
            .0
            .min(extent.0.saturating_sub(self.vertical.body_height()));
    }

    fn capture_horizontal_anchor(&self) -> Option<(ColId, u64)> {
        let cols = self.columns.solved_columns();
        if self.horizontal_anchor_mode == HorizontalAnchorMode::ClampOnly
            || cols.center_window(self.viewport.width_subpx) == 0
        {
            return None;
        }
        let x = cols.left_width.0.checked_add(self.viewport.scroll_x.0)?;
        let index = cols.edges[1..].partition_point(|&edge| edge <= x);
        (index < cols.center_end).then(|| (cols.cols[index].col_id, x - cols.edges[index]))
    }

    fn restore_horizontal_anchor(cols: &SolvedColumns, (id, intra): (ColId, u64)) -> Option<SubPx> {
        let index = cols.col_index_by_id(id)?;
        let col = &cols.cols[index];
        if col.effective_pin != PinZone::Center {
            return None;
        }
        let start = cols.edges[index] - cols.left_width.0;
        let offset = intra.min(u64::from(col.width_subpx.saturating_sub(1)));
        Some(SubPx(start + offset))
    }

    fn resize_anchor(&self) -> Option<(ColId, u64)> {
        self.columns
            .preview
            .as_ref()
            .map_or_else(|| self.capture_horizontal_anchor(), |p| p.anchor)
    }

    pub(crate) fn preview_width(
        &mut self,
        col: ColId,
        width: u32,
        id: Option<u64>,
    ) -> Result<bool, GridError> {
        self.columns.preview_width(
            col,
            width,
            self.viewport.width_subpx,
            self.viewport.scroll_x,
            self.resize_anchor(),
            id,
        )
    }

    pub(crate) fn commit_resize(
        &mut self,
        col: ColId,
        width: u32,
        id: u64,
    ) -> Result<Option<LayoutMutation>, GridError> {
        let anchor = self.resize_anchor();
        let mutation =
            self.columns
                .commit_resize_drag(col, width, id, self.viewport.width_subpx)?;
        Ok(mutation.map(|m| self.restore_anchor(anchor, m)))
    }

    pub(crate) fn prepare_measurement(
        &self,
        edit: MeasuredWidthEdit,
    ) -> Result<Option<(Self, LayoutMutation)>, GridError> {
        if !edit.changes(&self.columns)? {
            return Ok(None);
        }
        let mut next = self.clone();
        let mutation =
            next.mutate_columns(|state, width| state.update_measurements(edit, width))?;
        Ok(Some((next, mutation)))
    }

    pub(crate) fn mutate_columns(
        &mut self,
        apply: impl FnOnce(&mut ColumnLayoutState, u32) -> Result<LayoutMutation, GridError>,
    ) -> Result<LayoutMutation, GridError> {
        let anchor = self.capture_horizontal_anchor();
        let mutation = apply(&mut self.columns, self.viewport.width_subpx)?;
        Ok(self.restore_anchor(anchor, mutation))
    }

    fn restore_anchor(
        &self,
        anchor: Option<(ColId, u64)>,
        mut mutation: LayoutMutation,
    ) -> LayoutMutation {
        if mutation.layout_changed
            && let Some(x) = anchor
                .and_then(|a| Self::restore_horizontal_anchor(self.columns.solved_columns(), a))
        {
            mutation.restored_scroll_x = Some(x);
        }
        mutation
    }

    fn update_direction(&mut self, direction: LayoutDirection, mutation: &mut LayoutMutation) {
        if direction != self.viewport.direction {
            self.viewport.direction = direction;
            if !mutation.order_changed {
                self.columns.col_order_epoch = self.columns.col_order_epoch.saturating_add(1);
                mutation.order_changed = true;
            }
        }
    }

    pub(crate) fn update_viewport(
        &mut self,
        viewport: Viewport,
    ) -> Result<LayoutMutation, GridError> {
        let old = self.viewport;
        let mut mutation = if old.width_subpx == viewport.width_subpx {
            let layout_changed = old.height_subpx != viewport.height_subpx
                || old.scale != viewport.scale
                || old.header_row_height_subpx != viewport.header_row_height_subpx
                || old.direction != viewport.direction;
            if layout_changed {
                self.columns.bump_layout_epoch();
            }
            LayoutMutation {
                layout_changed,
                ..LayoutMutation::default()
            }
        } else {
            self.mutate_columns(|layout, _| layout.on_viewport_width_changed(viewport.width_subpx))?
        };
        self.update_direction(viewport.direction, &mut mutation);
        if viewport.scroll_x != old.scroll_x {
            mutation.restored_scroll_x = Some(viewport.scroll_x);
        }
        self.viewport = viewport;
        Ok(mutation)
    }

    pub(crate) fn reveal_column_scroll_offset(
        &self,
        col_id: ColId,
        current_scroll_x: SubPx,
        viewport_width_subpx: u32,
    ) -> Option<SubPx> {
        let cols = self.columns.solved_columns();
        let index = cols.col_index_by_id(col_id)?;
        let window = cols.center_window(viewport_width_subpx);
        let max = cols.center_width.0.saturating_sub(window);
        let current = current_scroll_x.0.min(max);
        if cols.cols[index].effective_pin != PinZone::Center {
            return Some(SubPx(current));
        }
        let start = cols.edges[index] - cols.left_width.0;
        let end = cols.edges[index + 1] - cols.left_width.0;
        Some(SubPx(
            current.max(end.saturating_sub(window)).min(start).min(max),
        ))
    }

    pub(crate) fn project_logical_headers(
        &self,
        include_overscan: bool,
    ) -> Vec<Vec<LogicalHeaderCell>> {
        let mut rows = alloc::vec![Vec::new(); usize::from(self.columns.compiled_headers().depth)];
        self.logical_headers(include_overscan, |cell| {
            rows[usize::from(cell.depth)].push(cell);
        });
        rows
    }

    pub(crate) fn project_logical_headers_into(
        &self,
        include_overscan: bool,
        out: &mut Vec<LogicalHeaderCell>,
    ) {
        out.clear();
        self.logical_headers(include_overscan, |cell| out.push(cell));
    }

    fn logical_headers(&self, include_overscan: bool, emit: impl FnMut(LogicalHeaderCell)) {
        crate::geometry::logical_headers(
            self.columns.solved_columns(),
            self.columns.compiled_headers(),
            self.viewport,
            include_overscan,
            emit,
        );
    }

    pub(crate) fn projection_input<'a>(
        &'a self,
        token: crate::FrameToken,
        rows: &'a crate::RowAxis,
        prepared: Option<&'a PreparedView>,
        resize_handle_half_width_subpx: u32,
    ) -> ProjectionInput<'a> {
        let headers = self.columns.compiled_headers();
        ProjectionInput {
            token,
            rows,
            columns: self.columns.solved_columns(),
            headers: (headers.depth > 0).then_some(headers),
            viewport: self.viewport,
            vertical_layout: self.vertical,
            pinned_top_axis: None,
            pinned_bottom_axis: None,
            pinned_resident_ranks: &[],
            interaction_residents: &[],
            group_spans: prepared.and_then(PreparedView::group_spans),
            resize_handle_half_width_subpx,
        }
    }
}

/// Outcome of a committed column-layout mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayoutMutation {
    pub(crate) order_changed: bool,
    pub(crate) layout_changed: bool,
    pub(crate) restored_scroll_x: Option<SubPx>,
}

#[derive(Clone, Copy)]
pub(crate) enum MeasuredWidthEdit {
    Set(ColId, u32),
    Clear(ColId),
    ClearAll,
}
impl MeasuredWidthEdit {
    fn changes(self, state: &ColumnLayoutState) -> Result<bool, GridError> {
        let id = match self {
            Self::ClearAll => return Ok(state.measured_count() != 0),
            Self::Set(_, 0) => return Err(GridError::InvalidInput),
            Self::Set(id, _) | Self::Clear(id) => id,
        };
        let col = state
            .columns
            .iter()
            .find(|c| c.id == id)
            .ok_or(GridError::InvalidInput)?;
        let width = if let Self::Set(_, w) = self {
            Some(w)
        } else {
            None
        };
        Ok(matches!(col.width, crate::WidthPolicy::Auto { .. })
            && state.measured_width(id) != width)
    }
}

/// Single-authority column schema, width override, live preview, and header state machine.
#[derive(Clone, Debug)]
pub(crate) struct ColumnLayoutState {
    columns: Vec<ColumnDef>,
    header_groups: Vec<ColumnGroup>,
    manual_widths: BTreeMap<ColId, u32>,
    measured_widths: BTreeMap<ColId, u32>,
    preview: Option<ResizePreviewState>,
    source_min_resize_gesture_id: u64,
    col_min_resize_gesture_id: BTreeMap<ColId, u64>,
    pin_demotion_policy: PinDemotionPolicy,
    committed_solved: SolvedColumns,
    committed_headers: CompiledHeaders,
    layout_epoch: u64,
    col_order_epoch: u64,
}

impl ColumnLayoutState {
    pub(crate) fn new(
        columns: Vec<ColumnDef>,
        viewport_width_subpx: u32,
        min_center_subpx: u64,
    ) -> Result<Self, GridError> {
        let pin_demotion_policy = PinDemotionPolicy::PreserveCenter(min_center_subpx);
        let committed_solved = solve_column_widths_with_policy(
            &columns,
            u64::from(viewport_width_subpx),
            pin_demotion_policy,
            &[],
        )?;
        let committed_headers = compile_solved_headers(&columns, &committed_solved, &[])?;
        Ok(Self {
            columns,
            header_groups: Vec::new(),
            manual_widths: BTreeMap::new(),
            measured_widths: BTreeMap::new(),
            preview: None,
            source_min_resize_gesture_id: 0,
            col_min_resize_gesture_id: BTreeMap::new(),
            pin_demotion_policy,
            committed_solved,
            committed_headers,
            layout_epoch: 1,
            col_order_epoch: 1,
        })
    }

    pub(crate) const fn pin_demotion_policy(&self) -> PinDemotionPolicy {
        self.pin_demotion_policy
    }

    pub(crate) fn columns(&self) -> &[ColumnDef] {
        &self.columns
    }

    pub(crate) fn solved_columns(&self) -> &SolvedColumns {
        self.preview
            .as_ref()
            .map_or(&self.committed_solved, |p| &p.solved_columns)
    }

    pub(crate) fn compiled_headers(&self) -> &CompiledHeaders {
        self.preview
            .as_ref()
            .map_or(&self.committed_headers, |p| &p.compiled_headers)
    }

    /// Returns `true` when an active live resize preview temporarily diverges from the
    /// committed display column order (for example via temporary pin demotion).
    pub(crate) fn preview_order_diverged(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| p.order_diverged)
    }

    pub(crate) fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.manual_widths.get(&col_id).copied()
    }

    pub(crate) fn committed_width(&self, col_id: ColId) -> Option<u32> {
        self.committed_solved
            .col_index_by_id(col_id)
            .map(|idx| self.committed_solved.cols[idx].width_subpx)
    }

    fn min_valid_gesture_id(&self, col_id: ColId) -> u64 {
        self.source_min_resize_gesture_id.max(
            self.col_min_resize_gesture_id
                .get(&col_id)
                .copied()
                .unwrap_or(0),
        )
    }

    fn advance_col_watermark(&mut self, col_id: ColId, min_id: u64) {
        let entry = self.col_min_resize_gesture_id.entry(col_id).or_insert(0);
        *entry = (*entry).max(min_id);
    }

    pub(crate) const fn layout_epoch(&self) -> u64 {
        self.layout_epoch
    }

    pub(crate) const fn col_order_epoch(&self) -> u64 {
        self.col_order_epoch
    }

    pub(crate) fn bump_layout_epoch(&mut self) {
        self.layout_epoch = self.layout_epoch.saturating_add(1);
    }

    pub(crate) fn bump_col_order_epoch(&mut self) {
        self.bump_layout_epoch();
        self.col_order_epoch = self.col_order_epoch.saturating_add(1);
    }

    fn effective_overrides(
        columns: &[ColumnDef],
        manual_widths: &BTreeMap<ColId, u32>,
        measured: &BTreeMap<ColId, u32>,
        preview: Option<(ColId, u32)>,
    ) -> Vec<(ColId, u32)> {
        let mut merged = manual_widths.clone();
        if !measured.is_empty() {
            for col in columns {
                if matches!(col.width, crate::WidthPolicy::Auto { .. })
                    && let Some(&width) = measured.get(&col.id)
                {
                    merged.entry(col.id).or_insert(width);
                }
            }
        }
        if let Some((col_id, width)) = preview {
            merged.insert(col_id, width);
        }
        merged.into_iter().collect()
    }

    fn solve_candidate(
        columns: &[ColumnDef],
        header_groups: &[ColumnGroup],
        viewport_width_subpx: u32,
        pin_demotion_policy: PinDemotionPolicy,
        overrides: &[(ColId, u32)],
    ) -> Result<(SolvedColumns, CompiledHeaders), GridError> {
        let solved = solve_column_widths_with_policy(
            columns,
            u64::from(viewport_width_subpx),
            pin_demotion_policy,
            overrides,
        )?;
        let compiled = compile_solved_headers(columns, &solved, header_groups)?;
        Ok((solved, compiled))
    }

    fn apply_committed(
        &mut self,
        committed_solved: SolvedColumns,
        committed_headers: CompiledHeaders,
        restore_preview_scroll: bool,
    ) -> LayoutMutation {
        let order_changed = display_order_changed(&self.committed_solved, &committed_solved);
        let restored_scroll_x = self
            .preview
            .take()
            .and_then(|p| restore_preview_scroll.then_some(p.saved_scroll_x));
        self.committed_solved = committed_solved;
        self.committed_headers = committed_headers;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        if order_changed {
            self.col_order_epoch = self.col_order_epoch.saturating_add(1);
        }
        LayoutMutation {
            order_changed,
            layout_changed: true,
            restored_scroll_x,
        }
    }

    pub(crate) fn set_header_groups(
        &mut self,
        groups: Vec<ColumnGroup>,
    ) -> Result<LayoutMutation, GridError> {
        let committed_headers =
            compile_solved_headers(&self.columns, &self.committed_solved, &groups)?;
        let restored_scroll_x = self.preview.take().map(|p| p.saved_scroll_x);
        self.committed_headers = committed_headers;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        Ok(LayoutMutation {
            restored_scroll_x,
            layout_changed: true,
            ..LayoutMutation::default()
        })
    }

    pub(crate) fn set_columns(
        &mut self,
        columns: Vec<ColumnDef>,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let valid_ids: BTreeSet<ColId> = columns.iter().map(|c| c.id).collect();
        let pruned_groups = prune_header_groups(&self.header_groups, &valid_ids);
        let (solved, compiled) = Self::solve_candidate(
            &columns,
            &pruned_groups,
            viewport_width_subpx,
            self.pin_demotion_policy,
            &Self::effective_overrides(&columns, &BTreeMap::new(), &self.measured_widths, None),
        )?;
        let fields_changed = self.committed_solved.cols.len() != solved.cols.len()
            || self
                .committed_solved
                .cols
                .iter()
                .zip(solved.cols.iter())
                .any(|(a, b)| a.field != b.field);
        let auto: BTreeSet<_> = columns
            .iter()
            .filter(|c| matches!(c.width, crate::WidthPolicy::Auto { .. }))
            .map(|c| c.id)
            .collect();
        self.measured_widths.retain(|id, _| auto.contains(id));
        self.columns = columns;
        self.header_groups = pruned_groups;
        self.manual_widths.clear();
        self.col_min_resize_gesture_id.clear();
        let mut mutation = self.apply_committed(solved, compiled, true);
        if fields_changed && !mutation.order_changed {
            self.col_order_epoch = self.col_order_epoch.saturating_add(1);
            mutation.order_changed = true;
        }
        Ok(mutation)
    }

    pub(crate) fn set_pin_demotion_policy(
        &mut self,
        policy: PinDemotionPolicy,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let overrides = Self::effective_overrides(
            &self.columns,
            &self.manual_widths,
            &self.measured_widths,
            None,
        );
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            policy,
            &overrides,
        )?;
        self.pin_demotion_policy = policy;
        Ok(self.apply_committed(solved, compiled, true))
    }

    pub(crate) fn on_viewport_width_changed(
        &mut self,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let overrides = Self::effective_overrides(
            &self.columns,
            &self.manual_widths,
            &self.measured_widths,
            None,
        );
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.pin_demotion_policy,
            &overrides,
        )?;
        Ok(self.apply_committed(solved, compiled, true))
    }

    /// Applies a live resize preview without mutating committed layout, `layout_epoch`,
    /// `col_order_epoch`, or `manual_widths`.
    pub(crate) fn preview_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
        current_scroll_x: SubPx,
        anchor: Option<(ColId, u64)>,
        gesture_id: Option<u64>,
    ) -> Result<bool, GridError> {
        if gesture_id.is_some_and(|id| id != 0 && id < self.min_valid_gesture_id(col_id)) {
            return Ok(false);
        }
        let (solved, compiled) =
            self.solve_width_candidate(col_id, width_subpx, viewport_width_subpx)?;
        let saved_scroll_x = self
            .preview
            .as_ref()
            .map_or(current_scroll_x, |existing| existing.saved_scroll_x);
        let order_diverged = display_order_changed(&self.committed_solved, &solved);
        if let Some(id) = gesture_id.filter(|&id| id != 0) {
            self.advance_col_watermark(col_id, id);
        }
        self.preview = Some(ResizePreviewState {
            gesture_id: gesture_id.filter(|&id| id != 0),
            col_id,
            width_subpx,
            saved_scroll_x,
            anchor,
            solved_columns: solved,
            compiled_headers: compiled,
            order_diverged,
        });
        Ok(true)
    }

    fn solve_width_candidate(
        &self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
    ) -> Result<(SolvedColumns, CompiledHeaders), GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        self.solve_overrides(
            &self.manual_widths,
            &self.measured_widths,
            viewport_width_subpx,
            Some((col_id, width_subpx)),
        )
    }

    /// Cancels any active resize preview in `O(1)`, losslessly restoring committed layout
    /// and returning the saved pre-drag `scroll_x`.
    pub(crate) fn cancel_preview(&mut self) -> Option<SubPx> {
        self.preview.take().map(|p| p.saved_scroll_x)
    }

    /// Cancels an active resize preview targeting `col_id` when `gesture_id` matches or
    /// supersedes it on that column, advancing the column's monotonic anti-ABA watermark.
    ///
    /// Returns `(accepted, restored_scroll_x)` where `accepted` is `false` only if `gesture_id`
    /// was already superseded by a newer source switch or same-column gesture.
    pub(crate) fn cancel_preview_for(
        &mut self,
        col_id: ColId,
        gesture_id: Option<u64>,
    ) -> (bool, Option<SubPx>) {
        if let Some(id) = gesture_id.filter(|&id| id != 0) {
            if id < self.min_valid_gesture_id(col_id) {
                return (false, None);
            }
            self.advance_col_watermark(col_id, id.saturating_add(1));
        }
        let matches = self.preview.as_ref().is_some_and(|p| {
            p.col_id == col_id
                && match gesture_id {
                    None => true,
                    Some(0) => p.gesture_id.is_none(),
                    Some(id) => p.gesture_id.is_some_and(|pid| pid <= id),
                }
        });
        (true, if matches { self.cancel_preview() } else { None })
    }

    /// Synchronously discards any active preview on source switch and invalidates all prior
    /// resize gesture IDs so delayed `ColumnResize*` effects from an old source cannot affect
    /// a newly started drag on the same `ColId` (anti-ABA).
    pub(crate) fn discard_preview_on_source_switch(&mut self, next_valid_gesture_id: u64) -> bool {
        self.col_min_resize_gesture_id.clear();
        self.invalidate_resize_gestures(next_valid_gesture_id)
            .is_some()
    }

    pub(crate) fn invalidate_resize_gestures(
        &mut self,
        next_valid_gesture_id: u64,
    ) -> Option<SubPx> {
        self.source_min_resize_gesture_id =
            self.source_min_resize_gesture_id.max(next_valid_gesture_id);
        self.cancel_preview()
    }

    /// Commits an interactive drag resize, rejecting stale cross-source or same-column gesture IDs,
    /// preserving responsive `Flex`/`Auto` policies on zero-change clamps, and preserving an
    /// active preview on any unrelated column.
    pub(crate) fn commit_resize_drag(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        gesture_id: u64,
        viewport_width_subpx: u32,
    ) -> Result<Option<LayoutMutation>, GridError> {
        if gesture_id != 0 && gesture_id < self.min_valid_gesture_id(col_id) {
            return Ok(None);
        }
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        let Some(col_def) = self.columns.iter().find(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        let clamped = width_subpx.clamp(col_def.min_subpx, col_def.max_subpx);
        let committed_width = self.committed_width(col_id);
        if !self.manual_widths.contains_key(&col_id) && committed_width == Some(clamped) {
            if gesture_id != 0 {
                self.advance_col_watermark(col_id, gesture_id.saturating_add(1));
            }
            let same_col_preview = self.preview.as_ref().is_some_and(|p| p.col_id == col_id);
            let restored_scroll_x = if same_col_preview {
                self.cancel_preview()
            } else {
                None
            };
            return Ok(Some(LayoutMutation {
                order_changed: false,
                layout_changed: restored_scroll_x.is_some(),
                restored_scroll_x,
            }));
        }
        let mutation =
            self.commit_width_impl(col_id, clamped, viewport_width_subpx, Some(gesture_id))?;
        if gesture_id != 0 {
            self.advance_col_watermark(col_id, gesture_id.saturating_add(1));
        }
        Ok(Some(mutation))
    }

    /// Commits a manual width override transactionally and clears any live preview.
    ///
    /// If committing an unrelated column implicitly cancels another column's live preview,
    /// returns the preview's `saved_scroll_x` so horizontal scroll position is preserved.
    pub(crate) fn commit_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        self.commit_width_impl(col_id, width_subpx, viewport_width_subpx, None)
    }

    fn commit_width_impl(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
        gesture_id: Option<u64>,
    ) -> Result<LayoutMutation, GridError> {
        let (committed_solved, committed_headers) =
            self.solve_width_candidate(col_id, width_subpx, viewport_width_subpx)?;
        if gesture_id.is_some() && display_order_changed(&self.committed_solved, &committed_solved)
        {
            let (_, restored_scroll_x) = self.cancel_preview_for(col_id, gesture_id);
            self.bump_col_order_epoch();
            return Ok(LayoutMutation {
                order_changed: true,
                layout_changed: true,
                restored_scroll_x,
            });
        }
        let mut next_manual = self.manual_widths.clone();
        next_manual.insert(col_id, width_subpx);
        let restore = self.preview.as_ref().is_some_and(|p| p.col_id != col_id);
        let keep_preview = gesture_id.is_some() && restore;
        let preview = self.solve_preview(
            &next_manual,
            &self.measured_widths,
            viewport_width_subpx,
            keep_preview,
        )?;
        let mutation = self.publish_widths((committed_solved, committed_headers), preview, restore);
        self.manual_widths = next_manual;
        Ok(mutation)
    }

    pub(crate) fn clear_width(
        &mut self,
        col_id: ColId,
        viewport: u32,
    ) -> Result<LayoutMutation, GridError> {
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let mut manual = self.manual_widths.clone();
        manual.remove(&col_id);
        let keep = self.preview.as_ref().is_some_and(|p| p.col_id != col_id);
        let solved = self.solve_overrides(&manual, &self.measured_widths, viewport, None)?;
        let preview = self.solve_preview(&manual, &self.measured_widths, viewport, keep)?;
        let mutation = self.publish_widths(solved, preview, true);
        self.manual_widths = manual;
        Ok(mutation)
    }

    fn solve_overrides(
        &self,
        manual: &BTreeMap<ColId, u32>,
        measured: &BTreeMap<ColId, u32>,
        viewport: u32,
        preview: Option<(ColId, u32)>,
    ) -> Result<(SolvedColumns, CompiledHeaders), GridError> {
        let overrides = Self::effective_overrides(&self.columns, manual, measured, preview);
        Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport,
            self.pin_demotion_policy,
            &overrides,
        )
    }

    // Solve both layers before publishing either. A measurement can arrive mid-drag.
    fn solve_preview(
        &self,
        manual: &BTreeMap<ColId, u32>,
        measured: &BTreeMap<ColId, u32>,
        viewport: u32,
        keep: bool,
    ) -> Result<Option<ResizePreviewState>, GridError> {
        let Some(p) = self.preview.as_ref().filter(|_| keep) else {
            return Ok(None);
        };
        let (solved_columns, compiled_headers) =
            self.solve_overrides(manual, measured, viewport, Some((p.col_id, p.width_subpx)))?;
        Ok(Some(ResizePreviewState {
            solved_columns,
            compiled_headers,
            ..*p
        }))
    }
    fn publish_widths(
        &mut self,
        committed: (SolvedColumns, CompiledHeaders),
        mut preview: Option<ResizePreviewState>,
        restore: bool,
    ) -> LayoutMutation {
        if let Some(p) = &mut preview {
            p.order_diverged = display_order_changed(&committed.0, &p.solved_columns);
        }
        let mutation = self.apply_committed(committed.0, committed.1, restore && preview.is_none());
        self.preview = preview;
        mutation
    }

    pub(crate) fn measured_width(&self, id: ColId) -> Option<u32> {
        self.measured_widths.get(&id).copied()
    }
    pub(crate) fn measured_count(&self) -> usize {
        self.measured_widths.len()
    }

    // This method only runs on a private candidate. A failed solve drops it wholesale.
    fn update_measurements(
        &mut self,
        edit: MeasuredWidthEdit,
        viewport: u32,
    ) -> Result<LayoutMutation, GridError> {
        match edit {
            MeasuredWidthEdit::Set(id, w) => {
                self.measured_widths.insert(id, w);
            }
            MeasuredWidthEdit::Clear(id) => {
                self.measured_widths.remove(&id);
            }
            MeasuredWidthEdit::ClearAll => self.measured_widths.clear(),
        }
        let solved =
            self.solve_overrides(&self.manual_widths, &self.measured_widths, viewport, None)?;
        if solved.0 == self.committed_solved {
            return Ok(LayoutMutation::default());
        }
        let mut preview =
            self.solve_preview(&self.manual_widths, &self.measured_widths, viewport, true)?;
        if let Some(p) = &mut preview {
            // Cancellation must reveal the new measured baseline at the pre-drag anchor.
            if let Some(x) = p
                .anchor
                .and_then(|a| ViewportLayoutKernel::restore_horizontal_anchor(&solved.0, a))
            {
                p.saved_scroll_x = x;
            }
            if p.solved_columns == *self.solved_columns()
                && !display_order_changed(&self.committed_solved, &solved.0)
            {
                // Updating a shadowed baseline must not invalidate the live gesture token.
                (self.committed_solved, self.committed_headers) = solved;
                self.preview = preview;
                return Ok(LayoutMutation::default());
            }
        }
        Ok(self.publish_widths(solved, preview, false))
    }

    pub(crate) fn set_visible(
        &mut self,
        edit: Option<&crate::EditSession>,
        col_id: ColId,
        visible: bool,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let Some(pos) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if self.columns[pos].visible == visible {
            return Ok(LayoutMutation::default());
        }
        let mut candidate = self.columns.clone();
        candidate[pos].visible = visible;
        ensure_columns_edit_compatible(&candidate, edit)?;
        let overrides = Self::effective_overrides(
            &self.columns,
            &self.manual_widths,
            &self.measured_widths,
            None,
        );
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.pin_demotion_policy,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled, true))
    }

    pub(crate) fn set_pin(
        &mut self,
        col_id: ColId,
        pin: PinZone,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let Some(pos) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if self.columns[pos].pin == pin {
            return Ok(LayoutMutation::default());
        }
        let mut candidate = self.columns.clone();
        candidate[pos].pin = pin;
        let overrides = Self::effective_overrides(
            &self.columns,
            &self.manual_widths,
            &self.measured_widths,
            None,
        );
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.pin_demotion_policy,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled, true))
    }

    pub(crate) fn move_column_relative(
        &mut self,
        source: ColId,
        target: ColId,
        before_visual: bool,
        direction: LayoutDirection,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let solved = &self.committed_solved;
        let pin = |id| {
            solved
                .col_index_by_id(id)
                .map(|i| solved.cols[i].effective_pin)
        };
        let zone = pin(source).ok_or(GridError::InvalidInput)?;
        if pin(target) != Some(zone) {
            return Err(GridError::InvalidInput);
        }
        if source == target {
            return Ok(LayoutMutation::default());
        }
        let schema_index = |id| {
            self.columns
                .iter()
                .position(|col| col.id == id)
                .ok_or(GridError::InvalidInput)
        };
        let old_index = schema_index(source)?;
        let target_index = schema_index(target)?;
        let before = before_visual ^ (direction == LayoutDirection::Rtl && zone == PinZone::Center);
        let target_after_removal = target_index - usize::from(old_index < target_index);
        self.reorder(
            source,
            target_after_removal + usize::from(!before),
            viewport_width_subpx,
        )
    }

    pub(crate) fn reorder(
        &mut self,
        col_id: ColId,
        new_index: usize,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let Some(old_index) = self.columns.iter().position(|c| c.id == col_id) else {
            return Err(GridError::InvalidInput);
        };
        if new_index >= self.columns.len() {
            return Err(GridError::InvalidInput);
        }
        if old_index == new_index {
            return Ok(LayoutMutation::default());
        }
        let mut candidate = self.columns.clone();
        let col = candidate.remove(old_index);
        candidate.insert(new_index, col);
        let overrides = Self::effective_overrides(
            &self.columns,
            &self.manual_widths,
            &self.measured_widths,
            None,
        );
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.pin_demotion_policy,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled, true))
    }
}

fn compile_solved_headers(
    schema_cols: &[ColumnDef],
    solved: &SolvedColumns,
    groups: &[ColumnGroup],
) -> Result<CompiledHeaders, GridError> {
    let all_ids: Vec<ColId> = schema_cols.iter().map(|c| c.id).collect();
    let leaves: Vec<(ColId, PinZone)> = solved
        .cols
        .iter()
        .map(|c| (c.col_id, c.effective_pin))
        .collect();
    Ok(compile_headers_for_schema(&all_ids, &leaves, groups)?)
}

fn display_order_changed(old: &SolvedColumns, new: &SolvedColumns) -> bool {
    old.cols.len() != new.cols.len()
        || old
            .cols
            .iter()
            .zip(new.cols.iter())
            .any(|(a, b)| a.col_id != b.col_id || a.effective_pin != b.effective_pin)
}

/// Check the candidate schema before solving or publishing any layout changes.
pub(crate) fn ensure_columns_edit_compatible(
    columns: &[ColumnDef],
    edit: Option<&crate::EditSession>,
) -> Result<(), GridError> {
    if let Some(edit) = edit
        && !columns.iter().any(|col| {
            col.id == edit.origin.col
                && col.visible
                && col.flags.contains(crate::ColumnFlags::EDITABLE)
                && col.field == edit.target.field
        })
    {
        return Err(GridError::ActiveEditConflict);
    }
    Ok(())
}

/// Allocate a nonzero filter identity distinct from the active external ID.
pub(crate) fn allocate_filter_id(
    last: &mut u64,
    current: Option<crate::FilterId>,
) -> crate::FilterId {
    loop {
        *last = last.wrapping_add(1).max(1);
        let candidate = crate::FilterId(*last);
        if Some(candidate) != current {
            return candidate;
        }
    }
}
