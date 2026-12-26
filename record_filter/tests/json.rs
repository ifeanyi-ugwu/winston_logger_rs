use chrono::{TimeZone, Utc};
use record_filter::{field, Filter, Literal};

fn parse(text: &str) -> Filter {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

#[test]
fn shorthand_parses_to_the_canonical_form() {
    assert_eq!(parse(r#"{"a":1}"#), field("a").eq(1));
    assert_eq!(parse(r#"{"a":null}"#), field("a").eq(Literal::Null));
    assert_eq!(
        parse(r#"{"a":1,"b":2}"#),
        field("a").eq(1) & field("b").eq(2)
    );
    assert_eq!(
        parse(r#"{"a":{"$gt":1,"$lt":5}}"#),
        field("a").gt(1) & field("a").lt(5)
    );
    assert_eq!(parse(r#"{"a":{"$ne":1}}"#), field("a").ne(1));
    assert_eq!(parse(r#"{"a":{"$nin":[1]}}"#), field("a").not_in([1]));
    assert_eq!(parse(r#"{"a":{"$exists":false}}"#), !field("a").exists());
    assert_eq!(parse(r#"{"a":{"$not":{"$gt":1}}}"#), !field("a").gt(1));
    assert_eq!(
        parse(r#"{"a":{"$or":[{"$eq":"x"},{"$eq":"y"}]}}"#),
        field("a").eq("x") | field("a").eq("y")
    );
}

#[test]
fn a_filter_that_would_lose_meaning_is_rejected() {
    for text in [
        r#"{"$foo":{"$eq":1}}"#,
        r#"{"a":{"$foo":1}}"#,
        r#"{"a":{"b":1}}"#,
        r#"{"a":{"$eq":{"b":1}}}"#,
        r#"{"a":{}}"#,
        r#"{"a":[1]}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a":{"$gt":1,"$gt":2}}"#,
        r#"{"a":{"$gt":true}}"#,
        r#"{"a":{"$regex":"("}}"#,
        r#"{"a[x]":1}"#,
        r#"{"a":{"$not":1}}"#,
        r#"{"a":{"$not":{}}}"#,
        r#"[]"#,
    ] {
        assert!(
            serde_json::from_str::<Filter>(text).is_err(),
            "{text} parsed"
        );
    }
}

#[test]
fn a_number_in_arbitrary_precision_form_parses() {
    let number = |digits| format!(r#"{{"a":{{"$serde_json::private::Number":"{digits}"}}}}"#);
    assert_eq!(parse(&number("1.5")), field("a").eq(1.5));
    assert_eq!(parse(&number("-7")), field("a").eq(-7));
    assert!(serde_json::from_str::<Filter>(&number("1e400")).is_err());
}

#[test]
fn an_error_names_where_it_is() {
    let error = serde_json::from_str::<Filter>(r#"{"$and":[{"a":1},{"b":{"$gt":[]}}]}"#)
        .unwrap_err()
        .to_string();
    assert!(error.contains("/$and/1/b/$gt"), "{error}");
}

#[test]
fn excessive_nesting_is_rejected() {
    let text = format!("{}{{}}{}", r#"{"$not":"#.repeat(80), "}".repeat(80));
    assert!(serde_json::from_str::<Filter>(&text).is_err());
}

#[test]
fn a_filter_at_the_depth_limit_round_trips_and_one_past_it_does_not_serialize() {
    let nested = |levels| {
        let leaf = field("a").is_in([Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()]);
        (0..levels).fold(leaf, |inner, _| Filter::And(vec![inner]))
    };
    let text = serde_json::to_string(&nested(32)).unwrap();
    assert_eq!(parse(&text), nested(32));
    assert!(serde_json::to_string(&nested(33)).is_err());
}

#[test]
fn a_year_rfc_3339_cannot_write_does_not_serialize() {
    let time = Utc.with_ymd_and_hms(10_000, 1, 1, 0, 0, 0).unwrap();
    assert!(serde_json::to_string(&field("a").lt(time)).is_err());
}

#[test]
fn a_non_finite_float_does_not_serialize() {
    assert!(serde_json::to_string(&field("a").eq(f64::INFINITY)).is_err());
}

/// Can only fail with serde_json's `arbitrary_precision` feature on:
/// `cargo test -p record_filter --features serde_json/arbitrary_precision`.
#[test]
fn a_number_reads_the_same_in_a_filter_and_a_record() {
    for digits in [
        "18446744073709551615",
        "18446744073709551617",
        "-9223372036854775809",
        "170141183460469231731687303715884105727",
        "170141183460469231731687303715884105728",
        "1.5",
    ] {
        let text = format!(r#"{{"a":{digits}}}"#);
        let record: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(parse(&text).matches(&record), "{digits}");
        let from_value: Filter = serde_json::from_value(record.clone()).unwrap();
        assert!(from_value.matches(&record), "{digits} through a Value");
    }
}
