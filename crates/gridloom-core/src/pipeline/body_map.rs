use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::{PreparedRowInfo, PreparedView};
use crate::error::{GridError, OverflowError};
use crate::group::GroupSpanIndex;
use crate::id::{DisplayKey, OccurrenceId, SummaryId, ViewRank};
use crate::source::DataSource;
use crate::units::VerticalBand;

/// Rows moved out of the scrolling body, or external rows owned by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PinnedRowSpec {
    Data(OccurrenceId),
    Summary(SummaryId),
}

#[derive(Debug, Default)]
pub(super) struct BodyMap {
    pub(super) excluded_ordinals: Vec<u64>,
    pub(super) top: Vec<PreparedRowInfo>,
    pub(super) bottom: Vec<PreparedRowInfo>,
    pinned_ranks: BTreeMap<DisplayKey, ViewRank>,
    pub(super) spans: Option<GroupSpanIndex>,
}

impl BodyMap {
    pub(super) fn build(
        view: &PreparedView,
        source: &dyn DataSource,
        top: &[PinnedRowSpec],
        bottom: &[PinnedRowSpec],
    ) -> Result<Self, GridError> {
        let mut map = Self::default();
        for (specs, rows) in [(top, &mut map.top), (bottom, &mut map.bottom)] {
            for spec in specs {
                let info = match *spec {
                    PinnedRowSpec::Summary(id) => {
                        PreparedRowInfo::flat(ViewRank(0), DisplayKey::Summary(id), None)
                    }
                    PinnedRowSpec::Data(occurrence) => {
                        let key = DisplayKey::Data(occurrence);
                        let Some(raw) = view.locate_raw_key(key, Some(source)) else {
                            continue;
                        };
                        let Some(info) = view.raw_row_info(raw, Some(source)) else {
                            continue;
                        };
                        if info.key != key {
                            continue;
                        }
                        info
                    }
                };
                if map.pinned_ranks.insert(info.key, ViewRank(0)).is_some() {
                    continue;
                }
                if info.key.is_writable() {
                    map.excluded_ordinals.push(info.rank.0);
                }
                rows.push(info);
            }
        }
        map.excluded_ordinals.sort_unstable();
        let body_count = view.raw_row_count - map.excluded_ordinals.len() as u64;
        let bottom_start = body_count
            .checked_add(map.top.len() as u64)
            .ok_or(OverflowError::RowCountLimit)?;
        bottom_start
            .checked_add(map.bottom.len() as u64)
            .ok_or(OverflowError::RowCountLimit)?;
        for (start, rows) in [(0, &mut map.top), (bottom_start, &mut map.bottom)] {
            for (index, info) in rows.iter_mut().enumerate() {
                info.rank = ViewRank(start + index as u64);
                *map.pinned_ranks.get_mut(&info.key).expect("registered pin") = info.rank;
            }
        }
        if !map.excluded_ordinals.is_empty()
            && let Some(index) = view.group_spans()
        {
            let spans = index
                .spans_by_depth()
                .iter()
                .map(|depth| {
                    depth
                        .iter()
                        .map(|span| {
                            let edge =
                                |raw: ViewRank| ViewRank(raw.0 - map.excluded_before(raw.0) as u64);
                            crate::group::GroupSpan {
                                start_rank: edge(span.start_rank),
                                end_rank: edge(span.end_rank),
                                ..*span
                            }
                        })
                        .collect()
                })
                .collect();
            map.spans = Some(GroupSpanIndex::new(spans)?);
        }
        Ok(map)
    }

    fn excluded_before(&self, raw: u64) -> usize {
        self.excluded_ordinals
            .partition_point(|&excluded| excluded < raw)
    }

    pub(super) fn body_to_raw(&self, body: u64) -> u64 {
        let mut low = 0;
        let mut high = self.excluded_ordinals.len();
        while low < high {
            let mid = low + (high - low) / 2;
            if self.excluded_ordinals[mid] - mid as u64 <= body {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        body + low as u64
    }

    pub(super) fn visual_rank(
        &self,
        key: DisplayKey,
        raw: impl FnOnce() -> Option<ViewRank>,
    ) -> Option<ViewRank> {
        self.pinned_ranks.get(&key).copied().or_else(|| {
            let raw = raw()?.0;
            let before = self.excluded_before(raw);
            (self.excluded_ordinals.get(before) != Some(&raw))
                .then(|| ViewRank(self.top.len() as u64 + (raw - before as u64)))
        })
    }

    pub(super) fn pins(&self, band: VerticalBand) -> &[PreparedRowInfo] {
        match band {
            VerticalBand::PinnedTop => &self.top,
            VerticalBand::PinnedBottom => &self.bottom,
            _ => &[],
        }
    }
}
