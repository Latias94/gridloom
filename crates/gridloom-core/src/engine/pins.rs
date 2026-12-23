use super::{GridEngine, PrepareDirty};
use crate::{
    DataSource, DisplayKey, OccurrenceId, PinnedRowSpec, PlanError, SourceId, SummaryId,
    VerticalBand, ViewRank,
};
use alloc::{collections::BTreeMap, vec::Vec};

#[derive(Debug, Default)]
struct Band {
    summaries: Vec<(usize, SummaryId)>,
    data: Vec<OccurrenceId>,
}
impl Band {
    fn rows(&self, switched: bool) -> Vec<PinnedRowSpec> {
        let mut summaries = self.summaries.iter().peekable();
        let mut rows =
            Vec::with_capacity(self.summaries.len() + if switched { 0 } else { self.data.len() });
        if !switched {
            for &occ in &self.data {
                while let Some(&(_, id)) = summaries.next_if(|&&(i, _)| i == rows.len()) {
                    rows.push(PinnedRowSpec::Summary(id));
                }
                rows.push(PinnedRowSpec::Data(occ));
            }
        }
        rows.extend(summaries.map(|&(_, id)| PinnedRowSpec::Summary(id)));
        rows
    }
    fn replace(&mut self, rows: impl IntoIterator<Item = PinnedRowSpec>) -> bool {
        let mut changed = false;
        let mut data = 0;
        let mut summaries = 0;
        for (i, row) in rows.into_iter().enumerate() {
            match row {
                PinnedRowSpec::Data(occ) => changed |= replace_at(&mut self.data, &mut data, occ),
                PinnedRowSpec::Summary(id) => {
                    changed |= replace_at(&mut self.summaries, &mut summaries, (i, id));
                }
            }
        }
        changed |= data != self.data.len() || summaries != self.summaries.len();
        self.data.truncate(data);
        self.summaries.truncate(summaries);
        changed
    }
}
fn replace_at<T: PartialEq>(items: &mut Vec<T>, index: &mut usize, value: T) -> bool {
    let changed = items.get(*index) != Some(&value);
    if *index == items.len() {
        items.push(value);
    } else {
        items[*index] = value;
    }
    *index += 1;
    changed
}
fn replace_keys(items: &mut Vec<DisplayKey>, keys: impl IntoIterator<Item = DisplayKey>) {
    items.clear();
    items.extend(keys);
}
#[derive(Debug, Default)]
struct Staged {
    bands: [Option<Band>; 2],
    keys: Option<Vec<DisplayKey>>,
}
#[derive(Debug, Default)]
pub(super) struct PinnedAndResidentState {
    bands: [Band; 2],
    keys: Vec<DisplayKey>,
    pub(super) ranks: Vec<ViewRank>,
    staged: BTreeMap<SourceId, Staged>,
}
impl PinnedAndResidentState {
    pub(super) fn candidate(&self, id: SourceId, switched: bool) -> [Vec<PinnedRowSpec>; 2] {
        core::array::from_fn(
            |i| match self.staged.get(&id).and_then(|s| s.bands[i].as_ref()) {
                Some(band) => band.rows(false),
                None => self.bands[i].rows(switched),
            },
        )
    }
    pub(super) fn commit(&mut self, id: SourceId, switched: bool) {
        if switched {
            self.keys.clear();
            self.ranks.clear();
            for band in &mut self.bands {
                band.data.clear();
            }
        }
        if let Some(staged) = self.staged.remove(&id) {
            if let Some(keys) = staged.keys {
                self.keys = keys;
            }
            for (band, next) in self.bands.iter_mut().zip(staged.bands) {
                if let Some(next) = next {
                    *band = next;
                }
            }
        }
    }
}
impl GridEngine {
    /// Stages the top band for the next successful [`Self::prepare`]. Top wins over bottom.
    /// Pinning data in a flat identity view requires `DataSource::locate_row`, or a row ID
    /// equal to the source ordinal. A pin outside the prepared row order is omitted.
    pub fn set_pinned_top_rows(&mut self, rows: impl IntoIterator<Item = PinnedRowSpec>) {
        self.set_pinned_rows(0, rows);
    }

    /// Stages the bottom band for the next successful [`Self::prepare`].
    pub fn set_pinned_bottom_rows(&mut self, rows: impl IntoIterator<Item = PinnedRowSpec>) {
        self.set_pinned_rows(1, rows);
    }

    fn set_pinned_rows(&mut self, band: usize, rows: impl IntoIterator<Item = PinnedRowSpec>) {
        if self.pins.bands[band].replace(rows) {
            self.dirty |= PrepareDirty::ORDER;
        }
    }
    /// Replaces the selected band when this source is next prepared successfully.
    pub fn set_pinned_rows_for_source(
        &mut self,
        source: SourceId,
        band: VerticalBand,
        rows: impl IntoIterator<Item = PinnedRowSpec>,
    ) {
        let index = match band {
            VerticalBand::PinnedTop => 0,
            VerticalBand::PinnedBottom => 1,
            _ => return,
        };
        self.pins.staged.entry(source).or_default().bands[index]
            .get_or_insert_default()
            .replace(rows);
    }
    pub fn set_resident_keys_for_source(
        &mut self,
        source: SourceId,
        keys: impl IntoIterator<Item = DisplayKey>,
    ) {
        replace_keys(
            self.pins
                .staged
                .entry(source)
                .or_default()
                .keys
                .get_or_insert_default(),
            keys,
        );
    }
    /// Keeps additional body rows in projected buffers without changing their position or clip.
    /// Identity-flat data keys that need a read lease resolve at the next [`Self::prepare`].
    pub fn set_resident_keys(&mut self, keys: impl IntoIterator<Item = DisplayKey>) {
        replace_keys(&mut self.pins.keys, keys);
        self.refresh_resident_ranks(None);
        self.frame_id = self.frame_id.saturating_add(1);
    }

    /// Resolves host residents immediately, including identity-flat data keys.
    pub fn set_resident_keys_with_source(
        &mut self,
        source: &dyn DataSource,
        keys: impl IntoIterator<Item = DisplayKey>,
    ) -> Result<(), PlanError> {
        self.prepared()
            .ok_or(PlanError::DirtyView)?
            .validate_lease(source)?;
        replace_keys(&mut self.pins.keys, keys);
        self.refresh_resident_ranks(Some(source));
        self.frame_id = self.frame_id.saturating_add(1);
        Ok(())
    }

    pub(super) fn refresh_resident_ranks(&mut self, source: Option<&dyn DataSource>) {
        self.pins.ranks.clear();
        if let Some(view) = self.dataset.prepared() {
            self.pins.ranks.extend(
                self.pins.keys.iter().filter_map(|&key| {
                    view.visual_to_body(view.locate_key_with_source(key, source)?)
                }),
            );
            self.pins.ranks.sort_unstable();
            self.pins.ranks.dedup();
        }
    }
}
