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
        r#"[]"#,
    ] {
        assert!(
            serde_json::from_str::<Filter>(text).is_err(),
            "{text} parsed"
        );
    }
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
fn a_non_finite_float_does_not_serialize() {
    assert!(serde_json::to_string(&field("a").eq(f64::INFINITY)).is_err());
}
