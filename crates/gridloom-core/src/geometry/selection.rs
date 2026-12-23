use super::projection::Projection;
use super::{BorderEdges, SelectionFragment, Vec};
use crate::selection::CellRange;

pub(super) fn project_selection_ranges(
    projection: &Projection<'_>,
    stack: &[CellRange],
    active: Option<CellRange>,
    out: &mut Vec<SelectionFragment>,
) {
    let input = projection.input;
    let direction = input.viewport.direction;
    let scale = input.viewport.scale;
    let columns = input.columns;
    for (range_index, range) in stack.iter().copied().chain(active).enumerate() {
        for strip in &projection.strips {
            let Some(axis) = strip.axis else { continue };
            let first = range
                .row_start
                .saturating_sub(strip.visual_start)
                .min(axis.len());
            let end = range
                .row_end
                .saturating_sub(strip.visual_start)
                .min(axis.len());
            if first >= end {
                continue;
            }
            let y = strip.local_span(axis.prefix(first).unwrap().0, axis.prefix(end).unwrap().0);
            let clip_y = y.clipped(strip.clip);
            let top = first + strip.visual_start == range.row_start && y.start == clip_y.start;
            let bottom = end + strip.visual_start == range.row_end && y.end == clip_y.end;
            for pane in &projection.panes {
                let first = (range.col_start as usize).max(pane.display.start);
                let end = (range.col_end as usize).min(pane.display.end);
                if first >= end {
                    continue;
                }
                let first_display = columns.visual_to_display(first, direction).unwrap();
                let last_display = columns.visual_to_display(end - 1, direction).unwrap();
                let x = pane.local_span(
                    columns.edges[first_display.min(last_display)],
                    columns.edges[first_display.max(last_display) + 1],
                );
                let clip_x = x.clipped(pane.clip);
                let phys_rect = clip_x.snapped_rect(clip_y, scale);
                if phys_rect.is_empty() {
                    continue;
                }
                let mut borders = BorderEdges::NONE;
                for (draw, edge) in [
                    (top, BorderEdges::TOP),
                    (bottom, BorderEdges::BOTTOM),
                    (
                        first == range.col_start as usize && x.start == clip_x.start,
                        BorderEdges::LEFT,
                    ),
                    (
                        end == range.col_end as usize && x.end == clip_x.end,
                        BorderEdges::RIGHT,
                    ),
                ] {
                    if draw {
                        borders = borders.union(edge);
                    }
                }
                out.push(SelectionFragment {
                    range_index,
                    active: range_index == stack.len(),
                    pin: pane.pin,
                    band: strip.band,
                    phys_rect,
                    borders,
                });
            }
        }
    }
}
