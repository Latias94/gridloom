//! Total-order `SortSpec`, `FilterExpr`, `ExecutionPlan`, and snapshot-validated `PageKey`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::error::{CapacityError, CapacityKind, PlanError};
use crate::group::{GroupSortPolicy, MAX_GROUP_DEPTH};
use crate::id::{CustomFilterId, FieldId, FilterId, PageRoute, RequestId, SourceId};
use crate::source::{
    CellValue, Count, DataCoverage, DataSource, NumericBound, Read, SourceCapabilities,
    TreeTopologySource, TypedValueKey,
};
use crate::units::SortDirection;

mod filter;
pub use filter::eval_filter;
pub(crate) use filter::{CompiledFilter, validate_custom_filters};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NullOrder {
    First,
    #[default]
    Last,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MissingOrder {
    First,
    #[default]
    Last,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextCollation {
    #[default]
    Binary,
    AsciiCaseInsensitive,
    /// Locale-independent Unicode lowercase using [`char::to_lowercase`].
    UnicodeLowercaseInsensitive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SortKeySpec {
    pub field: FieldId,
    pub direction: SortDirection,
    pub nulls: NullOrder,
    pub missing: MissingOrder,
    pub collation: TextCollation,
    /// Zero selects the built-in ordering, other IDs select a host comparator.
    pub compare_id: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SortSpec {
    pub keys: Vec<SortKeySpec>,
}

impl SortSpec {
    pub const fn empty() -> Self {
        Self { keys: Vec::new() }
    }

    pub fn single(key: SortKeySpec) -> Self {
        Self {
            keys: alloc::vec![key],
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Compares borrowed cells without coercion or allocation.
///
/// Unavailable reads form an outer bucket (missing before failed, then by error
/// code), and null placement applies within the available reads. Neither bucket
/// is reversed by descending order. Non-null values sort in the order bool,
/// numeric, text, bytes, custom.
pub fn compare_read_cells(
    left: Read<CellValue<'_>>,
    right: Read<CellValue<'_>>,
    spec: &SortKeySpec,
) -> Ordering {
    sort_bucket(left, *spec)
        .cmp(&sort_bucket(right, *spec))
        .then_with(|| match (left, right) {
            (Read::Missing, Read::Failed(_)) => Ordering::Less,
            (Read::Failed(_), Read::Missing) => Ordering::Greater,
            (Read::Failed(left), Read::Failed(right)) => left.cmp(&right),
            (Read::Value(left), Read::Value(right)) => {
                let order = compare_values(left, right, spec.collation);
                match spec.direction {
                    SortDirection::Ascending => order,
                    SortDirection::Descending => order.reverse(),
                }
            }
            _ => Ordering::Equal,
        })
}

fn sort_bucket(value: Read<CellValue<'_>>, spec: SortKeySpec) -> u8 {
    match value {
        Read::Missing | Read::Failed(_) => match spec.missing {
            MissingOrder::First => 0,
            MissingOrder::Last => 4,
        },
        Read::Value(CellValue::Null) => match spec.nulls {
            NullOrder::First => 1,
            NullOrder::Last => 3,
        },
        Read::Value(_) => 2,
    }
}

pub(crate) fn compare_values(
    left: CellValue<'_>,
    right: CellValue<'_>,
    collation: TextCollation,
) -> Ordering {
    match (left, right) {
        (CellValue::Bool(left), CellValue::Bool(right)) => left.cmp(&right),
        (CellValue::Text(left), CellValue::Text(right)) => match collation {
            TextCollation::Binary => left.cmp(right),
            TextCollation::AsciiCaseInsensitive => left
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
                .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase())),
            TextCollation::UnicodeLowercaseInsensitive => lowercase(left).cmp(lowercase(right)),
        },
        (CellValue::Bytes(left), CellValue::Bytes(right)) => left.cmp(right),
        (CellValue::Custom(left), CellValue::Custom(right)) => left.cmp(&right),
        _ => match (
            NumericBound::from_cell(left),
            NumericBound::from_cell(right),
        ) {
            (Some(left), Some(right)) => cmp_numeric(left, right),
            _ => value_kind(left).cmp(&value_kind(right)),
        },
    }
}

fn lowercase(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(char::to_lowercase)
}

const fn value_kind(value: CellValue<'_>) -> u8 {
    match value {
        CellValue::Null => 0,
        CellValue::Bool(_) => 1,
        CellValue::Int(_) | CellValue::UInt(_) | CellValue::Float(_) => 2,
        CellValue::Text(_) => 3,
        CellValue::Bytes(_) => 4,
        CellValue::Custom(_) => 5,
    }
}

/// Compares signed integers, unsigned integers, and floats in one exact order.
/// Equal numbers compare equal across representations. All NaNs follow positive infinity.
pub fn cmp_numeric(left: NumericBound, right: NumericBound) -> Ordering {
    use NumericBound::{Float, Int, UInt};
    match (left, right) {
        (Int(a), Int(b)) => a.cmp(&b),
        (UInt(a), UInt(b)) => a.cmp(&b),
        (Int(a), UInt(b)) => i128::from(a).cmp(&i128::from(b)),
        (UInt(a), Int(b)) => i128::from(a).cmp(&i128::from(b)),
        (Float(a), Float(b)) => a.cmp(&b),
        (Int(a), Float(b)) => cmp_integer_float(i128::from(a), b.as_f64()),
        (UInt(a), Float(b)) => cmp_integer_float(i128::from(a), b.as_f64()),
        (Float(a), Int(b)) => cmp_integer_float(i128::from(b), a.as_f64()).reverse(),
        (Float(a), UInt(b)) => cmp_integer_float(i128::from(b), a.as_f64()).reverse(),
    }
}

fn cmp_integer_float(integer: i128, float: f64) -> Ordering {
    if let Some((truncated, fraction)) = split_float_integer_part(float) {
        integer.cmp(&truncated).then(fraction.reverse())
    } else if float.is_sign_negative() {
        Ordering::Greater
    } else {
        // The only NaN reaching here is the canonical positive NaN.
        Ordering::Less
    }
}

/// For finite magnitudes below 2^64, returns the exact integer part and the
/// fractional remainder's order relative to zero.
pub(crate) fn split_float_integer_part(value: f64) -> Option<(i128, Ordering)> {
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    if exponent >= 64 {
        return None;
    }
    if value == 0.0 {
        return Some((0, Ordering::Equal));
    }
    let fraction_sign = if value.is_sign_negative() {
        Ordering::Less
    } else {
        Ordering::Greater
    };
    if exponent < 0 {
        return Some((0, fraction_sign));
    }
    let significand = i128::from((bits & ((1 << 52) - 1)) | (1 << 52));
    let shift = exponent - 52;
    let (magnitude, has_fraction) = if shift >= 0 {
        (significand << shift, false)
    } else {
        let shift = -shift;
        (
            significand >> shift,
            significand & ((1_i128 << shift) - 1) != 0,
        )
    };
    let integer = if value.is_sign_negative() {
        -magnitude
    } else {
        magnitude
    };
    Some((
        integer,
        if has_fraction {
            fraction_sign
        } else {
            Ordering::Equal
        },
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriMatch {
    True,
    False,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterOp {
    Equals(TypedValueKey),
    NotEquals(TypedValueKey),
    Contains(Box<str>),
    ContainsAsciiInsensitive(Box<str>),
    ContainsUnicodeLowercase(Box<str>),
    EqualsUnicodeLowercase(Box<str>),
    NumberRange {
        min: Option<NumericBound>,
        max: Option<NumericBound>,
    },
    IsNull,
    NotNull,
    OneOf(Vec<TypedValueKey>),
}

#[derive(Debug)]
pub enum FilterExpr {
    Predicate {
        field: FieldId,
        op: FilterOp,
    },
    Custom {
        id: CustomFilterId,
        field: Option<FieldId>,
    },
    And(Vec<FilterExpr>),
    Or(Vec<FilterExpr>),
    Not(Box<FilterExpr>),
}

impl Clone for FilterExpr {
    fn clone(&self) -> Self {
        enum Frame<'a> {
            Enter(&'a FilterExpr),
            BuildAnd(usize),
            BuildOr(usize),
            BuildNot,
        }

        let mut stack = alloc::vec![Frame::Enter(self)];
        let mut results: Vec<FilterExpr> = Vec::new();
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(expr) => match expr {
                    Self::Predicate { field, op } => results.push(Self::Predicate {
                        field: *field,
                        op: op.clone(),
                    }),
                    Self::Custom { id, field } => results.push(Self::Custom {
                        id: *id,
                        field: *field,
                    }),
                    Self::And(terms) => {
                        stack.push(Frame::BuildAnd(terms.len()));
                        for term in terms.iter().rev() {
                            stack.push(Frame::Enter(term));
                        }
                    }
                    Self::Or(terms) => {
                        stack.push(Frame::BuildOr(terms.len()));
                        for term in terms.iter().rev() {
                            stack.push(Frame::Enter(term));
                        }
                    }
                    Self::Not(inner) => {
                        stack.push(Frame::BuildNot);
                        stack.push(Frame::Enter(inner));
                    }
                },
                Frame::BuildAnd(count) => {
                    let start = results.len() - count;
                    let terms = results.drain(start..).collect();
                    results.push(Self::And(terms));
                }
                Frame::BuildOr(count) => {
                    let start = results.len() - count;
                    let terms = results.drain(start..).collect();
                    results.push(Self::Or(terms));
                }
                Frame::BuildNot => {
                    let inner = results.pop().expect("BuildNot expects one child");
                    results.push(Self::Not(Box::new(inner)));
                }
            }
        }
        results.pop().expect("clone produces root expression")
    }
}

impl PartialEq for FilterExpr {
    fn eq(&self, other: &Self) -> bool {
        let mut stack = alloc::vec![(self, other)];
        while let Some((left, right)) = stack.pop() {
            match (left, right) {
                (
                    Self::Predicate { field: lf, op: lop },
                    Self::Predicate { field: rf, op: rop },
                ) => {
                    if lf != rf || lop != rop {
                        return false;
                    }
                }
                (Self::Custom { id: li, field: lf }, Self::Custom { id: ri, field: rf })
                    if li == ri && lf == rf => {}
                (Self::And(lterms), Self::And(rterms)) | (Self::Or(lterms), Self::Or(rterms)) => {
                    if lterms.len() != rterms.len() {
                        return false;
                    }
                    for (lt, rt) in lterms.iter().zip(rterms.iter()) {
                        stack.push((lt, rt));
                    }
                }
                (Self::Not(l), Self::Not(r)) => stack.push((l, r)),
                _ => return false,
            }
        }
        true
    }
}

impl Eq for FilterExpr {}

impl FilterExpr {
    pub(crate) fn contains_custom(&self) -> bool {
        let mut pending = Vec::from([self]);
        while let Some(expr) = pending.pop() {
            match expr {
                Self::Custom { .. } => return true,
                Self::And(terms) | Self::Or(terms) => pending.extend(terms),
                Self::Not(inner) => pending.push(inner),
                Self::Predicate { .. } => {}
            }
        }
        false
    }
}

impl Drop for FilterExpr {
    fn drop(&mut self) {
        let mut worklist = Vec::new();
        match self {
            Self::Predicate { .. } | Self::Custom { .. } => return,
            Self::And(terms) | Self::Or(terms) => {
                worklist.append(terms);
            }
            Self::Not(inner) => {
                let placeholder = Self::And(Vec::new());
                let owned = core::mem::replace(&mut **inner, placeholder);
                worklist.push(owned);
            }
        }
        while let Some(mut node) = worklist.pop() {
            match &mut node {
                Self::Predicate { .. } | Self::Custom { .. } => {}
                Self::And(terms) | Self::Or(terms) => {
                    worklist.append(terms);
                }
                Self::Not(inner) => {
                    let placeholder = Self::And(Vec::new());
                    let owned = core::mem::replace(&mut **inner, placeholder);
                    worklist.push(owned);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ParentMatchPolicy {
    #[default]
    PathOnly,
    IncludeSubtree,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProjectionMode {
    #[default]
    Local,
    RemotePassthrough,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FlatTailPolicy {
    #[default]
    Hidden,
    Placeholder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GroupKeyMode {
    #[default]
    NumericCoalesce,
    TypedExact,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuerySpec {
    pub projection_mode: ProjectionMode,
    pub flat_tail_policy: FlatTailPolicy,
    pub group_key_mode: GroupKeyMode,
    pub sort: SortSpec,
    pub filter: Option<(FilterId, FilterExpr)>,
    pub parent_match_policy: ParentMatchPolicy,
    pub group_by: Vec<FieldId>,
    pub group_sort: GroupSortPolicy,
    pub seek_ordinal: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StageExecutor {
    Bypass,
    Local,
    Remote,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecutionPlan {
    pub filter: StageExecutor,
    pub sort: StageExecutor,
    pub tree: StageExecutor,
    pub grouping: StageExecutor,
    pub seek: StageExecutor,
    /// Whether the source can supply a complete export from this lease.
    pub export_complete: bool,
}

impl QuerySpec {
    pub(crate) fn local_filter_id(&self) -> Option<FilterId> {
        self.filter
            .as_ref()
            .filter(|_| self.projection_mode == ProjectionMode::Local)
            .map(|(id, _)| *id)
    }
}
impl ExecutionPlan {
    /// Negotiates built-in operations from capabilities alone. A supplied topology
    /// flag denotes a complete topology. Use [`Self::negotiate_for_source`] for a read lease.
    pub fn negotiate(
        caps: SourceCapabilities,
        count: Count,
        has_topology: bool,
        query: &QuerySpec,
    ) -> Result<Self, PlanError> {
        if query.projection_mode == ProjectionMode::Local {
            Self::validate_hooks(query, None)?;
        }
        Self::negotiate_stages(
            caps,
            count,
            has_topology.then_some(true),
            query,
            query.projection_mode,
        )
    }

    /// Validates host operations and topology coverage before materializing any rows.
    pub fn negotiate_for_source(
        source: &dyn DataSource,
        count: Count,
        query: &QuerySpec,
    ) -> Result<Self, PlanError> {
        Self::negotiate_for_source_with_mode(source, count, query, query.projection_mode)
    }
    pub fn negotiate_for_source_with_mode(
        source: &dyn DataSource,
        count: Count,
        query: &QuerySpec,
        mode: ProjectionMode,
    ) -> Result<Self, PlanError> {
        if mode == ProjectionMode::Local {
            Self::validate_hooks(query, Some(source))?;
        }
        Self::negotiate_stages(
            source.capabilities(),
            count,
            source.topology().map(TreeTopologySource::is_complete),
            query,
            mode,
        )
    }

    fn validate_hooks(query: &QuerySpec, source: Option<&dyn DataSource>) -> Result<(), PlanError> {
        for key in &query.sort.keys {
            if key.compare_id != 0
                && !source
                    .is_some_and(|src| src.supports_custom_comparator(key.compare_id, key.field))
            {
                return Err(PlanError::UnsupportedComparator(key.compare_id));
            }
        }
        if let Some((_, filter)) = &query.filter {
            validate_custom_filters(filter, source)?;
        }
        Ok(())
    }

    fn negotiate_stages(
        caps: SourceCapabilities,
        count: Count,
        topology_complete: Option<bool>,
        query: &QuerySpec,
        mode: ProjectionMode,
    ) -> Result<Self, PlanError> {
        use StageExecutor::{Bypass, Local, Remote};

        let passthrough = mode == ProjectionMode::RemotePassthrough;
        let complete_exact = caps.coverage == DataCoverage::Complete && count.exact().is_some();
        if query.group_by.len() > MAX_GROUP_DEPTH {
            return Err(PlanError::GroupDepthLimit);
        }
        let grouping = if query.group_by.is_empty() {
            Bypass
        } else if passthrough {
            Remote
        } else if complete_exact && topology_complete != Some(false) {
            Local
        } else {
            if !caps.remote_grouping {
                return Err(PlanError::UnsupportedGrouping);
            }
            Remote
        };
        let tree = match topology_complete {
            None => Bypass,
            Some(true) if complete_exact || passthrough => Local,
            Some(false) if passthrough => Remote,
            Some(false)
                if caps.child_pages
                    && (query.filter.is_none()
                        || (caps.remote_filter && caps.ancestor_closure)) =>
            {
                Remote
            }
            Some(_) => return Err(PlanError::UnsupportedTreeClosure),
        };
        let local = complete_exact && tree != Remote;
        let sort = negotiate_stage(
            !query.sort.is_empty(),
            local && !passthrough,
            passthrough || caps.remote_sort,
            PlanError::UnsupportedGlobalSort,
        )?;
        let filter = negotiate_stage(
            query.filter.is_some(),
            local && !passthrough,
            passthrough || caps.remote_filter,
            PlanError::UnsupportedGlobalFilter,
        )?;
        let seek = if query.seek_ordinal.is_none() {
            Bypass
        } else if caps.cursor_only || !caps.ordinal_seek || count.exact().is_none() {
            return Err(PlanError::UnsupportedExactSeek);
        } else if local {
            Local
        } else {
            Remote
        };
        Ok(Self {
            filter,
            sort,
            tree,
            grouping,
            seek,
            export_complete: local,
        })
    }
}

fn negotiate_stage(
    requested: bool,
    complete: bool,
    supports_remote: bool,
    error: PlanError,
) -> Result<StageExecutor, PlanError> {
    if !requested {
        Ok(StageExecutor::Bypass)
    } else if complete {
        Ok(StageExecutor::Local)
    } else if supports_remote {
        Ok(StageExecutor::Remote)
    } else {
        Err(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageKey {
    pub source: SourceId,
    pub paging_epoch: u64,
    pub snapshot_rev: u64,
    pub route: PageRoute,
    pub projection_hash: u64,
    pub start: u64,
    pub limit: u32,
    pub request_id: RequestId,
}

/// Bounded set of outstanding page requests, with one live request per route and start.
#[derive(Debug)]
pub struct PageRequestTracker {
    max_in_flight: usize,
    in_flight: BTreeMap<(PageRoute, u64), PageKey>,
}

impl PageRequestTracker {
    pub const fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight,
            in_flight: BTreeMap::new(),
        }
    }

    pub fn pending(&self, route: PageRoute, start: u64) -> Option<&PageKey> {
        self.in_flight.get(&(route, start))
    }
    pub fn iter_pending(&self) -> impl Iterator<Item = &PageKey> {
        self.in_flight.values()
    }
    pub fn cancel(&mut self, key: PageKey) -> bool {
        if self.pending(key.route, key.start) != Some(&key) {
            return false;
        }
        self.in_flight.remove(&(key.route, key.start));
        true
    }
    pub fn retain(&mut self, mut keep: impl FnMut(&PageKey) -> bool) -> usize {
        let before = self.len();
        self.in_flight.retain(|_, key| keep(key));
        before - self.len()
    }
    pub const fn capacity(&self) -> usize {
        self.max_in_flight
    }
    pub fn remaining(&self) -> usize {
        self.capacity().saturating_sub(self.len())
    }
    pub(crate) fn set_capacity(&mut self, limit: usize) {
        self.max_in_flight = limit;
    }

    /// Replaces a retry in place, even at capacity. Each request uses a fresh ID.
    pub fn register(&mut self, key: PageKey) -> Result<(), CapacityError> {
        let slot = (key.route, key.start);
        if self.in_flight.len() >= self.max_in_flight && !self.in_flight.contains_key(&slot) {
            return Err(CapacityError {
                kind: CapacityKind::Effects,
                required: self.in_flight.len().saturating_add(1),
                available: self.max_in_flight,
            });
        }
        self.in_flight.insert(slot, key);
        Ok(())
    }

    /// Accepts only an exact match for the live request and current lease, once.
    pub fn accept(
        &mut self,
        reply: PageKey,
        current_source: SourceId,
        current_paging_epoch: u64,
        current_snapshot_rev: u64,
    ) -> bool {
        if reply.source != current_source
            || reply.paging_epoch != current_paging_epoch
            || reply.snapshot_rev != current_snapshot_rev
        {
            return false;
        }
        let slot = (reply.route, reply.start);
        if self.in_flight.get(&slot) != Some(&reply) {
            return false;
        }
        self.in_flight.remove(&slot);
        true
    }

    pub fn invalidate_snapshot(&mut self, new_snapshot_rev: u64) {
        self.in_flight
            .retain(|_, key| key.snapshot_rev == new_snapshot_rev);
    }

    /// Drops any in-flight page requests that do not match the current source, paging epoch,
    /// and snapshot revision so stale requests cannot permanently occupy capacity.
    pub fn invalidate_context(
        &mut self,
        current_source: SourceId,
        current_paging_epoch: u64,
        current_snapshot_rev: u64,
    ) {
        self.in_flight.retain(|_, key| {
            key.source == current_source
                && key.paging_epoch == current_paging_epoch
                && key.snapshot_rev == current_snapshot_rev
        });
    }

    /// Clears all outstanding page requests (used when switching data sources).
    pub fn clear(&mut self) {
        self.in_flight.clear();
    }

    pub fn len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    use super::filter::matches_value;
    use crate::id::{OccurrenceId, RecordVersion, RowId};
    use crate::source::{CanonicalFloatBits, GroupValue};

    #[test]
    fn numeric_edges_compare_in_exact_equivalence_classes() {
        use CellValue::{Float, Int, UInt};

        const TWO_53: i64 = 1 << 53;
        const TWO_63: u64 = 1 << 63;
        const TWO_64: f64 = 18_446_744_073_709_551_616.0;
        let smallest = f64::from_bits(1);
        let classes: &[&[CellValue<'_>]] = &[
            &[Float(f64::NEG_INFINITY)],
            &[Float(-f64::MAX)],
            &[Float(-TWO_64)],
            &[Float(-(TWO_63 as f64) - 2048.0)],
            &[Int(i64::MIN), Float(-(TWO_63 as f64))],
            &[Int(i64::MIN + 1)],
            &[Int(-TWO_53 - 1)],
            &[Int(-TWO_53), Float(-TWO_53 as f64)],
            &[Int(-TWO_53 + 1), Float((-TWO_53 + 1) as f64)],
            &[Float(-1.25)],
            &[Int(-1), Float(-1.0)],
            &[Float(-smallest)],
            &[Int(0), UInt(0), Float(-0.0), Float(0.0)],
            &[Float(smallest)],
            &[Float(0.75)],
            &[Int(1), UInt(1), Float(1.0)],
            &[
                Int(TWO_53 - 1),
                UInt(TWO_53 as u64 - 1),
                Float((TWO_53 - 1) as f64),
            ],
            &[Int(TWO_53), UInt(TWO_53 as u64), Float(TWO_53 as f64)],
            &[Int(TWO_53 + 1), UInt(TWO_53 as u64 + 1)],
            &[Int(i64::MAX), UInt(i64::MAX as u64)],
            &[UInt(TWO_63), Float(TWO_63 as f64)],
            &[UInt(TWO_63 + 1)],
            &[
                UInt(u64::MAX - 2047),
                Float(f64::from_bits(TWO_64.to_bits() - 1)),
            ],
            &[UInt(u64::MAX)],
            &[Float(TWO_64)],
            &[Float(f64::MAX)],
            &[Float(f64::INFINITY)],
            &[
                Float(f64::NAN),
                Float(f64::from_bits(0x7ff0_0000_0000_0001)),
                Float(-f64::NAN),
            ],
        ];
        for (i, left_class) in classes.iter().enumerate() {
            for &left in *left_class {
                for (j, right_class) in classes.iter().enumerate() {
                    for &right in *right_class {
                        let expected = i.cmp(&j);
                        let (a, b) = (
                            NumericBound::from_cell(left).unwrap(),
                            NumericBound::from_cell(right).unwrap(),
                        );
                        assert_eq!(cmp_numeric(a, b), expected, "{left:?} vs {right:?}");
                        assert_eq!(compare_values(left, right, TextCollation::Binary), expected);
                        let (a, b) = (GroupValue::from_cell(left), GroupValue::from_cell(right));
                        assert_eq!(a.cmp(&b), expected);
                        assert_eq!(a == b, expected.is_eq());
                    }
                }
            }
        }
        assert_eq!(
            GroupValue::from_cell(Float(-(TWO_63 as f64))),
            GroupValue::Int(i64::MIN)
        );
        assert_eq!(
            GroupValue::from_cell(Float(TWO_63 as f64)),
            GroupValue::UInt(TWO_63)
        );
        assert_eq!(
            GroupValue::from_cell(Float(TWO_64)),
            GroupValue::Float(TWO_64.to_bits())
        );
        assert_eq!(GroupValue::from_cell(Float(f64::NAN)), GroupValue::NaN);
        assert_ne!(GroupValue::NaN, GroupValue::Null);
    }

    #[test]
    fn typed_filter_keys_normalize_float_bits_and_preserve_types() {
        fn assert_reflexive<T: Eq + core::fmt::Debug>(value: &T) {
            assert_eq!(value, value);
        }

        let nan = CellValue::Float(f64::from_bits(0xfff8_0000_0000_002a));
        let key = TypedValueKey::from_cell(nan);
        assert_eq!(key, TypedValueKey::Float(CanonicalFloatBits::new(f64::NAN)));
        assert_eq!(CanonicalFloatBits::new(-0.0).to_bits(), 0);
        assert_eq!(
            CanonicalFloatBits::new(-f64::NAN).to_bits(),
            0x7ff8_0000_0000_0000
        );
        assert!(matches_value(nan, &FilterOp::Equals(key.clone())));
        assert!(!matches_value(nan, &FilterOp::NotEquals(key.clone())));
        assert!(matches_value(
            CellValue::Float(-0.0),
            &FilterOp::Equals(TypedValueKey::from_cell(CellValue::Float(0.0)))
        ));
        let one_of = FilterOp::OneOf(vec![key, TypedValueKey::UInt(0)]);
        assert!(matches_value(nan, &one_of));
        assert!(matches_value(CellValue::UInt(0), &one_of));
        assert!(!matches_value(CellValue::Int(0), &one_of));
        assert!(!matches_value(CellValue::Float(0.0), &one_of));
        let expr = predicate(8, one_of);
        assert_reflexive(&expr);
        assert_eq!(expr, expr.clone());
    }

    #[test]
    fn number_range_preserves_unsigned_endpoints_and_excludes_nan() {
        let exact = (1_u64 << 53) + 1;
        let exact_bound = Some(NumericBound::UInt(exact));
        let point = FilterOp::NumberRange {
            min: exact_bound,
            max: exact_bound,
        };
        assert!(matches_value(CellValue::UInt(exact), &point));
        assert!(matches_value(CellValue::Int(exact as i64), &point));
        assert!(!matches_value(CellValue::UInt(exact - 1), &point));
        assert!(!matches_value(CellValue::Float((exact - 1) as f64), &point));
        assert!(!matches_value(CellValue::Float((exact + 1) as f64), &point));

        let range = FilterOp::NumberRange {
            min: exact_bound,
            max: Some(NumericBound::UInt(u64::MAX)),
        };
        assert!(matches_value(CellValue::UInt(u64::MAX), &range));
        assert!(!matches_value(
            CellValue::Float(18_446_744_073_709_551_616.0),
            &range
        ));
        let nan = Some(NumericBound::Float(f64::NAN.into()));
        for (min, max) in [(nan, None), (None, nan), (nan, nan)] {
            let range = FilterOp::NumberRange { min, max };
            for value in [CellValue::Int(1), CellValue::UInt(1), CellValue::Float(1.0)] {
                assert!(!matches_value(value, &range));
            }
        }
        let unbounded = FilterOp::NumberRange {
            min: None,
            max: None,
        };
        assert!(!matches_value(CellValue::Float(f64::NAN), &unbounded));
        assert!(matches_value(CellValue::Float(f64::INFINITY), &unbounded));
    }

    #[test]
    fn unicode_lowercase_matching_handles_expansion_and_overlapping_prefixes() {
        for (text, needle, contained, equal) in [
            ("Éclair", "ÉcL", true, false),
            ("Éclair", "éCLAIR", true, true),
            ("XİY", "i\u{307}y", true, false),
            ("İ", "i\u{307}", true, true),
            ("İ", "i", true, false),
            ("abc", "", true, false),
            ("", "", true, true),
            ("", "é", false, false),
        ] {
            let value = CellValue::Text(text);
            assert_eq!(
                matches_value(value, &FilterOp::ContainsUnicodeLowercase(needle.into())),
                contained
            );
            assert_eq!(
                matches_value(value, &FilterOp::EqualsUnicodeLowercase(needle.into())),
                equal
            );
        }
        let mut text = "a".repeat(50_000);
        let mut needle = "A".repeat(25_000);
        needle.push('B');
        let op = FilterOp::ContainsUnicodeLowercase(needle.into_boxed_str());
        assert!(!matches_value(CellValue::Text(&text), &op));
        text.push('b');
        assert!(matches_value(CellValue::Text(&text), &op));
    }

    #[test]
    fn read_cell_order_is_total_for_all_policies() {
        let cells = [
            Read::Missing,
            Read::Failed(0),
            Read::Failed(u16::MAX),
            Read::Value(CellValue::Null),
            Read::Value(CellValue::Bool(false)),
            Read::Value(CellValue::Bool(true)),
            Read::Value(CellValue::Int(i64::MIN)),
            Read::Value(CellValue::Int(i64::MAX - 1)),
            Read::Value(CellValue::Int(i64::MAX)),
            Read::Value(CellValue::Float(-f64::NAN)),
            Read::Value(CellValue::Float(f64::NEG_INFINITY)),
            Read::Value(CellValue::Float(-0.0)),
            Read::Value(CellValue::Float(0.0)),
            Read::Value(CellValue::Float(f64::INFINITY)),
            Read::Value(CellValue::Float(f64::from_bits(0x7ff8_0000_0000_0001))),
            Read::Value(CellValue::Float(f64::from_bits(0x7ff8_0000_0000_0002))),
            Read::Value(CellValue::Text("A")),
            Read::Value(CellValue::Text("a")),
            Read::Value(CellValue::Text("B")),
            Read::Value(CellValue::Bytes(b"A")),
            Read::Value(CellValue::Bytes(b"a")),
            Read::Value(CellValue::Custom(0)),
            Read::Value(CellValue::Custom(u64::MAX)),
        ];
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            for nulls in [NullOrder::First, NullOrder::Last] {
                for missing in [MissingOrder::First, MissingOrder::Last] {
                    for collation in [
                        TextCollation::Binary,
                        TextCollation::AsciiCaseInsensitive,
                        TextCollation::UnicodeLowercaseInsensitive,
                    ] {
                        let spec = SortKeySpec {
                            direction,
                            nulls,
                            missing,
                            collation,
                            ..SortKeySpec::default()
                        };
                        let compare = |left, right| compare_read_cells(left, right, &spec);
                        for &left in &cells {
                            assert_eq!(compare(left, left), Ordering::Equal);
                            for &right in &cells {
                                let order = compare(left, right);
                                assert_eq!(order, compare(right, left).reverse());
                                for &last in &cells {
                                    let next = compare(right, last);
                                    if !order.is_gt() && !next.is_gt() {
                                        assert!(!compare(left, last).is_gt());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sorting_respects_placement_float_order_and_collation() {
        let mut spec = SortKeySpec {
            direction: SortDirection::Descending,
            nulls: NullOrder::First,
            missing: MissingOrder::Last,
            ..SortKeySpec::default()
        };
        let expected = [
            Read::Value(CellValue::Null),
            Read::Value(CellValue::Float(f64::NAN)),
            Read::Value(CellValue::Float(f64::INFINITY)),
            Read::Value(CellValue::Float(-0.0)),
            Read::Value(CellValue::Float(f64::NEG_INFINITY)),
            Read::Missing,
            Read::Failed(1),
            Read::Failed(2),
        ];
        for pair in expected.windows(2) {
            assert!(compare_read_cells(pair[0], pair[1], &spec).is_lt());
        }

        spec.direction = SortDirection::Ascending;
        spec.missing = MissingOrder::First;
        spec.nulls = NullOrder::Last;
        let lower = Read::Value(CellValue::Text("a"));
        let upper = Read::Value(CellValue::Text("A"));
        let other = Read::Value(CellValue::Text("B"));
        assert!(compare_read_cells(Read::Failed(2), upper, &spec).is_lt());
        assert!(compare_read_cells(lower, Read::Value(CellValue::Null), &spec).is_lt());
        assert!(compare_read_cells(lower, other, &spec).is_gt());
        spec.collation = TextCollation::AsciiCaseInsensitive;
        assert!(compare_read_cells(lower, other, &spec).is_lt());
        assert!(compare_read_cells(upper, lower, &spec).is_eq());
    }

    struct FilterSource;

    impl DataSource for FilterSource {
        fn source_id(&self) -> SourceId {
            SourceId(1)
        }

        fn revision(&self) -> u64 {
            1
        }

        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::local_complete()
        }

        fn count(&self) -> Count {
            Count::Exact(1)
        }

        fn row_at(&self, ordinal: u64) -> Read<RowId> {
            if ordinal == 0 {
                Read::Value(RowId(0))
            } else {
                Read::Missing
            }
        }

        fn record_version(&self, _row: RowId) -> Read<RecordVersion> {
            Read::Value(RecordVersion(1))
        }

        fn cell(&self, _row: RowId, field: FieldId) -> Read<CellValue<'_>> {
            match field.0 {
                0 => Read::Value(CellValue::Bool(true)),
                1 => Read::Value(CellValue::Bool(false)),
                2 => Read::Missing,
                3 => Read::Failed(5),
                4 => Read::Value(CellValue::Text("ÜBER alpha")),
                5 => Read::Value(CellValue::Null),
                6 => Read::Value(CellValue::Int(42)),
                7 => Read::Value(CellValue::Float(-1.5)),
                _ => Read::Value(CellValue::Float(f64::NAN)),
            }
        }
    }

    fn predicate(field: u32, op: FilterOp) -> FilterExpr {
        FilterExpr::Predicate {
            field: FieldId(field),
            op,
        }
    }

    #[test]
    fn filtering_uses_kleene_truth_tables() {
        use TriMatch::{False, True, Unknown};

        let and = [
            [True, False, Unknown, Unknown],
            [False, False, False, False],
            [Unknown, False, Unknown, Unknown],
            [Unknown, False, Unknown, Unknown],
        ];
        let or = [
            [True, True, True, True],
            [True, False, Unknown, Unknown],
            [True, Unknown, Unknown, Unknown],
            [True, Unknown, Unknown, Unknown],
        ];
        let test = |field| predicate(field, FilterOp::Equals(TypedValueKey::Bool(true)));
        let evaluate = |expr| eval_filter(&FilterSource, RowId(0), &expr);
        for (left, negated) in [False, True, Unknown, Unknown].into_iter().enumerate() {
            assert_eq!(
                evaluate(FilterExpr::Not(Box::new(test(left as u32)))),
                negated
            );
            for right in 0..4 {
                let operands = vec![test(left as u32), test(right as u32)];
                assert_eq!(
                    evaluate(FilterExpr::And(operands.clone())),
                    and[left][right]
                );
                assert_eq!(evaluate(FilterExpr::Or(operands)), or[left][right]);
            }
        }
        assert_eq!(evaluate(FilterExpr::And(Vec::new())), True);
        assert_eq!(evaluate(FilterExpr::Or(Vec::new())), False);
    }

    #[test]
    fn filter_predicates_distinguish_data_types_and_unavailable_reads() {
        use TriMatch::{False, True, Unknown};

        let range = FilterOp::NumberRange {
            min: Some(NumericBound::Float((-1.5).into())),
            max: Some(NumericBound::Float((42.0).into())),
        };
        let cases = [
            (2, FilterOp::NotNull, Unknown),
            (3, FilterOp::IsNull, Unknown),
            (3, FilterOp::NotEquals(TypedValueKey::Null), Unknown),
            (5, FilterOp::IsNull, True),
            (5, FilterOp::NotNull, False),
            (4, FilterOp::Contains("alpha".into()), True),
            (4, FilterOp::Contains("ALPHA".into()), False),
            (
                4,
                FilterOp::ContainsAsciiInsensitive("Über ALPHA".into()),
                True,
            ),
            (4, FilterOp::ContainsAsciiInsensitive("über".into()), False),
            (4, FilterOp::ContainsAsciiInsensitive("".into()), True),
            (5, FilterOp::ContainsAsciiInsensitive("".into()), False),
            (0, range.clone(), False),
            (6, range.clone(), True),
            (7, range.clone(), True),
            (8, range, False),
            (
                6,
                FilterOp::OneOf(vec![TypedValueKey::Int(42), TypedValueKey::Null]),
                True,
            ),
            (
                6,
                FilterOp::OneOf(vec![TypedValueKey::Float(42.0.into())]),
                False,
            ),
        ];
        for (field, op, expected) in cases {
            assert_eq!(
                eval_filter(&FilterSource, RowId(0), &predicate(field, op)),
                expected
            );
        }
    }

    #[test]
    fn negotiation_prefers_local_stages_for_complete_sources() {
        use StageExecutor::{Bypass, Local};

        let caps = SourceCapabilities {
            remote_filter: true,
            remote_sort: true,
            remote_grouping: true,
            ..SourceCapabilities::local_complete()
        };
        let count = Count::Exact(10);
        let plan = ExecutionPlan::negotiate(caps, count, false, &QuerySpec::default()).unwrap();
        assert_eq!(
            plan,
            ExecutionPlan {
                filter: Bypass,
                sort: Bypass,
                tree: Bypass,
                grouping: Bypass,
                seek: Bypass,
                export_complete: true,
            }
        );

        let query = QuerySpec {
            sort: SortSpec::single(SortKeySpec::default()),
            filter: Some((FilterId(1), predicate(0, FilterOp::NotNull))),
            seek_ordinal: Some(5),
            ..QuerySpec::default()
        };
        assert_eq!(
            ExecutionPlan::negotiate(caps, count, true, &query).unwrap(),
            ExecutionPlan {
                filter: Local,
                sort: Local,
                tree: Local,
                grouping: Bypass,
                seek: Local,
                export_complete: true,
            }
        );

        // P1-24: DataCoverage::Complete without Count::Exact must refuse local global sort/filter
        // and report export_complete = false!
        let local_only = SourceCapabilities::local_complete();
        assert!(
            !ExecutionPlan::negotiate(local_only, Count::Unknown, false, &QuerySpec::default())
                .unwrap()
                .export_complete
        );
        assert_eq!(
            ExecutionPlan::negotiate(
                local_only,
                Count::Unknown,
                false,
                &QuerySpec {
                    sort: SortSpec::single(SortKeySpec::default()),
                    ..QuerySpec::default()
                }
            ),
            Err(PlanError::UnsupportedGlobalSort)
        );
    }

    #[test]
    fn incomplete_sources_refuse_unsupported_global_stages() {
        let cases = [
            (
                QuerySpec {
                    sort: SortSpec::single(SortKeySpec::default()),
                    ..QuerySpec::default()
                },
                PlanError::UnsupportedGlobalSort,
            ),
            (
                QuerySpec {
                    filter: Some((FilterId(1), predicate(0, FilterOp::NotNull))),
                    ..QuerySpec::default()
                },
                PlanError::UnsupportedGlobalFilter,
            ),
            (
                QuerySpec {
                    group_by: vec![FieldId(0)],
                    ..QuerySpec::default()
                },
                PlanError::UnsupportedGrouping,
            ),
            (
                QuerySpec {
                    seek_ordinal: Some(5),
                    ..QuerySpec::default()
                },
                PlanError::UnsupportedExactSeek,
            ),
        ];
        for coverage in [
            DataCoverage::Windowed,
            DataCoverage::Prefix(10),
            DataCoverage::Unknown,
        ] {
            let caps = SourceCapabilities {
                coverage,
                cursor_only: true,
                ..SourceCapabilities::local_complete()
            };
            for (query, error) in &cases {
                assert_eq!(
                    ExecutionPlan::negotiate(caps, Count::Exact(10), false, query),
                    Err(*error)
                );
            }
        }
    }

    #[test]
    fn remote_stages_require_exact_seek_and_tree_closure_capabilities() {
        use StageExecutor::Remote;

        let mut caps = SourceCapabilities {
            remote_grouping: true,
            cursor_only: false,
            ..SourceCapabilities::remote_paged()
        };
        let query = QuerySpec {
            sort: SortSpec::single(SortKeySpec::default()),
            filter: Some((FilterId(1), predicate(0, FilterOp::NotNull))),
            seek_ordinal: Some(5),
            ..QuerySpec::default()
        };
        let exact = Count::Exact(10);
        assert_eq!(
            ExecutionPlan::negotiate(caps, exact, false, &query),
            Err(PlanError::UnsupportedExactSeek)
        );
        caps.ordinal_seek = true;
        for count in [Count::Unknown, Count::LowerBound(10)] {
            assert_eq!(
                ExecutionPlan::negotiate(caps, count, false, &query),
                Err(PlanError::UnsupportedExactSeek)
            );
        }
        // P1-23: Incomplete/remote tree is explicitly rejected until remote occurrence paging lands.
        assert_eq!(
            ExecutionPlan::negotiate(caps, exact, true, &query),
            Err(PlanError::UnsupportedTreeClosure)
        );
        // Flat remote query succeeds with Remote stages.
        assert_eq!(
            ExecutionPlan::negotiate(caps, exact, false, &query).unwrap(),
            ExecutionPlan {
                filter: Remote,
                sort: Remote,
                tree: StageExecutor::Bypass,
                grouping: StageExecutor::Bypass,
                seek: Remote,
                export_complete: false,
            }
        );
    }

    #[test]
    fn deep_filter_expr_evaluates_clones_compares_and_drops_iteratively_without_stack_overflow() {
        let mut expr = predicate(6, FilterOp::Equals(TypedValueKey::Int(42)));
        for _ in 0..20_000 {
            expr = FilterExpr::Not(Box::new(expr));
        }
        let cloned = expr.clone();
        assert_eq!(expr, cloned);
        assert_eq!(eval_filter(&FilterSource, RowId(0), &expr), TriMatch::True);
        drop(cloned);
        drop(expr);
    }

    #[test]
    fn number_range_compares_large_i64_without_53_bit_f64_precision_loss() {
        // P1-26 regression: 2^53 + 1 must NOT match max = 2^53, and i64::MAX must NOT match min = 2^63!
        let two_53 = 9_007_199_254_740_992_i64;
        assert!(!matches_value(
            CellValue::Int(two_53 + 1),
            &FilterOp::NumberRange {
                min: None,
                max: Some(NumericBound::Float((two_53 as f64).into())),
            }
        ));
        assert!(matches_value(
            CellValue::Int(two_53),
            &FilterOp::NumberRange {
                min: None,
                max: Some(NumericBound::Float((two_53 as f64).into())),
            }
        ));
        assert!(!matches_value(
            CellValue::Int(i64::MAX),
            &FilterOp::NumberRange {
                min: Some(NumericBound::Float((9_223_372_036_854_775_808.0).into())), // 2^63
                max: None,
            }
        ));
        assert!(matches_value(
            CellValue::Int(i64::MIN),
            &FilterOp::NumberRange {
                min: Some(NumericBound::Float((-9_223_372_036_854_775_808.0).into())), // -2^63
                max: Some(NumericBound::Float((-9_223_372_036_854_775_808.0).into())),
            }
        ));
        assert!(!matches_value(
            CellValue::Int(1),
            &FilterOp::NumberRange {
                min: Some(NumericBound::Float((1.5).into())),
                max: None,
            }
        ));
        assert!(matches_value(
            CellValue::Int(-1),
            &FilterOp::NumberRange {
                min: Some(NumericBound::Float((-1.5).into())),
                max: Some(NumericBound::Float((-0.5).into())),
            }
        ));
    }

    const PAGE: PageKey = PageKey {
        source: SourceId(1),
        paging_epoch: 2,
        snapshot_rev: 3,
        route: PageRoute::TreeRoots,
        projection_hash: 5,
        start: 6,
        limit: 7,
        request_id: RequestId(8),
    };

    #[test]
    fn page_retries_replace_in_place_and_replies_are_consumed_once() {
        let mut tracker = PageRequestTracker::new(1);
        let other = PageKey {
            route: PageRoute::TreeChildren(OccurrenceId(0)),
            request_id: RequestId(9),
            ..PAGE
        };
        let retry = PageKey {
            request_id: RequestId(10),
            ..PAGE
        };
        tracker.register(PAGE).unwrap();
        let error = tracker.register(other).unwrap_err();
        assert_eq!((error.required, error.available), (2, 1));
        tracker.register(retry).unwrap();
        for stale in [
            PAGE,
            other,
            PageKey {
                source: SourceId(11),
                ..retry
            },
            PageKey {
                paging_epoch: 12,
                ..retry
            },
            PageKey {
                snapshot_rev: 13,
                ..retry
            },
            PageKey {
                projection_hash: 14,
                ..retry
            },
            PageKey { start: 15, ..retry },
            PageKey { limit: 16, ..retry },
        ] {
            assert!(!tracker.accept(stale, PAGE.source, PAGE.paging_epoch, PAGE.snapshot_rev));
        }
        assert!(!tracker.accept(retry, SourceId(99), PAGE.paging_epoch, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, 99, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, PAGE.paging_epoch, 99));
        assert!(tracker.accept(retry, PAGE.source, PAGE.paging_epoch, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, PAGE.paging_epoch, PAGE.snapshot_rev));
        tracker.register(other).unwrap();
    }

    #[test]
    fn page_routes_keep_flat_roots_and_occurrence_zero_independent() {
        let mut tracker = PageRequestTracker::new(3);
        let keys = [
            PageRoute::Flat,
            PageRoute::TreeRoots,
            PageRoute::TreeChildren(OccurrenceId(0)),
        ]
        .map(|route| PageKey { route, ..PAGE });
        for key in keys {
            tracker.register(key).unwrap();
        }
        assert_eq!(tracker.len(), 3);
        for key in keys {
            assert!(tracker.accept(key, PAGE.source, PAGE.paging_epoch, PAGE.snapshot_rev));
        }
    }

    #[test]
    fn snapshot_drift_drops_only_old_in_flight_slots() {
        let mut tracker = PageRequestTracker::new(2);
        let current = PageKey {
            snapshot_rev: 11,
            start: 42,
            request_id: RequestId(10),
            ..PAGE
        };
        tracker.register(PAGE).unwrap();
        tracker.register(current).unwrap();
        tracker.invalidate_snapshot(current.snapshot_rev);
        assert!(!tracker.accept(PAGE, PAGE.source, PAGE.paging_epoch, PAGE.snapshot_rev));
        let replacement = PageKey {
            snapshot_rev: current.snapshot_rev,
            request_id: RequestId(11),
            ..PAGE
        };
        tracker.register(replacement).unwrap();
        assert!(tracker.accept(
            current,
            current.source,
            current.paging_epoch,
            current.snapshot_rev
        ));
        assert!(tracker.accept(
            replacement,
            current.source,
            current.paging_epoch,
            current.snapshot_rev
        ));
    }
}
