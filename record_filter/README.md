# record_filter

A filter over structured records that can be built in code, written as JSON, and
run in memory or in a database without changing its meaning.

```toml
[dependencies]
record_filter = "0.1.0-dev"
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
- Types are not coerced. A time matches an RFC 3339 string.
- A path enters arrays: `tags` equals `"x"` if any element does. Two conditions on
  one array may be met by different elements.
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
`$gt`, `$gte`, `$lt`, `$lte`, `$startsWith`, `$endsWith`, `$contains` and
`$regex`. The spelling follows MongoDB's, and the behaviour is this crate's.
`{"a": 1}` is short for `{"a": {"$eq": 1}}`.

## Other record types

Implement `Record` to match a type without converting it to JSON.

## Running a filter in a store

Implement `Backend` to translate the tests a store can decide exactly.
`Filter::plan` returns that query and the part left to check with
`Filter::matches`.

Requires Rust 1.88. Licensed under MIT.
