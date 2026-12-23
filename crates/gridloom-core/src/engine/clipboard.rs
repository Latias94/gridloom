use alloc::boxed::Box;
use alloc::vec::Vec;

use super::GridEngine;
use crate::clipboard::{
    ClipboardSink, PasteView, SyntheticRowPastePolicy, TsvDialect, encode_csv_row, encode_tsv_row,
    export_view_range, plan_view_paste_patches,
};
use crate::edit::{CellPatch, DuplicateTargetPolicy};
use crate::error::{GridError, PlanError};
use crate::id::{FrameToken, TxId, ViewRank};
use crate::interaction::EffectQueue;
use crate::selection::CellRange;
use crate::source::DataSource;

impl GridEngine {
    /// Exports a visual [`CellRange`] as TSV into a bounded [`ClipboardSink`] under a validated read lease.
    pub fn export_range_tsv(
        &self,
        source: &dyn DataSource,
        origin: FrameToken,
        range: CellRange,
        dialect: TsvDialect,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
        if origin != self.current_token() {
            return Err(PlanError::StaleFrameToken.into());
        }
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        export_view_range(
            prepared,
            self.layout.solved_columns(),
            self.viewport.direction,
            source,
            range,
            sink,
            |cells, sink, is_last| {
                encode_tsv_row(cells, dialect, sink)?;
                if !is_last {
                    sink.write_str("\n").map_err(GridError::Capacity)?;
                }
                Ok(())
            },
        )
    }

    /// Exports a visual [`CellRange`] as RFC-4180 CSV into a bounded [`ClipboardSink`] under a validated read lease.
    pub fn export_range_csv(
        &self,
        source: &dyn DataSource,
        origin: FrameToken,
        range: CellRange,
        crlf: bool,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
        if origin != self.current_token() {
            return Err(PlanError::StaleFrameToken.into());
        }
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        export_view_range(
            prepared,
            self.layout.solved_columns(),
            self.viewport.direction,
            source,
            range,
            sink,
            |cells, sink, _| encode_csv_row(cells, crlf, sink),
        )
    }

    /// Plans deduplicated, anti-ABA OCC [`CellPatch`]es for pasting parsed clipboard cells
    /// starting at `(anchor_rank, anchor_visual_col)` from the originating frame.
    pub fn plan_paste_patches(
        &self,
        source: &dyn DataSource,
        origin: FrameToken,
        anchor: (ViewRank, u32),
        grid_cells: &[Vec<Box<str>>],
        policy: DuplicateTargetPolicy,
        synthetic: SyntheticRowPastePolicy,
    ) -> Result<Vec<CellPatch>, GridError> {
        let token = self.current_token();
        if origin != token || self.dirty.affects_order() {
            return Err(PlanError::StaleFrameToken.into());
        }
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(Vec::new());
        };
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        plan_view_paste_patches(
            PasteView {
                prepared,
                solved: self.layout.solved_columns(),
                columns: self.layout.columns(),
                direction: self.viewport.direction,
                token,
            },
            origin,
            source,
            anchor,
            grid_cells,
            policy,
            synthetic,
        )
    }

    /// Validates that `patches` belong to the currently bound dataset and submits them
    /// atomically into the interaction write pipeline.
    pub fn submit_paste_write(
        &mut self,
        patches: Vec<CellPatch>,
        atomic: bool,
        effects: &mut EffectQueue,
    ) -> Result<TxId, GridError> {
        let Some(bound) = self.dataset.source_id() else {
            return Err(GridError::InvalidInput);
        };
        if patches.first().is_none_or(|p| p.target.source != bound) {
            return Err(GridError::InvalidInput);
        }
        self.interaction
            .submit_paste_write(patches, atomic, effects)
    }
}
