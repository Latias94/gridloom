//! Total-order `SortSpec`, `FilterExpr`, `ExecutionPlan`, and snapshot-validated `PageKey`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::error::{CapacityError, CapacityKind, PlanError};
use crate::id::{FieldId, FilterId, RequestId, RouteId, RowId, SourceId};
use crate::source::{
    CellValue, Count, DataCoverage, DataSource, OwnedValue, Read, SourceCapabilities,
};
use crate::units::SortDirection;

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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SortKeySpec {
    pub field: FieldId,
    pub direction: SortDirection,
    pub nulls: NullOrder,
    pub missing: MissingOrder,
    pub collation: TextCollation,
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
/// is reversed by descending order. Non-null types sort by type first: bool,
/// int, float, text, bytes, custom.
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

fn compare_values(left: CellValue<'_>, right: CellValue<'_>, collation: TextCollation) -> Ordering {
    match (left, right) {
        (CellValue::Bool(left), CellValue::Bool(right)) => left.cmp(&right),
        (CellValue::Int(left), CellValue::Int(right)) => left.cmp(&right),
        (CellValue::Float(left), CellValue::Float(right)) => left.total_cmp(&right),
        (CellValue::Text(left), CellValue::Text(right)) => match collation {
            TextCollation::Binary => left.cmp(right),
            TextCollation::AsciiCaseInsensitive => left
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
                .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
                .then_with(|| left.cmp(right)),
        },
        (CellValue::Bytes(left), CellValue::Bytes(right)) => left.cmp(right),
        (CellValue::Custom(left), CellValue::Custom(right)) => left.cmp(&right),
        _ => value_kind(left).cmp(&value_kind(right)),
    }
}

const fn value_kind(value: CellValue<'_>) -> u8 {
    match value {
        CellValue::Null => 0,
        CellValue::Bool(_) => 1,
        CellValue::Int(_) => 2,
        CellValue::Float(_) => 3,
        CellValue::Text(_) => 4,
        CellValue::Bytes(_) => 5,
        CellValue::Custom(_) => 6,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TriMatch {
    True,
    False,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FilterOp {
    Equals(OwnedValue),
    NotEquals(OwnedValue),
    Contains(Box<str>),
    ContainsAsciiInsensitive(Box<str>),
    NumberRange { min: Option<f64>, max: Option<f64> },
    IsNull,
    NotNull,
    OneOf(Vec<OwnedValue>),
}

#[derive(Debug)]
pub enum FilterExpr {
    Predicate { field: FieldId, op: FilterOp },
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

impl Drop for FilterExpr {
    fn drop(&mut self) {
        let mut worklist = Vec::new();
        match self {
            Self::Predicate { .. } => return,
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
                Self::Predicate { .. } => {}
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

/// Evaluates a predicate iteratively with short-circuiting Kleene 3-valued logic.
///
/// Uses an explicit heap work stack so arbitrarily deep filter trees never overflow the call stack.
pub fn eval_filter(source: &dyn DataSource, row: RowId, expr: &FilterExpr) -> TriMatch {
    enum Frame<'a> {
        And {
            terms: &'a [FilterExpr],
            index: usize,
            acc: TriMatch,
        },
        Or {
            terms: &'a [FilterExpr],
            index: usize,
            acc: TriMatch,
        },
        Not,
    }

    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut current: Option<&FilterExpr> = Some(expr);
    let mut value = TriMatch::True;

    loop {
        if let Some(node) = current.take() {
            match node {
                FilterExpr::Predicate { field, op } => {
                    value = match source.cell(row, *field) {
                        Read::Value(cell) => {
                            if matches_value(cell, op) {
                                TriMatch::True
                            } else {
                                TriMatch::False
                            }
                        }
                        Read::Missing | Read::Failed(_) => TriMatch::Unknown,
                    };
                }
                FilterExpr::And(terms) => {
                    if let Some((first, rest)) = terms.split_first() {
                        stack.push(Frame::And {
                            terms: rest,
                            index: 0,
                            acc: TriMatch::True,
                        });
                        current = Some(first);
                        continue;
                    }
                    value = TriMatch::True;
                }
                FilterExpr::Or(terms) => {
                    if let Some((first, rest)) = terms.split_first() {
                        stack.push(Frame::Or {
                            terms: rest,
                            index: 0,
                            acc: TriMatch::False,
                        });
                        current = Some(first);
                        continue;
                    }
                    value = TriMatch::False;
                }
                FilterExpr::Not(inner) => {
                    stack.push(Frame::Not);
                    current = Some(inner);
                    continue;
                }
            }
        }

        let Some(frame) = stack.last_mut() else {
            return value;
        };
        match frame {
            Frame::Not => {
                stack.pop();
                value = match value {
                    TriMatch::True => TriMatch::False,
                    TriMatch::False => TriMatch::True,
                    TriMatch::Unknown => TriMatch::Unknown,
                };
            }
            Frame::And { terms, index, acc } => match value {
                TriMatch::False => {
                    stack.pop();
                    value = TriMatch::False;
                }
                TriMatch::True | TriMatch::Unknown => {
                    if value == TriMatch::Unknown {
                        *acc = TriMatch::Unknown;
                    }
                    if let Some(next) = terms.get(*index) {
                        *index += 1;
                        current = Some(next);
                    } else {
                        value = *acc;
                        stack.pop();
                    }
                }
            },
            Frame::Or { terms, index, acc } => match value {
                TriMatch::True => {
                    stack.pop();
                    value = TriMatch::True;
                }
                TriMatch::False | TriMatch::Unknown => {
                    if value == TriMatch::Unknown {
                        *acc = TriMatch::Unknown;
                    }
                    if let Some(next) = terms.get(*index) {
                        *index += 1;
                        current = Some(next);
                    } else {
                        value = *acc;
                        stack.pop();
                    }
                }
            },
        }
    }
}

/// Exact `#![no_std]` comparison between an `i64` and an `f64` without 53-bit truncation.
fn cmp_i64_f64(value: i64, bound: f64) -> Option<Ordering> {
    let bits = bound.to_bits();
    let sign = (bits >> 63) != 0;
    let exp_raw = ((bits >> 52) & 0x7ff) as i32;
    let mant = bits & ((1_u64 << 52) - 1);

    if exp_raw == 0x7ff {
        return if mant != 0 {
            None
        } else if sign {
            Some(Ordering::Greater)
        } else {
            Some(Ordering::Less)
        };
    }
    if exp_raw == 0 && mant == 0 {
        return Some(value.cmp(&0));
    }

    let (exp, sig) = if exp_raw == 0 {
        (-1022, mant)
    } else {
        (exp_raw - 1023, (1_u64 << 52) | mant)
    };

    if exp >= 63 {
        return if !sign {
            Some(Ordering::Less)
        } else if exp == 63 && mant == 0 {
            Some(value.cmp(&i64::MIN))
        } else {
            Some(Ordering::Greater)
        };
    }
    if exp < 0 {
        return if sign {
            Some(if value >= 0 {
                Ordering::Greater
            } else {
                Ordering::Less
            })
        } else {
            Some(if value <= 0 {
                Ordering::Less
            } else {
                Ordering::Greater
            })
        };
    }

    let shift = exp - 52;
    if shift >= 0 {
        let mag = i128::from(sig) << (shift as u32);
        let bound_int = if sign { -mag } else { mag };
        return Some(i128::from(value).cmp(&bound_int));
    }
    let rshift = (-shift) as u32;
    let int_mag = i128::from(sig >> rshift);
    let has_frac = (sig & ((1_u64 << rshift) - 1)) != 0;
    let int_val = if sign { -int_mag } else { int_mag };
    match i128::from(value).cmp(&int_val) {
        Ordering::Equal if !has_frac => Some(Ordering::Equal),
        Ordering::Equal if sign => Some(Ordering::Greater),
        Ordering::Equal => Some(Ordering::Less),
        non_eq => Some(non_eq),
    }
}

fn matches_value(value: CellValue<'_>, op: &FilterOp) -> bool {
    match op {
        FilterOp::Equals(expected) => value == expected.as_cell_value(),
        FilterOp::NotEquals(expected) => value != expected.as_cell_value(),
        FilterOp::Contains(needle) => {
            matches!(value, CellValue::Text(text) if text.contains(&**needle))
        }
        FilterOp::ContainsAsciiInsensitive(needle) => {
            let CellValue::Text(text) = value else {
                return false;
            };
            needle.is_empty()
                || text
                    .as_bytes()
                    .windows(needle.len())
                    .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
        }
        FilterOp::NumberRange { min, max } => match value {
            CellValue::Int(number) => {
                min.is_none_or(|bound| {
                    cmp_i64_f64(number, bound).is_some_and(|ord| ord != Ordering::Less)
                }) && max.is_none_or(|bound| {
                    cmp_i64_f64(number, bound).is_some_and(|ord| ord != Ordering::Greater)
                })
            }
            CellValue::Float(number) => {
                !number.is_nan()
                    && min.is_none_or(|bound| !bound.is_nan() && number >= bound)
                    && max.is_none_or(|bound| !bound.is_nan() && number <= bound)
            }
            _ => false,
        },
        FilterOp::IsNull => matches!(value, CellValue::Null),
        FilterOp::NotNull => !matches!(value, CellValue::Null),
        FilterOp::OneOf(values) => values.iter().any(|item| value == item.as_cell_value()),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ParentMatchPolicy {
    #[default]
    PathOnly,
    IncludeSubtree,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuerySpec {
    pub sort: SortSpec,
    pub filter: Option<(FilterId, FilterExpr)>,
    pub parent_match_policy: ParentMatchPolicy,
    pub group_by: Vec<FieldId>,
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

impl ExecutionPlan {
    pub fn negotiate(
        caps: SourceCapabilities,
        count: Count,
        has_topology: bool,
        query: &QuerySpec,
    ) -> Result<Self, PlanError> {
        use StageExecutor::{Bypass, Local, Remote};

        let complete_exact = caps.coverage == DataCoverage::Complete && count.exact().is_some();
        let sort = negotiate_stage(
            !query.sort.is_empty(),
            complete_exact,
            caps.remote_sort,
            PlanError::UnsupportedGlobalSort,
        )?;
        let filter = negotiate_stage(
            query.filter.is_some(),
            complete_exact,
            caps.remote_filter,
            PlanError::UnsupportedGlobalFilter,
        )?;
        let grouping = if query.group_by.is_empty() {
            Bypass
        } else if caps.remote_grouping {
            Remote
        } else {
            return Err(PlanError::UnsupportedGrouping);
        };
        let seek = if query.seek_ordinal.is_none() {
            Bypass
        } else if caps.cursor_only || !caps.ordinal_seek || count.exact().is_none() {
            return Err(PlanError::UnsupportedExactSeek);
        } else if complete_exact {
            Local
        } else {
            Remote
        };
        let tree = if !has_topology {
            Bypass
        } else if complete_exact {
            Local
        } else {
            return Err(PlanError::UnsupportedTreeClosure);
        };
        Ok(Self {
            filter,
            sort,
            tree,
            grouping,
            seek,
            export_complete: complete_exact,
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
    pub query_epoch: u64,
    pub snapshot_rev: u64,
    pub route: RouteId,
    pub projection_hash: u64,
    pub start: u64,
    pub limit: u32,
    pub request_id: RequestId,
}

/// Bounded set of outstanding page requests, with one live request per route and start.
#[derive(Debug)]
pub struct PageRequestTracker {
    max_in_flight: usize,
    in_flight: BTreeMap<(RouteId, u64), PageKey>,
}

impl PageRequestTracker {
    pub const fn new(max_in_flight: usize) -> Self {
        Self {
            max_in_flight,
            in_flight: BTreeMap::new(),
        }
    }

    /// Replaces a retry in place, even at capacity. Each request uses a fresh ID.
    pub fn register(&mut self, key: PageKey) -> Result<(), CapacityError> {
        let slot = (key.route, key.start);
        if self.in_flight.len() == self.max_in_flight && !self.in_flight.contains_key(&slot) {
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
        current_query_epoch: u64,
        current_snapshot_rev: u64,
    ) -> bool {
        if reply.source != current_source
            || reply.query_epoch != current_query_epoch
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

    /// Drops any in-flight page requests that do not match the current source, query epoch,
    /// and snapshot revision so stale requests cannot permanently occupy capacity.
    pub fn invalidate_context(
        &mut self,
        current_source: SourceId,
        current_query_epoch: u64,
        current_snapshot_rev: u64,
    ) {
        self.in_flight.retain(|_, key| {
            key.source == current_source
                && key.query_epoch == current_query_epoch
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

    use crate::id::RecordVersion;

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
                    for collation in [TextCollation::Binary, TextCollation::AsciiCaseInsensitive] {
                        let spec = SortKeySpec {
                            direction,
                            nulls,
                            missing,
                            collation,
                            ..SortKeySpec::default()
                        };
                        let compare = |left, right| compare_read_cells(left, right, &spec);
                        for (left_index, &left) in cells.iter().enumerate() {
                            for (right_index, &right) in cells.iter().enumerate() {
                                let order = compare(left, right);
                                assert_eq!(order, compare(right, left).reverse());
                                assert_eq!(order.is_eq(), left_index == right_index);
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
            Read::Value(CellValue::Float(0.0)),
            Read::Value(CellValue::Float(-0.0)),
            Read::Value(CellValue::Float(-f64::NAN)),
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
        assert!(compare_read_cells(upper, lower, &spec).is_lt());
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
        let test = |field| predicate(field, FilterOp::Equals(OwnedValue::Bool(true)));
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
            min: Some(-1.5),
            max: Some(42.0),
        };
        let cases = [
            (2, FilterOp::NotNull, Unknown),
            (3, FilterOp::IsNull, Unknown),
            (3, FilterOp::NotEquals(OwnedValue::Null), Unknown),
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
                FilterOp::OneOf(vec![OwnedValue::Int(42), OwnedValue::Null]),
                True,
            ),
            (6, FilterOp::OneOf(vec![OwnedValue::Float(42.0)]), False),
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
            group_by: vec![FieldId(0)],
            seek_ordinal: Some(5),
            ..QuerySpec::default()
        };
        assert_eq!(
            ExecutionPlan::negotiate(caps, count, true, &query).unwrap(),
            ExecutionPlan {
                filter: Local,
                sort: Local,
                tree: Local,
                grouping: StageExecutor::Remote,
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
            group_by: vec![FieldId(0)],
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
                grouping: Remote,
                seek: Remote,
                export_complete: false,
            }
        );
    }

    #[test]
    fn deep_filter_expr_evaluates_clones_compares_and_drops_iteratively_without_stack_overflow() {
        let mut expr = predicate(6, FilterOp::Equals(OwnedValue::Int(42)));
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
                max: Some(two_53 as f64),
            }
        ));
        assert!(matches_value(
            CellValue::Int(two_53),
            &FilterOp::NumberRange {
                min: None,
                max: Some(two_53 as f64),
            }
        ));
        assert!(!matches_value(
            CellValue::Int(i64::MAX),
            &FilterOp::NumberRange {
                min: Some(9_223_372_036_854_775_808.0), // 2^63
                max: None,
            }
        ));
        assert!(matches_value(
            CellValue::Int(i64::MIN),
            &FilterOp::NumberRange {
                min: Some(-9_223_372_036_854_775_808.0), // -2^63
                max: Some(-9_223_372_036_854_775_808.0),
            }
        ));
        assert!(!matches_value(
            CellValue::Int(1),
            &FilterOp::NumberRange {
                min: Some(1.5),
                max: None,
            }
        ));
        assert!(matches_value(
            CellValue::Int(-1),
            &FilterOp::NumberRange {
                min: Some(-1.5),
                max: Some(-0.5),
            }
        ));
    }

    const PAGE: PageKey = PageKey {
        source: SourceId(1),
        query_epoch: 2,
        snapshot_rev: 3,
        route: RouteId(4),
        projection_hash: 5,
        start: 6,
        limit: 7,
        request_id: RequestId(8),
    };

    #[test]
    fn page_retries_replace_in_place_and_replies_are_consumed_once() {
        let mut tracker = PageRequestTracker::new(1);
        let other = PageKey {
            route: RouteId(9),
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
                query_epoch: 12,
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
            assert!(!tracker.accept(stale, PAGE.source, PAGE.query_epoch, PAGE.snapshot_rev));
        }
        assert!(!tracker.accept(retry, SourceId(99), PAGE.query_epoch, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, 99, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, PAGE.query_epoch, 99));
        assert!(tracker.accept(retry, PAGE.source, PAGE.query_epoch, PAGE.snapshot_rev));
        assert!(!tracker.accept(retry, PAGE.source, PAGE.query_epoch, PAGE.snapshot_rev));
        tracker.register(other).unwrap();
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
        assert!(!tracker.accept(PAGE, PAGE.source, PAGE.query_epoch, PAGE.snapshot_rev));
        let replacement = PageKey {
            snapshot_rev: current.snapshot_rev,
            request_id: RequestId(11),
            ..PAGE
        };
        tracker.register(replacement).unwrap();
        assert!(tracker.accept(
            current,
            current.source,
            current.query_epoch,
            current.snapshot_rev
        ));
        assert!(tracker.accept(
            replacement,
            current.source,
            current.query_epoch,
            current.snapshot_rev
        ));
    }
}
