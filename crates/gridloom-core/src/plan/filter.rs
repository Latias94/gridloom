//! Stack-safe filter compilation and evaluation.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use super::{FilterExpr, FilterOp, TriMatch, cmp_numeric};
use crate::error::PlanError;
use crate::id::{CustomFilterId, FieldId, RowId};
use crate::source::{CellValue, DataSource, NumericBound, Read};

/// Evaluates a filter with short-circuiting Kleene three-valued logic.
pub fn eval_filter(source: &dyn DataSource, row: RowId, expr: &FilterExpr) -> TriMatch {
    CompiledFilter::new(expr).evaluate(source, row)
}

pub(crate) fn validate_custom_filters(
    filter: &FilterExpr,
    source: Option<&dyn DataSource>,
) -> Result<(), PlanError> {
    let mut work = vec![filter];
    while let Some(node) = work.pop() {
        match node {
            FilterExpr::Custom { id, field } => {
                if !source.is_some_and(|src| src.supports_custom_filter(*id, *field)) {
                    return Err(PlanError::UnsupportedFilter(*id));
                }
            }
            FilterExpr::And(terms) | FilterExpr::Or(terms) => work.extend(terms.iter().rev()),
            FilterExpr::Not(inner) => work.push(inner),
            FilterExpr::Predicate { .. } => {}
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct CompiledFilter<'a> {
    nodes: Vec<Node<'a>>,
    stack: Vec<EvalFrame>,
}

#[derive(Debug)]
enum Node<'a> {
    Predicate(FieldId, CompiledPredicate<'a>),
    Custom(CustomFilterId, Option<FieldId>),
    // Preorder subtree end, allowing the evaluator to jump past unused operands.
    Combine { end: usize, decisive: TriMatch },
    Not,
}

#[derive(Debug)]
enum EvalFrame {
    Combine {
        end: usize,
        decisive: TriMatch,
        acc: TriMatch,
    },
    Not,
}

impl<'a> CompiledFilter<'a> {
    pub(crate) fn new(expr: &'a FilterExpr) -> Self {
        enum Task<'a> {
            Visit(&'a FilterExpr),
            End(usize),
        }

        let mut tasks = vec![Task::Visit(expr)];
        let mut nodes = Vec::new();
        while let Some(task) = tasks.pop() {
            match task {
                Task::Visit(FilterExpr::Predicate { field, op }) => {
                    nodes.push(Node::Predicate(*field, CompiledPredicate::new(op)));
                }
                Task::Visit(FilterExpr::Custom { id, field }) => {
                    nodes.push(Node::Custom(*id, *field));
                }
                Task::Visit(FilterExpr::Not(inner)) => {
                    nodes.push(Node::Not);
                    tasks.push(Task::Visit(inner));
                }
                Task::Visit(expr @ (FilterExpr::And(terms) | FilterExpr::Or(terms))) => {
                    let decisive = if matches!(expr, FilterExpr::And(_)) {
                        TriMatch::False
                    } else {
                        TriMatch::True
                    };
                    tasks.push(Task::End(nodes.len()));
                    nodes.push(Node::Combine { end: 0, decisive });
                    tasks.extend(terms.iter().rev().map(Task::Visit));
                }
                Task::End(index) => {
                    let next = nodes.len();
                    if let Node::Combine { end, .. } = &mut nodes[index] {
                        *end = next;
                    }
                }
            }
        }
        Self {
            nodes,
            stack: Vec::new(),
        }
    }

    pub(crate) fn evaluate(&mut self, source: &dyn DataSource, row: RowId) -> TriMatch {
        let mut cursor = 0;
        'visit: loop {
            let node = &self.nodes[cursor];
            cursor += 1;
            let mut value = match node {
                Node::Predicate(field, predicate) => match source.cell(row, *field) {
                    Read::Value(cell) if predicate.matches(cell) => TriMatch::True,
                    Read::Value(_) => TriMatch::False,
                    Read::Missing | Read::Failed(_) => TriMatch::Unknown,
                },
                Node::Custom(id, field) => source.eval_custom_filter(row, *id, *field),
                Node::Not => {
                    self.stack.push(EvalFrame::Not);
                    continue;
                }
                Node::Combine { end, decisive } => {
                    let identity = negate(*decisive);
                    if cursor < *end {
                        self.stack.push(EvalFrame::Combine {
                            end: *end,
                            decisive: *decisive,
                            acc: identity,
                        });
                        continue;
                    }
                    identity
                }
            };
            while let Some(frame) = self.stack.last_mut() {
                match frame {
                    EvalFrame::Not => value = negate(value),
                    EvalFrame::Combine { end, decisive, acc } => {
                        if value == *decisive {
                            cursor = *end;
                        } else {
                            if value == TriMatch::Unknown {
                                *acc = value;
                            }
                            if cursor < *end {
                                continue 'visit;
                            }
                            value = *acc;
                        }
                    }
                }
                self.stack.pop();
            }
            return value;
        }
    }
}

const fn negate(value: TriMatch) -> TriMatch {
    match value {
        TriMatch::True => TriMatch::False,
        TriMatch::False => TriMatch::True,
        TriMatch::Unknown => TriMatch::Unknown,
    }
}

#[derive(Debug)]
enum CompiledPredicate<'a> {
    Simple(&'a FilterOp),
    ContainsLowercase(alloc::string::String),
    EqualsLowercase(alloc::string::String),
}

impl<'a> CompiledPredicate<'a> {
    fn new(op: &'a FilterOp) -> Self {
        match op {
            FilterOp::ContainsUnicodeLowercase(needle) => {
                Self::ContainsLowercase(needle.to_lowercase())
            }
            FilterOp::EqualsUnicodeLowercase(needle) => {
                Self::EqualsLowercase(needle.to_lowercase())
            }
            _ => Self::Simple(op),
        }
    }

    fn matches(&self, value: CellValue<'_>) -> bool {
        match self {
            Self::ContainsLowercase(pattern) => {
                matches!(value, CellValue::Text(text) if text.to_lowercase().contains(pattern))
            }
            Self::EqualsLowercase(needle) => {
                matches!(value, CellValue::Text(text) if text.to_lowercase()==*needle)
            }
            Self::Simple(op) => match op {
                FilterOp::Equals(expected) => expected.matches(value),
                FilterOp::NotEquals(expected) => !expected.matches(value),
                FilterOp::OneOf(keys) => keys.iter().any(|key| key.matches(value)),
                FilterOp::Contains(needle) => {
                    matches!(value, CellValue::Text(text) if text.contains(&**needle))
                }
                FilterOp::ContainsAsciiInsensitive(needle) => {
                    matches!(value, CellValue::Text(text) if needle.is_empty() || text.as_bytes()
                        .windows(needle.len()).any(|part| part.eq_ignore_ascii_case(needle.as_bytes())))
                }
                FilterOp::NumberRange { min, max } => {
                    NumericBound::from_cell(value).is_some_and(|number| {
                        !number.is_nan()
                            && min.is_none_or(|bound| {
                                !bound.is_nan() && cmp_numeric(number, bound) != Ordering::Less
                            })
                            && max.is_none_or(|bound| {
                                !bound.is_nan() && cmp_numeric(number, bound) != Ordering::Greater
                            })
                    })
                }
                FilterOp::IsNull => matches!(value, CellValue::Null),
                FilterOp::NotNull => !matches!(value, CellValue::Null),
                FilterOp::ContainsUnicodeLowercase(_) | FilterOp::EqualsUnicodeLowercase(_) => {
                    unreachable!("lowercase predicates are compiled")
                }
            },
        }
    }
}

#[cfg(test)]
pub(super) fn matches_value(value: CellValue<'_>, op: &FilterOp) -> bool {
    CompiledPredicate::new(op).matches(value)
}
