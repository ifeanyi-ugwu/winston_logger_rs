use std::cell::Cell;

use chrono::{TimeZone, Utc};
use proptest::prelude::*;
use record_filter::{
    field, Backend, CmpOp, FieldPath, Filter, Literal, Ordered, Pattern, Test as Check,
};
use serde_json::{Map, Value};

// Keys and scalars come from small pools so that filters and records collide.
fn key() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["a", "b", "c.d"]).prop_map(str::to_owned)
}

fn text() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["", "x", "xy", "2026-01-01T00:00:00Z"]).prop_map(str::to_owned)
}

fn scalar() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        (-2i64..3).prop_map(Value::from),
        Just(Value::from(1.5)),
        text().prop_map(Value::from),
    ]
}

fn record() -> impl Strategy<Value = Value> {
    let value = scalar().prop_recursive(3, 24, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
            prop::collection::vec((key(), inner), 0..3)
                .prop_map(|entries| Value::Object(entries.into_iter().collect::<Map<_, _>>())),
        ]
    });
    prop::collection::vec((key(), value), 0..3)
        .prop_map(|entries| Value::Object(entries.into_iter().collect()))
}

fn path() -> impl Strategy<Value = FieldPath> {
    prop::collection::vec(key(), 1..3).prop_map(|keys| FieldPath::from_segments(keys).unwrap())
}

fn ordered() -> impl Strategy<Value = Ordered> {
    prop_oneof![
        (-2i64..3).prop_map(Ordered::from),
        any::<u64>().prop_map(Ordered::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Ordered::from),
        text().prop_map(Ordered::from),
        (0i64..4_000_000_000, 0u32..1_000_000_000)
            .prop_map(|(s, n)| Ordered::from(Utc.timestamp_opt(s, n).unwrap())),
    ]
}

fn literal() -> impl Strategy<Value = Literal> {
    prop_oneof![
        Just(Literal::Null),
        any::<bool>().prop_map(Literal::from),
        ordered().prop_map(Literal::from),
    ]
}

fn check() -> impl Strategy<Value = Check> {
    let op = prop::sample::select(vec![CmpOp::Gt, CmpOp::Gte, CmpOp::Lt, CmpOp::Lte]);
    prop_oneof![
        Just(Check::Exists),
        literal().prop_map(Check::Eq),
        prop::collection::vec(literal(), 0..3).prop_map(Check::In),
        (op, ordered()).prop_map(|(op, bound)| Check::Cmp(op, bound)),
        (ordered(), ordered()).prop_map(|(low, high)| Check::Between(low, high)),
        text().prop_map(Check::StartsWith),
        text().prop_map(Check::EndsWith),
        text().prop_map(Check::Contains),
        prop::sample::select(vec!["x", "^x$", "(?i)Y"])
            .prop_map(|p| Check::Regex(Pattern::new(p).unwrap())),
    ]
}

fn filter() -> impl Strategy<Value = Filter> {
    let leaf = (path(), check()).prop_map(|(path, check)| Filter::Field(path, check));
    leaf.prop_recursive(3, 24, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Filter::And),
            prop::collection::vec(inner.clone(), 0..3).prop_map(Filter::Or),
            inner.prop_map(|f| !f),
        ]
    })
}

/// A store whose query language is `Filter` and which refuses the tests picked
/// by `refusals`.
struct Refusing {
    refusals: u64,
    asked: Cell<u32>,
}

impl Backend for Refusing {
    type Query = Filter;

    fn test(&self, path: &FieldPath, test: &Check) -> Option<Filter> {
        let n = self.asked.replace(self.asked.get() + 1);
        (self.refusals & (1 << (n % 64)) == 0).then(|| Filter::Field(path.clone(), test.clone()))
    }

    fn and(&self, parts: Vec<Filter>) -> Filter {
        assert!(parts.len() >= 2);
        Filter::And(parts)
    }

    fn or(&self, parts: Vec<Filter>) -> Filter {
        assert!(parts.len() >= 2);
        Filter::Or(parts)
    }

    fn not(&self, inner: Filter) -> Filter {
        !inner
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    #[test]
    fn serialized_filters_parse_back_equal(filter in filter()) {
        let text = serde_json::to_string(&filter).unwrap();
        prop_assert_eq!(serde_json::from_str::<Filter>(&text).unwrap(), filter);
    }

    #[test]
    fn negation_and_de_morgan(a in filter(), b in filter(), record in record()) {
        let both = a.clone() & b.clone();
        let either = a.clone() | b.clone();
        prop_assert_eq!((!!a.clone()).matches(&record), a.matches(&record));
        prop_assert_eq!(
            (!both).matches(&record),
            (!a.clone() | !b.clone()).matches(&record)
        );
        prop_assert_eq!((!either).matches(&record), (!a & !b).matches(&record));
    }

    #[test]
    fn a_plan_means_what_its_filter_means(
        filter in filter(),
        record in record(),
        refusals in any::<u64>(),
    ) {
        let plan = filter.plan(&Refusing { refusals, asked: Cell::new(0) });
        let pushed = plan.pushed.is_none_or(|q| q.matches(&record));
        let residual = plan.residual.is_none_or(|r| r.matches(&record));

        prop_assert!(pushed || !filter.matches(&record), "the store dropped a match");
        prop_assert_eq!(pushed && residual, filter.matches(&record));
    }
}

#[test]
fn a_store_that_refuses_nothing_leaves_no_residual() {
    let filter: Filter = serde_json::from_str(r#"{"$or":[{"a":1},{"$not":{"b":2}}]}"#).unwrap();
    let plan = filter.plan(&Refusing {
        refusals: 0,
        asked: Cell::new(0),
    });
    assert_eq!(plan.pushed, Some(filter));
    assert_eq!(plan.residual, None);
}

/// Refuses tests on the field `no`.
struct RefusingField;

impl Backend for RefusingField {
    type Query = Filter;

    fn test(&self, path: &FieldPath, test: &Check) -> Option<Filter> {
        (path.to_string() != "no").then(|| Filter::Field(path.clone(), test.clone()))
    }

    fn and(&self, parts: Vec<Filter>) -> Filter {
        Filter::And(parts)
    }

    fn or(&self, parts: Vec<Filter>) -> Filter {
        Filter::Or(parts)
    }

    fn not(&self, inner: Filter) -> Filter {
        !inner
    }
}

#[test]
fn an_or_with_a_partly_pushed_branch_keeps_itself_as_residual() {
    let filter = (field("yes").eq(1) & field("no").eq(1)) | field("yes").eq(2);
    let plan = filter.plan(&RefusingField);
    assert_eq!(plan.pushed, Some(field("yes").eq(1) | field("yes").eq(2)));
    assert_eq!(plan.residual, Some(filter));
}

/// Refuses `Between` and decides every other test.
struct NoBetween;

impl Backend for NoBetween {
    type Query = Filter;

    fn test(&self, path: &FieldPath, test: &Check) -> Option<Filter> {
        (!matches!(test, Check::Between(..))).then(|| Filter::Field(path.clone(), test.clone()))
    }

    fn and(&self, parts: Vec<Filter>) -> Filter {
        Filter::And(parts)
    }

    fn or(&self, parts: Vec<Filter>) -> Filter {
        Filter::Or(parts)
    }

    fn not(&self, inner: Filter) -> Filter {
        !inner
    }
}

#[test]
fn a_refused_between_still_narrows_what_the_store_returns() {
    let between = field("a").between(1, 5);
    let plan = between.plan(&NoBetween);
    assert_eq!(plan.pushed, Some(field("a").gte(1) & field("a").lte(5)));
    assert_eq!(plan.residual, Some(between));
}
