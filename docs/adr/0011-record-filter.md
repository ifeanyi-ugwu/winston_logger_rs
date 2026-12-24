# ADR 0011 — Record filter

**Status:** Accepted. Implemented.

## Context

`winston_transport::query_dsl` was a filter over `serde_json::Value`, meant to be usable
beyond logging. It had two evaluators, the in-memory one and the MongoDB translation in
`winston_mongodb`, and they gave different answers to the same filter.

- The translation merged operators on one field into one document, so a repeated operator
  overwrote the earlier one. `gt 18 AND (lt 30 OR gt 50)` became `gt 50 AND lt 30`.
- A comparator with no translation became `$eq`.
- `ne` on a missing field was false in memory and true in MongoDB.
- `Exists`, `NotExists`, `Empty` and `NotEmpty` were never true in memory.
- The comparators outnumbered what the builders and the JSON parser could construct, which was
  `eq`, `gt` and `lt`. There was no `not` and no serializer.

A widened filter was destructive: `query_consuming` deletes the documents it emitted.

Requirements:

- A filter means the same thing on every backend.
- Usable without the logger, against record types other than `LogInfo`.
- Serializable, so a filter can be stored or sent.

## Decision

A new crate, `record_filter`, answers one question: does this record match? It depends on
`serde`, `serde_json`, `regex` and `chrono`, with no async runtime, no `logform` and no
feature flags. A flag that removes an operator would change what a stored filter means.

`winston_transport` depends on it and re-exports it. `LogQuery` stays there and keeps the
time window, levels, search term, order, paging and projection. `LogQuery::predicate()`
turns levels, search term and filter into one `Filter`. The time window stays with each
backend, which knows where its timestamp lives and how to parse it.

For entries written in time order with RFC 3339 timestamps, a query reads the same from a
file and from MongoDB, which keeps times to the millisecond: a `limit` of 0 selects
nothing, `fields` are exact names, and a descending order returns the newest matches first.
A file takes its line order as time order.

### Model

```rust
#[non_exhaustive]
pub enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
    Field(FieldPath, Test),
}

#[non_exhaustive]
pub enum Test {
    Exists,
    Eq(Literal),
    In(Vec<Literal>),
    Cmp(CmpOp, Ordered),
    StartsWith(String),
    EndsWith(String),
    Contains(String),
    Regex(Pattern),
    Between(Ordered, Ordered),
}

pub enum CmpOp { Gt, Gte, Lt, Lte }
pub enum Literal { Null, Bool(bool), Ordered(Ordered) }
pub enum Ordered { Number(Number), Str(String), Time(DateTime<Utc>) }
pub struct Number;  // i128 or f64, compared exactly
pub struct Pattern; // source and compiled regex; flags are inline, as in `(?i)`
pub struct FieldPath(Vec<String>);
```

`Literal`, `Ordered` and `ValueRef` are `#[non_exhaustive]`.

`Ordered` excludes booleans and null, so `gt(true)` does not compile.

### Semantics

- Logic is two-valued. `Not` is the exact complement and the only negation. `ne(x)` is
  `Not(Eq(x))`, so it matches a record that lacks the field.
- Every test on a missing field is false. `null` is present: `Exists` is true, and
  `Eq(Null)` matches only an explicit null.
- A type mismatch is false, never an error or a coercion. The exception is a `Time`
  literal, which compares with an RFC 3339 string because JSON logs store time that way.
- A path step fans out over the records inside an array, and a final test sees the array's
  elements. Arrays nested directly in arrays are not entered. A test is true if any
  reached value satisfies it. `a > 1 AND a < 5` can
  therefore be satisfied by two different elements.
- `between` needs one value inside both bounds, inclusive. `$between` takes two bounds.
- A path is a list of keys, and `\.` escapes a literal dot, as in `http\.status`. `[`,
  `]` and `*` are rejected.

### Records

```rust
pub trait Record {
    fn get(&self, key: &str) -> Option<ValueRef<'_>>;
}

pub trait List {
    fn len(&self) -> usize;
    fn at(&self, index: usize) -> Option<ValueRef<'_>>;
}

pub enum ValueRef<'a> {
    Null,
    Bool(bool),
    Number(Number),
    Str(Cow<'a, str>),
    Time(DateTime<Utc>),
    List(&'a dyn List),
    Record(&'a dyn Record),
}

impl Filter {
    pub fn matches(&self, record: &dyn Record) -> bool;
}
```

The crate implements `Record` for `serde_json::Map` and `serde_json::Value`. `winston_transport` implements it for
a borrowed view of `LogInfo`, so matching does not clone the entry.

### Backends

```rust
pub trait Backend {
    type Query;
    /// `None` when the store cannot decide this test exactly as `Filter::matches` does.
    fn test(&self, path: &FieldPath, test: &Test) -> Option<Self::Query>;
    fn and(&self, parts: Vec<Self::Query>) -> Self::Query;
    fn or(&self, parts: Vec<Self::Query>) -> Self::Query;
    fn not(&self, inner: Self::Query) -> Self::Query;
}

/// `pushed` returns a superset of the matches and `residual` removes the rest.
pub struct Plan<Q> {
    pub pushed: Option<Q>,
    pub residual: Option<Filter>,
}

impl Filter {
    pub fn plan<B: Backend>(&self, backend: &B) -> Plan<B::Query>;
}
```

The planner is shared by all backends:

- `And` pushes the parts that translate, and the rest is residual.
- `Or` pushes only if every branch pushes something. The whole node stays residual unless
  every branch is exact.
- `Not` pushes only an exact child, because negating a superset loses matches.
- A refused `Between` pushes the store's `gte` and `lte`, which select a superset, and
  stays residual.

With a residual, a backend must apply `skip`, `limit` and projection after it. A consuming
query must record a document for deletion only after the residual accepts it. The residual
is observable, so a query that streams candidates to the client can be noticed.

MongoDB translation:

- `Not` is `$nor`.
- `Eq(Null)` is `$type: 10`, because `$eq: null` also matches a missing field.
- `In` is an `$or` of equalities, because `$in` with a null also matches a missing field.
- Prefix, suffix and substring tests are escaped regexes, and a suffix anchors with `\z`.
- A regex of plain text and `|` is pushed. Any other stays residual, as the two dialects
  differ.
- `Time` is pushed only for the top-level `timestamp` and only at whole milliseconds, and
  no other test on `timestamp` is pushed.
- `_id`, an all-digit key and a key holding a dot or starting with `$` stay residual,
  because MongoDB reads them differently.
- A NaN or an integer wider than `i64` stays residual.

### Builder and JSON

```rust
field("user.age").gte(18) & (field("status").eq("active") | field("role").is_in(["admin", "ops"]))
!field("path").starts_with("/health")
```

`&`, `|`, `!`, `all` and `any` replace the macros. `field` takes a `&'static str` and panics
on a malformed one. `try_field`, `FieldPath::from_str` and `FieldPath::from_segments` are
the fallible routes.

```json
{"$and": [{"user.age": {"$gte": 18}},
          {"$not": {"path": {"$startsWith": "/health"}}},
          {"ts": {"$gt": {"$date": "2026-01-01T00:00:00Z"}}}]}
```

The spelling follows MongoDB's without being MongoDB's language. The parser accepts
`{"a": 1}`, several keys or operators as an implicit `$and`, `$ne`, `$nin`, and `$and` or
`$or` or `$not` under a field. The serializer emits one canonical form. Unknown `$` operators,
object literals, duplicate keys and excessive nesting are errors that name their location.
A non-finite float, a year
outside 0000 to 9999 and more than 32 levels of `And`, `Or` and `Not` are serialization
errors, so that what serializes also deserializes.

### Scope of v1

In: and, or, not, exists, eq, in, gt, gte, lt, lte, starts_with, ends_with, contains,
regex, between, and the sugar ne, not_in and has_all.

Out: closures, length and emptiness tests, multiple-of, same-day (a range covers it),
array and object equality, same-element matching, array indexes, field-to-field
comparison, arithmetic, aggregation and a text syntax. Same-element matching is the first
candidate to add.

v1 is complete when these hold as tests:

1. `parse(serialize(f)) == f`.
2. `!!f` matches what `f` matches, De Morgan holds, `And([])` is true and `Or([])` false.
3. For any backend, including a fake one that refuses tests at random, the pushed query
   returns a superset of the matches, and pushed plus residual equals `matches`.
4. MongoDB agrees with `matches` on generated filters and documents (`container-tests`).
5. Every operator has a builder, a JSON spelling and an evaluator case.
6. One `LogQuery` returns the same entries from a file and from MongoDB.

## Alternatives

- **CEL.** A real expression language, and the choice if users need one. A missing field
  is an error there, and translating arbitrary expressions to a database is harder than
  this crate.
- **JSONLogic.** `==` coerces types and there are no date operators.
- **MongoDB's query language.** Adopting it whole ties every backend to its behaviour.
- **LogQL.** A text language tied to Loki's streams. It could be a front end.
- **A module in `winston_transport`.** Cheaper, and the crate becomes a public dependency
  whose breaking changes are also `winston_transport`'s. The crate is chosen because the
  filter is meant for use outside the logger, and the boundary makes the compiler enforce
  that.

## Migration

Each step compiles and is one pull request.

1. Add `record_filter` with laws 1, 2, 3 and 5. No consumer changes.
2. Implement `Record` for `LogInfo` in `winston_transport`.
3. Add the MongoDB `Backend` beside the old translator, with law 4.
4. Switch over: `LogQuery::filter` becomes `Option<Filter>`; `matches_query`,
   `build_filter` and the example use it, and both MongoDB sources apply the residual.
5. Delete `query_dsl`, its macros and `to_mongodb_filter.rs`, and drop `jsonpath-rust` and
   `dateparser` from `winston_transport`.
6. Fix `LogQuery`: fallible `from`, `until` and `search_term`; projection without `level`
   or `message` on MongoDB; `limit(0)`; descending order on files, through a buffer of
   `start + limit` entries; and an error from `DynQueryHandle::query`.

The crate stays at `0.1` until the file and MongoDB backends pass laws 4 and 6.
