use crate::{CmpOp, FieldPath, Filter, Literal, Ordered, PathError, Pattern, Test};

/// Starts a condition on the field at a path written in the source. A path
/// built at runtime goes through [`try_field`].
///
/// # Panics
///
/// If `path` is not a valid [`FieldPath`].
pub fn field(path: &'static str) -> Field {
    match try_field(path) {
        Ok(field) => field,
        Err(error) => panic!("invalid field path {path:?}: {error}"),
    }
}

/// Starts a condition on the field at `path`.
pub fn try_field(path: &str) -> Result<Field, PathError> {
    path.parse().map(Field)
}

/// Matches when every filter matches.
pub fn all(filters: impl IntoIterator<Item = Filter>) -> Filter {
    Filter::And(filters.into_iter().collect())
}

/// Matches when at least one filter matches.
pub fn any(filters: impl IntoIterator<Item = Filter>) -> Filter {
    Filter::Or(filters.into_iter().collect())
}

/// A field awaiting its test.
#[derive(Debug, Clone)]
pub struct Field(FieldPath);

impl From<FieldPath> for Field {
    fn from(path: FieldPath) -> Self {
        Field(path)
    }
}

impl Field {
    fn test(self, test: Test) -> Filter {
        Filter::Field(self.0, test)
    }

    /// Matches when the path reaches anything, including `null`, an object or an
    /// empty array. To test for absence, negate it: `!field("a").exists()`.
    pub fn exists(self) -> Filter {
        self.test(Test::Exists)
    }

    /// Matches a value equal to `value`. On an array, one equal element is enough,
    /// so this is also the test for membership.
    ///
    /// `eq(Literal::Null)` matches an explicit null and not a missing field. An
    /// `f32` is widened to `f64`, so `eq(0.1f32)` does not match a JSON `0.1`.
    pub fn eq(self, value: impl Into<Literal>) -> Filter {
        self.test(Test::Eq(value.into()))
    }

    /// The complement of [`Field::eq`], so it also matches a missing field. To
    /// require the field, write `field("a").exists() & field("a").ne(1)`.
    pub fn ne(self, value: impl Into<Literal>) -> Filter {
        !self.eq(value)
    }

    /// Matches a value equal to at least one of `values`, by the rules of
    /// [`Field::eq`]. With no values it matches nothing. To mix types, pass
    /// [`Literal`]s.
    pub fn is_in<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        self.test(Test::In(values.into_iter().map(Into::into).collect()))
    }

    /// The complement of [`Field::is_in`].
    pub fn not_in<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        !self.is_in(values)
    }

    /// Matches when the field equals each of `values`: an array holding all of
    /// them, or a single value equal to the only one given. With no values it
    /// matches every record.
    pub fn has_all<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        all(values.into_iter().map(|v| self.clone().eq(v)))
    }

    /// Matches a value greater than `bound`.
    ///
    /// Numbers compare by value, times by instant and strings by bytes, so
    /// `"10"` is less than `"9"` and `"Z"` is less than `"a"`. A time bound also
    /// compares with a string holding an RFC 3339 time. No other mix of types
    /// matches, so a record whose `a` is missing or a string satisfies
    /// `!field("a").gt(1)` but not `field("a").lte(1)`.
    ///
    /// To hold one value inside a range use [`Field::between`], because separate
    /// bounds may be met by different elements of an array.
    pub fn gt(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Gt, bound.into()))
    }

    /// Matches a value greater than or equal to `bound`, ordered as in
    /// [`Field::gt`].
    pub fn gte(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Gte, bound.into()))
    }

    /// Matches a value less than `bound`, ordered as in [`Field::gt`].
    pub fn lt(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Lt, bound.into()))
    }

    /// Matches a value less than or equal to `bound`, ordered as in [`Field::gt`].
    pub fn lte(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Lte, bound.into()))
    }

    /// One value within both bounds, inclusive. `[0, 9]` is not between 1 and
    /// 5, though it satisfies `gte(1)` and `lte(5)` taken separately.
    pub fn between(self, low: impl Into<Ordered>, high: impl Into<Ordered>) -> Filter {
        self.test(Test::Between(low.into(), high.into()))
    }

    /// Matches a string beginning with `prefix`, case-sensitively. An empty prefix
    /// matches every string and no value of another type.
    pub fn starts_with(self, prefix: impl Into<String>) -> Filter {
        self.test(Test::StartsWith(prefix.into()))
    }

    /// Matches a string ending with `suffix`, case-sensitively. An empty suffix
    /// matches every string and no value of another type.
    pub fn ends_with(self, suffix: impl Into<String>) -> Filter {
        self.test(Test::EndsWith(suffix.into()))
    }

    /// Matches a string that has `part` as a substring, case-sensitively.
    ///
    /// This is not array membership, which is [`Field::eq`]. On an array it matches
    /// if any string element has the substring, so `["abc"]` contains `"bc"`.
    pub fn contains(self, part: impl Into<String>) -> Filter {
        self.test(Test::Contains(part.into()))
    }

    /// Matches a string in which `pattern` is found anywhere. Anchor it with `^`
    /// and `$` to match the whole string. A `(?i)` flag gives a case-insensitive
    /// text test.
    pub fn regex(self, pattern: Pattern) -> Filter {
        self.test(Test::Regex(pattern))
    }
}
