use crate::axis::{AnchorMode, RowAxis};
use crate::group::{StickyPushOff, StickyStack, sticky_stack_at};
use crate::id::{DisplayKey, GroupId, ViewRank};
use crate::pipeline::PreparedView;
use crate::source::DataSource;
use crate::units::SubPx;

const SPARSE_NEIGHBOR_LIMIT: u64 = 32;

#[derive(Clone, Copy, Debug)]
pub(super) struct CapturedAnchor {
    pub(super) key: DisplayKey,
    pub(super) rank: ViewRank,
    scroll_y: SubPx,
    intra_offset_subpx: u64,
    sticky_inset_subpx: u64,
    body_occluded: bool,
    outgoing: Option<StickyPushOff>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AnchorViewport {
    pub(crate) body_height: u64,
    pub(crate) max_sticky_depth: u8,
}

impl AnchorViewport {
    pub(crate) fn sticky(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        scroll: u64,
        max_depth: u8,
    ) -> StickyStack {
        sticky_stack_at(
            axis,
            view.group_spans()
                .map_or(&[], |index| index.spans_by_depth()),
            SubPx(scroll),
            self.body_height,
            max_depth,
        )
    }

    pub(super) fn capture(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        scroll_y: SubPx,
        source: Option<&dyn DataSource>,
        cached: Option<CapturedAnchor>,
    ) -> Option<CapturedAnchor> {
        let stack = self.sticky(view, axis, scroll_y.0, self.max_sticky_depth);
        let point = scroll_y.0.saturating_add(stack.sticky_inset_subpx);
        let body_occluded = stack.body_occluded || point >= axis.total_extent().0;
        let (rank, intra) = axis.locate(if body_occluded {
            scroll_y
        } else {
            SubPx(point)
        })?;
        let rank = view.body_to_visual(ViewRank(rank))?;
        let key = view
            .row_info_validated(rank, source)
            .map(|info| info.key)
            .or_else(|| view.display_key_at(rank))?;
        let key = cached
            .filter(|old| {
                source.is_none()
                    && view.is_identity_flat()
                    && matches!(key, DisplayKey::Gap { .. })
                    && old.rank == rank
                    && old.scroll_y == scroll_y
            })
            .map_or(key, |old| old.key);
        Some(CapturedAnchor {
            key,
            rank,
            scroll_y,
            intra_offset_subpx: intra.0,
            sticky_inset_subpx: stack.sticky_inset_subpx,
            body_occluded,
            outgoing: stack.outgoing,
        })
    }

    pub(super) fn restore(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        scroll_y: SubPx,
        mode: AnchorMode,
        anchor: Option<(ViewRank, CapturedAnchor)>,
    ) -> SubPx {
        let maximum = axis.total_extent().0.saturating_sub(self.body_height);
        let current = scroll_y.0.min(maximum);
        let desired = match mode {
            AnchorMode::FollowTail => maximum,
            AnchorMode::ThumbDrag | AnchorMode::ExplicitJump => current,
            AnchorMode::Anchor => anchor
                .and_then(|(rank, anchor)| {
                    let rank = view.visual_to_body(rank)?;
                    let intra = anchor
                        .intra_offset_subpx
                        .min(u64::from(axis.height_at(rank.0)? - 1));
                    let point = axis.prefix(rank.0)?.0 + intra;
                    if anchor.body_occluded
                        || self.max_sticky_depth == 0
                        || view.group_spans().is_none()
                    {
                        return Some(point.min(maximum));
                    }
                    Some(self.restore_visible_point(view, axis, point, maximum, anchor))
                })
                .unwrap_or(current),
        };
        SubPx(desired)
    }

    /// Align the point with the exposed body, or its own sticky slot. At a push-off
    /// plateau the last matching scroll puts the incoming header in its final slot.
    pub(crate) fn offset_for_rank(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        rank: ViewRank,
        intra: SubPx,
    ) -> Option<SubPx> {
        let point = axis
            .prefix(rank.0)?
            .0
            .checked_add(intra.0.min(u64::from(axis.height_at(rank.0)? - 1)))?;
        let limit = point.min(axis.total_extent().0.saturating_sub(self.body_height));
        if self.max_sticky_depth == 0 || view.group_spans().is_none() {
            return Some(SubPx(limit));
        }
        let past = |scroll: u64| {
            let stack = self.sticky(view, axis, scroll, self.max_sticky_depth);
            let inset = stack
                .layers()
                .iter()
                .find(|layer| layer.rank == rank)
                .map_or(stack.sticky_inset_subpx, |layer| layer.clip_start_subpx);
            scroll.saturating_add(inset) > point
        };
        Some(SubPx(if past(limit) {
            first_scroll(0, limit, past).saturating_sub(1)
        } else {
            limit
        }))
    }

    pub(crate) fn reveal_rank(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        rank: ViewRank,
        current: SubPx,
    ) -> Option<SubPx> {
        let start = axis.prefix(rank.0)?.0;
        let height = u64::from(axis.height_at(rank.0)?);
        let bottom_aligned = (start + height).saturating_sub(self.body_height);
        let current = current
            .0
            .min(axis.total_extent().0.saturating_sub(self.body_height));
        if self.max_sticky_depth == 0 || view.group_spans().is_none() {
            return Some(SubPx(current.max(bottom_aligned).min(start)));
        }
        let candidate = current.max(bottom_aligned);
        // Full visibility requires the bottom edge inside the viewport and the top
        // below the stack. A complete sticky copy also satisfies both conditions.
        let obscured = |scroll: u64| {
            let stack = self.sticky(view, axis, scroll, self.max_sticky_depth);
            if let Some(layer) = stack.layers().iter().find(|layer| layer.rank == rank) {
                return layer.clip_end_subpx - layer.clip_start_subpx < height;
            }
            scroll.saturating_add(stack.sticky_inset_subpx) > start
        };
        if !obscured(candidate) {
            return Some(SubPx(candidate));
        }
        if candidate > bottom_aligned && !obscured(bottom_aligned) {
            return Some(SubPx(first_scroll(bottom_aligned, candidate, obscured) - 1));
        }
        // The row cannot fit even at its earliest bottom-aligned position.
        self.offset_for_rank(view, axis, rank, SubPx::ZERO)
    }

    fn restore_visible_point(
        self,
        view: &PreparedView,
        axis: &RowAxis,
        point: u64,
        maximum: u64,
        anchor: CapturedAnchor,
    ) -> u64 {
        let at = |scroll| self.sticky(view, axis, scroll, self.max_sticky_depth);
        let guess = point.saturating_sub(anchor.sticky_inset_subpx).min(maximum);
        let guess_stack = at(guess);
        if guess.saturating_add(guess_stack.sticky_inset_subpx) == point
            && guess_stack.outgoing == anchor.outgoing
        {
            return guess;
        }
        if let Some(outgoing) = anchor.outgoing
            && let Some((preceding, end)) = outgoing_edges(view, axis, outgoing.id)
            && end == point
        {
            let phase = end
                .saturating_sub(preceding.saturating_add(outgoing.outgoing_visible_subpx))
                .min(maximum);
            let phase_stack = at(phase);
            if phase_stack.outgoing == Some(outgoing)
                && phase.saturating_add(phase_stack.sticky_inset_subpx) == point
            {
                return phase;
            }
        }
        let exposed = |scroll: u64| scroll.saturating_add(at(scroll).sticky_inset_subpx);
        let exposed_guess = guess.saturating_add(guess_stack.sticky_inset_subpx);
        if exposed_guess == point {
            return guess;
        }
        let (start, end) = if exposed_guess < point {
            (guess, maximum)
        } else {
            (0, guess)
        };
        let low = first_scroll(start, end, |scroll| exposed(scroll) >= point);
        let left = low.saturating_sub(1);
        if exposed(left).abs_diff(point) < exposed(low).abs_diff(point) {
            left
        } else {
            low
        }
    }
}

// The upper bound is known to satisfy the predicate, or is the clamped limit.
fn first_scroll(mut low: u64, mut high: u64, reached: impl Fn(u64) -> bool) -> u64 {
    while low < high {
        let mid = low + (high - low) / 2;
        if reached(mid) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

fn outgoing_edges(view: &PreparedView, axis: &RowAxis, id: GroupId) -> Option<(u64, u64)> {
    let visual_rank = view.locate_display_key(DisplayKey::Group(id))?;
    let depth = view.row_info(visual_rank, None)?.group_depth;
    let rank = view.visual_to_body(visual_rank)?;
    let spans = view
        .group_spans()?
        .spans_by_depth()
        .get(usize::from(depth))?;
    let idx = spans.partition_point(|span| span.start_rank < rank);
    let span = spans.get(idx)?;
    if span.id != id {
        return None;
    }
    let mut preceding = 0_u64;
    let mut parent = view.group_node(id)?.parent;
    while let Some(id) = parent {
        let rank = view.locate_display_key(DisplayKey::Group(id))?;
        preceding =
            preceding.checked_add(u64::from(axis.height_at(view.visual_to_body(rank)?.0)?))?;
        parent = view.group_node(id)?.parent;
    }
    Some((preceding, axis.prefix(span.end_rank.0)?.0))
}

fn resolve_key(
    view: &PreparedView,
    key: DisplayKey,
    source: Option<&dyn DataSource>,
) -> Option<ViewRank> {
    let rank = view.locate_key_with_source(key, source)?;
    view.visual_to_body(rank).map(|_| rank)
}

pub(super) fn resolve_in_previous(
    previous: &PreparedView,
    next: &PreparedView,
    source: &dyn DataSource,
    anchor: CapturedAnchor,
) -> Option<(ViewRank, CapturedAnchor)> {
    let resolve = |key| resolve_key(next, key, Some(source)).map(|rank| (rank, anchor));
    if let Some(ordinal) = previous.source_ordinal(anchor.rank)
        && let Some(rank) = next.locate_identity_at_ordinal(anchor.key, ordinal, source)
        && next.visual_to_body(rank).is_some()
    {
        return Some((rank, anchor));
    }
    if let Some(resolved) = resolve(anchor.key) {
        return Some(resolved);
    }
    let limit = if previous.is_identity_flat() || previous.remote_tree_segments().is_some() {
        previous.body_count().min(SPARSE_NEIGHBOR_LIMIT)
    } else {
        previous.body_count()
    };
    let lease = previous.validate_lease(source).is_ok().then_some(source);
    for distance in 1..=limit {
        let ranks = [
            anchor.rank.0.checked_add(distance),
            anchor.rank.0.checked_sub(distance),
        ];
        for rank in ranks.into_iter().flatten() {
            if previous.visual_to_body(ViewRank(rank)).is_some()
                && let Some(info) = previous.row_info(ViewRank(rank), lease)
                && let Some(resolved) = resolve(info.key)
            {
                return Some(resolved);
            }
        }
    }
    let end = next
        .body_start()
        .checked_add(next.body_count().checked_sub(1)?)?;
    let rank = anchor.rank.0.clamp(next.body_start(), end);
    Some((ViewRank(rank), anchor))
}

pub(super) fn resolve_for_height(
    view: &PreparedView,
    source: Option<&dyn DataSource>,
    anchor: CapturedAnchor,
) -> (ViewRank, CapturedAnchor) {
    (
        resolve_key(view, anchor.key, source).unwrap_or(anchor.rank),
        anchor,
    )
}
