use crate::{CmpOp, FieldPath, Filter, Literal, Ordered, Pattern, Test};

/// Starts a condition on the field at `path`.
///
/// # Panics
///
/// If `path` is not a valid [`FieldPath`]. Parse a path that is not a literal
/// with [`str::parse`] and pass the result to [`Field::from`].
pub fn field(path: &str) -> Field {
    match path.parse() {
        Ok(path) => Field(path),
        Err(error) => panic!("invalid field path {path:?}: {error}"),
    }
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

    pub fn exists(self) -> Filter {
        self.test(Test::Exists)
    }

    pub fn eq(self, value: impl Into<Literal>) -> Filter {
        self.test(Test::Eq(value.into()))
    }

    /// The complement of [`Field::eq`], so it also matches a missing field. To
    /// require the field, write `field("a").exists() & field("a").ne(1)`.
    pub fn ne(self, value: impl Into<Literal>) -> Filter {
        !self.eq(value)
    }

    pub fn is_in<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        self.test(Test::In(values.into_iter().map(Into::into).collect()))
    }

    /// The complement of [`Field::is_in`].
    pub fn not_in<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        !self.is_in(values)
    }

    /// Matches an array holding every one of `values`.
    pub fn has_all<V: Into<Literal>>(self, values: impl IntoIterator<Item = V>) -> Filter {
        all(values.into_iter().map(|v| self.clone().eq(v)))
    }

    pub fn gt(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Gt, bound.into()))
    }

    pub fn gte(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Gte, bound.into()))
    }

    pub fn lt(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Lt, bound.into()))
    }

    pub fn lte(self, bound: impl Into<Ordered>) -> Filter {
        self.test(Test::Cmp(CmpOp::Lte, bound.into()))
    }

    /// Inclusive at both ends. On an array the two bounds may be met by
    /// different elements.
    pub fn between(self, low: impl Into<Ordered>, high: impl Into<Ordered>) -> Filter {
        self.clone().gte(low) & self.lte(high)
    }

    pub fn starts_with(self, prefix: impl Into<String>) -> Filter {
        self.test(Test::StartsWith(prefix.into()))
    }

    pub fn ends_with(self, suffix: impl Into<String>) -> Filter {
        self.test(Test::EndsWith(suffix.into()))
    }

    pub fn contains(self, part: impl Into<String>) -> Filter {
        self.test(Test::Contains(part.into()))
    }

    pub fn regex(self, pattern: Pattern) -> Filter {
        self.test(Test::Regex(pattern))
    }
}
