use alloc::{boxed::Box, collections::BTreeSet, vec::Vec};
use gridloom_core::{
    FieldId, GridEngine, GridError, GroupValue, OccurrenceId, PlanError, SourceId, SubPx,
};
use serde::{Deserialize, Serialize};

/// Current version of source-specific view state.
pub const VIEW_STATE_SNAPSHOT_VERSION: u32 = 1;

/// Exact group path component. Raw floats preserve signed zero and NaN payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerializedGroupValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    FloatBits(u64),
    NaN,
    Text(Box<str>),
    Bytes(Box<[u8]>),
    Custom(u64),
}
impl From<GroupValue> for SerializedGroupValue {
    fn from(value: GroupValue) -> Self {
        match value {
            GroupValue::Null => Self::Null,
            GroupValue::Bool(v) => Self::Bool(v),
            GroupValue::Int(v) => Self::Int(v),
            GroupValue::UInt(v) => Self::UInt(v),
            GroupValue::Float(v) => Self::FloatBits(v),
            GroupValue::NaN => Self::NaN,
            GroupValue::Text(v) => Self::Text(v),
            GroupValue::Bytes(v) => Self::Bytes(v),
            GroupValue::Custom(v) => Self::Custom(v),
        }
    }
}
impl From<SerializedGroupValue> for GroupValue {
    fn from(value: SerializedGroupValue) -> Self {
        match value {
            SerializedGroupValue::Null => Self::Null,
            SerializedGroupValue::Bool(v) => Self::Bool(v),
            SerializedGroupValue::Int(v) => Self::Int(v),
            SerializedGroupValue::UInt(v) => Self::UInt(v),
            SerializedGroupValue::FloatBits(v) => Self::Float(v),
            SerializedGroupValue::NaN => Self::NaN,
            SerializedGroupValue::Text(v) => Self::Text(v),
            SerializedGroupValue::Bytes(v) => Self::Bytes(v),
            SerializedGroupValue::Custom(v) => Self::Custom(v),
        }
    }
}

/// Source-specific view state, stored separately from portable column preferences.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewStateSnapshot {
    pub version: u32,
    pub source_id: u64,
    pub scroll_x_subpx: u64,
    pub scroll_y_subpx: u64,
    pub collapsed_group_paths: Vec<Vec<(u32, SerializedGroupValue)>>,
    pub tree_expansion_overrides: Vec<(u64, bool)>,
}

/// Captures the bound source's collapsed paths and explicit base expansion overrides.
pub fn capture_view_state(engine: &GridEngine) -> Option<ViewStateSnapshot> {
    let source_id = engine.prepared()?.token().source.0;
    let vp = engine.viewport();
    Some(ViewStateSnapshot {
        version: VIEW_STATE_SNAPSHOT_VERSION,
        source_id,
        scroll_x_subpx: vp.scroll_x.0,
        scroll_y_subpx: vp.scroll_y.0,
        collapsed_group_paths: engine
            .collapsed_group_paths()
            .into_iter()
            .map(|path| {
                path.into_iter()
                    .map(|(field, value)| (field.0, value.into()))
                    .collect()
            })
            .collect(),
        tree_expansion_overrides: engine
            .tree_expansion()
            .base_overrides()
            .map(|(occ, expanded)| (occ.0, expanded))
            .collect(),
    })
}

/// Restores source-scoped state. Prepare once to resolve group paths and clamp the
/// saved offsets against the new body extent. Unbound engines stage by source ID.
/// Disabled staging on an unbound engine, invalid path depths and snapshots exceeding
/// [`GridEngine::max_collapsed_group_paths`] return [`GridError::InvalidInput`] before mutation.
pub fn apply_view_state(
    engine: &mut GridEngine,
    state: &ViewStateSnapshot,
) -> Result<(), GridError> {
    let mut seen = BTreeSet::new();
    if state.version != VIEW_STATE_SNAPSHOT_VERSION
        || (engine.prepared().is_none() && engine.max_staged_sources() == 0)
        || state.collapsed_group_paths.len() > engine.max_collapsed_group_paths()
        || state
            .collapsed_group_paths
            .iter()
            .any(|p| p.is_empty() || p.len() > gridloom_core::MAX_GROUP_DEPTH)
        || state
            .tree_expansion_overrides
            .iter()
            .any(|&(occ, _)| !seen.insert(occ))
    {
        return Err(GridError::InvalidInput);
    }
    let source = SourceId(state.source_id);
    let overrides = state
        .tree_expansion_overrides
        .iter()
        .map(|&(occ, expanded)| (OccurrenceId(occ), expanded));
    if let Some(view) = engine.prepared() {
        let expected = view.token().source;
        if expected != source {
            return Err(PlanError::SourceMismatch {
                expected,
                actual: source,
            }
            .into());
        }
    }
    let paths = state.collapsed_group_paths.iter().map(|path| {
        path.iter()
            .map(|(field, value)| (FieldId(*field), value.clone().into()))
            .collect()
    });
    engine.restore_view_position_for_source(
        source,
        paths,
        SubPx(state.scroll_x_subpx),
        SubPx(state.scroll_y_subpx),
    );
    engine.restore_tree_base_for_source(source, overrides);
    Ok(())
}
