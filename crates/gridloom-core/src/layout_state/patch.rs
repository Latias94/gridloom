use super::{
    ColumnLayoutState, LayoutMutation, ViewportLayoutKernel, ensure_columns_edit_compatible,
};
use crate::{
    ColId, ColumnDef, CompiledHeaders, EditSession, GridError, LayoutDirection, PinDemotionPolicy,
    PinZone, SolvedColumns,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

/// Changes to one existing column. Omitted fields retain their committed values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnLayoutItemPatch {
    pub col_id: ColId,
    pub visible: Option<bool>,
    pub pin: Option<PinZone>,
    /// `None` keeps the override, `Some(None)` clears it and `Some(Some(w))` sets it.
    pub manual_width_subpx: Option<Option<u32>>,
}

/// One atomic layout change. Each list must contain unique, known column IDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnLayoutPatch {
    /// Move these columns to the front, preserving the relative order of all others.
    pub order: Option<Vec<ColId>>,
    pub items: Vec<ColumnLayoutItemPatch>,
    pub direction: Option<LayoutDirection>,
    pub pin_demotion_policy: Option<PinDemotionPolicy>,
}

pub(crate) struct Candidate {
    pub(crate) columns: Vec<ColumnDef>,
    pub(crate) solved: SolvedColumns,
    headers: CompiledHeaders,
    widths: BTreeMap<ColId, u32>,
    policy: PinDemotionPolicy,
    direction: LayoutDirection,
}

impl ViewportLayoutKernel {
    pub(crate) fn prepare_patch(
        &self,
        patch: &ColumnLayoutPatch,
        edit: Option<&EditSession>,
    ) -> Result<Option<Candidate>, GridError> {
        let state = &self.columns;
        let indices: BTreeMap<_, _> = state
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id, i))
            .collect();
        let mut seen = BTreeSet::new();
        let mut columns = state.columns.clone();
        let mut widths = state.manual_widths.clone();
        for item in &patch.items {
            let id = item.col_id;
            let &index = indices.get(&id).ok_or(GridError::InvalidInput)?;
            if !seen.insert(id) || item.manual_width_subpx == Some(Some(0)) {
                return Err(GridError::InvalidInput);
            }
            let col = &mut columns[index];
            col.visible = item.visible.unwrap_or(col.visible);
            col.pin = item.pin.unwrap_or(col.pin);
            match item.manual_width_subpx {
                Some(Some(width)) => {
                    widths.insert(id, width);
                }
                Some(None) => {
                    widths.remove(&id);
                }
                None => {}
            }
        }
        if let Some(order) = &patch.order {
            seen.clear();
            let mut ordered = Vec::with_capacity(columns.len());
            for &id in order {
                let &index = indices.get(&id).ok_or(GridError::InvalidInput)?;
                if !seen.insert(id) {
                    return Err(GridError::InvalidInput);
                }
                ordered.push(columns[index].clone());
            }
            ordered.extend(columns.into_iter().filter(|c| !seen.contains(&c.id)));
            columns = ordered;
        }
        ensure_columns_edit_compatible(&columns, edit)?;
        let direction = patch.direction.unwrap_or(self.viewport.direction);
        let policy = patch
            .pin_demotion_policy
            .unwrap_or(state.pin_demotion_policy);
        if columns == state.columns
            && widths == state.manual_widths
            && policy == state.pin_demotion_policy
            && direction == self.viewport.direction
        {
            return Ok(None);
        }
        let (solved, headers) = ColumnLayoutState::solve_candidate(
            &columns,
            &state.header_groups,
            self.viewport.width_subpx,
            policy,
            &ColumnLayoutState::effective_overrides(
                &columns,
                &widths,
                &state.measured_widths,
                None,
            ),
        )?;
        Ok(Some(Candidate {
            columns,
            solved,
            headers,
            widths,
            policy,
            direction,
        }))
    }

    pub(crate) fn commit_patch(&mut self, next: Candidate) -> LayoutMutation {
        let anchor = self.capture_horizontal_anchor();
        let state = &mut self.columns;
        state.columns = next.columns;
        state.manual_widths = next.widths;
        state.pin_demotion_policy = next.policy;
        if let Some((id, gesture)) = state
            .preview
            .as_ref()
            .and_then(|p| p.gesture_id.map(|g| (p.col_id, g)))
        {
            state.advance_col_watermark(id, gesture.saturating_add(1));
        }
        let mut mutation = state.apply_committed(next.solved, next.headers, true);
        self.update_direction(next.direction, &mut mutation);
        self.restore_anchor(anchor, mutation)
    }
}
