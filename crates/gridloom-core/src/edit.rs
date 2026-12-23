//! Versioned editing sessions, in-flight writes, and bounded OCC history with
//! unbroken-chain version rebasing.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry};
use alloc::vec::Vec;
use core::mem::size_of;

use crate::error::GridError;
use crate::id::{
    EditSessionId, FieldId, RecordVersion, RequestId, RowId, SourceId, TxId, VisualOrigin,
    WriteTarget,
};
use crate::source::OwnedValue;

/// Granularity at which [`DataSource::record_version`](crate::source::DataSource::record_version)
/// tracks optimistic concurrency versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VersionScope {
    /// One [`RecordVersion`] per `(SourceId, RowId)` (default, matching `DataSource::record_version`).
    #[default]
    Row,
    /// Independent [`RecordVersion`] per `(SourceId, RowId, FieldId)`.
    Field,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryBudget {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub version_scope: VersionScope,
}

impl Default for HistoryBudget {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_bytes: 8 * 1024 * 1024,
            version_scope: VersionScope::Row,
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

/// Direction of a grid-owned history transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistoryDirection {
    Undo,
    Redo,
}

/// Actionable conflict surfaced when a grid-owned Undo or Redo transaction collides
/// with an external or concurrent modification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryConflict {
    pub direction: HistoryDirection,
    pub tx_id: TxId,
    pub target: WriteTarget,
    pub actual_version: Option<RecordVersion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditPhase {
    /// Overlay opened; host must supply the authoritative baseline via `initialize_edit`
    /// before validation or commit is allowed. Preserves IME composition state across
    /// asynchronous initialization.
    AwaitingOriginal {
        composing: bool,
    },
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
    /// `None` until `initialize_edit` supplies the authoritative baseline value from the read lease.
    pub original: Option<OwnedValue>,
    pub draft: OwnedValue,
    pub seed_char: Option<char>,
    pub draft_rev: u64,
    pub phase: EditPhase,
}

impl EditSession {
    /// Returns `true` once `initialize_edit` has supplied the authoritative baseline value.
    pub fn is_initialized(&self) -> bool {
        self.original.is_some() && !matches!(self.phase, EditPhase::AwaitingOriginal { .. })
    }

    pub fn update_draft(&mut self, next: OwnedValue) {
        self.draft = next;
        self.draft_rev = self.draft_rev.saturating_add(1);
        if !matches!(self.phase, EditPhase::AwaitingOriginal { .. }) {
            self.phase = EditPhase::Draft {
                composing: self.is_composing(),
            };
        }
    }

    pub fn set_composing(&mut self, active: bool) {
        match self.phase {
            EditPhase::AwaitingOriginal { .. } => {
                self.phase = EditPhase::AwaitingOriginal { composing: active };
            }
            EditPhase::Draft { .. } => {
                self.phase = EditPhase::Draft { composing: active };
            }
            EditPhase::Validating { .. } | EditPhase::Conflict { .. } if active => {
                self.phase = EditPhase::Draft { composing: true };
            }
            EditPhase::Validating { .. }
            | EditPhase::Committing { .. }
            | EditPhase::Conflict { .. } => {}
        }
    }

    pub fn is_composing(&self) -> bool {
        matches!(
            self.phase,
            EditPhase::Draft { composing: true } | EditPhase::AwaitingOriginal { composing: true }
        )
    }

    /// Transitions an initialized, non-composing `Draft` session into `Validating`.
    ///
    /// Returns `false` (leaving `phase` untouched) if `original` has not been initialized
    /// or the session is composing / not in `Draft`.
    pub fn begin_validation(&mut self, req_id: RequestId) -> bool {
        if self.original.is_none() || self.phase != (EditPhase::Draft { composing: false }) {
            return false;
        }
        self.phase = EditPhase::Validating { req_id };
        true
    }

    pub fn matches_validation(
        &self,
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
    ) -> bool {
        self.original.is_some()
            && self.session_id == session_id
            && self.draft_rev == draft_rev
            && self.phase == EditPhase::Validating { req_id }
    }

    /// Builds the OCC [`CellPatch`] for this session only when the authoritative baseline
    /// has been supplied by `initialize_edit`.
    pub fn try_build_patch(&self) -> Option<CellPatch> {
        let before = self.original.clone()?;
        Some(CellPatch {
            target: self.target,
            before,
            after: self.draft.clone(),
        })
    }
}

/// Construction-validated batch of [`CellPatch`]es belonging to a single [`SourceId`]
/// with strictly unique canonical `(RowId, FieldId)` targets.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedPatchBatch {
    source: SourceId,
    patches: Vec<CellPatch>,
}

impl ValidatedPatchBatch {
    /// Validates that `patches` is non-empty, targets one [`SourceId`], and contains no
    /// duplicate `(RowId, FieldId)` targets.
    pub fn try_new(patches: Vec<CellPatch>) -> Result<Self, GridError> {
        let Some(first) = patches.first() else {
            return Err(GridError::InvalidInput);
        };
        let source = first.target.source;
        let mut seen = BTreeSet::new();
        for patch in &patches {
            if patch.target.source != source {
                return Err(GridError::InvalidInput);
            }
            if !seen.insert((patch.target.row, patch.target.field)) {
                return Err(GridError::DuplicateWriteTarget {
                    row: patch.target.row,
                    field: patch.target.field,
                });
            }
        }
        Ok(Self { source, patches })
    }

    /// Validates batch structural invariants AND per-row pre-version consistency under [`VersionScope::Row`].
    pub fn try_new_for_scope(
        patches: Vec<CellPatch>,
        scope: VersionScope,
    ) -> Result<Self, GridError> {
        let batch = Self::try_new(patches)?;
        if scope == VersionScope::Row {
            let mut row_versions: BTreeMap<RowId, RecordVersion> = BTreeMap::new();
            for patch in &batch.patches {
                if let Some(&prev) = row_versions.get(&patch.target.row)
                    && prev != patch.target.expected_version
                {
                    return Err(GridError::BatchVersionMismatch {
                        row: patch.target.row,
                        field: patch.target.field,
                    });
                }
                row_versions.insert(patch.target.row, patch.target.expected_version);
            }
        }
        Ok(batch)
    }

    pub const fn source(&self) -> SourceId {
        self.source
    }

    pub fn patches(&self) -> &[CellPatch] {
        &self.patches
    }

    pub fn into_patches(self) -> Vec<CellPatch> {
        self.patches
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

fn owned_value_same_bits(left: &OwnedValue, right: &OwnedValue) -> bool {
    match (left, right) {
        (OwnedValue::Float(a), OwnedValue::Float(b)) => {
            (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
        }
        _ => left == right,
    }
}

/// Deduplicates batch patches targeting the same canonical `(SourceId, RowId, FieldId)`.
///
/// Requires duplicate targets to agree on both `expected_version` and `before` baseline
/// (using bit-exact/NaN-consistent comparison for floats) so patches from incompatible
/// snapshots are never silently merged.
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
        if result[index].target.expected_version != patch.target.expected_version
            || !owned_value_same_bits(&result[index].before, &patch.before)
        {
            return Err(GridError::BatchVersionMismatch {
                row: patch.target.row,
                field: patch.target.field,
            });
        }
        if owned_value_same_bits(&result[index].after, &patch.after) {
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
    /// Honest partial outcome for non-atomic batches where a non-empty prefix committed
    /// before hitting a conflict or missing target.
    PartialCommit {
        committed: Vec<(RowId, FieldId, RecordVersion)>,
        failed_target: WriteTarget,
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
    /// Whether this transaction requested atomic all-or-nothing execution from the backend.
    pub atomic: bool,
    /// Version granularity captured when this write was submitted.
    pub version_scope: VersionScope,
    pub patches: Vec<CellPatch>,
}

/// A verified patch with its original OCC target and authoritative post-write version.
#[derive(Clone, Debug, PartialEq)]
pub struct CommittedPatch {
    pub patch: CellPatch,
    pub new_version: RecordVersion,
}

/// Verified backend result, in submission order even if the receipt was reordered.
/// The engine retains the latest 256 undrained results per binding. Check
/// [`GridEngine::dropped_write_settlements`](crate::GridEngine::dropped_write_settlements) for loss.
#[derive(Clone, Debug, PartialEq)]
pub struct WriteSettlement {
    pub tx_id: TxId,
    pub source: SourceId,
    pub origin_kind: WriteOriginKind,
    pub session_id: Option<EditSessionId>,
    pub atomic: bool,
    pub version_scope: VersionScope,
    pub committed: Vec<CommittedPatch>,
    pub outcome: SettlementOutcome,
}

/// Outcome of a verified transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementOutcome {
    Committed,
    PartialCommit {
        failed_target: WriteTarget,
        actual_version: Option<RecordVersion>,
        atomic_violation: bool,
    },
    Conflict {
        target: WriteTarget,
        actual_version: Option<RecordVersion>,
    },
    CancelledByBackend,
}

impl InFlightWrite {
    /// Validates `outcome` against this pending write before any state mutation or overlay close.
    ///
    /// Returns `None` for spoofed, misrouted, or structurally invalid receipts so the pending
    /// transaction remains intact awaiting the genuine reply.
    pub(crate) fn verify_outcome(
        &self,
        outcome: &WriteOutcome,
    ) -> Option<(SettlementOutcome, Vec<RecordVersion>)> {
        let scope = self.version_scope;
        match outcome {
            WriteOutcome::Committed { new_versions } => {
                validate_receipt(&self.patches, new_versions, scope).map(|receipt| {
                    (
                        SettlementOutcome::Committed,
                        self.patches
                            .iter()
                            .map(|p| receipt[&(p.target.row, p.target.field)])
                            .collect(),
                    )
                })
            }
            WriteOutcome::Conflict {
                target,
                actual_version,
            } => self.patches.iter().any(|p| p.target == *target).then_some((
                SettlementOutcome::Conflict {
                    target: *target,
                    actual_version: *actual_version,
                },
                Vec::new(),
            )),
            WriteOutcome::PartialCommit {
                committed,
                failed_target,
                actual_version,
            } => validate_partial_commit(&self.patches, committed, *failed_target, scope).then(
                || {
                    (
                        SettlementOutcome::PartialCommit {
                            failed_target: *failed_target,
                            actual_version: *actual_version,
                            atomic_violation: self.atomic,
                        },
                        committed.iter().map(|v| v.2).collect(),
                    )
                },
            ),
            WriteOutcome::CancelledByBackend => {
                Some((SettlementOutcome::CancelledByBackend, Vec::new()))
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InFlightWriteTable {
    writes: BTreeMap<TxId, InFlightWrite>,
}

impl InFlightWriteTable {
    /// Inserts a new in-flight transaction. Returns `false` without overwriting if `tx_id` already exists.
    pub fn insert(&mut self, write: InFlightWrite) -> bool {
        match self.writes.entry(write.tx_id) {
            Entry::Vacant(vacant) => {
                vacant.insert(write);
                true
            }
            Entry::Occupied(_) => false,
        }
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

/// One cell patch stored inside an [`UndoEntry`] along with its exact pre-commit and
/// post-commit version link so rebasing never crosses an external write discontinuity.
#[derive(Clone, Debug, PartialEq)]
pub struct UndoPatch {
    pub patch: CellPatch,
    /// Authoritative version immediately before this patch was applied (for Undo continuity).
    pub pre_commit_version: RecordVersion,
    /// Authoritative version immediately after this patch was applied (or after Undo/Redo rebase).
    pub post_commit_version: RecordVersion,
}

impl UndoPatch {
    fn estimated_bytes(patch: &CellPatch) -> usize {
        patch
            .estimated_bytes()
            .saturating_add(2 * size_of::<RecordVersion>())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UndoEntry {
    pub tx_id: TxId,
    pub patches: Vec<UndoPatch>,
    pub approx_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ScopeKey {
    Row(SourceId, RowId),
    Field(SourceId, RowId, FieldId),
}

fn scope_key(target: WriteTarget, scope: VersionScope) -> ScopeKey {
    match scope {
        VersionScope::Row => ScopeKey::Row(target.source, target.row),
        VersionScope::Field => ScopeKey::Field(target.source, target.row, target.field),
    }
}

/// Validates that `new_versions` matches `patches` 1-to-1 with unique canonical patch targets,
/// single source identity, no duplicate or extra receipt targets, and consistent per-row pre-
/// and post-commit versions when `scope == VersionScope::Row`.
pub(crate) fn validate_receipt(
    patches: &[CellPatch],
    new_versions: &[(RowId, FieldId, RecordVersion)],
    scope: VersionScope,
) -> Option<BTreeMap<(RowId, FieldId), RecordVersion>> {
    if patches.is_empty() || patches.len() != new_versions.len() {
        return None;
    }
    let expected_source = patches[0].target.source;
    let mut patch_cells: BTreeSet<(RowId, FieldId)> = BTreeSet::new();
    let mut pre_by_row: BTreeMap<RowId, RecordVersion> = BTreeMap::new();
    for patch in patches {
        if patch.target.source != expected_source {
            return None;
        }
        if !patch_cells.insert((patch.target.row, patch.target.field)) {
            return None;
        }
        if scope == VersionScope::Row
            && let Some(&prev) = pre_by_row.get(&patch.target.row)
            && prev != patch.target.expected_version
        {
            return None;
        }
        pre_by_row.insert(patch.target.row, patch.target.expected_version);
    }
    let mut by_cell: BTreeMap<(RowId, FieldId), RecordVersion> = BTreeMap::new();
    let mut by_row: BTreeMap<RowId, RecordVersion> = BTreeMap::new();
    for &(row, field, version) in new_versions {
        if !patch_cells.contains(&(row, field)) {
            return None;
        }
        if by_cell.insert((row, field), version).is_some() {
            return None;
        }
        if scope == VersionScope::Row
            && let Some(&prev) = by_row.get(&row)
            && prev != version
        {
            return None;
        }
        by_row.insert(row, version);
    }
    (by_cell.len() == patch_cells.len()).then_some(by_cell)
}

/// Validates that a `PartialCommit` receipt matches a strict non-empty committed prefix
/// of `patches` and that `failed_target` exactly matches an uncommitted remainder target
/// (including its OCC `expected_version`).
pub(crate) fn validate_partial_commit(
    patches: &[CellPatch],
    committed: &[(RowId, FieldId, RecordVersion)],
    failed_target: WriteTarget,
    scope: VersionScope,
) -> bool {
    if committed.is_empty() || committed.len() >= patches.len() {
        return false;
    }
    let prefix = &patches[..committed.len()];
    if validate_receipt(prefix, committed, scope).is_none() {
        return false;
    }
    for (patch, &(row, field, _)) in prefix.iter().zip(committed.iter()) {
        if patch.target.row != row || patch.target.field != field {
            return false;
        }
    }
    patches[committed.len()..]
        .iter()
        .any(|patch| patch.target == failed_target)
}

fn validate_undo_receipt(
    patches: &[UndoPatch],
    new_versions: &[(RowId, FieldId, RecordVersion)],
    scope: VersionScope,
) -> Option<BTreeMap<(RowId, FieldId), RecordVersion>> {
    if patches.is_empty() || patches.len() != new_versions.len() {
        return None;
    }
    let expected_source = patches[0].patch.target.source;
    let mut patch_cells: BTreeSet<(RowId, FieldId)> = BTreeSet::new();
    let mut row_links: BTreeMap<RowId, (RecordVersion, RecordVersion, RecordVersion)> =
        BTreeMap::new();
    for item in patches {
        if item.patch.target.source != expected_source {
            return None;
        }
        if !patch_cells.insert((item.patch.target.row, item.patch.target.field)) {
            return None;
        }
        let tuple = (
            item.pre_commit_version,
            item.post_commit_version,
            item.patch.target.expected_version,
        );
        if scope == VersionScope::Row
            && let Some(&prev) = row_links.get(&item.patch.target.row)
            && prev != tuple
        {
            return None;
        }
        row_links.insert(item.patch.target.row, tuple);
    }
    let mut by_cell: BTreeMap<(RowId, FieldId), RecordVersion> = BTreeMap::new();
    let mut by_row: BTreeMap<RowId, RecordVersion> = BTreeMap::new();
    for &(row, field, version) in new_versions {
        if !patch_cells.contains(&(row, field)) {
            return None;
        }
        if by_cell.insert((row, field), version).is_some() {
            return None;
        }
        if scope == VersionScope::Row
            && let Some(&prev) = by_row.get(&row)
            && prev != version
        {
            return None;
        }
        by_row.insert(row, version);
    }
    (by_cell.len() == patch_cells.len()).then_some(by_cell)
}

#[derive(Clone, Debug, PartialEq)]
pub struct UndoStack {
    budget: HistoryBudget,
    undo: VecDeque<UndoEntry>,
    redo: Vec<UndoEntry>,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryRecordOutcome {
    Recorded,
    SkippedOverBudget,
    Disabled,
    InvalidReceipt,
}

impl UndoStack {
    pub(crate) fn classify_commit(&self, patches: &[CellPatch]) -> (HistoryRecordOutcome, usize) {
        if self.budget.max_entries == 0 || self.budget.max_bytes == 0 {
            return (HistoryRecordOutcome::Disabled, 0);
        }
        let bytes = patches.iter().fold(0usize, |total, p| {
            total.saturating_add(UndoPatch::estimated_bytes(p))
        });
        if bytes > self.budget.max_bytes {
            (HistoryRecordOutcome::SkippedOverBudget, bytes)
        } else {
            (HistoryRecordOutcome::Recorded, bytes)
        }
    }

    pub fn new(budget: HistoryBudget) -> Self {
        Self {
            budget,
            undo: VecDeque::new(),
            redo: Vec::new(),
            bytes: 0,
        }
    }

    /// Records a committed forward write after strictly validating the backend version receipt.
    ///
    /// Each `patch.target.expected_version` MUST carry the pre-commit version sent to the backend;
    /// `new_versions` supplies the exact post-commit version for every patch.
    /// Invalid receipts leave history untouched. An oversized entry clears both stacks.
    pub fn record_committed(
        &mut self,
        tx_id: TxId,
        patches: Vec<CellPatch>,
        new_versions: &[(RowId, FieldId, RecordVersion)],
    ) -> HistoryRecordOutcome {
        let Some(receipt) = validate_receipt(&patches, new_versions, self.budget.version_scope)
        else {
            return HistoryRecordOutcome::InvalidReceipt;
        };
        let decision = self.classify_commit(&patches);
        let verified = patches.into_iter().map(|patch| {
            let post = receipt[&(patch.target.row, patch.target.field)];
            (patch, post)
        });
        self.record_verified(tx_id, verified, decision)
    }

    /// Consume only recordable patches. The reducer can preflight its barrier effect
    /// before touching either stack and avoid copying oversized values entirely.
    pub(crate) fn record_verified(
        &mut self,
        tx_id: TxId,
        verified: impl Iterator<Item = (CellPatch, RecordVersion)>,
        (result, approx_bytes): (HistoryRecordOutcome, usize),
    ) -> HistoryRecordOutcome {
        if result == HistoryRecordOutcome::SkippedOverBudget {
            self.clear();
        }
        if result != HistoryRecordOutcome::Recorded {
            return result;
        }
        for entry in self.redo.drain(..) {
            self.bytes = self.bytes.saturating_sub(entry.approx_bytes);
        }
        let undo_patches: Vec<UndoPatch> = verified
            .map(|(mut patch, post)| {
                let pre = patch.target.expected_version;
                patch.target.expected_version = post;
                UndoPatch {
                    patch,
                    pre_commit_version: pre,
                    post_commit_version: post,
                }
            })
            .collect();
        while self.undo.len() >= self.budget.max_entries
            || self.bytes > self.budget.max_bytes.saturating_sub(approx_bytes)
        {
            if let Some(oldest) = self.undo.pop_front() {
                self.bytes = self.bytes.saturating_sub(oldest.approx_bytes);
            } else {
                break;
            }
        }
        self.undo.push_back(UndoEntry {
            tx_id,
            patches: undo_patches,
            approx_bytes,
        });
        self.bytes = self.bytes.saturating_add(approx_bytes);
        HistoryRecordOutcome::Recorded
    }

    pub fn peek_undo_patches(&self) -> Option<Vec<CellPatch>> {
        self.undo.back().map(|entry| {
            entry
                .patches
                .iter()
                .map(|item| CellPatch {
                    target: item.patch.target,
                    before: item.patch.after.clone(),
                    after: item.patch.before.clone(),
                })
                .collect()
        })
    }

    pub fn peek_redo_patches(&self) -> Option<Vec<CellPatch>> {
        self.redo.last().map(|entry| {
            entry
                .patches
                .iter()
                .map(|item| item.patch.clone())
                .collect()
        })
    }

    /// Confirms an Undo transaction after validating the exact receipt.
    ///
    /// Rebases the immediately preceding Undo entry for each touched scope key ONLY if
    /// its `post_commit_version` strictly equals the undone entry's `pre_commit_version`
    /// (proving zero interleaved external writes). Any discontinuity stops rebasing so
    /// subsequent Undo attempts fail safely with an OCC conflict instead of overwriting
    /// third-party changes.
    pub fn confirm_undo(&mut self, new_versions: &[(RowId, FieldId, RecordVersion)]) -> bool {
        let Some(mut entry) = self.undo.pop_back() else {
            return false;
        };
        let scope = self.budget.version_scope;
        let Some(receipt) = validate_undo_receipt(&entry.patches, new_versions, scope) else {
            self.clear();
            return false;
        };

        // Map scope_key -> (expected_prev_post_version, new_live_version)
        let mut links: BTreeMap<ScopeKey, (RecordVersion, RecordVersion)> = BTreeMap::new();
        for item in &mut entry.patches {
            let new_ver = receipt[&(item.patch.target.row, item.patch.target.field)];
            let key = scope_key(item.patch.target, scope);
            links.insert(key, (item.pre_commit_version, new_ver));
            // For subsequent Redo of this entry:
            // - expected_version becomes `new_ver` (the live version after undo)
            // - pre_commit_version remembers what version was active right before undo
            //   so Redo continuity can link to any older redo entry waiting beneath it.
            item.post_commit_version = item.patch.target.expected_version;
            item.pre_commit_version = new_ver;
            item.patch.target.expected_version = new_ver;
        }

        // Rebase ONLY unbroken adjacent links in the remaining undo stack, grouping
        // all patches within an UndoEntry that share a ScopeKey atomically together.
        rebase_entries(self.undo.iter_mut().rev(), scope, links, true);

        self.redo.push(entry);
        true
    }

    /// Confirms a Redo transaction after validating the exact receipt, rebasing adjacent
    /// Redo entries strictly along unbroken version links.
    pub fn confirm_redo(&mut self, new_versions: &[(RowId, FieldId, RecordVersion)]) -> bool {
        let Some(mut entry) = self.redo.pop() else {
            return false;
        };
        let scope = self.budget.version_scope;
        let Some(receipt) = validate_undo_receipt(&entry.patches, new_versions, scope) else {
            self.clear();
            return false;
        };

        let mut links: BTreeMap<ScopeKey, (RecordVersion, RecordVersion)> = BTreeMap::new();
        for item in &mut entry.patches {
            let new_ver = receipt[&(item.patch.target.row, item.patch.target.field)];
            let key = scope_key(item.patch.target, scope);
            // `item.post_commit_version` held the version before this entry was undone;
            // the next deeper redo entry expects that exact version if unbroken!
            links.insert(key, (item.post_commit_version, new_ver));
            // Restore forward undo metadata:
            // - pre_commit_version is the live version just before this redo (`expected_version`)
            // - post_commit_version & expected_version become `new_ver`
            item.pre_commit_version = item.patch.target.expected_version;
            item.post_commit_version = new_ver;
            item.patch.target.expected_version = new_ver;
        }

        // Rebase ONLY unbroken adjacent links in the remaining redo stack, grouping
        // all patches within a Redo entry that share a ScopeKey atomically together.
        rebase_entries(self.redo.iter_mut().rev(), scope, links, false);

        self.undo.push_back(entry);
        true
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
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

/// Shared atomic `ScopeKey`-grouped rebasing engine for both Undo and Redo stacks.
///
/// Runs in `O(P log K)` per entry: pass 1 aggregates per-`ScopeKey` unbroken-version agreement
/// across all patches in the entry, consumes every touched link so deeper entries cannot jump
/// over an intervening entry, and pass 2 applies approved rebases atomically.
fn rebase_entries<'a>(
    entries: impl Iterator<Item = &'a mut UndoEntry>,
    scope: VersionScope,
    mut links: BTreeMap<ScopeKey, (RecordVersion, RecordVersion)>,
    is_undo_stack: bool,
) {
    for entry in entries {
        if links.is_empty() {
            break;
        }
        let mut decisions: BTreeMap<ScopeKey, Option<RecordVersion>> = BTreeMap::new();
        for item in &entry.patches {
            let key = scope_key(item.patch.target, scope);
            let Some(&(expected_version, new_live)) = links.get(&key) else {
                continue;
            };
            let matches = if is_undo_stack {
                item.post_commit_version == expected_version
            } else {
                item.patch.target.expected_version == expected_version
            };
            decisions
                .entry(key)
                .and_modify(|state| {
                    if !matches {
                        *state = None;
                    }
                })
                .or_insert(matches.then_some(new_live));
        }
        if decisions.is_empty() {
            continue;
        }
        for &key in decisions.keys() {
            links.remove(&key);
        }
        if decisions.values().any(Option::is_some) {
            for item in &mut entry.patches {
                let key = scope_key(item.patch.target, scope);
                if let Some(Some(new_live)) = decisions.get(&key).copied() {
                    if is_undo_stack {
                        item.post_commit_version = new_live;
                    } else {
                        item.pre_commit_version = new_live;
                    }
                    item.patch.target.expected_version = new_live;
                }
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

    fn patch(row: u64, field: u32, before: i64, after: i64, pre_version: u64) -> CellPatch {
        CellPatch {
            target: target(row, field, pre_version),
            before: OwnedValue::Int(before),
            after: OwnedValue::Int(after),
        }
    }

    #[test]
    fn dedup_rejects_mismatched_versions_and_conflicts_while_lww_preserves_identity() {
        let mismatched = vec![patch(1, 2, 0, 1, 7), patch(1, 2, 0, 2, 99)];
        assert_eq!(
            dedup_batch_patches(mismatched.clone(), DuplicateTargetPolicy::RejectConflict),
            Err(GridError::BatchVersionMismatch {
                row: RowId(1),
                field: FieldId(2),
            })
        );
        assert_eq!(
            dedup_batch_patches(mismatched, DuplicateTargetPolicy::LastWriteWins),
            Err(GridError::BatchVersionMismatch {
                row: RowId(1),
                field: FieldId(2),
            })
        );

        let same_snapshot = vec![patch(1, 2, 0, 1, 7), patch(1, 2, 0, 2, 7)];
        assert_eq!(
            dedup_batch_patches(same_snapshot.clone(), DuplicateTargetPolicy::RejectConflict),
            Err(GridError::DuplicateWriteTarget {
                row: RowId(1),
                field: FieldId(2),
            })
        );
        let result =
            dedup_batch_patches(same_snapshot, DuplicateTargetPolicy::LastWriteWins).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].before, OwnedValue::Int(0));
        assert_eq!(result[0].after, OwnedValue::Int(2));
        assert_eq!(result[0].target.expected_version, RecordVersion(7));
    }

    #[test]
    fn undo_rebasing_stops_at_interleaved_external_write_but_chains_cross_field_row_edits() {
        // P0-01 regression: A(v1) -> B(v2), EXTERNAL B->X(v3), X->C(v4).
        // Undo 1 restores X(v5). Undo 2 MUST still expect v2 (NOT v5!) so OCC rejects it.
        let mut history = UndoStack::new(HistoryBudget::default());
        assert_eq!(
            history.record_committed(
                TxId(1),
                vec![patch(1, 1, 10, 20, 1)],
                &[(RowId(1), FieldId(1), RecordVersion(2))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert_eq!(
            history.record_committed(
                TxId(2),
                vec![patch(1, 1, 99, 30, 3)], // pre=v3 != prev post=v2 -> external write happened!
                &[(RowId(1), FieldId(1), RecordVersion(4))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert!(history.confirm_undo(&[(RowId(1), FieldId(1), RecordVersion(5))]));
        let next_undo = history.peek_undo_patches().unwrap();
        assert_eq!(
            next_undo[0].target.expected_version,
            RecordVersion(2),
            "Undo rebasing MUST NOT bridge across external write discontinuity"
        );

        // P1-01 regression: continuous cross-field edits on the same row (Row VersionScope).
        let mut row_hist = UndoStack::new(HistoryBudget::default());
        assert_eq!(
            row_hist.record_committed(
                TxId(1),
                vec![patch(1, 1, 1, 2, 1)],
                &[(RowId(1), FieldId(1), RecordVersion(2))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert_eq!(
            row_hist.record_committed(
                TxId(2),
                vec![patch(1, 2, 10, 20, 2)],
                &[(RowId(1), FieldId(2), RecordVersion(3))],
            ),
            HistoryRecordOutcome::Recorded
        );
        // Undo F2 (v3 -> v4) -> must rebase F1 from v2 to v4!
        assert!(row_hist.confirm_undo(&[(RowId(1), FieldId(2), RecordVersion(4))]));
        assert_eq!(
            row_hist.peek_undo_patches().unwrap()[0]
                .target
                .expected_version,
            RecordVersion(4)
        );
        // Undo F1 (v4 -> v5) -> Redo F1 (v5 -> v6) -> must rebase Redo F2 to v6!
        assert!(row_hist.confirm_undo(&[(RowId(1), FieldId(1), RecordVersion(5))]));
        assert_eq!(
            row_hist.peek_redo_patches().unwrap()[0]
                .target
                .expected_version,
            RecordVersion(5)
        );
        assert!(row_hist.confirm_redo(&[(RowId(1), FieldId(1), RecordVersion(6))]));
        assert_eq!(
            row_hist.peek_redo_patches().unwrap()[0]
                .target
                .expected_version,
            RecordVersion(6)
        );
    }

    #[test]
    fn history_round_trip_validates_receipts_and_evicts_by_both_caps() {
        let sample_bytes = UndoPatch::estimated_bytes(&patch(0, 0, 0, 0, 0));
        let mut history = UndoStack::new(HistoryBudget {
            max_entries: 2,
            max_bytes: sample_bytes * 2,
            version_scope: VersionScope::Row,
        });
        assert_eq!(
            history.record_committed(
                TxId(1),
                vec![patch(1, 1, 0, 1, 0)],
                &[(RowId(1), FieldId(1), RecordVersion(1))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert_eq!(
            history.record_committed(
                TxId(2),
                vec![patch(2, 1, 0, 1, 0)],
                &[(RowId(2), FieldId(1), RecordVersion(1))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert_eq!(
            history.record_committed(
                TxId(3),
                vec![patch(3, 1, 0, 1, 0)],
                &[(RowId(3), FieldId(1), RecordVersion(1))],
            ),
            HistoryRecordOutcome::Recorded
        );
        assert_eq!(history.peek_undo_patches().unwrap()[0].target.row, RowId(3));
        assert!(history.peek_redo_patches().is_none());

        // P1-06 regression: extra/duplicate receipt entries must be rejected!
        let mut strict = UndoStack::new(HistoryBudget::default());
        assert_eq!(
            strict.record_committed(
                TxId(1),
                vec![patch(1, 1, 0, 1, 0)],
                &[
                    (RowId(1), FieldId(1), RecordVersion(1)),
                    (RowId(2), FieldId(1), RecordVersion(1)),
                ],
            ),
            HistoryRecordOutcome::InvalidReceipt
        );
        assert_eq!(strict.undo_len(), 0);

        let oversized = CellPatch {
            target: target(9, 9, 0),
            before: OwnedValue::Text(Box::from("a")),
            after: OwnedValue::Text(Box::from("a")),
        };
        let mut bounded = UndoStack::new(HistoryBudget {
            max_entries: 10,
            max_bytes: 8,
            version_scope: VersionScope::Row,
        });
        assert_eq!(
            bounded.record_committed(
                TxId(9),
                vec![oversized],
                &[(RowId(9), FieldId(9), RecordVersion(1))],
            ),
            HistoryRecordOutcome::SkippedOverBudget
        );
        assert!(bounded.peek_undo_patches().is_none());
    }

    #[test]
    fn in_flight_table_rejects_duplicate_tx_ids() {
        let mut writes = InFlightWriteTable::default();
        let entry = InFlightWrite {
            tx_id: TxId(1),
            session_id: Some(EditSessionId(2)),
            origin_kind: WriteOriginKind::Edit,
            atomic: true,
            version_scope: VersionScope::Row,
            patches: vec![patch(1, 1, 0, 1, 1)],
        };
        assert!(writes.insert(entry.clone()));
        assert!(!writes.insert(entry));
        assert_eq!(writes.take(TxId(1)).unwrap().patches.len(), 1);
        assert!(writes.is_empty());
    }
}
