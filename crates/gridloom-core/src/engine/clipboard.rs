use alloc::boxed::Box;
use alloc::vec::Vec;

use super::GridEngine;
use crate::clipboard::{
    ClipboardSink, TsvDialect, encode_csv_row, encode_tsv_row, export_view_range,
    plan_view_paste_patches,
};
use crate::edit::{CellPatch, DuplicateTargetPolicy};
use crate::error::GridError;
use crate::id::{TxId, ViewRank};
use crate::interaction::EffectQueue;
use crate::selection::CellRange;
use crate::source::DataSource;

impl GridEngine {
    /// Exports a visual [`CellRange`] as TSV into a bounded [`ClipboardSink`] under a validated read lease.
    pub fn export_range_tsv(
        &self,
        source: &dyn DataSource,
        range: CellRange,
        dialect: TsvDialect,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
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
        range: CellRange,
        crlf: bool,
        sink: &mut dyn ClipboardSink,
    ) -> Result<(), GridError> {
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
            source,
            range,
            sink,
            |cells, sink, _| encode_csv_row(cells, crlf, sink),
        )
    }

    /// Plans deduplicated, anti-ABA OCC [`CellPatch`]es for pasting parsed clipboard cells
    /// starting at `(anchor_rank, anchor_display_col)`.
    pub fn plan_paste_patches(
        &self,
        source: &dyn DataSource,
        anchor_rank: ViewRank,
        anchor_display_col: u32,
        grid_cells: &[Vec<Box<str>>],
        policy: DuplicateTargetPolicy,
    ) -> Result<Vec<CellPatch>, GridError> {
        let Some(prepared) = self.dataset.prepared() else {
            return Ok(Vec::new());
        };
        prepared.validate_lease(source)?;
        if self.layout.preview_order_diverged() {
            return Err(GridError::InvalidInput);
        }
        plan_view_paste_patches(
            prepared,
            self.layout.solved_columns(),
            self.layout.columns(),
            source,
            (anchor_rank, anchor_display_col),
            grid_cells,
            policy,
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
