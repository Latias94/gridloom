//! Stable row and occurrence selection, plus epoch-bound visual ranges.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::id::{ColId, DisplayKey, OccurrenceId, RowId, SourceId};

/// Sorted, disjoint, non-adjacent half-open index ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactSelection {
    ranges: Vec<(u64, u64)>,
}

impl CompactSelection {
    pub const fn new() -> Self {
        Self::empty()
    }

    pub const fn empty() -> Self {
        Self { ranges: Vec::new() }
    }

    /// The last representable index is `u64::MAX - 1` because the end is exclusive.
    pub fn from_single(idx: u64) -> Self {
        Self::from_range(idx, idx.saturating_add(1))
    }

    pub fn from_range(start: u64, end: u64) -> Self {
        let mut selection = Self::new();
        selection.add_range(start, end);
        selection
    }

    pub fn add_range(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let first = self.ranges.partition_point(|&(_, upper)| upper < start);
        let past = self.ranges.partition_point(|&(lower, _)| lower <= end);
        if first == past {
            self.ranges.insert(first, (start, end));
        } else {
            self.ranges[first] = (
                start.min(self.ranges[first].0),
                end.max(self.ranges[past - 1].1),
            );
            self.ranges.drain(first + 1..past);
        }
    }

    pub fn remove_range(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let first = self.ranges.partition_point(|&(_, upper)| upper <= start);
        let past = self.ranges.partition_point(|&(lower, _)| lower < end);
        if first < past {
            let remainders = [
                (self.ranges[first].0, start),
                (end, self.ranges[past - 1].1),
            ];
            self.ranges.splice(
                first..past,
                remainders
                    .into_iter()
                    .filter(|&(lower, upper)| lower < upper),
            );
        }
    }

    pub fn toggle(&mut self, idx: u64) {
        let end = idx.saturating_add(1);
        if self.contains(idx) {
            self.remove_range(idx, end);
        } else {
            self.add_range(idx, end);
        }
    }

    pub fn contains(&self, idx: u64) -> bool {
        self.ranges
            .binary_search_by(|&(start, end)| {
                if idx < start {
                    Ordering::Greater
                } else if idx >= end {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            })
            .is_ok()
    }

    pub fn len(&self) -> u64 {
        self.ranges
            .iter()
            .fold(0_u64, |len, &(start, end)| len.saturating_add(end - start))
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn ranges(&self) -> &[(u64, u64)] {
        &self.ranges
    }

    pub fn first(&self) -> Option<u64> {
        self.ranges.first().map(|&(start, _)| start)
    }

    pub fn last(&self) -> Option<u64> {
        self.ranges.last().map(|&(_, end)| end - 1)
    }

    pub fn clear(&mut self) {
        self.ranges.clear();
    }
}

/// A rectangle in visual coordinates, with exclusive row and column ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellRange {
    pub row_start: u64,
    pub row_end: u64,
    pub col_start: u32,
    pub col_end: u32,
}

impl CellRange {
    /// Normalizes two inclusive cell coordinates. Exclusive ends saturate at the axis limit.
    pub fn from_corners(row_a: u64, col_a: u32, row_b: u64, col_b: u32) -> Self {
        Self {
            row_start: row_a.min(row_b),
            row_end: row_a.max(row_b).saturating_add(1),
            col_start: col_a.min(col_b),
            col_end: col_a.max(col_b).saturating_add(1),
        }
    }

    pub fn contains(&self, row: u64, col: u32) -> bool {
        (self.row_start..self.row_end).contains(&row)
            && (self.col_start..self.col_end).contains(&col)
    }

    pub const fn row_count(&self) -> u64 {
        self.row_end.saturating_sub(self.row_start)
    }

    pub const fn col_count(&self) -> u32 {
        self.col_end.saturating_sub(self.col_start)
    }

    pub const fn is_empty(&self) -> bool {
        self.row_count() == 0 || self.col_count() == 0
    }
}

/// An active cell range and any ranges retained by additive selections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisualRangeSelection {
    pub view_epoch: u64,
    pub col_order_epoch: u64,
    pub direction: crate::units::LayoutDirection,
    pub anchor: Option<(u64, u32)>,
    pub current: Option<CellRange>,
    pub stack: Vec<CellRange>,
}

impl VisualRangeSelection {
    pub fn begin(
        &mut self,
        order: (u64, u64, crate::units::LayoutDirection),
        row: u64,
        col: u32,
        additive: bool,
    ) {
        self.on_epochs_changed(order.0, order.1, order.2);
        if additive {
            if let Some(previous) = self.current.take() {
                self.stack.push(previous);
            }
        } else {
            self.stack.clear();
        }
        self.anchor = Some((row, col));
        self.current = Some(CellRange::from_corners(row, col, row, col));
    }

    pub fn extend(
        &mut self,
        order: (u64, u64, crate::units::LayoutDirection),
        row: u64,
        col: u32,
    ) -> bool {
        self.on_epochs_changed(order.0, order.1, order.2);
        if let Some((anchor_row, anchor_col)) = self.anchor {
            self.current = Some(CellRange::from_corners(anchor_row, anchor_col, row, col));
            true
        } else {
            false
        }
    }

    pub fn on_epochs_changed(
        &mut self,
        view_epoch: u64,
        col_order_epoch: u64,
        direction: crate::units::LayoutDirection,
    ) {
        if (self.view_epoch, self.col_order_epoch, self.direction)
            != (view_epoch, col_order_epoch, direction)
        {
            self.view_epoch = view_epoch;
            self.col_order_epoch = col_order_epoch;
            self.direction = direction;
            self.anchor = None;
            self.current = None;
            self.stack.clear();
        }
    }
}

/// Logical focus, keyed by stable display identity rather than visual rank.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusTarget {
    #[default]
    None,
    Header(ColId),
    Row(DisplayKey),
    Cell {
        key: DisplayKey,
        col: ColId,
    },
    TreeChevron(OccurrenceId),
}

impl FocusTarget {
    pub(crate) const fn display_key(self) -> Option<DisplayKey> {
        match self {
            Self::Row(key) | Self::Cell { key, .. } => Some(key),
            Self::TreeChevron(occ) => Some(DisplayKey::Data(occ)),
            Self::None | Self::Header(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeSelectionScope {
    SelfOnly,
    AllDescendants,
    FilteredDescendants,
    VisibleDescendants,
}

/// Subtree selection includes the root occurrence in either scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtreeSelectionScope {
    /// Only nodes present in the prepared projection, including offscreen rows.
    VisibleOnly,
    /// Includes filtered and folded descendants. Requires complete child reads.
    AllInTopology,
}

/// Knowledge of a row's membership in the committed direct-match selection domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMembership {
    Matched,
    NotMatched,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllMatchingSelection {
    pub source: SourceId,
    pub query_epoch: u64,
    pub exclusions: BTreeSet<RowId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionModel {
    pub focus: FocusTarget,
    pub selected_rows: BTreeSet<RowId>,
    pub selected_occurrences: BTreeSet<OccurrenceId>,
    pub all_matching: Option<AllMatchingSelection>,
    pub visual_rows: CompactSelection,
    pub visual_cols: CompactSelection,
    pub ranges: VisualRangeSelection,
}

impl SelectionModel {
    fn has_selection_outside_current_range(&self) -> bool {
        !self.selected_rows.is_empty()
            || !self.selected_occurrences.is_empty()
            || self.all_matching.is_some()
            || !self.visual_rows.is_empty()
            || !self.visual_cols.is_empty()
            || !self.ranges.stack.is_empty()
    }

    pub(crate) fn has_multiple_selection(&self) -> bool {
        self.has_selection_outside_current_range()
            || self
                .ranges
                .current
                .is_some_and(|r| r.row_count() > 1 || r.col_count() > 1)
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.has_selection_outside_current_range() || self.ranges.current.is_some()
    }

    pub(crate) fn clear_preserving_focus(&mut self) -> bool {
        let changed = self.has_selection();
        self.selected_rows.clear();
        self.selected_occurrences.clear();
        self.all_matching = None;
        self.visual_rows.clear();
        self.visual_cols.clear();
        self.ranges.anchor = None;
        self.ranges.current = None;
        self.ranges.stack.clear();
        changed
    }

    pub fn on_source_changed(&mut self) {
        *self = Self::default();
    }

    pub fn on_view_or_columns_changed(
        &mut self,
        view_epoch: u64,
        col_order_epoch: u64,
        direction: crate::units::LayoutDirection,
    ) {
        if self.ranges.view_epoch != view_epoch {
            self.visual_rows.clear();
        }
        if self.ranges.col_order_epoch != col_order_epoch || self.ranges.direction != direction {
            self.visual_cols.clear();
        }
        self.ranges
            .on_epochs_changed(view_epoch, col_order_epoch, direction);
    }

    pub fn select_all_matching(&mut self, source: SourceId, query_epoch: u64) {
        self.selected_rows.clear();
        self.all_matching = Some(AllMatchingSelection {
            source,
            query_epoch,
            exclusions: BTreeSet::new(),
        });
    }

    pub fn is_row_selected(
        &self,
        row: RowId,
        current_source: SourceId,
        current_query_epoch: u64,
        direct_match: bool,
    ) -> bool {
        self.selected_rows.contains(&row)
            || (direct_match
                && self.all_matching.as_ref().is_some_and(|all| {
                    all.source == current_source
                        && all.query_epoch == current_query_epoch
                        && !all.exclusions.contains(&row)
                }))
    }

    pub fn toggle_row_selection(
        &mut self,
        row: RowId,
        current_source: SourceId,
        current_query_epoch: u64,
        direct_match: bool,
    ) {
        if direct_match
            && let Some(all) = self.all_matching.as_mut().filter(|all| {
                all.source == current_source && all.query_epoch == current_query_epoch
            })
        {
            if self.selected_rows.remove(&row) || !all.exclusions.remove(&row) {
                all.exclusions.insert(row);
            }
        } else if !self.selected_rows.remove(&row) {
            self.selected_rows.insert(row);
        }
    }

    pub(crate) fn has_active_all_matching(&self, source: SourceId, query_epoch: u64) -> bool {
        self.all_matching
            .as_ref()
            .is_some_and(|all| all.source == source && all.query_epoch == query_epoch)
    }

    pub(crate) fn toggle_row_membership(
        &mut self,
        row: RowId,
        source: SourceId,
        query_epoch: u64,
        membership: MatchMembership,
    ) -> bool {
        if membership == MatchMembership::Unknown
            && self.has_active_all_matching(source, query_epoch)
        {
            return false;
        }
        self.toggle_row_selection(
            row,
            source,
            query_epoch,
            membership == MatchMembership::Matched,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_selection_matches_small_oracle_after_each_change() {
        fn check(selection: &CompactSelection, oracle: [bool; 8]) {
            assert!(selection.ranges().iter().all(|&(start, end)| start < end));
            assert!(
                selection
                    .ranges()
                    .windows(2)
                    .all(|pair| pair[0].1 < pair[1].0)
            );
            for (index, &selected) in oracle.iter().enumerate() {
                assert_eq!(selection.contains(index as u64), selected);
            }
            assert_eq!(
                selection.len(),
                oracle.iter().filter(|&&selected| selected).count() as u64
            );
            assert_eq!(
                selection.first(),
                oracle
                    .iter()
                    .position(|&selected| selected)
                    .map(|index| index as u64)
            );
            assert_eq!(
                selection.last(),
                oracle
                    .iter()
                    .rposition(|&selected| selected)
                    .map(|index| index as u64)
            );
        }

        for mask in 0_u16..=255 {
            let oracle = core::array::from_fn(|index| mask & (1 << index) != 0);
            let mut base = CompactSelection::new();
            for (index, &selected) in oracle.iter().enumerate() {
                if selected {
                    base.toggle(index as u64);
                }
            }
            check(&base, oracle);
            for start in 0..=8 {
                for end in 0..=8 {
                    let mut selection = base.clone();
                    selection.add_range(start as u64, end as u64);
                    check(
                        &selection,
                        core::array::from_fn(|index| {
                            oracle[index] || (start..end).contains(&index)
                        }),
                    );
                    let mut selection = base.clone();
                    selection.remove_range(start as u64, end as u64);
                    check(
                        &selection,
                        core::array::from_fn(|index| {
                            oracle[index] && !(start..end).contains(&index)
                        }),
                    );
                }
            }
        }
    }

    #[test]
    fn exclusive_ends_do_not_wrap() {
        let mut selection = CompactSelection::from_range(0, u64::MAX);
        assert_eq!(selection.len(), u64::MAX);
        selection.toggle(u64::MAX - 1);
        selection.toggle(u64::MAX);
        assert_eq!(selection.ranges(), &[(0, u64::MAX - 1)]);
        assert!(CompactSelection::from_single(u64::MAX).is_empty());
        let range = CellRange::from_corners(u64::MAX - 1, u32::MAX - 1, 9, 3);
        assert_eq!(range.row_count(), u64::MAX - 9);
        assert_eq!(range.col_count(), u32::MAX - 3);
        assert!(range.contains(u64::MAX - 1, u32::MAX - 1));
        assert!(!range.contains(u64::MAX, 3));
    }

    #[test]
    fn epochs_invalidate_visual_state_but_not_identity() {
        let mut model = SelectionModel::default();
        let row = RowId(9);
        let occurrence = OccurrenceId(42);
        model.selected_rows.insert(row);
        model.selected_occurrences.insert(occurrence);
        model.focus = FocusTarget::Row(DisplayKey::Data(occurrence));
        let direction = crate::LayoutDirection::Ltr;
        model.on_view_or_columns_changed(3, 6, direction);
        model.visual_rows.toggle(1);
        model.visual_cols.toggle(2);
        model.ranges.begin((3, 6, direction), 2, 1, false);
        assert!(model.ranges.extend((3, 6, direction), 1, 0));
        model.ranges.begin((3, 6, direction), 1, 3, true);
        assert_eq!(model.ranges.stack, [CellRange::from_corners(1, 0, 2, 1)]);
        model.on_view_or_columns_changed(3, 7, direction);
        assert!(model.visual_rows.contains(1));
        assert!(model.visual_cols.is_empty());
        assert!(!model.ranges.extend((3, 7, direction), 2, 0));
        assert!(model.ranges.current.is_none() && model.ranges.stack.is_empty());
        assert_eq!(model.focus, FocusTarget::Row(DisplayKey::Data(occurrence)));
        assert!(model.selected_rows.contains(&row));
        assert!(model.selected_occurrences.contains(&occurrence));
        model.ranges.begin((3, 7, direction), 1, 0, false);
        assert!(!model.ranges.extend((4, 7, direction), 2, 0));
        assert!(model.ranges.anchor.is_none() && model.ranges.current.is_none());
    }

    #[test]
    fn all_matching_is_scoped_and_source_change_resets_selection() {
        let mut model = SelectionModel::default();
        let source = SourceId(1);
        let row = RowId(123);
        model.select_all_matching(source, 5);
        assert!(model.is_row_selected(row, source, 5, true));
        assert!(!model.is_row_selected(row, source, 5, false));
        assert!(!model.is_row_selected(row, source, 6, true));
        assert!(!model.is_row_selected(row, SourceId(2), 5, true));
        model.toggle_row_selection(row, source, 5, true);
        assert!(!model.is_row_selected(row, source, 5, true));
        model.toggle_row_selection(row, source, 5, true);
        assert!(model.is_row_selected(row, source, 5, true));
        model.focus = FocusTarget::Header(ColId(10));
        model.on_source_changed();
        assert_eq!(model, SelectionModel::default());
    }
}
