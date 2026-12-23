use super::{
    CapacityError, CellPatch, CommittedPatch, DirtyFlags, DisplayKey, EditPhase, EditSession,
    EditSessionId, Effect, EffectQueue, FocusTarget, GestureFsm, GridError, HistoryConflict,
    HistoryDirection, HistoryOwner, HistoryRecordOutcome, HitHint, InFlightWrite, InteractionState,
    Modifiers, OwnedValue, ReduceStep, RequestId, SettlementOutcome, StagedEffects, String, TxId,
    UndoStack, ValidatedPatchBatch, Vec, VisualOrigin, WriteOriginKind, WriteOutcome,
    WriteSettlement, WriteTarget, vec,
};
use alloc::collections::VecDeque;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct WriteSettlementLog {
    entries: VecDeque<WriteSettlement>,
    dropped: u64,
}
impl WriteSettlementLog {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.dropped = 0;
    }
    fn push(&mut self, settlement: WriteSettlement) {
        if self.entries.len() == 256 {
            self.entries.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.entries.push_back(settlement);
    }
}

impl InteractionState {
    pub(crate) fn ignores_editor_input(&self, input: &crate::Input<'_>) -> bool {
        match input {
            crate::Input::TextInput { session_id, .. }
            | crate::Input::SetDraftValue { session_id, .. }
            | crate::Input::ImeComposition { session_id, .. } => self
                .active_edit()
                .is_none_or(|edit| edit.session_id != *session_id),
            _ => false,
        }
    }

    pub fn active_edit(&self) -> Option<&EditSession> {
        self.edit.as_ref()
    }

    /// Undrained settlements evicted since the last take or source reset.
    pub fn dropped_write_settlements(&self) -> u64 {
        self.settlements.dropped
    }

    /// Returns the eviction count and resets it without draining retained settlements.
    pub fn take_dropped_write_settlements(&mut self) -> u64 {
        core::mem::take(&mut self.settlements.dropped)
    }

    /// Removes a verified write from the last 256 undrained settlements for this source.
    pub fn take_write_settlement(&mut self, tx_id: TxId) -> Option<WriteSettlement> {
        let index = self
            .settlements
            .entries
            .iter()
            .position(|s| s.tx_id == tx_id)?;
        self.settlements.entries.remove(index)
    }

    /// Removes all retained settlements in reply order, oldest first.
    pub fn drain_write_settlements(&mut self) -> Vec<WriteSettlement> {
        self.settlements.entries.drain(..).collect()
    }

    pub fn undo(&self) -> Option<&UndoStack> {
        self.undo.as_ref()
    }

    pub const fn last_history_conflict(&self) -> Option<HistoryConflict> {
        self.last_history_conflict
    }

    pub fn clear_history_conflict(&mut self) {
        self.last_history_conflict = None;
    }

    /// Changes [`HistoryOwner`] without resetting monotonic transaction/session IDs.
    ///
    /// Returns [`GridError::InvalidInput`] if an edit session or in-flight write is active,
    /// or if [`HistoryOwner::Grid`] specifies a [`crate::VersionScope`] conflicting with the bound
    /// data source's declared `version_scope()`.
    pub fn set_history_owner(&mut self, owner: HistoryOwner) -> Result<(), GridError> {
        if self.edit.is_some() || !self.in_flight.is_empty() {
            return Err(GridError::InvalidInput);
        }
        if let (HistoryOwner::Grid(budget), Some(src_scope)) = (owner, self.bound_version_scope())
            && budget.version_scope != src_scope
        {
            return Err(GridError::InvalidInput);
        }
        self.history_owner = owner;
        self.undo = match owner {
            HistoryOwner::Grid(budget) => Some(UndoStack::new(budget)),
            HistoryOwner::Host | HistoryOwner::Disabled => None,
        };
        self.last_history_conflict = None;
        Ok(())
    }

    /// Submits a validated batch paste write into the in-flight table and emits `ApplyWrite`.
    ///
    /// Rejects empty batches, mixed sources, duplicate `(SourceId, RowId, FieldId)` targets,
    /// unbound engine submissions, cross-source batches, or concurrent forward writes while
    /// another write is in flight under `HistoryOwner::Grid`.
    pub fn submit_paste_write(
        &mut self,
        patches: Vec<CellPatch>,
        atomic: bool,
        effects: &mut EffectQueue,
    ) -> Result<TxId, GridError> {
        if self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty())
        {
            return Err(GridError::InvalidInput);
        }
        let scope = self.effective_version_scope();
        let batch = ValidatedPatchBatch::try_new_for_scope(patches, scope)?;
        if !self.allows_source(batch.source()) {
            return Err(GridError::InvalidInput);
        }
        let Some((tx_id, next_id)) = self.available_tx_id() else {
            return Err(GridError::IdExhausted);
        };
        effects.try_push_slice(&[Effect::ApplyWrite { tx_id, atomic }, Effect::NeedsRedraw])?;
        self.next_tx_id = next_id;
        let inserted = self.in_flight.insert(InFlightWrite {
            tx_id,
            session_id: None,
            origin_kind: WriteOriginKind::Paste,
            atomic,
            version_scope: scope,
            patches: batch.into_patches(),
        });
        debug_assert!(inserted);
        Ok(tx_id)
    }

    /// Supply the original value for a newly opened overlay using the version from the same read lease.
    ///
    /// Transitions the session out of [`EditPhase::AwaitingOriginal`] into [`EditPhase::Draft`]
    /// while preserving any IME composition state that began during asynchronous initialization.
    pub fn initialize_edit(
        &mut self,
        session_id: EditSessionId,
        target: WriteTarget,
        original: OwnedValue,
    ) -> bool {
        if !self.allows_source(target.source) {
            return false;
        }
        let Some(edit) = &mut self.edit else {
            return false;
        };
        let EditPhase::AwaitingOriginal { composing } = edit.phase else {
            return false;
        };
        if edit.session_id != session_id || edit.target != target {
            return false;
        }
        if edit.draft_rev == 0 && edit.seed_char.is_none() {
            edit.draft = original.clone();
        }
        edit.original = Some(original);
        edit.phase = EditPhase::Draft { composing };
        true
    }

    pub(super) fn open_edit(
        &mut self,
        seed_char: Option<char>,
        replacing: Option<EditSessionId>,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let ctx = step.ctx;
        let HitHint::Cell {
            key: DisplayKey::Data(occurrence),
            row: Some(row),
            field,
            version: Some(version),
            col_id,
            editable: true,
            ..
        } = ctx.hit
        else {
            return Ok(DirtyFlags::NONE);
        };
        let (Some((rank, col)), Some(next_id)) =
            (ctx.cell_position(), self.next_session_id.checked_add(1))
        else {
            return Ok(DirtyFlags::NONE);
        };
        if !self.allows_source(ctx.token.source)
            || self.edit.as_ref().map(|edit| edit.session_id) != replacing
            || self.gesture != GestureFsm::Idle
        {
            return Ok(DirtyFlags::NONE);
        }
        let session_id = EditSessionId(self.next_session_id);
        let origin = VisualOrigin {
            occurrence,
            col: col_id,
        };
        let mut staged = StagedEffects::from([]);
        if let Some(session_id) = replacing {
            staged.push(Effect::CloseEditOverlay { session_id });
        }
        if self.last_cursor != crate::CursorHint::Default {
            staged.push(Effect::CursorChanged(crate::CursorHint::Default));
        }
        staged.push(Effect::BeginEditOverlay {
            session_id,
            origin,
            seed_char,
        });
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::EDIT | DirtyFlags::FOCUS | DirtyFlags::SELECTION,
            staged,
        )?;
        self.last_cursor = crate::CursorHint::Default;
        self.post_commit_move = None;
        self.next_session_id = next_id;
        self.selection.focus = FocusTarget::Cell {
            key: DisplayKey::Data(occurrence),
            col: col_id,
        };
        self.pending_nav_focus = None;
        self.select_cell(rank, col, Modifiers::NONE, ctx);
        self.edit = Some(EditSession {
            session_id,
            origin,
            target: WriteTarget {
                source: ctx.token.source,
                row,
                field,
                expected_version: version,
            },
            original: None,
            draft: seed_char.map_or(OwnedValue::Null, |character| {
                OwnedValue::Text(String::from(character).into_boxed_str())
            }),
            seed_char,
            draft_rev: 0,
            phase: EditPhase::AwaitingOriginal { composing: false },
        });
        Ok(dirty)
    }

    pub(super) fn edit_draft(
        &mut self,
        value: Option<OwnedValue>,
        composing: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let Some(edit) = &mut self.edit else {
            return Ok(DirtyFlags::NONE);
        };
        if edit.target.source != step.ctx.token.source
            || matches!(edit.phase, EditPhase::Committing { .. })
            || (value.is_none() && edit.is_composing() == composing)
        {
            return Ok(DirtyFlags::NONE);
        }
        let dirty = step.commit(&mut self.selection, DirtyFlags::EDIT, [].into())?;
        if let Some(value) = value {
            edit.update_draft(value);
        }
        edit.set_composing(composing);
        self.post_commit_move = None;
        Ok(dirty)
    }

    pub(super) fn request_validation(
        &mut self,
        advance: Option<crate::GridMove>,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let allows_source = self.allows_source(step.ctx.token.source);
        let (Some(edit), Some(next_id)) = (&mut self.edit, self.next_req_id.checked_add(1)) else {
            return Ok(DirtyFlags::NONE);
        };
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        if !allows_source
            || !edit.is_initialized()
            || edit.phase != (EditPhase::Draft { composing: false })
            || edit.target.source != step.ctx.token.source
            || blocked_by_in_flight
        {
            return Ok(DirtyFlags::NONE);
        }
        let req_id = RequestId(self.next_req_id);
        let dirty = step.commit(
            &mut self.selection,
            DirtyFlags::EDIT,
            [Effect::RequestValidation {
                session_id: edit.session_id,
                draft_rev: edit.draft_rev,
                req_id,
            }]
            .into(),
        )?;
        self.next_req_id = next_id;
        self.post_commit_move = advance.filter(|_| step.ctx.edit_origin.is_some());
        let transitioned = edit.begin_validation(req_id);
        debug_assert!(transitioned);
        Ok(dirty)
    }

    pub(super) fn validation_reply(
        &mut self,
        session_id: EditSessionId,
        draft_rev: u64,
        req_id: RequestId,
        valid: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        let tx = self.available_tx_id();
        let version_scope = self.effective_version_scope();
        let blocked_by_in_flight = self.in_flight.history_write_pending()
            || (matches!(self.history_owner, HistoryOwner::Grid(_)) && !self.in_flight.is_empty());
        let Some(edit) = self.edit.as_mut().filter(|edit| {
            edit.matches_validation(session_id, draft_rev, req_id)
                && edit.target.source == step.ctx.token.source
        }) else {
            return Ok(DirtyFlags::NONE);
        };
        let patch = edit.try_build_patch();
        if let (Some((tx_id, next_id)), Some(patch)) =
            (tx.filter(|_| valid && !blocked_by_in_flight), patch)
        {
            let dirty = step.commit(
                &mut self.selection,
                DirtyFlags::EDIT,
                [Effect::ApplyWrite {
                    tx_id,
                    atomic: true,
                }]
                .into(),
            )?;
            self.next_tx_id = next_id;
            let inserted = self.in_flight.insert(InFlightWrite {
                tx_id,
                session_id: Some(session_id),
                origin_kind: WriteOriginKind::Edit,
                atomic: true,
                version_scope,
                patches: vec![patch],
            });
            debug_assert!(inserted);
            edit.phase = EditPhase::Committing { tx_id };
            Ok(dirty)
        } else {
            let dirty = step.commit(&mut self.selection, DirtyFlags::EDIT, [].into())?;
            edit.phase = EditPhase::Draft { composing: false };
            self.post_commit_move = None;
            Ok(dirty)
        }
    }

    fn available_tx_id(&self) -> Option<(TxId, u64)> {
        let mut candidate = self.next_tx_id;
        loop {
            let next = candidate.checked_add(1)?;
            let tx_id = TxId(candidate);
            if self.in_flight.get(tx_id).is_none() {
                return Some((tx_id, next));
            }
            candidate = next;
        }
    }

    pub(super) fn request_history(
        &mut self,
        undo: bool,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        if !self.allows_source(step.ctx.token.source) {
            return Ok(DirtyFlags::NONE);
        }
        match self.history_owner {
            HistoryOwner::Host => step.commit(
                &mut self.selection,
                DirtyFlags::HISTORY,
                [if undo {
                    Effect::HostUndoRequest
                } else {
                    Effect::HostRedoRequest
                }]
                .into(),
            ),
            HistoryOwner::Disabled => Ok(DirtyFlags::NONE),
            HistoryOwner::Grid(budget) => {
                if !step.ctx.can_write_history || !self.in_flight.is_empty() {
                    return Ok(DirtyFlags::NONE);
                }
                let (Some(stack), Some((tx_id, next_id))) = (&self.undo, self.available_tx_id())
                else {
                    return Ok(DirtyFlags::NONE);
                };
                if stack.budget() != budget {
                    return Ok(DirtyFlags::NONE);
                }
                let patches = if undo {
                    stack.peek_undo_patches()
                } else {
                    stack.peek_redo_patches()
                };
                let Some(patches) = patches.filter(|patches| {
                    patches
                        .iter()
                        .all(|patch| patch.target.source == step.ctx.token.source)
                }) else {
                    return Ok(DirtyFlags::NONE);
                };
                let dirty = step.commit(
                    &mut self.selection,
                    DirtyFlags::HISTORY,
                    [Effect::ApplyWrite {
                        tx_id,
                        atomic: true,
                    }]
                    .into(),
                )?;
                self.next_tx_id = next_id;
                let inserted = self.in_flight.insert(InFlightWrite {
                    tx_id,
                    session_id: None,
                    atomic: true,
                    version_scope: budget.version_scope,
                    patches,
                    origin_kind: if undo {
                        WriteOriginKind::Undo
                    } else {
                        WriteOriginKind::Redo
                    },
                });
                debug_assert!(inserted);
                Ok(dirty)
            }
        }
    }

    pub(super) fn settle_write(
        &mut self,
        tx_id: TxId,
        outcome: WriteOutcome,
        step: &mut ReduceStep<'_>,
    ) -> Result<DirtyFlags, CapacityError> {
        let Some(write) = self.in_flight.get(tx_id) else {
            return Ok(DirtyFlags::NONE);
        };
        let Some(write_source) = write.patches.first().map(|p| p.target.source) else {
            return Ok(DirtyFlags::NONE);
        };
        if write_source != step.ctx.token.source || !self.allows_source(write_source) {
            return Ok(DirtyFlags::NONE);
        }
        // Single verification gate: rejects spoofed/misrouted receipts BEFORE mutating state.
        let Some((verified, versions)) = write.verify_outcome(&outcome) else {
            return Ok(DirtyFlags::NONE);
        };

        let session = self
            .edit
            .as_ref()
            .filter(|edit| {
                Some(edit.session_id) == write.session_id
                    && edit.phase == EditPhase::Committing { tx_id }
            })
            .map(|edit| edit.session_id);
        let history_direction = match write.origin_kind {
            WriteOriginKind::Undo => Some(HistoryDirection::Undo),
            WriteOriginKind::Redo => Some(HistoryDirection::Redo),
            WriteOriginKind::Edit | WriteOriginKind::Paste => None,
        };
        let (history_conflict, atomic_violation_effect) = match verified {
            SettlementOutcome::Conflict {
                target,
                actual_version,
            } => (
                history_direction.map(|direction| HistoryConflict {
                    direction,
                    tx_id,
                    target,
                    actual_version,
                }),
                None,
            ),
            SettlementOutcome::PartialCommit {
                failed_target,
                actual_version,
                atomic_violation,
                ..
            } => {
                if let Some(direction) = history_direction {
                    (
                        Some(HistoryConflict {
                            direction,
                            tx_id,
                            target: failed_target,
                            actual_version,
                        }),
                        None,
                    )
                } else if atomic_violation {
                    (
                        None,
                        Some(Effect::AtomicWriteViolated {
                            tx_id,
                            target: failed_target,
                            actual_version,
                        }),
                    )
                } else {
                    (None, None)
                }
            }
            SettlementOutcome::Committed | SettlementOutcome::CancelledByBackend => (None, None),
        };
        let committed = matches!(verified, SettlementOutcome::Committed);
        let partially_committed = matches!(verified, SettlementOutcome::PartialCommit { .. });

        let mut dirty = DirtyFlags::NONE;
        let mut staged = StagedEffects::from([]);
        if let Some(session_id) = session {
            dirty |= DirtyFlags::EDIT;
            if committed {
                staged.push(Effect::CloseEditOverlay { session_id });
            }
        }
        // Only the still-open editor can move focus. Late writes after Escape
        // still settle normally but must not move a newer session.
        let advance = step
            .ctx
            .edit_origin
            .map(|(rank, col)| (rank.0, col))
            .zip(self.post_commit_move)
            .filter(|_| {
                session.is_some() && committed && write.origin_kind == WriteOriginKind::Edit
            })
            .and_then(|(start, movement)| {
                movement
                    .destination(start, step.ctx, self.config.tab_boundary)
                    .map(|target| (start, target))
            });
        if let Some((_, target)) = advance {
            dirty |= target.stage(step.ctx, &mut staged);
        }
        if committed || partially_committed {
            dirty |= DirtyFlags::VIEW;
            staged.push(Effect::InvalidateSourceCache);
        }
        if let Some(conflict) = history_conflict {
            staged.push(Effect::HistoryConflict(conflict));
        }
        if let Some(violation) = atomic_violation_effect {
            staged.push(violation);
        }
        if matches!(self.history_owner, HistoryOwner::Grid(_))
            && (committed || partially_committed || history_direction.is_some())
        {
            dirty |= DirtyFlags::HISTORY;
        }
        staged.push(Effect::WriteSettled { tx_id });
        let atomic_violation = matches!(
            verified,
            SettlementOutcome::PartialCommit {
                atomic_violation: true,
                ..
            }
        );
        let forward = history_direction.is_none() && !atomic_violation && !versions.is_empty();
        let recording = self
            .undo
            .as_ref()
            .filter(|_| forward)
            .map(|stack| stack.classify_commit(&write.patches[..versions.len()]));
        if matches!(
            recording,
            Some((HistoryRecordOutcome::SkippedOverBudget, _))
        ) {
            staged.push(Effect::HistoryBarrier { tx_id });
        }
        let dirty = step.commit(&mut self.selection, dirty, staged)?;
        let write = self.in_flight.take(tx_id).expect("verified pending write");
        if committed {
            self.last_history_conflict = None;
        }
        if let Some(conflict) = history_conflict {
            self.last_history_conflict = Some(conflict);
        }
        if let Some(stack) = &mut self.undo {
            if atomic_violation {
                stack.clear();
            } else if let Some(decision) = recording {
                let patches = write.patches[..versions.len()]
                    .iter()
                    .cloned()
                    .zip(versions.iter().copied());
                stack.record_verified(tx_id, patches, decision);
            } else if let WriteOutcome::Committed { new_versions } = outcome {
                match history_direction {
                    Some(HistoryDirection::Undo) => {
                        stack.confirm_undo(&new_versions);
                    }
                    Some(HistoryDirection::Redo) => {
                        stack.confirm_redo(&new_versions);
                    }
                    None => {}
                }
            }
        }
        if session.is_some()
            && let Some(edit) = &mut self.edit
        {
            self.post_commit_move = None;
            match verified {
                SettlementOutcome::Committed => self.close_edit(),
                SettlementOutcome::PartialCommit { actual_version, .. }
                | SettlementOutcome::Conflict { actual_version, .. } => {
                    edit.phase = EditPhase::Conflict { actual_version }
                }
                SettlementOutcome::CancelledByBackend => {
                    edit.phase = EditPhase::Draft { composing: false }
                }
            }
        }
        if let Some((start, target)) = advance {
            self.apply_destination(target, start, false, false, step.ctx);
            if let Some(pending) = &mut self.pending_nav_focus {
                pending.post_commit = true;
            }
        }
        self.settlements.push(WriteSettlement {
            tx_id,
            source: write_source,
            origin_kind: write.origin_kind,
            session_id: write.session_id,
            atomic: write.atomic,
            version_scope: write.version_scope,
            committed: write
                .patches
                .into_iter()
                .zip(versions)
                .map(|(patch, new_version)| CommittedPatch { patch, new_version })
                .collect(),
            outcome: verified,
        });
        Ok(dirty)
    }
}
