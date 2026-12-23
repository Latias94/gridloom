//! Column schema, multi-level header compilation, and breakpoint width solver.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::ops::BitOr;

use crate::error::{GridError, OverflowError, TopologyError};
use crate::id::{ColId, FieldId, HeaderId};
use crate::units::{LayoutDirection, PinZone, SubPx};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidthPolicy {
    Fixed(u32),
    Flex {
        weight: u16,
    },
    /// Uses the clamped fallback until the host calls `set_measured_column_width`.
    /// A live drag takes priority over a manual width, which takes priority over
    /// a measurement. Only manual widths are persisted in layout snapshots.
    Auto {
        fallback_subpx: u32,
    },
}

/// Column capabilities and host hints.
///
/// - **Engine-enforced** flags gate sort toggles (`SORTABLE`), resize handles
///   (`RESIZABLE`) and editing (`EDITABLE`).
/// - **Engine-assisted** flags identify tree disclosure (`TREE_PRIMARY`) and
///   columns whose solved widths affect row measurements (`HEIGHT_DRIVING`).
/// - **Host metadata** includes `FILTERABLE`, `GROUPABLE`, `REORDERABLE`, `PINNABLE`
///   and `HIDDEN_BY_DEFAULT`. Hosts translate these hints into controls and initial
///   visibility. Explicit layout and query APIs accept programmatic changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColumnFlags(pub u16);

impl ColumnFlags {
    pub const NONE: Self = Self(0);
    pub const SORTABLE: Self = Self(1 << 0);
    pub const FILTERABLE: Self = Self(1 << 1);
    pub const EDITABLE: Self = Self(1 << 2);
    pub const RESIZABLE: Self = Self(1 << 3);
    pub const REORDERABLE: Self = Self(1 << 4);
    pub const TREE_PRIMARY: Self = Self(1 << 5);
    pub const HEIGHT_DRIVING: Self = Self(1 << 6);
    pub const GROUPABLE: Self = Self(1 << 7);
    pub const PINNABLE: Self = Self(1 << 8);
    pub const HIDDEN_BY_DEFAULT: Self = Self(1 << 9);

    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl BitOr for ColumnFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    pub id: ColId,
    pub field: FieldId,
    pub width: WidthPolicy,
    pub min_subpx: u32,
    pub max_subpx: u32,
    pub pin: PinZone,
    pub visible: bool,
    pub pin_priority: u16,
    pub flags: ColumnFlags,
    pub format_id: u16,
    pub compare_id: u16,
    pub editor_id: Option<u16>,
}

impl ColumnDef {
    pub fn validate(&self) -> Result<(), TopologyError> {
        let positive = match self.width {
            WidthPolicy::Fixed(width)
            | WidthPolicy::Auto {
                fallback_subpx: width,
            } => width > 0,
            WidthPolicy::Flex { weight } => weight > 0,
        };
        if self.min_subpx == 0 || self.min_subpx > self.max_subpx || !positive {
            return Err(TopologyError::InvalidColumnSize(self.id));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnGroup {
    pub id: HeaderId,
    pub children: Vec<ColumnGroupChild>,
}

impl Drop for ColumnGroup {
    fn drop(&mut self) {
        let mut stack = core::mem::take(&mut self.children);
        while let Some(child) = stack.pop() {
            if let ColumnGroupChild::Group(mut group) = child {
                stack.append(&mut group.children);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnGroupChild {
    Leaf(ColId),
    Group(ColumnGroup),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderKind {
    Group(HeaderId),
    Leaf(ColId),
    Placeholder(ColId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderSpan {
    pub kind: HeaderKind,
    pub pin: PinZone,
    pub col_start: u32,
    pub col_end: u32,
    pub depth: u16,
    pub row_span: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledHeaders {
    pub depth: u16,
    pub rows: Vec<Vec<HeaderSpan>>,
}

#[derive(Clone, Copy)]
struct GroupNode {
    id: HeaderId,
    parent: Option<usize>,
    level: usize,
}

/// Compiles the header tree against visible columns in display order.
/// Column positions and leaf depths must fit the corresponding span fields.
pub fn compile_headers(
    visible_leaves: &[(ColId, PinZone)],
    groups: &[ColumnGroup],
) -> Result<CompiledHeaders, TopologyError> {
    let schema: Vec<ColId> = visible_leaves.iter().map(|&(id, _)| id).collect();
    compile_headers_for_schema(&schema, visible_leaves, groups)
}

/// Validates `groups` against the complete schema `all_schema_cols`, then compiles header
/// spans strictly over `visible_leaves` so hiding a grouped column cleanly prunes its span
/// without failing validation.
pub fn compile_headers_for_schema(
    all_schema_cols: &[ColId],
    visible_leaves: &[(ColId, PinZone)],
    groups: &[ColumnGroup],
) -> Result<CompiledHeaders, TopologyError> {
    let mut parents: BTreeMap<ColId, Option<usize>> = BTreeMap::new();
    for &id in all_schema_cols {
        if parents.insert(id, None).is_some() {
            return Err(TopologyError::DuplicateColumn(id));
        }
    }
    let mut visible_set = BTreeSet::new();
    for (index, &(id, _)) in visible_leaves.iter().enumerate() {
        if u32::try_from(index + 1).is_err() {
            return Err(TopologyError::InvalidColumnSize(id));
        }
        if !visible_set.insert(id) {
            return Err(TopologyError::DuplicateColumn(id));
        }
        if !parents.contains_key(&id) {
            return Err(TopologyError::UnknownGroupLeaf(id));
        }
    }

    let mut depth = u16::from(!visible_leaves.is_empty());
    let mut group_ids = BTreeSet::new();
    let mut nodes: Vec<GroupNode> = Vec::new();
    let mut pending: Vec<_> = groups.iter().rev().map(|group| (group, None)).collect();
    while let Some((group, parent)) = pending.pop() {
        if !group_ids.insert(group.id) {
            return Err(TopologyError::DuplicateHeaderGroup(group.id));
        }
        let level = parent.map_or(0, |index: usize| nodes[index].level + 1);
        let node = nodes.len();
        nodes.push(GroupNode {
            id: group.id,
            parent,
            level,
        });
        for child in group.children.iter().rev() {
            match child {
                ColumnGroupChild::Group(child) => pending.push((child, Some(node))),
                ColumnGroupChild::Leaf(id) => {
                    let entry = parents
                        .get_mut(id)
                        .ok_or(TopologyError::UnknownGroupLeaf(*id))?;
                    if entry.replace(node).is_some() {
                        return Err(TopologyError::RepeatedGroupLeaf(*id));
                    }
                    if visible_set.contains(id) {
                        let leaf_depth = u16::try_from(level + 2)
                            .map_err(|_| TopologyError::InvalidColumnSize(*id))?;
                        depth = depth.max(leaf_depth);
                    }
                }
            }
        }
    }

    let mut rows: Vec<Vec<HeaderSpan>> = (0..depth).map(|_| Vec::new()).collect();
    for (index, &(id, pin)) in visible_leaves.iter().enumerate() {
        let col_start = index as u32;
        let mut ancestor = parents[&id];
        let leaf_level = ancestor.map_or(0, |node| nodes[node].level as u16 + 1);
        while let Some(node) = ancestor {
            let group = nodes[node];
            let row = &mut rows[group.level];
            let kind = HeaderKind::Group(group.id);
            if let Some(span) = row.last_mut()
                && span.kind == kind
                && span.pin == pin
                && span.col_end == col_start
            {
                span.col_end += 1;
            } else {
                row.push(HeaderSpan {
                    kind,
                    pin,
                    col_start,
                    col_end: col_start + 1,
                    depth: group.level as u16,
                    row_span: 1,
                });
            }
            ancestor = group.parent;
        }
        for level in leaf_level..depth {
            let (kind, row_span) = if level == leaf_level {
                (HeaderKind::Leaf(id), depth - level)
            } else {
                (HeaderKind::Placeholder(id), 0)
            };
            rows[usize::from(level)].push(HeaderSpan {
                kind,
                pin,
                col_start,
                col_end: col_start + 1,
                depth: level,
                row_span,
            });
        }
    }
    Ok(CompiledHeaders { depth, rows })
}

/// Iteratively prunes leaves absent from `valid_ids` and drops any header groups that become empty.
pub(crate) fn prune_header_groups(
    groups: &[ColumnGroup],
    valid_ids: &BTreeSet<ColId>,
) -> Vec<ColumnGroup> {
    enum Frame<'a> {
        Enter(&'a ColumnGroup),
        Leaf(ColId),
        Exit { id: HeaderId, children_start: usize },
    }

    let mut stack = Vec::new();
    let mut children_stack: Vec<ColumnGroupChild> = Vec::new();
    let mut pruned = Vec::new();
    for group in groups {
        stack.push(Frame::Enter(group));
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(group) => {
                    let children_start = children_stack.len();
                    stack.push(Frame::Exit {
                        id: group.id,
                        children_start,
                    });
                    for child in group.children.iter().rev() {
                        match child {
                            ColumnGroupChild::Leaf(col_id) => {
                                if valid_ids.contains(col_id) {
                                    stack.push(Frame::Leaf(*col_id));
                                }
                            }
                            ColumnGroupChild::Group(child_group) => {
                                stack.push(Frame::Enter(child_group));
                            }
                        }
                    }
                }
                Frame::Leaf(col_id) => {
                    children_stack.push(ColumnGroupChild::Leaf(col_id));
                }
                Frame::Exit { id, children_start } => {
                    let children: Vec<_> = children_stack.drain(children_start..).collect();
                    if !children.is_empty() {
                        let rebuilt = ColumnGroup { id, children };
                        if stack.is_empty() {
                            pruned.push(rebuilt);
                        } else {
                            children_stack.push(ColumnGroupChild::Group(rebuilt));
                        }
                    }
                }
            }
        }
    }
    pruned
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SolvedColumn {
    pub col_id: ColId,
    pub field: FieldId,
    pub effective_pin: PinZone,
    pub width_subpx: u32,
    pub display_index: u32,
    pub schema_index: usize,
    pub resizable: bool,
}

/// Visible columns and their cumulative edges in left, center, right order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolvedColumns {
    pub cols: Vec<SolvedColumn>,
    pub edges: Vec<u64>,
    pub left_count: usize,
    pub center_end: usize,
    pub left_width: SubPx,
    pub center_width: SubPx,
    pub right_width: SubPx,
    pub total_width: SubPx,
}

impl SolvedColumns {
    pub fn col_index_by_id(&self, id: ColId) -> Option<usize> {
        self.cols.iter().position(|column| column.col_id == id)
    }

    /// Maps logical pane order to physical left-to-right order in constant time.
    pub fn display_to_visual(
        &self,
        display_col: usize,
        direction: LayoutDirection,
    ) -> Option<usize> {
        if display_col >= self.cols.len() {
            return None;
        }
        if direction == LayoutDirection::Rtl
            && (self.left_count..self.center_end).contains(&display_col)
        {
            Some(self.left_count + (self.center_end - 1 - display_col))
        } else {
            Some(display_col)
        }
    }

    /// Maps physical left-to-right order to logical pane order in constant time.
    pub fn visual_to_display(
        &self,
        visual_col: usize,
        direction: LayoutDirection,
    ) -> Option<usize> {
        self.display_to_visual(visual_col, direction)
    }
}

/// Controls whether pinned columns are demoted to the center pane when the viewport is narrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PinDemotionPolicy {
    /// Demotes lowest-priority pinned columns until at least this center pane width remains.
    PreserveCenter(u64),
    /// Keeps every pinned column in its configured pin zone and clips overlapping panes to the
    /// viewport (left pane takes precedence over right pane). When a pinned column's resize edge
    /// falls outside its visible clip interval, no interactive resize handle is projected for it
    /// until the viewport widens or widths change programmatically.
    Never,
}

impl Default for PinDemotionPolicy {
    fn default() -> Self {
        Self::PreserveCenter(crate::layout_state::DEFAULT_MIN_CENTER_SUBPX)
    }
}

#[derive(Clone, Copy)]
struct WidthCandidate<'a> {
    def: &'a ColumnDef,
    schema_index: usize,
    width: u32,
    pin: PinZone,
    weight: u16,
}

/// Solves visible widths together, then reduces the set of pins to fit the viewport.
/// Manual widths are clamped like fixed widths. Pane order is stable within each zone.
pub fn solve_column_widths(
    cols: &[ColumnDef],
    viewport_width_subpx: u64,
    min_center_subpx: u64,
    manual_overrides: &[(ColId, u32)],
) -> Result<SolvedColumns, GridError> {
    solve_column_widths_with_policy(
        cols,
        viewport_width_subpx,
        PinDemotionPolicy::PreserveCenter(min_center_subpx),
        manual_overrides,
    )
}

/// Solves visible widths together and applies `policy` to pinned columns.
/// Manual widths are clamped like fixed widths. Pane order is stable within each zone.
pub fn solve_column_widths_with_policy(
    cols: &[ColumnDef],
    viewport_width_subpx: u64,
    policy: PinDemotionPolicy,
    manual_overrides: &[(ColId, u32)],
) -> Result<SolvedColumns, GridError> {
    let mut ids = BTreeSet::new();
    let mut overrides = BTreeMap::new();
    overrides.extend(manual_overrides.iter().copied());
    let mut candidates = Vec::new();
    for (schema_index, def) in cols.iter().enumerate() {
        if !ids.insert(def.id) {
            return Err(TopologyError::DuplicateColumn(def.id).into());
        }
        def.validate()?;
        if !def.visible {
            continue;
        }
        let (width, weight) = match (overrides.get(&def.id), def.width) {
            (Some(&width), _)
            | (
                None,
                WidthPolicy::Fixed(width)
                | WidthPolicy::Auto {
                    fallback_subpx: width,
                },
            ) => (width, 0),
            (None, WidthPolicy::Flex { weight }) => (def.min_subpx, weight),
        };
        candidates.push(WidthCandidate {
            def,
            schema_index,
            width: width.clamp(def.min_subpx, def.max_subpx),
            pin: def.pin,
            weight,
        });
    }
    // Both the number of visible columns and each width fit u32, so their sum fits u64.
    u32::try_from(candidates.len()).map_err(|_| OverflowError::TotalExtentOverflow)?;
    solve_flex(&mut candidates, viewport_width_subpx);
    if let PinDemotionPolicy::PreserveCenter(min_center_subpx) = policy {
        demote_pins(
            &mut candidates,
            viewport_width_subpx.saturating_sub(min_center_subpx),
        );
    }
    candidates.sort_by_key(|column| column.pin);

    let left_count = candidates.partition_point(|column| column.pin == PinZone::Left);
    let center_end = candidates.partition_point(|column| column.pin != PinZone::Right);
    let edge_count = candidates
        .len()
        .checked_add(1)
        .ok_or(OverflowError::TotalExtentOverflow)?;
    let mut edges = Vec::with_capacity(edge_count);
    let mut cols = Vec::with_capacity(candidates.len());
    let mut total = 0_u64;
    edges.push(total);
    for (display_index, candidate) in candidates.into_iter().enumerate() {
        total = total
            .checked_add(u64::from(candidate.width))
            .ok_or(OverflowError::TotalExtentOverflow)?;
        edges.push(total);
        cols.push(SolvedColumn {
            col_id: candidate.def.id,
            field: candidate.def.field,
            effective_pin: candidate.pin,
            width_subpx: candidate.width,
            display_index: display_index as u32,
            schema_index: candidate.schema_index,
            resizable: candidate.def.flags.contains(ColumnFlags::RESIZABLE),
        });
    }
    let left = edges[left_count];
    let right_start = edges[center_end];
    Ok(SolvedColumns {
        cols,
        edges,
        left_count,
        center_end,
        left_width: SubPx(left),
        center_width: SubPx(right_start - left),
        right_width: SubPx(total - right_start),
        total_width: SubPx(total),
    })
}

fn demote_pins(columns: &mut [WidthCandidate<'_>], budget: u64) {
    let mut pinned_width: u64 = columns
        .iter()
        .filter(|column| column.pin != PinZone::Center)
        .map(|column| u64::from(column.width))
        .sum();
    if pinned_width <= budget {
        return;
    }
    let mut pinned: Vec<_> = columns
        .iter_mut()
        .filter(|column| column.pin != PinZone::Center)
        .collect();
    pinned.sort_unstable_by_key(|column| (column.def.pin_priority, Reverse(column.def.id)));
    for column in pinned {
        pinned_width -= u64::from(column.width);
        column.pin = PinZone::Center;
        if pinned_width <= budget {
            break;
        }
    }
}

#[derive(Clone, Copy)]
struct Breakpoint {
    width: u32,
    weight: u16,
    starts: bool,
}

fn solve_flex(columns: &mut [WidthCandidate<'_>], viewport: u64) {
    let mut fixed = 0;
    let mut minimum = 0;
    let mut maximum = 0;
    for column in &*columns {
        if column.weight == 0 {
            fixed += u64::from(column.width);
        } else {
            minimum += u64::from(column.def.min_subpx);
            maximum += u64::from(column.def.max_subpx);
        }
    }
    let target = viewport.saturating_sub(fixed);
    if target <= minimum {
        return;
    }
    if target >= maximum {
        for column in columns.iter_mut().filter(|column| column.weight != 0) {
            column.width = column.def.max_subpx;
        }
        return;
    }

    let (numerator, denominator) = flex_lambda(columns, minimum, target);
    let mut remaining = target;
    let mut fractions = Vec::new();
    for (index, column) in columns
        .iter_mut()
        .enumerate()
        .filter(|(_, column)| column.weight != 0)
    {
        let scaled = (numerator * u128::from(column.weight)).clamp(
            u128::from(column.def.min_subpx) * denominator,
            u128::from(column.def.max_subpx) * denominator,
        );
        column.width = (scaled / denominator) as u32;
        remaining -= u64::from(column.width);
        let remainder = scaled % denominator;
        if remainder != 0 {
            fractions.push((Reverse(remainder), column.def.id, index));
        }
    }
    fractions.sort_unstable();
    for (_, _, index) in fractions.into_iter().take(remaining as usize) {
        columns[index].width += 1;
    }
}

fn flex_lambda(columns: &[WidthCandidate<'_>], minimum: u64, target: u64) -> (u128, u128) {
    let mut breakpoints = Vec::new();
    for column in columns
        .iter()
        .filter(|column| column.weight != 0 && column.def.min_subpx < column.def.max_subpx)
    {
        breakpoints.push(Breakpoint {
            width: column.def.min_subpx,
            weight: column.weight,
            starts: true,
        });
        breakpoints.push(Breakpoint {
            width: column.def.max_subpx,
            weight: column.weight,
            starts: false,
        });
    }
    breakpoints.sort_unstable_by(|a, b| {
        (u128::from(a.width) * u128::from(b.weight))
            .cmp(&(u128::from(b.width) * u128::from(a.weight)))
    });

    // Between breakpoints the sum of clamped widths is constant + slope * lambda.
    let mut constant = u128::from(minimum);
    let mut slope = 0;
    let target = u128::from(target);
    for event in breakpoints {
        let width = u128::from(event.width);
        let weight = u128::from(event.weight);
        if slope != 0 && target * weight <= constant * weight + slope * width {
            return (target - constant, slope);
        }
        if event.starts {
            constant -= width;
            slope += weight;
        } else {
            constant += width;
            slope -= weight;
        }
    }
    unreachable!("the target is strictly between the sum of minima and the sum of maxima")
}

/// Moves the trailing divider of `col_idx`, compensating in following columns
/// from nearest to farthest. The total width stays constant.
pub fn cascade_resize_adjacent(
    widths: &mut [u32],
    mins: &[u32],
    maxs: &[u32],
    col_idx: usize,
    delta_subpx: i64,
) -> i64 {
    if col_idx >= widths.len()
        || mins.len() != widths.len()
        || maxs.len() != widths.len()
        || delta_subpx == 0
    {
        return 0;
    }
    let growing = delta_subpx > 0;
    let limit = if growing {
        maxs[col_idx].saturating_sub(widths[col_idx])
    } else {
        widths[col_idx].saturating_sub(mins[col_idx])
    };
    let requested = delta_subpx.unsigned_abs().min(u64::from(limit)) as u32;
    let mut remaining = requested;
    for next in col_idx + 1..widths.len() {
        if remaining == 0 {
            break;
        }
        if growing {
            let shift = remaining.min(widths[next].saturating_sub(mins[next]));
            widths[next] -= shift;
            remaining -= shift;
        } else {
            let shift = remaining.min(maxs[next].saturating_sub(widths[next]));
            widths[next] += shift;
            remaining -= shift;
        }
    }
    let applied = requested - remaining;
    if growing {
        widths[col_idx] += applied;
        i64::from(applied)
    } else {
        widths[col_idx] -= applied;
        -i64::from(applied)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn flex(id: u32, weight: u16, min_subpx: u32, max_subpx: u32) -> ColumnDef {
        ColumnDef {
            id: ColId(id),
            field: FieldId(id),
            width: WidthPolicy::Flex { weight },
            min_subpx,
            max_subpx,
            pin: PinZone::Center,
            visible: true,
            pin_priority: 0,
            flags: ColumnFlags::NONE,
            format_id: 0,
            compare_id: 0,
            editor_id: None,
        }
    }

    fn widths(layout: &SolvedColumns) -> Vec<u32> {
        layout.cols.iter().map(|col| col.width_subpx).collect()
    }

    #[test]
    fn visual_indices_mirror_only_the_effective_center_pane() {
        let pins = [
            PinZone::Center,
            PinZone::Left,
            PinZone::Right,
            PinZone::Center,
            PinZone::Left,
        ];
        let columns: Vec<_> = pins
            .into_iter()
            .enumerate()
            .map(|(id, pin)| ColumnDef {
                pin,
                pin_priority: u16::from(pin == PinZone::Left),
                width: WidthPolicy::Fixed(20),
                ..flex(id as u32, 1, 10, 50)
            })
            .collect();
        let solved = solve_column_widths(&columns, 100, 50, &[]).unwrap();
        // The right pin is demoted and joins the two logical center columns.
        assert_eq!((solved.left_count, solved.center_end), (2, 5));
        for (display, visual) in [0, 1, 4, 3, 2].into_iter().enumerate() {
            assert_eq!(
                solved.display_to_visual(display, LayoutDirection::Rtl),
                Some(visual)
            );
            assert_eq!(
                solved.visual_to_display(visual, LayoutDirection::Rtl),
                Some(display)
            );
            assert_eq!(
                solved.display_to_visual(display, LayoutDirection::Ltr),
                Some(display)
            );
        }
        assert_eq!(solved.display_to_visual(5, LayoutDirection::Rtl), None);
        assert_eq!(
            solved.visual_to_display(usize::MAX, LayoutDirection::Ltr),
            None
        );
    }

    #[test]
    fn relative_moves_translate_visual_slots_into_schema_order() {
        let mut columns: Vec<_> = (0..6)
            .map(|id| ColumnDef {
                width: WidthPolicy::Fixed(100),
                ..flex(id, 1, 1, 100)
            })
            .collect();
        columns[1].pin = PinZone::Left;
        columns[4].pin = PinZone::Left;
        columns[3].pin = PinZone::Right;
        columns[2].visible = false;
        let mut grid = crate::GridEngine::new(columns, 10).unwrap();
        let order = |grid: &crate::GridEngine, direction| {
            let solved = grid.solved_columns();
            (0..solved.cols.len())
                .map(|visual| {
                    let display = solved.visual_to_display(visual, direction).unwrap();
                    solved.cols[display].col_id.0
                })
                .collect::<Vec<_>>()
        };

        grid.set_direction(LayoutDirection::Rtl);
        grid.move_column_relative(ColId(0), ColId(5), true).unwrap();
        assert_eq!(order(&grid, LayoutDirection::Rtl), [1, 4, 0, 5, 3]);
        grid.set_direction(LayoutDirection::Ltr);
        grid.move_column_relative(ColId(0), ColId(5), true).unwrap();
        assert_eq!(order(&grid, LayoutDirection::Ltr), [1, 4, 0, 5, 3]);
        grid.set_direction(LayoutDirection::Rtl);
        grid.move_column_relative(ColId(1), ColId(4), false)
            .unwrap();
        assert_eq!(order(&grid, LayoutDirection::Rtl), [4, 1, 5, 0, 3]);
        let before = grid.epochs();
        for target in [ColId(2), ColId(3), ColId(99)] {
            assert_eq!(
                grid.move_column_relative(ColId(0), target, true),
                Err(GridError::InvalidInput)
            );
        }
        assert_eq!(grid.epochs(), before);
    }

    #[test]
    fn solves_breakpoints_between_a_minimum_and_a_maximum() {
        let columns = [
            flex(0, 1, 200 * 64, u32::MAX),
            flex(1, 2, 64, 240 * 64),
            flex(2, 1, 64, u32::MAX),
        ];
        let solved = solve_column_widths(&columns, 600 * 64, 0, &[]).unwrap();
        assert_eq!(widths(&solved), [200 * 64, 240 * 64, 160 * 64]);
        assert_eq!(solved.edges, [0, 200 * 64, 440 * 64, 600 * 64]);
        assert_eq!(solved.total_width, SubPx::from_px(600));
        assert_eq!(
            solve_column_widths(&columns, 1, 0, &[])
                .unwrap()
                .total_width,
            SubPx::from_px(202)
        );
    }

    #[test]
    fn rounds_by_remainder_then_id_and_handles_exact_breakpoints() {
        let cols = [flex(9, 1, 1, 10), flex(2, 1, 1, 10), flex(5, 1, 1, 10)];
        assert_eq!(
            widths(&solve_column_widths(&cols, 5, 0, &[]).unwrap()),
            [1, 2, 2]
        );
        let cols = [flex(9, 3, 1, 10), flex(2, 2, 1, 10), flex(5, 1, 1, 10)];
        assert_eq!(
            widths(&solve_column_widths(&cols, 9, 0, &[]).unwrap()),
            [4, 3, 2]
        );
        let cols = [flex(0, 1, 1, 2), flex(1, 1, 4, 8)];
        assert_eq!(
            widths(&solve_column_widths(&cols, 6, 0, &[]).unwrap()),
            [2, 4]
        );
        assert_eq!(
            widths(&solve_column_widths(&cols, u64::MAX, 0, &[]).unwrap()),
            [2, 8]
        );
    }

    #[test]
    fn solves_manual_and_auto_widths_and_demotes_pins_in_priority_order() {
        let cols = [
            ColumnDef {
                width: WidthPolicy::Fixed(100),
                pin: PinZone::Right,
                pin_priority: 2,
                ..flex(3, 1, 1, 100)
            },
            ColumnDef {
                width: WidthPolicy::Auto { fallback_subpx: 90 },
                pin: PinZone::Left,
                pin_priority: 2,
                ..flex(2, 1, 1, 80)
            },
            ColumnDef {
                width: WidthPolicy::Fixed(99),
                pin: PinZone::Left,
                pin_priority: 1,
                ..flex(4, 1, 1, 100)
            },
            flex(1, 1, 10, 100),
            ColumnDef {
                visible: false,
                ..flex(5, 1, 10, 100)
            },
        ];
        let solved =
            solve_column_widths(&cols, 170, 35, &[(ColId(3), 500), (ColId(4), 40)]).unwrap();
        assert_eq!(
            solved
                .cols
                .iter()
                .map(|col| (col.col_id.0, col.effective_pin))
                .collect::<Vec<_>>(),
            [
                (2, PinZone::Left),
                (3, PinZone::Center),
                (4, PinZone::Center),
                (1, PinZone::Center)
            ]
        );
        assert_eq!(widths(&solved), [80, 100, 40, 10]);
        assert_eq!((solved.left_count, solved.center_end), (1, 4));
        assert_eq!(
            (solved.left_width, solved.center_width, solved.right_width),
            (SubPx(80), SubPx(150), SubPx::ZERO)
        );
        assert_eq!(solved.col_index_by_id(ColId(4)), Some(2));
        assert_eq!(solved.col_index_by_id(ColId(5)), None);
        assert_eq!(cols[0].pin, PinZone::Right);
        let empty_pins = solve_column_widths(&cols, 20, 40, &[]).unwrap();
        assert_eq!(empty_pins.left_width, SubPx::ZERO);
        assert_eq!(empty_pins.right_width, SubPx::ZERO);
    }

    #[test]
    fn validates_even_hidden_columns() {
        let col = flex(2, 1, 1, 10);
        let hidden = ColumnDef {
            visible: false,
            ..col.clone()
        };
        assert_eq!(
            solve_column_widths(&[col, hidden], 10, 0, &[]),
            Err(TopologyError::DuplicateColumn(ColId(2)).into())
        );
        for col in [
            flex(1, 1, 0, 10),
            flex(1, 1, 11, 10),
            flex(1, 0, 1, 10),
            ColumnDef {
                width: WidthPolicy::Fixed(0),
                ..flex(1, 1, 1, 10)
            },
            ColumnDef {
                visible: false,
                width: WidthPolicy::Auto { fallback_subpx: 0 },
                ..flex(1, 1, 1, 10)
            },
        ] {
            assert_eq!(
                solve_column_widths(&[col], 10, 0, &[]),
                Err(TopologyError::InvalidColumnSize(ColId(1)).into())
            );
        }
    }

    fn leaf(id: u32) -> ColumnGroupChild {
        ColumnGroupChild::Leaf(ColId(id))
    }

    #[test]
    fn splits_nested_headers_at_pins_and_disjoint_runs() {
        let visible = [
            (ColId(1), PinZone::Left),
            (ColId(2), PinZone::Center),
            (ColId(3), PinZone::Center),
            (ColId(4), PinZone::Center),
            (ColId(5), PinZone::Center),
            (ColId(6), PinZone::Right),
        ];
        let nested = ColumnGroup {
            id: HeaderId(20),
            children: vec![leaf(5), leaf(2), leaf(4)],
        };
        let group = ColumnGroup {
            id: HeaderId(10),
            children: vec![leaf(1), ColumnGroupChild::Group(nested), leaf(6)],
        };
        let headers = compile_headers(&visible, &[group]).unwrap();
        assert_eq!(headers.depth, 3);
        let root = HeaderKind::Group(HeaderId(10));
        let segments: Vec<_> = headers.rows[0]
            .iter()
            .map(|span| {
                (
                    span.kind,
                    span.pin,
                    span.col_start..span.col_end,
                    span.row_span,
                )
            })
            .collect();
        assert_eq!(
            segments,
            [
                (root, PinZone::Left, 0..1, 1),
                (root, PinZone::Center, 1..2, 1),
                (HeaderKind::Leaf(ColId(3)), PinZone::Center, 2..3, 3),
                (root, PinZone::Center, 3..5, 1),
                (root, PinZone::Right, 5..6, 1)
            ]
        );
        let nested_spans: Vec<_> = headers.rows[1]
            .iter()
            .filter(|span| span.kind == HeaderKind::Group(HeaderId(20)))
            .map(|span| span.col_start..span.col_end)
            .collect();
        assert_eq!(nested_spans, [1..2, 3..5]);
        assert_eq!(headers.rows[1][0].row_span, 2);
        assert_eq!(headers.rows[2][0].kind, HeaderKind::Placeholder(ColId(1)));
        assert_eq!(headers.rows[2][2].kind, HeaderKind::Placeholder(ColId(3)));
        assert_eq!(headers.rows[2][2].row_span, 0);
    }

    #[test]
    fn rejects_unknown_and_repeated_header_nodes() {
        let visible = [(ColId(1), PinZone::Left)];
        let group = |children| ColumnGroup {
            id: HeaderId(1),
            children,
        };
        assert_eq!(
            compile_headers(&visible, &[group(vec![leaf(2)])]),
            Err(TopologyError::UnknownGroupLeaf(ColId(2)))
        );
        assert_eq!(
            compile_headers(&visible, &[group(vec![leaf(1), leaf(1)])]),
            Err(TopologyError::RepeatedGroupLeaf(ColId(1)))
        );
        assert_eq!(
            compile_headers(
                &visible,
                &[group(vec![ColumnGroupChild::Group(group(Vec::new()))])]
            ),
            Err(TopologyError::DuplicateHeaderGroup(HeaderId(1)))
        );
        assert_eq!(compile_headers(&[], &[group(Vec::new())]).unwrap().depth, 0);
    }

    #[test]
    fn resize_cascades_through_following_columns_and_preserves_total() {
        let mut widths = [100, 80, 60, 50];
        let mins = [50, 70, 30, 45];
        let maxs = [130, 100, 100, 55];
        assert_eq!(
            cascade_resize_adjacent(&mut widths, &mins, &maxs, 0, 50),
            30
        );
        assert_eq!(widths, [130, 70, 40, 50]);
        assert_eq!(
            cascade_resize_adjacent(&mut widths, &mins, &maxs, 0, i64::MIN),
            -80
        );
        assert_eq!(widths, [50, 100, 90, 50]);
        assert_eq!(
            cascade_resize_adjacent(&mut widths, &mins, &maxs, 2, 100),
            5
        );
        assert_eq!(widths, [50, 100, 95, 45]);
        assert_eq!(
            cascade_resize_adjacent(&mut widths, &mins, &maxs, 3, 100),
            0
        );
        assert_eq!(
            cascade_resize_adjacent(&mut widths, &mins[..2], &maxs, 0, 100),
            0
        );
        assert_eq!(widths.iter().sum::<u32>(), 290);
    }
}
