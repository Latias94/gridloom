use super::staging::StagedSourceState;
use super::{GridEngine, PrepareDirty};
use crate::{DataSource, DisplayKey, PinnedRowSpec, PlanError, SourceId, VerticalBand, ViewRank};
use alloc::{borrow::Cow, vec::Vec};

#[derive(Debug, Default)]
struct Band {
    specs: Vec<PinnedRowSpec>,
}
impl Band {
    // The ordered slice belongs to the current source. Only summary identities
    // are portable, and a successful switch replaces this entire slice.
    fn summaries(&self) -> impl Iterator<Item = crate::SummaryId> + '_ {
        self.specs.iter().filter_map(|spec| match spec {
            PinnedRowSpec::Summary(id) => Some(*id),
            PinnedRowSpec::Data(_) => None,
        })
    }
    fn replace(&mut self, rows: impl IntoIterator<Item = PinnedRowSpec>) -> bool {
        let mut changed = false;
        let mut count = 0;
        for row in rows {
            changed |= replace_at(&mut self.specs, &mut count, row);
        }
        changed |= count != self.specs.len();
        self.specs.truncate(count);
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
pub(super) struct PinnedAndResidentState {
    bands: [Band; 2],
    keys: Vec<DisplayKey>,
    pub(super) ranks: Vec<ViewRank>,
}
impl PinnedAndResidentState {
    pub(super) fn specs(&self, band: VerticalBand) -> &[PinnedRowSpec] {
        match band {
            VerticalBand::PinnedTop => &self.bands[0].specs,
            VerticalBand::PinnedBottom => &self.bands[1].specs,
            _ => &[],
        }
    }
    pub(super) fn candidate<'a>(
        &'a self,
        staged: Option<&'a StagedSourceState>,
        switched: bool,
    ) -> [Cow<'a, [PinnedRowSpec]>; 2] {
        core::array::from_fn(|i| {
            if let Some(rows) = staged.and_then(|s| [&s.pinned_top, &s.pinned_bottom][i].as_deref())
            {
                Cow::Borrowed(rows)
            } else if switched {
                Cow::Owned(
                    self.bands[i]
                        .summaries()
                        .map(PinnedRowSpec::Summary)
                        .collect(),
                )
            } else {
                Cow::Borrowed(self.bands[i].specs.as_slice())
            }
        })
    }
    pub(super) fn commit(&mut self, staged: StagedSourceState, switched: bool) {
        if switched {
            self.keys.clear();
            self.ranks.clear();
            for band in &mut self.bands {
                band.specs
                    .retain(|spec| matches!(spec, PinnedRowSpec::Summary(_)));
            }
        }
        if let Some(keys) = staged.resident_keys {
            self.keys = keys;
        }
        for (band, next) in self
            .bands
            .iter_mut()
            .zip([staged.pinned_top, staged.pinned_bottom])
        {
            if let Some(next) = next {
                band.specs = next;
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
        if !matches!(band, VerticalBand::PinnedTop | VerticalBand::PinnedBottom) {
            return;
        }
        if let Some(state) = self.staging.touch(source) {
            let slot = if band == VerticalBand::PinnedTop {
                &mut state.pinned_top
            } else {
                &mut state.pinned_bottom
            };
            *slot = Some(rows.into_iter().collect());
        }
    }
    pub fn set_resident_keys_for_source(
        &mut self,
        source: SourceId,
        keys: impl IntoIterator<Item = DisplayKey>,
    ) {
        if let Some(state) = self.staging.touch(source) {
            replace_keys(state.resident_keys.get_or_insert_default(), keys);
        }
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
