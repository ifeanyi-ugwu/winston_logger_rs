# record_filter

A filter over structured records that can be built in code, written as JSON, and
run in memory or in a database without changing its meaning.

```toml
[dependencies]
record_filter = "0.1"
serde_json = "1"
```

```rust
use record_filter::{field, Filter};
use serde_json::json;

let filter = field("user.age").gte(18)
    & (field("status").eq("active") | field("role").is_in(["admin", "ops"]));

let record = json!({ "user": { "age": 30 }, "status": "active" });
assert!(filter.matches(&record));

// The same filter as data.
let text = serde_json::to_string(&filter).unwrap();
assert_eq!(serde_json::from_str::<Filter>(&text).unwrap(), filter);
```

## Semantics

- A test on a missing field is false. `null` is present.
- `!` is the exact complement, so `field("a").ne(1)` matches a record without `a`.
- Types are not coerced, with one exception: a time in a filter also matches an
  RFC 3339 string. A string in a filter does not match a time in a record.
- A path enters arrays: `tags` equals `"x"` if any element does. Two conditions on
  one array may be met by different elements.
- `between(1, 5)` needs one value inside both bounds, so `[0, 9]` is not between.
- `\.` is a literal dot: `http\.status` names one key.

## JSON

```json
{"$and": [
  {"user.age": {"$gte": 18}},
  {"$not": {"path": {"$startsWith": "/health"}}},
  {"ts": {"$gt": {"$date": "2026-01-01T00:00:00Z"}}}
]}
```

The operators are `$and`, `$or`, `$not`, `$exists`, `$eq`, `$ne`, `$in`, `$nin`,
`$gt`, `$gte`, `$lt`, `$lte`, `$between`, `$startsWith`, `$endsWith`, `$contains` and
`$regex`. `$not` also works under a field. The spelling follows MongoDB's, and the behaviour is this crate's.
`{"a": 1}` is short for `{"a": {"$eq": 1}}`.

## Paths built at runtime

`field` takes a literal and panics on a bad one. `try_field` takes any string and
returns an error, and `FieldPath::from_segments` takes keys that need no escaping.

## Other record types

Implement `Record` to match a type without converting it to JSON. A `Vec` of
`String`s, numbers, booleans or `DateTime<Utc>` times is a list. So is a `Vec` of
your own records, once `From<&'a YourType>` is implemented for `ValueRef<'a>`.

## Running a filter in a store

Implement `Backend` to translate the tests a store can decide exactly.
`Filter::plan` returns that query and the part left to check with
`Filter::matches`.

Requires Rust 1.88.

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
