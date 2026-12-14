//! Versioned editing sessions, in-flight writes, and bounded OCC history.

use alloc::collections::{BTreeMap, VecDeque, btree_map::Entry};
use alloc::vec::Vec;
use core::mem::size_of;

use crate::error::GridError;
use crate::id::{
    EditSessionId, FieldId, RecordVersion, RequestId, RowId, SourceId, TxId, VisualOrigin,
    WriteTarget,
};
use crate::source::OwnedValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryBudget {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for HistoryBudget {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_bytes: 8 * 1024 * 1024,
        }
    }
}

/// The single authority for undo and redo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryOwner {
    #[default]
    Host,
    Grid(HistoryBudget),
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditPhase {
    Draft {
        composing: bool,
    },
    Validating {
        req_id: RequestId,
    },
    Committing {
        tx_id: TxId,
    },
    Conflict {
        actual_version: Option<RecordVersion>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditSession {
    pub session_id: EditSessionId,
    pub target: WriteTarget,
    pub origin: VisualOrigin,
    pub original: OwnedValue,
    pub draft: OwnedValue,
    pub draft_rev: u64,
    pub phase: EditPhase,
}

impl EditSession {
    pub fn update_draft(&mut self, next: OwnedValue) {
        self.draft = next;
        self.draft_rev = self.draft_rev.saturating_add(1);
        self.phase = EditPhase::Draft {
            composing: self.is_composing(),
        };
    }

    pub fn set_composing(&mut self, active: bool) {
        if matches!(self.phase, EditPhase::Draft { .. })
            || (active
                && matches!(
                    self.phase,
                    EditPhase::Validating { .. } | EditPhase::Conflict { .. }
                ))
        {
            self.phase = EditPhase::Draft { composing: active };
        }
    }

    pub fn is_composing(&self) -> bool {
        matches!(self.phase, EditPhase::Draft { composing: true })
    }

    pub fn begin_validation(&mut self, req_id: RequestId) {
        self.phase = EditPhase::Validating { req_id };
    }

    pub fn matches_validation(
        &self,
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
    ) -> bool {
        self.session_id == session_id
            && self.draft_rev == draft_rev
            && self.phase == EditPhase::Validating { req_id }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellPatch {
    pub target: WriteTarget,
    pub before: OwnedValue,
    pub after: OwnedValue,
}

type CellKey = (SourceId, RowId, FieldId);

impl CellPatch {
    fn key(&self) -> CellKey {
        (self.target.source, self.target.row, self.target.field)
    }

    pub fn estimated_bytes(&self) -> usize {
        (size_of::<Self>() - 2 * size_of::<OwnedValue>())
            .saturating_add(self.before.estimated_bytes())
            .saturating_add(self.after.estimated_bytes())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateTargetPolicy {
    RejectConflict,
    LastWriteWins,
}

pub fn dedup_batch_patches(
    patches: Vec<CellPatch>,
    policy: DuplicateTargetPolicy,
) -> Result<Vec<CellPatch>, GridError> {
    let mut positions = BTreeMap::new();
    let mut result: Vec<CellPatch> = Vec::new();
    for patch in patches {
        let index = match positions.entry(patch.key()) {
            Entry::Occupied(position) => *position.get(),
            Entry::Vacant(position) => {
                position.insert(result.len());
                result.push(patch);
                continue;
            }
        };
        if result[index].after == patch.after {
            continue;
        }
        match policy {
            DuplicateTargetPolicy::RejectConflict => {
                return Err(GridError::DuplicateWriteTarget {
                    row: patch.target.row,
                    field: patch.target.field,
                });
            }
            DuplicateTargetPolicy::LastWriteWins => {
                result[index].after = patch.after;
            }
        }
    }
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Committed {
        new_versions: Vec<(RowId, FieldId, RecordVersion)>,
    },
    Conflict {
        target: WriteTarget,
        actual_version: Option<RecordVersion>,
    },
    CancelledByBackend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOriginKind {
    Edit,
    Paste,
    Undo,
    Redo,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InFlightWrite {
    pub tx_id: TxId,
    pub session_id: Option<EditSessionId>,
    pub origin_kind: WriteOriginKind,
    pub patches: Vec<CellPatch>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InFlightWriteTable {
    writes: BTreeMap<TxId, InFlightWrite>,
}

impl InFlightWriteTable {
    pub fn insert(&mut self, write: InFlightWrite) {
        self.writes.insert(write.tx_id, write);
    }

    /// Borrows the patches for an `ApplyWrite` effect without settling the transaction.
    pub fn get(&self, tx_id: TxId) -> Option<&InFlightWrite> {
        self.writes.get(&tx_id)
    }

    pub fn take(&mut self, tx_id: TxId) -> Option<InFlightWrite> {
        self.writes.remove(&tx_id)
    }

    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.writes.len()
    }

    pub fn clear_for_source(&mut self, source: SourceId) {
        self.writes.retain(|_, write| {
            !write
                .patches
                .iter()
                .any(|patch| patch.target.source == source)
        });
    }

    pub(crate) fn history_write_pending(&self) -> bool {
        self.writes.values().any(|write| {
            matches!(
                write.origin_kind,
                WriteOriginKind::Undo | WriteOriginKind::Redo
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UndoEntry {
    pub tx_id: TxId,
    pub patches: Vec<CellPatch>,
    pub approx_bytes: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UndoStack {
    budget: HistoryBudget,
    undo: VecDeque<UndoEntry>,
    redo: Vec<UndoEntry>,
    bytes: usize,
}

impl UndoStack {
    pub fn new(budget: HistoryBudget) -> Self {
        Self {
            budget,
            undo: VecDeque::new(),
            redo: Vec::new(),
            bytes: 0,
        }
    }

    /// Records patches whose targets already carry the versions confirmed by the backend.
    pub fn record_committed(&mut self, tx_id: TxId, patches: Vec<CellPatch>) {
        for entry in self.redo.drain(..) {
            self.bytes -= entry.approx_bytes;
        }
        let approx_bytes = patches.iter().fold(0_usize, |total, patch| {
            total.saturating_add(patch.estimated_bytes())
        });
        if patches.is_empty()
            || self.budget.max_entries == 0
            || approx_bytes > self.budget.max_bytes
        {
            return;
        }
        while self.undo.len() >= self.budget.max_entries
            || self.bytes > self.budget.max_bytes.saturating_sub(approx_bytes)
        {
            if let Some(oldest) = self.undo.pop_front() {
                self.bytes -= oldest.approx_bytes;
            } else {
                break;
            }
        }
        self.undo.push_back(UndoEntry {
            tx_id,
            patches,
            approx_bytes,
        });
        self.bytes += approx_bytes;
    }

    pub fn peek_undo_patches(&self) -> Option<Vec<CellPatch>> {
        self.undo.back().map(|entry| {
            entry
                .patches
                .iter()
                .map(|patch| CellPatch {
                    target: patch.target,
                    before: patch.after.clone(),
                    after: patch.before.clone(),
                })
                .collect()
        })
    }

    pub fn peek_redo_patches(&self) -> Option<Vec<CellPatch>> {
        self.redo.last().map(|entry| entry.patches.clone())
    }

    pub fn confirm_undo(&mut self, new_versions: &[(RowId, FieldId, RecordVersion)]) {
        let Some(mut entry) = self.undo.pop_back() else {
            return;
        };
        if update_patch_versions(&mut entry.patches, new_versions) {
            rebase_frontier_versions(self.undo.iter_mut().rev(), new_versions);
            self.redo.push(entry);
        } else {
            self.clear();
        }
    }

    pub fn confirm_redo(&mut self, new_versions: &[(RowId, FieldId, RecordVersion)]) {
        let Some(mut entry) = self.redo.pop() else {
            return;
        };
        if update_patch_versions(&mut entry.patches, new_versions) {
            rebase_frontier_versions(self.redo.iter_mut().rev(), new_versions);
            self.undo.push_back(entry);
        } else {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.bytes = 0;
    }

    pub(crate) fn budget(&self) -> HistoryBudget {
        self.budget
    }
}

pub(crate) fn update_patch_versions(
    patches: &mut [CellPatch],
    new_versions: &[(RowId, FieldId, RecordVersion)],
) -> bool {
    let versions: BTreeMap<_, _> = new_versions
        .iter()
        .map(|&(row, field, version)| ((row, field), version))
        .collect();
    patches.iter_mut().all(|patch| {
        let Some(&version) = versions.get(&(patch.target.row, patch.target.field)) else {
            return false;
        };
        patch.target.expected_version = version;
        true
    })
}

fn rebase_frontier_versions<'a>(
    entries: impl Iterator<Item = &'a mut UndoEntry>,
    new_versions: &[(RowId, FieldId, RecordVersion)],
) {
    let mut remaining: BTreeMap<_, _> = new_versions
        .iter()
        .map(|&(row, field, version)| ((row, field), version))
        .collect();
    for entry in entries {
        if remaining.is_empty() {
            break;
        }
        for patch in &mut entry.patches {
            if let Some(version) = remaining.remove(&(patch.target.row, patch.target.field)) {
                patch.target.expected_version = version;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec};

    use super::*;

    fn target(row: u64, field: u32, version: u64) -> WriteTarget {
        WriteTarget {
            source: SourceId(1),
            row: RowId(row),
            field: FieldId(field),
            expected_version: RecordVersion(version),
        }
    }

    fn patch(row: u64, field: u32, before: i64, after: i64, version: u64) -> CellPatch {
        CellPatch {
            target: target(row, field, version),
            before: OwnedValue::Int(before),
            after: OwnedValue::Int(after),
        }
    }

    #[test]
    fn dedup_rejects_conflicting_targets_and_lww_preserves_original_identity() {
        let patches = vec![patch(1, 2, 0, 1, 7), patch(1, 2, 0, 2, 99)];
        assert_eq!(
            dedup_batch_patches(patches.clone(), DuplicateTargetPolicy::RejectConflict),
            Err(GridError::DuplicateWriteTarget {
                row: RowId(1),
                field: FieldId(2),
            })
        );
        let result = dedup_batch_patches(patches, DuplicateTargetPolicy::LastWriteWins).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].before, OwnedValue::Int(0));
        assert_eq!(result[0].after, OwnedValue::Int(2));
        assert_eq!(result[0].target.expected_version, RecordVersion(7));
    }

    #[test]
    fn history_round_trip_updates_occ_version_and_evicts_by_both_caps() {
        let mut history = UndoStack::new(HistoryBudget {
            max_entries: 2,
            max_bytes: patch(0, 0, 0, 0, 0).estimated_bytes() * 2,
        });
        history.record_committed(TxId(1), vec![patch(1, 1, 0, 1, 1)]);
        history.record_committed(TxId(2), vec![patch(2, 1, 0, 1, 1)]);
        history.record_committed(TxId(3), vec![patch(3, 1, 0, 1, 1)]);
        assert_eq!(history.peek_undo_patches().unwrap()[0].target.row, RowId(3));
        assert!(history.peek_redo_patches().is_none());
        let inverse = history.peek_undo_patches().unwrap();
        assert_eq!(inverse[0].before, OwnedValue::Int(1));
        assert_eq!(inverse[0].after, OwnedValue::Int(0));
        history.confirm_undo(&[(RowId(3), FieldId(1), RecordVersion(4))]);
        let redo = history.peek_redo_patches().unwrap();
        assert_eq!(redo[0].target.expected_version, RecordVersion(4));
        history.confirm_redo(&[(RowId(3), FieldId(1), RecordVersion(5))]);
        assert_eq!(
            history.peek_undo_patches().unwrap()[0]
                .target
                .expected_version,
            RecordVersion(5)
        );
        let oversized = CellPatch {
            target: target(9, 9, 0),
            before: OwnedValue::Text(Box::from("a")),
            after: OwnedValue::Text(Box::from("a")),
        };
        let mut bounded = UndoStack::new(HistoryBudget {
            max_entries: 10,
            max_bytes: oversized.estimated_bytes().saturating_sub(1),
        });
        bounded.record_committed(TxId(9), vec![oversized]);
        assert!(bounded.peek_undo_patches().is_none());
    }

    #[test]
    fn late_write_table_entries_can_settle_after_editor_closes() {
        let mut writes = InFlightWriteTable::default();
        writes.insert(InFlightWrite {
            tx_id: TxId(1),
            session_id: Some(EditSessionId(2)),
            origin_kind: WriteOriginKind::Edit,
            patches: vec![patch(1, 1, 0, 1, 1)],
        });
        assert_eq!(writes.take(TxId(1)).unwrap().patches.len(), 1);
        assert!(writes.is_empty());
    }
}
