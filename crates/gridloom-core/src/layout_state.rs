//! Transactional column layout & live drag-resize preview state machine.
//!
//! Shared by both [`TableView`](crate::table_view::TableView) and
//! [`GridEngine`](crate::engine::GridEngine) so width solving, pin demotion,
//! header compilation, and preview isolation have one single source of truth.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

#[cfg(not(target_has_atomic = "64"))]
use core::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;

use crate::column::{
    ColumnDef, ColumnFlags, ColumnGroup, CompiledHeaders, SolvedColumns,
    compile_headers_for_schema, solve_column_widths,
};
use crate::error::{GridError, OverflowError, PlanError};
use crate::geometry::{HitTarget, RowIdentityMode};
use crate::id::ColId;
use crate::pipeline::PreparedView;
use crate::plan::{QuerySpec, SortKeySpec};
use crate::units::{PinZone, SortDirection, SubPx};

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
    hit: &HitTarget,
) -> Result<(), PlanError> {
    let HitTarget::BodyCell {
        identity_mode,
        rank,
        key,
        ..
    } = *hit
    else {
        return Ok(());
    };
    let Some(view) = prepared else {
        return Err(PlanError::StaleFrameToken);
    };
    let expected_mode = if view.is_identity_flat() {
        RowIdentityMode::IdentityFlat
    } else {
        RowIdentityMode::Materialized
    };
    if identity_mode != expected_mode {
        return Err(PlanError::StaleFrameToken);
    }
    if expected_mode == RowIdentityMode::Materialized
        && view.materialized_display_key_at(rank) != key
    {
        return Err(PlanError::StaleFrameToken);
    }
    Ok(())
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
            ..SortKeySpec::default()
        });
    }
    true
}

/// Active live column-resize preview isolated from committed `manual_widths` and epochs.
#[derive(Clone, Debug)]
struct ResizePreviewState {
    col_id: ColId,
    width_subpx: u32,
    baseline_order: Vec<ColId>,
    saved_scroll_x: SubPx,
}

/// Outcome of a committed column-layout mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayoutMutation {
    pub(crate) order_changed: bool,
    pub(crate) layout_changed: bool,
}

/// Single-authority column schema, width override, live preview, and header state machine.
#[derive(Debug)]
pub(crate) struct ColumnLayoutState {
    columns: Vec<ColumnDef>,
    header_groups: Vec<ColumnGroup>,
    manual_widths: BTreeMap<ColId, u32>,
    preview: Option<ResizePreviewState>,
    min_center_subpx: u64,
    solved_columns: SolvedColumns,
    compiled_headers: CompiledHeaders,
    layout_epoch: u64,
    col_order_epoch: u64,
}

impl ColumnLayoutState {
    pub(crate) fn new(
        columns: Vec<ColumnDef>,
        viewport_width_subpx: u32,
        min_center_subpx: u64,
    ) -> Result<Self, GridError> {
        let solved_columns = solve_column_widths(
            &columns,
            u64::from(viewport_width_subpx),
            min_center_subpx,
            &[],
        )?;
        let compiled_headers = compile_solved_headers(&columns, &solved_columns, &[])?;
        Ok(Self {
            columns,
            header_groups: Vec::new(),
            manual_widths: BTreeMap::new(),
            preview: None,
            min_center_subpx,
            solved_columns,
            compiled_headers,
            layout_epoch: 1,
            col_order_epoch: 1,
        })
    }

    pub(crate) fn columns(&self) -> &[ColumnDef] {
        &self.columns
    }

    pub(crate) fn solved_columns(&self) -> &SolvedColumns {
        &self.solved_columns
    }

    pub(crate) fn compiled_headers(&self) -> &CompiledHeaders {
        &self.compiled_headers
    }

    pub(crate) fn manual_width(&self, col_id: ColId) -> Option<u32> {
        self.manual_widths.get(&col_id).copied()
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

    /// Computes horizontal bounds of the center scroll pane for `viewport_width_subpx`.
    pub(crate) fn center_pane_bounds_subpx(&self, viewport_width_subpx: u32) -> (i64, i64) {
        let width = u64::from(viewport_width_subpx);
        let left_clip = self.solved_columns.left_width.0.min(width);
        let right_clip = width
            .saturating_sub(self.solved_columns.right_width.0)
            .max(left_clip);
        (left_clip as i64, right_clip as i64)
    }

    fn effective_overrides(
        manual_widths: &BTreeMap<ColId, u32>,
        preview: Option<(ColId, u32)>,
    ) -> Vec<(ColId, u32)> {
        let mut merged = manual_widths.clone();
        if let Some((col_id, width)) = preview {
            merged.insert(col_id, width);
        }
        merged.into_iter().collect()
    }

    fn current_preview_pair(&self) -> Option<(ColId, u32)> {
        self.preview.as_ref().map(|p| (p.col_id, p.width_subpx))
    }

    fn solve_candidate(
        columns: &[ColumnDef],
        header_groups: &[ColumnGroup],
        viewport_width_subpx: u32,
        min_center_subpx: u64,
        overrides: &[(ColId, u32)],
    ) -> Result<(SolvedColumns, CompiledHeaders), GridError> {
        let solved = solve_column_widths(
            columns,
            u64::from(viewport_width_subpx),
            min_center_subpx,
            overrides,
        )?;
        let compiled = compile_solved_headers(columns, &solved, header_groups)?;
        Ok((solved, compiled))
    }

    fn apply_committed(
        &mut self,
        solved: SolvedColumns,
        compiled: CompiledHeaders,
    ) -> LayoutMutation {
        let order_changed = match self.preview.take() {
            Some(prev) => display_order_differs_from_ids(&prev.baseline_order, &solved),
            None => display_order_changed(&self.solved_columns, &solved),
        };
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        if order_changed {
            self.col_order_epoch = self.col_order_epoch.saturating_add(1);
        }
        LayoutMutation {
            order_changed,
            layout_changed: true,
        }
    }

    pub(crate) fn set_header_groups(&mut self, groups: Vec<ColumnGroup>) -> Result<(), GridError> {
        let compiled = compile_solved_headers(&self.columns, &self.solved_columns, &groups)?;
        self.compiled_headers = compiled;
        self.header_groups = groups;
        self.layout_epoch = self.layout_epoch.saturating_add(1);
        Ok(())
    }

    pub(crate) fn set_min_center_subpx(
        &mut self,
        min_center_subpx: u64,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let overrides = Self::effective_overrides(&self.manual_widths, self.current_preview_pair());
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            min_center_subpx,
            &overrides,
        )?;
        self.min_center_subpx = min_center_subpx;
        Ok(self.apply_committed(solved, compiled))
    }

    pub(crate) fn on_viewport_width_changed(
        &mut self,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        let overrides = Self::effective_overrides(&self.manual_widths, self.current_preview_pair());
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        Ok(self.apply_committed(solved, compiled))
    }

    /// Applies a live resize preview without bumping `layout_epoch`, `col_order_epoch`, or `manual_widths`.
    pub(crate) fn preview_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
        current_scroll_x: SubPx,
    ) -> Result<(), GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let overrides = Self::effective_overrides(&self.manual_widths, Some((col_id, width_subpx)));
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        let (baseline_order, saved_scroll_x) = match &self.preview {
            Some(existing) => (existing.baseline_order.clone(), existing.saved_scroll_x),
            None => (display_order_ids(&self.solved_columns), current_scroll_x),
        };
        self.preview = Some(ResizePreviewState {
            col_id,
            width_subpx,
            baseline_order,
            saved_scroll_x,
        });
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        Ok(())
    }

    /// Cancels any active resize preview, restoring pre-drag layout and returning saved `scroll_x`.
    pub(crate) fn cancel_preview(
        &mut self,
        viewport_width_subpx: u32,
    ) -> Result<Option<SubPx>, GridError> {
        let Some(active) = self.preview.as_ref() else {
            return Ok(None);
        };
        let saved_scroll_x = active.saved_scroll_x;
        let overrides = Self::effective_overrides(&self.manual_widths, None);
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.preview = None;
        self.solved_columns = solved;
        self.compiled_headers = compiled;
        Ok(Some(saved_scroll_x))
    }

    /// Cancels an active resize preview only when it targets `col_id`.
    pub(crate) fn cancel_preview_for(
        &mut self,
        col_id: ColId,
        viewport_width_subpx: u32,
    ) -> Result<Option<SubPx>, GridError> {
        if self.preview.as_ref().is_some_and(|p| p.col_id == col_id) {
            self.cancel_preview(viewport_width_subpx)
        } else {
            Ok(None)
        }
    }

    /// Commits a manual width override transactionally and clears any live preview.
    pub(crate) fn commit_width(
        &mut self,
        col_id: ColId,
        width_subpx: u32,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        if width_subpx == 0 {
            return Err(OverflowError::RowHeightZero.into());
        }
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let mut next_manual = self.manual_widths.clone();
        next_manual.insert(col_id, width_subpx);
        let overrides = Self::effective_overrides(&next_manual, None);
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.manual_widths = next_manual;
        Ok(self.apply_committed(solved, compiled))
    }

    /// Clears a manual width override for `col_id` transactionally without disturbing unrelated previews.
    pub(crate) fn clear_width(
        &mut self,
        col_id: ColId,
        viewport_width_subpx: u32,
    ) -> Result<LayoutMutation, GridError> {
        if !self.columns.iter().any(|c| c.id == col_id) {
            return Err(GridError::InvalidInput);
        }
        let mut next_manual = self.manual_widths.clone();
        next_manual.remove(&col_id);
        let keep_preview = self
            .preview
            .as_ref()
            .filter(|p| p.col_id != col_id)
            .map(|p| (p.col_id, p.width_subpx));
        let overrides = Self::effective_overrides(&next_manual, keep_preview);
        let (solved, compiled) = Self::solve_candidate(
            &self.columns,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.manual_widths = next_manual;
        if keep_preview.is_some() {
            // Preserve the unrelated active preview while applying the manual-width removal.
            let order_changed = display_order_changed(&self.solved_columns, &solved);
            self.solved_columns = solved;
            self.compiled_headers = compiled;
            self.layout_epoch = self.layout_epoch.saturating_add(1);
            if order_changed {
                self.col_order_epoch = self.col_order_epoch.saturating_add(1);
            }
            Ok(LayoutMutation {
                order_changed,
                layout_changed: true,
            })
        } else {
            Ok(self.apply_committed(solved, compiled))
        }
    }

    pub(crate) fn set_visible(
        &mut self,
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
        let overrides = Self::effective_overrides(&self.manual_widths, self.current_preview_pair());
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled))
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
        let overrides = Self::effective_overrides(&self.manual_widths, self.current_preview_pair());
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled))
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
        let overrides = Self::effective_overrides(&self.manual_widths, self.current_preview_pair());
        let (solved, compiled) = Self::solve_candidate(
            &candidate,
            &self.header_groups,
            viewport_width_subpx,
            self.min_center_subpx,
            &overrides,
        )?;
        self.columns = candidate;
        Ok(self.apply_committed(solved, compiled))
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

fn display_order_ids(solved: &SolvedColumns) -> Vec<ColId> {
    solved.cols.iter().map(|c| c.col_id).collect()
}

fn display_order_differs_from_ids(old: &[ColId], new: &SolvedColumns) -> bool {
    old.len() != new.cols.len() || old.iter().zip(new.cols.iter()).any(|(&a, b)| a != b.col_id)
}

fn display_order_changed(old: &SolvedColumns, new: &SolvedColumns) -> bool {
    old.cols.len() != new.cols.len()
        || old
            .cols
            .iter()
            .zip(new.cols.iter())
            .any(|(a, b)| a.col_id != b.col_id)
}
