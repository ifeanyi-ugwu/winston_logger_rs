use chrono::{TimeZone, Utc};
use record_filter::{field, try_field, FieldPath, Filter, Literal, Pattern, Record, ValueRef};
use serde_json::json;

#[test]
fn a_missing_field_fails_every_test_and_satisfies_their_complements() {
    let record = json!({});
    assert!(!field("a").exists().matches(&record));
    assert!(!field("a").eq(Literal::Null).matches(&record));
    assert!(!field("a").lt(1).matches(&record));
    assert!(field("a").ne(1).matches(&record));
    assert!(field("a").not_in([1]).matches(&record));
}

#[test]
fn null_is_present() {
    let record = json!({ "a": null });
    assert!(field("a").exists().matches(&record));
    assert!(field("a").eq(Literal::Null).matches(&record));
}

#[test]
fn types_are_not_coerced() {
    let record = json!({ "n": "1", "b": 1 });
    assert!(!field("n").eq(1).matches(&record));
    assert!(!field("n").gt(0).matches(&record));
    assert!(!field("b").eq(true).matches(&record));
}

#[test]
fn numbers_compare_exactly_across_integers_and_floats() {
    let record = json!({ "n": 9_007_199_254_740_993_u64 });
    let float = 9_007_199_254_740_992.0_f64;
    assert!(!field("n").eq(float).matches(&record));
    assert!(field("n").gt(float).matches(&record));
    assert!(!field("n").eq(f64::NAN).matches(&record));
    assert!(field("h").lt(2.5).matches(&json!({ "h": 2 })));
}

#[test]
fn a_time_matches_an_rfc_3339_string() {
    let noon = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
    let record = json!({ "ts": "2026-01-01T13:00:00+01:00" });
    assert!(field("ts").eq(noon).matches(&record));
    assert!(!field("ts").gt(noon).matches(&record));
}

#[test]
fn a_path_enters_arrays() {
    let record = json!({ "tags": ["a", "b"], "items": [{ "id": 1 }, { "id": 2 }] });
    assert!(field("tags").eq("b").matches(&record));
    assert!(field("tags").has_all(["a", "b"]).matches(&record));
    assert!(field("items.id").eq(2).matches(&record));
    assert!(!field("items.id").eq(3).matches(&record));
}

#[test]
fn between_needs_one_value_inside_both_bounds() {
    let between = field("a").between(1, 5);
    for (value, expected) in [
        (json!(3), true),
        (json!(9), false),
        (json!([0, 9]), false),
        (json!([0, 3, 9]), true),
    ] {
        assert_eq!(between.matches(&json!({ "a": value })), expected, "{value}");
    }
}

#[test]
fn nested_arrays_are_not_entered() {
    let record = json!({ "a": [[1], [{ "b": 1 }]] });
    assert!(!field("a").eq(1).matches(&record));
    assert!(!field("a.b").exists().matches(&record));
}

#[test]
fn an_empty_array_exists() {
    let record = json!({ "a": [] });
    assert!(field("a").exists().matches(&record));
    assert!(!field("a").eq(Literal::Null).matches(&record));
}

#[test]
fn text_tests_apply_to_strings() {
    let record = json!({ "m": "Connection refused", "n": 10 });
    assert!(field("m").starts_with("Conn").matches(&record));
    assert!(field("m").ends_with("refused").matches(&record));
    assert!(field("m").contains("tion ref").matches(&record));
    assert!(field("m")
        .regex(Pattern::new("(?i)CONNECTION").unwrap())
        .matches(&record));
    assert!(!field("n").contains("1").matches(&record));
}

#[test]
fn a_record_type_of_the_callers_own_can_be_matched() {
    struct Span {
        millis: u64,
    }
    impl Record for Span {
        fn get(&self, key: &str) -> Option<ValueRef<'_>> {
            (key == "millis").then(|| ValueRef::Number(self.millis.into()))
        }
    }
    assert!(field("millis").gt(100).matches(&Span { millis: 250 }));
}

#[test]
fn an_escaped_dot_names_one_key() {
    let record = json!({ "http.status": 200 });
    assert!(field(r"http\.status").eq(200).matches(&record));
    assert!(!field("http.status").exists().matches(&record));
}

#[test]
fn a_malformed_path_is_rejected() {
    for path in ["", "a..b", ".a", "a.", "$a", "a[0]", "a.*", r"a\x", r"a\"] {
        assert!(path.parse::<FieldPath>().is_err(), "{path:?} parsed");
    }
}

#[test]
fn empty_and_matches_everything_and_empty_or_nothing() {
    assert!(Filter::And(vec![]).matches(&json!({})));
    assert!(!Filter::Or(vec![]).matches(&json!({})));
}

#[test]
fn a_record_with_vectors_of_its_own_types_can_be_matched() {
    struct Query {
        table: String,
        millis: u64,
    }
    impl Record for Query {
        fn get(&self, key: &str) -> Option<ValueRef<'_>> {
            match key {
                "table" => Some(ValueRef::from(&self.table)),
                "millis" => Some(ValueRef::from(&self.millis)),
                _ => None,
            }
        }
    }
    impl<'a> From<&'a Query> for ValueRef<'a> {
        fn from(query: &'a Query) -> Self {
            ValueRef::Record(query)
        }
    }
    struct Request {
        tags: Vec<String>,
        queries: Vec<Query>,
    }
    impl Record for Request {
        fn get(&self, key: &str) -> Option<ValueRef<'_>> {
            match key {
                "tags" => Some(ValueRef::List(&self.tags)),
                "queries" => Some(ValueRef::List(&self.queries)),
                _ => None,
            }
        }
    }

    let request = Request {
        tags: vec!["checkout".into()],
        queries: vec![Query {
            table: "orders".into(),
            millis: 900,
        }],
    };
    assert!(field("tags").eq("checkout").matches(&request));
    assert!(field("queries.table").eq("orders").matches(&request));
    assert!(field("queries.millis").gt(500).matches(&request));
}

#[test]
fn a_path_built_at_runtime_is_checked_and_not_a_panic() {
    let key = "region";
    let record = json!({ "attrs": { "region": "eu", "http.status": 200 } });
    let built = try_field(&format!("attrs.{key}")).unwrap();
    assert!(built.eq("eu").matches(&record));
    assert!(try_field("a..b").is_err());

    let path = FieldPath::from_segments(["attrs", "http.status"]).unwrap();
    assert!(record_filter::Field::from(path).eq(200).matches(&record));
    for segments in [vec![], vec![""], vec!["$a"], vec!["a[0]"]] {
        assert!(
            FieldPath::from_segments(segments.clone()).is_err(),
            "{segments:?}"
        );
    }
}
