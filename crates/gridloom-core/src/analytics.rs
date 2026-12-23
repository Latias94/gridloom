//! Lease-validated aggregation and faceting over committed direct matches.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::error::PlanError;
use crate::id::{FieldId, RowId};
use crate::plan::{
    CompiledFilter, FilterExpr, TextCollation, TriMatch, cmp_numeric, compare_values,
    validate_custom_filters,
};
use crate::source::{CellValue, DataCoverage, DataSource, NumericBound, OwnedValue, TypedValueKey};

/// Ordering of distinct values returned in [`ColumnFacets::unique_counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FacetOrder {
    /// Deterministic value order with nulls last.
    #[default]
    ByValue,
    /// Source row order of first occurrence.
    FirstSeen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Aggregation {
    Sum,
    /// Preserves integral sums through i128. Floating inputs use compensated summation.
    SumExact,
    Avg,
    Min,
    Max,
    CountRows,
    CountNonNull,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnFacets {
    pub unique_counts: Vec<(TypedValueKey, OwnedValue, u64)>,
    pub min_max: Option<(OwnedValue, OwnedValue)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AggregateValue {
    Null,
    Int(i64),
    UInt(u64),
    Int128(i128),
    Float(f64),
}
impl AggregateValue {
    fn integer(sum: i128, signed: bool) -> Self {
        if signed && let Ok(value) = i64::try_from(sum) {
            Self::Int(value)
        } else if let Ok(value) = u64::try_from(sum) {
            Self::UInt(value)
        } else {
            Self::Int128(sum)
        }
    }
    pub(crate) fn into_owned(self) -> Result<OwnedValue, PlanError> {
        Ok(match self {
            Self::Null => OwnedValue::Null,
            Self::Int(v) => OwnedValue::Int(v),
            Self::UInt(v) => OwnedValue::UInt(v),
            Self::Float(v) => OwnedValue::Float(v),
            Self::Int128(_) => return Err(PlanError::AggregateOverflow),
        })
    }
}

pub(crate) fn aggregate_rows(
    source: &dyn DataSource,
    rows: impl Iterator<Item = Result<RowId, PlanError>>,
    requests: &[(FieldId, Aggregation)],
) -> Result<Vec<AggregateValue>, PlanError> {
    let mut accumulators: Vec<_> = requests
        .iter()
        .map(|&(_, op)| Accumulator::new(op))
        .collect();
    for row in rows {
        let row = row?;
        for (&(field, op), accumulator) in requests.iter().zip(&mut accumulators) {
            let value = if op == Aggregation::CountRows {
                CellValue::Null
            } else {
                source
                    .cell(row, field)
                    .value()
                    .ok_or(PlanError::IncompleteData)?
            };
            accumulator.push(value);
        }
    }
    accumulators.into_iter().map(Accumulator::finish).collect()
}

enum Accumulator {
    Sum {
        integer: Option<i128>,
        float: Neumaier,
        has_float: bool,
        has_number: bool,
        signed: bool,
        exact: bool,
    },
    Avg {
        count: u64,
        mean: f64,
    },
    Extremum(Extremum, Option<(NumericBound, OwnedValue)>),
    Count {
        non_null_only: bool,
        count: u64,
    },
}

#[derive(Clone, Copy)]
enum Extremum {
    Min,
    Max,
}

impl Extremum {
    fn update(
        self,
        current: &mut Option<(NumericBound, OwnedValue)>,
        candidate: NumericBound,
        value: CellValue<'_>,
    ) {
        let direction = match self {
            Self::Min => Ordering::Less,
            Self::Max => Ordering::Greater,
        };
        if current
            .as_ref()
            .is_none_or(|(prior, _)| cmp_numeric(candidate, *prior) == direction)
        {
            *current = Some((candidate, value.to_owned_value()));
        }
    }
}

impl Accumulator {
    fn new(op: Aggregation) -> Self {
        match op {
            Aggregation::Sum | Aggregation::SumExact => Self::Sum {
                integer: Some(0),
                float: Neumaier::default(),
                has_float: false,
                has_number: false,
                signed: false,
                exact: op == Aggregation::SumExact,
            },
            Aggregation::Avg => Self::Avg {
                count: 0,
                mean: 0.0,
            },
            Aggregation::Min => Self::Extremum(Extremum::Min, None),
            Aggregation::Max => Self::Extremum(Extremum::Max, None),
            Aggregation::CountRows | Aggregation::CountNonNull => Self::Count {
                non_null_only: op == Aggregation::CountNonNull,
                count: 0,
            },
        }
    }

    fn push(&mut self, value: CellValue<'_>) {
        if let Self::Count {
            non_null_only,
            count,
        } = self
        {
            *count += u64::from(!*non_null_only || !matches!(value, CellValue::Null));
            return;
        }
        let Some(number) = finite_number(value) else {
            return;
        };
        match self {
            Self::Sum {
                integer,
                float,
                has_float,
                has_number,
                signed,
                ..
            } => {
                *has_number = true;
                match number {
                    NumericBound::Int(value) => {
                        *signed = true;
                        *integer = integer.and_then(|sum| sum.checked_add(i128::from(value)));
                    }
                    NumericBound::UInt(value) => {
                        *integer = integer.and_then(|sum| sum.checked_add(i128::from(value)));
                    }
                    NumericBound::Float(value) => {
                        *has_float = true;
                        float.add(value.as_f64());
                    }
                }
            }
            Self::Avg { count, mean } => {
                let value = as_float(number);
                let prev = *count;
                *count += 1;
                let total = *count as f64;
                if prev == 0 {
                    *mean = value;
                } else if mean.is_sign_negative() == value.is_sign_negative() {
                    *mean += (value - *mean) / total;
                } else {
                    *mean = *mean * (prev as f64 / total) + value / total;
                }
            }
            Self::Extremum(kind, current) => kind.update(current, number, value),
            Self::Count { .. } => {}
        }
    }

    fn finish(self) -> Result<AggregateValue, PlanError> {
        use AggregateValue as Value;
        Ok(match self {
            Self::Sum {
                has_number: false, ..
            }
            | Self::Avg { count: 0, .. } => Value::Null,
            Self::Sum {
                integer,
                mut float,
                has_float,
                signed,
                exact,
                ..
            } => {
                let sum = integer.ok_or(PlanError::AggregateOverflow)?;
                if has_float {
                    float.add_integer(sum);
                    Value::Float(float.total())
                } else if exact {
                    Value::integer(sum, signed)
                } else {
                    Value::Float(sum as f64)
                }
            }
            Self::Avg { mean, .. } => Value::Float(mean),
            Self::Extremum(_, value) => match value {
                Some((_, OwnedValue::Int(v))) => Value::Int(v),
                Some((_, OwnedValue::UInt(v))) => Value::UInt(v),
                Some((_, OwnedValue::Float(v))) => Value::Float(v),
                _ => Value::Null,
            },
            Self::Count { count, .. } => Value::UInt(count),
        })
    }
}

fn finite_number(value: CellValue<'_>) -> Option<NumericBound> {
    match value {
        CellValue::Float(value) if !value.is_finite() => None,
        _ => NumericBound::from_cell(value),
    }
}

fn as_float(number: NumericBound) -> f64 {
    match number {
        NumericBound::Int(value) => value as f64,
        NumericBound::UInt(value) => value as f64,
        NumericBound::Float(value) => value.as_f64(),
    }
}

struct Neumaier {
    sum: f64,
    correction: f64,
    scale: f64,
}

impl Default for Neumaier {
    fn default() -> Self {
        Self {
            sum: 0.0,
            correction: 0.0,
            scale: 1.0,
        }
    }
}

impl Neumaier {
    fn add_integer(&mut self, integer: i128) {
        let sign = if integer < 0 { -1.0 } else { 1.0 };
        let mut remaining = integer.unsigned_abs();
        while remaining != 0 {
            let bits = u128::BITS - remaining.leading_zeros();
            let shift = bits.saturating_sub(f64::MANTISSA_DIGITS);
            let high = (remaining >> shift) << shift;
            self.add(sign * high as f64);
            remaining -= high;
        }
    }

    fn add(&mut self, value: f64) {
        let mut value = value * self.scale;
        if !(self.sum + value).is_finite() {
            self.sum *= 0.5;
            self.correction *= 0.5;
            self.scale *= 0.5;
            value *= 0.5;
        }
        let next = self.sum + value;
        self.correction += if self.sum.abs() >= value.abs() {
            (self.sum - next) + value
        } else {
            (value - next) + self.sum
        };
        self.sum = next;
    }

    fn total(&self) -> f64 {
        (self.sum + self.correction) / self.scale
    }
}

/// Evaluates column facets directly against a complete [`DataSource`] without requiring
/// a prepared view, excluding filter conjuncts that depend solely on `field`.
pub fn compute_column_facets(
    source: &dyn DataSource,
    field: FieldId,
    filter: Option<&FilterExpr>,
    order: FacetOrder,
) -> Result<ColumnFacets, PlanError> {
    if source.capabilities().coverage != DataCoverage::Complete
        || source
            .topology()
            .is_some_and(|topology| !topology.is_complete())
    {
        return Err(PlanError::IncompleteData);
    }
    let count = source.count().exact().ok_or(PlanError::IncompleteData)?;
    if let Some(expr) = filter {
        validate_custom_filters(expr, Some(source))?;
    }
    facets(source, count, field, filter, order)
}

pub(crate) fn facets(
    source: &dyn DataSource,
    count: u64,
    field: FieldId,
    filter: Option<&FilterExpr>,
    order: FacetOrder,
) -> Result<ColumnFacets, PlanError> {
    let mut filters = facet_filters(filter, field);
    let mut indices = BTreeMap::<TypedValueKey, usize>::new();
    let mut unique_counts = Vec::<(TypedValueKey, OwnedValue, u64)>::new();
    let mut min = None;
    let mut max = None;
    'rows: for ordinal in 0..count {
        let row = source
            .row_at(ordinal)
            .value()
            .ok_or(PlanError::IncompleteData)?;
        let mut unknown = false;
        for filter in &mut filters {
            match filter.evaluate(source, row) {
                TriMatch::False => continue 'rows,
                TriMatch::Unknown => unknown = true,
                TriMatch::True => {}
            }
        }
        if unknown {
            return Err(PlanError::IncompleteData);
        }
        let value = source
            .cell(row, field)
            .value()
            .ok_or(PlanError::IncompleteData)?;
        let key = TypedValueKey::from_cell(value);
        if let Some(&index) = indices.get(&key) {
            unique_counts[index].2 += 1;
        } else {
            let owned = key.as_cell_value().to_owned_value();
            let index = unique_counts.len();
            indices.insert(key.clone(), index);
            unique_counts.push((key, owned, 1));
        }
        if let Some(number) = finite_number(value) {
            Extremum::Min.update(&mut min, number, value);
            Extremum::Max.update(&mut max, number, value);
        }
    }
    if order == FacetOrder::ByValue {
        unique_counts.sort_unstable_by(|(left, _, _), (right, _, _)| {
            let null = |key: &TypedValueKey| matches!(key, TypedValueKey::Null);
            null(left)
                .cmp(&null(right))
                .then_with(|| {
                    compare_values(
                        left.as_cell_value(),
                        right.as_cell_value(),
                        TextCollation::Binary,
                    )
                })
                .then_with(|| left.cmp(right))
        });
    }
    Ok(ColumnFacets {
        unique_counts,
        min_max: min.zip(max).map(|((_, min), (_, max))| (min, max)),
    })
}

fn facet_filters(filter: Option<&FilterExpr>, field: FieldId) -> Vec<CompiledFilter<'_>> {
    let mut stack: Vec<_> = filter.into_iter().collect();
    let mut filters = Vec::new();
    while let Some(conjunct) = stack.pop() {
        if let FilterExpr::And(children) = conjunct {
            stack.extend(children.iter().rev());
        } else if !depends_only_on(conjunct, field) {
            filters.push(CompiledFilter::new(conjunct));
        }
    }
    filters
}

fn depends_only_on(expr: &FilterExpr, target: FieldId) -> bool {
    let mut stack = vec![expr];
    let mut has_target = false;
    while let Some(expr) = stack.pop() {
        match expr {
            FilterExpr::And(children) | FilterExpr::Or(children) => stack.extend(children),
            FilterExpr::Not(child) => stack.push(child),
            FilterExpr::Predicate { field, .. }
            | FilterExpr::Custom {
                field: Some(field), ..
            } if *field == target => has_target = true,
            _ => return false,
        }
    }
    has_target
}
