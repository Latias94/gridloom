//! Per-source intent is consumed only after a successful prepare.
use super::GridEngine;
use crate::dataset::PendingHeights;
use crate::group::GroupPath;
use crate::{DisplayKey, OccurrenceId, PinnedRowSpec, SourceId, SubPx, TreeExpansionState};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

const DEFAULT_MAX_STAGED_SOURCES: usize = 64;

#[derive(Debug)]
pub(crate) enum StagedTreeIntent {
    Full(TreeExpansionState),
    BaseOverrides(Vec<(OccurrenceId, bool)>),
}

#[derive(Debug, Default)]
pub(crate) struct StagedSourceState {
    pub(crate) tree: Option<StagedTreeIntent>,
    pub(crate) group_paths: Option<BTreeMap<GroupPath, bool>>,
    pub(crate) scroll: Option<(SubPx, SubPx)>,
    pub(crate) pinned_top: Option<Vec<PinnedRowSpec>>,
    pub(crate) pinned_bottom: Option<Vec<PinnedRowSpec>>,
    pub(crate) resident_keys: Option<Vec<DisplayKey>>,
    pub(crate) heights: Option<PendingHeights>,
}
impl StagedSourceState {
    fn is_empty(&self) -> bool {
        self.tree.is_none()
            && self.group_paths.is_none()
            && self.scroll.is_none()
            && self.pinned_top.is_none()
            && self.pinned_bottom.is_none()
            && self.resident_keys.is_none()
            && self.heights.is_none()
    }
}

#[derive(Debug)]
pub(crate) struct SourceStagingTable {
    entries: BTreeMap<SourceId, StagedSourceState>,
    order: VecDeque<SourceId>,
    capacity: usize,
}
impl Default for SourceStagingTable {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            order: VecDeque::new(),
            capacity: DEFAULT_MAX_STAGED_SOURCES,
        }
    }
}
impl SourceStagingTable {
    pub(crate) fn get(&self, id: SourceId) -> Option<&StagedSourceState> {
        self.entries.get(&id)
    }
    pub(crate) fn get_mut(&mut self, id: SourceId) -> Option<&mut StagedSourceState> {
        self.entries.get_mut(&id)
    }
    pub(crate) fn touch(&mut self, id: SourceId) -> Option<&mut StagedSourceState> {
        if self.capacity == 0 {
            return None;
        }
        if self.order.back() != Some(&id) {
            self.order.retain(|&key| key != id);
            self.order.push_back(id);
            self.trim();
        }
        Some(self.entries.entry(id).or_default())
    }
    fn trim(&mut self) {
        while self.order.len() > self.capacity {
            let id = self.order.pop_front().expect("nonempty staging queue");
            self.entries.remove(&id);
        }
    }
    pub(super) fn take(&mut self, id: SourceId) -> Option<StagedSourceState> {
        let state = self.entries.remove(&id)?;
        self.order.retain(|&key| key != id);
        Some(state)
    }
    pub(crate) fn heights_mut(&mut self) -> impl Iterator<Item = (SourceId, &mut PendingHeights)> {
        self.entries
            .iter_mut()
            .filter_map(|(&id, state)| Some((id, state.heights.as_mut()?)))
    }
    // Pre-bind registrations expire on the first successful bind, even for other sources.
    pub(super) fn finish_binding(&mut self) {
        self.entries.retain(|_, state| {
            state.heights = None;
            !state.is_empty()
        });
        self.order.retain(|id| self.entries.contains_key(id));
    }
}
impl GridEngine {
    /// Discards all pending intent and pre-bind heights for one source. Live state is unchanged.
    pub fn clear_staged_source(&mut self, source: SourceId) -> bool {
        self.staging.take(source).is_some()
    }
    /// Discards pending intent and pre-bind heights, returning the distinct source count.
    pub fn clear_all_staged_sources(&mut self) -> usize {
        let count = self.staged_source_count();
        self.staging.entries.clear();
        self.staging.order.clear();
        count
    }
    /// Number of sources waiting for a successful prepare, including pre-bind heights.
    pub fn staged_source_count(&self) -> usize {
        self.staging.entries.len()
    }
    /// Maximum staged sources (64 by default).
    pub fn max_staged_sources(&self) -> usize {
        self.staging.capacity
    }
    /// Evicts least recently staged sources first. Zero clears and disables staging.
    /// Pre-bind measurement registrations are then rejected. Source-specific pre-bind
    /// overrides requiring storage return `GridError::InvalidInput`. Live state is unaffected.
    pub fn set_max_staged_sources(&mut self, max_sources: usize) {
        self.staging.capacity = max_sources;
        self.staging.trim();
    }
}
