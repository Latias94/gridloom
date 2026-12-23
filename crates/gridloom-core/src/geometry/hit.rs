use super::{GridViewSnapshot, RowIdentityMode};
use crate::column::HeaderKind;
use crate::error::PlanError;
use crate::id::{ColId, DisplayKey, FieldId, FrameToken, GroupId, RecordVersion, RowId, ViewRank};
use crate::pipeline::validate_frame_lease;
use crate::source::DataSource;
use crate::units::{LayoutDirection, PinZone, ResizeEdge, VerticalBand};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    Empty,
    ResizeHandle {
        token: FrameToken,
        col_id: ColId,
        pin: PinZone,
        edge: ResizeEdge,
    },
    Header {
        token: FrameToken,
        kind: HeaderKind,
        pin: PinZone,
        depth: u16,
    },
    StickyGroup {
        token: FrameToken,
        group_id: GroupId,
        rank: ViewRank,
        depth: u16,
    },
    InlineGroup {
        token: FrameToken,
        group_id: GroupId,
        rank: ViewRank,
        depth: u16,
    },
    BodyCell {
        token: FrameToken,
        identity_mode: RowIdentityMode,
        pin: PinZone,
        band: VerticalBand,
        rank: ViewRank,
        key: Option<DisplayKey>,
        source_ordinal: Option<u64>,
        display_col: u32,
        visual_col: u32,
        col_id: ColId,
    },
}

impl HitTarget {
    pub const fn token(self) -> Option<FrameToken> {
        match self {
            Self::Empty => None,
            Self::ResizeHandle { token, .. }
            | Self::Header { token, .. }
            | Self::StickyGroup { token, .. }
            | Self::InlineGroup { token, .. }
            | Self::BodyCell { token, .. } => Some(token),
        }
    }
}

/// Logical dimensions of a tree disclosure control, measured from the leading edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeDisclosureMetrics {
    pub indent_subpx: u32,
    pub chevron_width_subpx: u32,
    pub leading_padding_subpx: u32,
}

/// Snaps both edges in viewport coordinates, then clips to the visible part of the cell.
pub fn tree_disclosure_rect(
    snapshot: &GridViewSnapshot<'_>,
    row: &super::RowBand,
    col: &super::ColBand,
    depth: u16,
    metrics: TreeDisclosureMetrics,
) -> Option<crate::PhysRect> {
    if !row.visible || !col.visible {
        return None;
    }
    let inset = i64::from(metrics.leading_padding_subpx)
        + i64::from(depth) * i64::from(metrics.indent_subpx);
    let width = i64::from(metrics.chevron_width_subpx);
    let left = match snapshot.direction {
        LayoutDirection::Ltr => col.local_x0.saturating_add(inset),
        LayoutDirection::Rtl => col.local_x1.saturating_sub(inset + width),
    };
    let y0 = if row.phys_y0 >= snapshot.body_clip_y.0 && row.phys_y0 < snapshot.body_clip_y.1 {
        row.phys_y0.max(snapshot.unoccluded_body_clip_y().0)
    } else {
        row.phys_y0
    };
    let rect = crate::PhysicalRect {
        x0: snapshot
            .scale
            .snap_subpx_to_device_px(left)
            .max(col.phys_x0),
        x1: snapshot
            .scale
            .snap_subpx_to_device_px(left.saturating_add(width))
            .min(col.phys_x1),
        y0,
        y1: row.phys_y1,
    };
    (!rect.is_empty()).then_some(rect)
}

/// Hit-tests the same half-open device-pixel rectangles published for painting.
pub fn hit_test(snapshot: &GridViewSnapshot<'_>, phys_x: i32, phys_y: i32) -> HitTarget {
    let token = snapshot.token;
    let pane = snapshot
        .pane_clips
        .partition_point(|clip| clip.x1 <= phys_x);
    if !snapshot
        .pane_clips
        .get(pane)
        .is_some_and(|clip| clip.contains(phys_x, phys_y))
    {
        return HitTarget::Empty;
    }
    if phys_y >= snapshot.header_clip_y.0 && phys_y < snapshot.header_clip_y.1 {
        if let Some(handle) = snapshot
            .handles
            .iter()
            .find(|handle| handle.phys_rect.contains(phys_x, phys_y))
        {
            return HitTarget::ResizeHandle {
                token,
                col_id: handle.col_id,
                pin: handle.pin,
                edge: handle.edge,
            };
        }
        if let Some(header) = snapshot
            .headers
            .iter()
            .find(|header| header.phys_rect.contains(phys_x, phys_y))
        {
            return HitTarget::Header {
                token,
                kind: header.kind,
                pin: header.pin,
                depth: header.depth,
            };
        }
    }
    let contains_y = |(start, end)| (start..end).contains(&phys_y);
    let (band, rows) = if contains_y(snapshot.pinned_top_clip_y) {
        (VerticalBand::PinnedTop, snapshot.pinned_top_rows)
    } else if contains_y(snapshot.pinned_bottom_clip_y) {
        (VerticalBand::PinnedBottom, snapshot.pinned_bottom_rows)
    } else if contains_y(snapshot.body_clip_y) {
        if let Some(sticky) = snapshot
            .sticky
            .iter()
            .find(|sticky| contains_y((sticky.phys_y0, sticky.phys_y1)))
        {
            return HitTarget::StickyGroup {
                token,
                group_id: sticky.group_id,
                rank: sticky.rank,
                depth: sticky.depth,
            };
        }
        (VerticalBand::Body, snapshot.rows)
    } else {
        return HitTarget::Empty;
    };
    let Some(row) = rows
        .get(rows.partition_point(|row| row.phys_y1 <= phys_y))
        .filter(|row| row.visible && phys_y >= row.phys_y0)
    else {
        return HitTarget::Empty;
    };
    if let Some(DisplayKey::Group(group_id)) = row.key {
        return HitTarget::InlineGroup {
            token,
            group_id,
            rank: row.rank,
            depth: row.group_depth,
        };
    }
    let split_start = snapshot.col_splits[pane];
    let split_end = snapshot.col_splits[pane + 1];
    let Some(cols) = snapshot.cols.get(split_start..split_end) else {
        return HitTarget::Empty;
    };
    let col = if pane == 1 && snapshot.direction == LayoutDirection::Rtl {
        cols.get(cols.partition_point(|col| col.phys_x0 > phys_x))
    } else {
        cols.get(cols.partition_point(|col| col.phys_x1 <= phys_x))
    };
    if let Some(col) = col
        && col.visible
        && (col.phys_x0..col.phys_x1).contains(&phys_x)
    {
        return HitTarget::BodyCell {
            token,
            identity_mode: match (band, snapshot.identity_mode) {
                (
                    VerticalBand::PinnedTop | VerticalBand::PinnedBottom,
                    RowIdentityMode::IdentityFlat,
                ) => RowIdentityMode::Materialized,
                (_, mode) => mode,
            },
            pin: col.pin,
            band,
            rank: row.rank,
            key: row.key,
            source_ordinal: row.source_ordinal,
            display_col: col.display_col,
            visual_col: col.visual_col,
            col_id: col.col_id,
        };
    }
    HitTarget::Empty
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedHit {
    pub token: FrameToken,
    pub rank: ViewRank,
    pub band: VerticalBand,
    pub col_id: ColId,
    pub row_id: RowId,
    pub version: RecordVersion,
}

/// Resolves a body hit and reads its row-level version. A keyless hit uses
/// source ordinals only for a flat view in source order. Transformed views must
/// supply a display key before resolving the hit.
pub fn resolve_hit(
    source: &dyn DataSource,
    hit: HitTarget,
    current_token: FrameToken,
) -> Result<Option<ResolvedHit>, PlanError> {
    resolve_hit_in_scope(source, hit, current_token, None)
}

/// Resolves a body hit using the OCC version of the supplied, host-validated field.
pub fn resolve_hit_for_field(
    source: &dyn DataSource,
    hit: HitTarget,
    current_token: FrameToken,
    field: FieldId,
) -> Result<Option<ResolvedHit>, PlanError> {
    resolve_hit_in_scope(source, hit, current_token, Some(field))
}

fn resolve_hit_in_scope(
    source: &dyn DataSource,
    hit: HitTarget,
    current_token: FrameToken,
    field: Option<FieldId>,
) -> Result<Option<ResolvedHit>, PlanError> {
    let Some(token) = hit.token() else {
        return Ok(None);
    };
    if token != current_token {
        return Err(PlanError::StaleFrameToken);
    }
    validate_frame_lease(token, source)?;
    let HitTarget::BodyCell {
        identity_mode,
        band,
        rank,
        col_id,
        key,
        source_ordinal,
        ..
    } = hit
    else {
        return Ok(None);
    };
    let row = match key {
        Some(DisplayKey::Data(occurrence)) => match source.topology() {
            Some(topology) => topology.node(occurrence).value().map(|node| node.row),
            None => Some(RowId(occurrence.0)),
        },
        None if band == VerticalBand::Body
            && identity_mode == RowIdentityMode::IdentityFlat
            && source.topology().is_none() =>
        {
            source_ordinal
                .filter(|&ordinal| ordinal < source.count().known_floor())
                .and_then(|ordinal| source.row_at(ordinal).value())
        }
        Some(DisplayKey::Group(_) | DisplayKey::Summary(_) | DisplayKey::Gap { .. }) | None => None,
    };
    Ok(row.and_then(|row_id| {
        let version = match field {
            Some(field) => source.field_version(row_id, field),
            None => source.record_version(row_id),
        }
        .value()?;
        Some(ResolvedHit {
            token,
            rank,
            band,
            col_id,
            row_id,
            version,
        })
    }))
}
