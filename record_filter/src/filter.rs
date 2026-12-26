use std::ops;

use chrono::{DateTime, Utc};

use crate::{FieldPath, List, Literal, Ordered, Pattern, Record, ValueRef};

/// A condition on a record.
///
/// Logic is two-valued and `Not` is the exact complement, so `!field("a").eq(1)`
/// matches a record that has no `a`. An empty `And` matches every record and an
/// empty `Or` matches none.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Filter {
    /// Every part matches. Evaluation is in order and stops at the first part
    /// that does not.
    And(Vec<Filter>),
    /// At least one part matches. Evaluation is in order and stops at the first
    /// part that does.
    Or(Vec<Filter>),
    /// Matches exactly when the inner filter does not.
    Not(Box<Filter>),
    /// A [`Test`] on the values the path reaches.
    Field(FieldPath, Test),
}

/// A test on the values a path reaches. It holds if any of them satisfies it,
/// and is false for a missing field or a value of another type.
///
/// A path step through an array visits each record in it, and the last step
/// tests each element of an array. Arrays nested directly in arrays are not
/// entered.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Test {
    /// The path reaches something, `null` included.
    Exists,
    /// `Null` matches an explicit null and not a missing field.
    Eq(Literal),
    /// Equal to any of the literals. An empty list holds for nothing.
    In(Vec<Literal>),
    /// The value orders against the bound as the [`CmpOp`] says. The value is the
    /// left operand, so `Gt` with a bound of 5 means `value > 5`.
    Cmp(CmpOp, Ordered),
    /// A string with this prefix, case-sensitively.
    StartsWith(String),
    /// A string with this suffix, case-sensitively.
    EndsWith(String),
    /// A string with this substring, case-sensitively.
    Contains(String),
    /// A string in which the pattern is found anywhere.
    Regex(Pattern),
    /// One value within both bounds, inclusive.
    Between(Ordered, Ordered),
}

/// How a value must order against the bound of a [`Test::Cmp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// Greater than the bound.
    Gt,
    /// Greater than or equal to the bound.
    Gte,
    /// Less than the bound.
    Lt,
    /// Less than or equal to the bound.
    Lte,
}

impl Filter {
    /// Evaluates the filter against `record` in memory. There is no error case: a
    /// test on a missing field or a mismatched type is false.
    ///
    /// A [`serde_json::Value`] can be passed directly. One that is not an object
    /// has no keys, so a top-level array is not entered.
    pub fn matches(&self, record: &dyn Record) -> bool {
        match self {
            Filter::And(parts) => parts.iter().all(|part| part.matches(record)),
            Filter::Or(parts) => parts.iter().any(|part| part.matches(record)),
            Filter::Not(inner) => !inner.matches(record),
            Filter::Field(path, test) => {
                let segments = path.segments();
                record
                    .get(&segments[0])
                    .is_some_and(|value| test.reached(value, &segments[1..]))
            }
        }
    }
}

impl Test {
    fn reached(&self, value: ValueRef<'_>, rest: &[String]) -> bool {
        let Some((key, deeper)) = rest.split_first() else {
            return match value {
                _ if matches!(self, Test::Exists) => true,
                ValueRef::List(list) => elements(list).any(|element| self.holds(&element)),
                value => self.holds(&value),
            };
        };
        let step = |record: &dyn Record| {
            record
                .get(key)
                .is_some_and(|next| self.reached(next, deeper))
        };
        match value {
            ValueRef::Record(record) => step(record),
            ValueRef::List(list) => elements(list).any(|element| match element {
                ValueRef::Record(record) => step(record),
                _ => false,
            }),
            _ => false,
        }
    }

    fn holds(&self, value: &ValueRef<'_>) -> bool {
        match self {
            Test::Exists => true,
            Test::Eq(literal) => equals(value, literal),
            Test::In(literals) => literals.iter().any(|literal| equals(value, literal)),
            Test::Cmp(op, bound) => compare(value, bound).is_some_and(|order| match op {
                CmpOp::Gt => order.is_gt(),
                CmpOp::Gte => order.is_ge(),
                CmpOp::Lt => order.is_lt(),
                CmpOp::Lte => order.is_le(),
            }),
            Test::StartsWith(prefix) => text(value).is_some_and(|s| s.starts_with(prefix)),
            Test::EndsWith(suffix) => text(value).is_some_and(|s| s.ends_with(suffix)),
            Test::Contains(part) => text(value).is_some_and(|s| s.contains(part)),
            Test::Between(low, high) => {
                compare(value, low).is_some_and(|o| o.is_ge())
                    && compare(value, high).is_some_and(|o| o.is_le())
            }
            Test::Regex(pattern) => text(value).is_some_and(|s| pattern.is_match(s)),
        }
    }
}

fn elements(list: &dyn List) -> impl Iterator<Item = ValueRef<'_>> {
    (0..list.len()).filter_map(|i| list.at(i))
}

fn text<'v>(value: &'v ValueRef<'_>) -> Option<&'v str> {
    match value {
        ValueRef::Str(s) => Some(s),
        _ => None,
    }
}

fn equals(value: &ValueRef<'_>, literal: &Literal) -> bool {
    match literal {
        Literal::Null => matches!(value, ValueRef::Null),
        Literal::Bool(expected) => matches!(value, ValueRef::Bool(b) if b == expected),
        Literal::Ordered(expected) => compare(value, expected).is_some_and(|o| o.is_eq()),
    }
}

/// How `value` orders against `bound`, or `None` if the types differ.
fn compare(value: &ValueRef<'_>, bound: &Ordered) -> Option<std::cmp::Ordering> {
    match (value, bound) {
        (ValueRef::Number(a), Ordered::Number(b)) => a.partial_cmp(b),
        (ValueRef::Str(a), Ordered::Str(b)) => Some(a.as_ref().cmp(b.as_str())),
        (ValueRef::Time(a), Ordered::Time(b)) => Some(a.cmp(b)),
        (ValueRef::Str(a), Ordered::Time(b)) => DateTime::parse_from_rfc3339(a)
            .ok()
            .map(|a| a.with_timezone(&Utc).cmp(b)),
        _ => None,
    }
}

impl ops::BitAnd for Filter {
    type Output = Filter;

    fn bitand(self, other: Filter) -> Filter {
        match self {
            Filter::And(mut parts) => {
                parts.push(other);
                Filter::And(parts)
            }
            first => Filter::And(vec![first, other]),
        }
    }
}

impl ops::BitOr for Filter {
    type Output = Filter;

    fn bitor(self, other: Filter) -> Filter {
        match self {
            Filter::Or(mut parts) => {
                parts.push(other);
                Filter::Or(parts)
            }
            first => Filter::Or(vec![first, other]),
        }
    }
}

impl ops::Not for Filter {
    type Output = Filter;

    fn not(self) -> Filter {
        Filter::Not(Box::new(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field;

    /// A new operator fails to compile here until it has a builder, a JSON
    /// spelling and an evaluator case.
    #[test]
    fn every_operator_has_a_builder_a_spelling_and_an_evaluator_case() {
        let record = serde_json::json!({ "a": "x" });
        let built = [
            field("a").exists(),
            field("a").eq("x"),
            field("a").is_in(["x"]),
            field("a").gte("x"),
            field("a").between("w", "y"),
            field("a").starts_with("x"),
            field("a").ends_with("x"),
            field("a").contains("x"),
            field("a").regex(Pattern::new("x").unwrap()),
        ];
        let mut seen = [false; 9];
        for filter in built {
            let Filter::Field(_, test) = &filter else {
                panic!("{filter:?} is not a field test");
            };
            let index = match test {
                Test::Exists => 0,
                Test::Eq(_) => 1,
                Test::In(_) => 2,
                Test::Cmp(..) => 3,
                Test::StartsWith(_) => 4,
                Test::EndsWith(_) => 5,
                Test::Contains(_) => 6,
                Test::Regex(_) => 7,
                Test::Between(..) => 8,
            };
            seen[index] = true;
            assert!(filter.matches(&record), "{filter:?}");
            let text = serde_json::to_string(&filter).unwrap();
            assert_eq!(serde_json::from_str::<Filter>(&text).unwrap(), filter);
        }
        assert_eq!(seen, [true; 9]);
    }
}
