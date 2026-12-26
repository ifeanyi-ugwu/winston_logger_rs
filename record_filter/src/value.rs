use std::{borrow::Cow, cmp::Ordering};

use chrono::{DateTime, Utc};
use regex::Regex;

/// An integer or a float, compared by exact numeric value: `2^53 + 1` is
/// greater than the float `2^53`, and NaN equals nothing.
#[derive(Debug, Clone, Copy)]
pub struct Number(Repr);

#[derive(Debug, Clone, Copy)]
enum Repr {
    Int(i128),
    Float(f64),
}

impl Number {
    /// The value, if it was built from an integer.
    pub fn as_int(&self) -> Option<i128> {
        match self.0 {
            Repr::Int(i) => Some(i),
            Repr::Float(_) => None,
        }
    }

    /// The value, if it was built from a float.
    pub fn as_float(&self) -> Option<f64> {
        match self.0 {
            Repr::Int(_) => None,
            Repr::Float(f) => Some(f),
        }
    }

    fn compare(&self, other: &Number) -> Option<Ordering> {
        match (self.0, other.0) {
            (Repr::Int(a), Repr::Int(b)) => Some(a.cmp(&b)),
            (Repr::Float(a), Repr::Float(b)) => a.partial_cmp(&b),
            (Repr::Int(a), Repr::Float(b)) => int_to_float(a, b),
            (Repr::Float(a), Repr::Int(b)) => int_to_float(b, a).map(Ordering::reverse),
        }
    }
}

// Casting the integer to f64 would round it above 2^53.
fn int_to_float(int: i128, float: f64) -> Option<Ordering> {
    let limit = 2f64.powi(127);
    if float.is_nan() {
        None
    } else if float >= limit {
        Some(Ordering::Less)
    } else if float < -limit {
        Some(Ordering::Greater)
    } else {
        match int.cmp(&(float.trunc() as i128)) {
            Ordering::Equal => 0f64.partial_cmp(&float.fract()),
            unequal => Some(unequal),
        }
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        self.compare(other) == Some(Ordering::Equal)
    }
}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.compare(other)
    }
}

macro_rules! number_from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Number {
            fn from(value: $t) -> Self {
                Number(Repr::Int(value as i128))
            }
        }
    )*};
}
number_from_int!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, i128);

impl From<f64> for Number {
    fn from(value: f64) -> Self {
        Number(Repr::Float(value))
    }
}

impl From<f32> for Number {
    fn from(value: f32) -> Self {
        Number(Repr::Float(value.into()))
    }
}

/// A value with an order, so it can bound a range.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Ordered {
    /// An integer or a float, compared by exact value.
    Number(Number),
    /// Compared by bytes, so case matters and digits are not read as numbers. It
    /// does not match a time in a record.
    Str(String),
    /// Also compares with a string holding an RFC 3339 time.
    Time(DateTime<Utc>),
}

/// A value a field can equal.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Literal {
    /// An explicit null, which a missing field does not equal. No `From`
    /// conversion produces it, so name the variant.
    Null,
    /// A boolean. It does not equal `1` or `"true"`.
    Bool(bool),
    /// A number, a string or a time.
    Ordered(Ordered),
}

macro_rules! from_number {
    ($($t:ty),*) => {$(
        impl From<$t> for Ordered {
            fn from(value: $t) -> Self {
                Ordered::Number(value.into())
            }
        }
        impl From<$t> for Literal {
            fn from(value: $t) -> Self {
                Literal::Ordered(value.into())
            }
        }
    )*};
}
from_number!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, i128, f32, f64, Number);

macro_rules! from_ordered {
    ($($t:ty => $variant:ident),*) => {$(
        impl From<$t> for Ordered {
            fn from(value: $t) -> Self {
                Ordered::$variant(value.into())
            }
        }
        impl From<$t> for Literal {
            fn from(value: $t) -> Self {
                Literal::Ordered(value.into())
            }
        }
    )*};
}
from_ordered!(&str => Str, String => Str, DateTime<Utc> => Time);

impl From<bool> for Literal {
    fn from(value: bool) -> Self {
        Literal::Bool(value)
    }
}

impl From<Ordered> for Literal {
    fn from(value: Ordered) -> Self {
        Literal::Ordered(value)
    }
}

/// A compiled regular expression. Flags are written inline, as in `(?i)error`.
#[derive(Debug, Clone)]
pub struct Pattern(Regex);

impl Pattern {
    /// Compiles `source` in the syntax of the `regex` crate, which has no
    /// look-around or backreferences. Compile once and clone to reuse it.
    ///
    /// # Errors
    ///
    /// If the syntax is invalid, or the compiled expression exceeds the size limit
    /// of the `regex` crate.
    pub fn new(source: &str) -> Result<Self, regex::Error> {
        Regex::new(source).map(Pattern)
    }

    /// The expression as given to [`Pattern::new`], inline flags included. Two
    /// patterns are equal when their sources are, so equivalent expressions written
    /// differently are unequal.
    pub fn source(&self) -> &str {
        self.0.as_str()
    }

    /// True if the pattern matches anywhere in `text`.
    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.source() == other.source()
    }
}

/// A structured record a [`Filter`](crate::Filter) can be matched against.
pub trait Record {
    /// The value under `key`, or `None` if the record has no such key.
    fn get(&self, key: &str) -> Option<ValueRef<'_>>;
}

/// An array inside a record.
pub trait List {
    /// The number of elements. Matching asks [`List::at`] only for indices below
    /// it.
    fn len(&self) -> usize;
    /// The element at `index`, or `None` when out of range. Matching skips a `None`,
    /// so return `Some(ValueRef::Null)` for a null element.
    fn at(&self, index: usize) -> Option<ValueRef<'_>>;

    /// Follows [`List::len`] unless overridden. Matching does not call it.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A borrowed view of one value in a record.
#[non_exhaustive]
pub enum ValueRef<'a> {
    /// A value that is present and null. For an absent key, [`Record::get`] returns
    /// `None`.
    Null,
    /// A boolean. Only equality tests and [`Test::Exists`](crate::Test::Exists) can
    /// hold for it.
    Bool(bool),
    /// An integer or a float. `.into()` converts every primitive number type to a
    /// [`Number`] except `u128`.
    Number(Number),
    /// A string, borrowed from the record or computed on request. One holding an
    /// RFC 3339 time also compares with a time in a filter.
    Str(Cow<'a, str>),
    /// A time. It compares only with a time in a filter, not with a string, and the
    /// text tests do not apply to it.
    Time(DateTime<Utc>),
    /// An array. A path enters the records in it. At the end of a path
    /// [`Test::Exists`](crate::Test::Exists) holds for the array itself, even if
    /// empty, and any other test applies to each element. Arrays nested directly
    /// inside are not entered.
    List(&'a dyn List),
    /// A nested record, in which the next key of a path is looked up. At the end of
    /// a path only [`Test::Exists`](crate::Test::Exists) holds for it.
    Record(&'a dyn Record),
}

impl<'a> From<&'a serde_json::Value> for ValueRef<'a> {
    fn from(value: &'a serde_json::Value) -> Self {
        use serde_json::Value;
        match value {
            Value::Null => ValueRef::Null,
            Value::Bool(b) => ValueRef::Bool(*b),
            Value::Number(n) => ValueRef::Number(from_json_number(n)),
            Value::String(s) => ValueRef::Str(Cow::Borrowed(s)),
            Value::Array(items) => ValueRef::List(items),
            Value::Object(map) => ValueRef::Record(map),
        }
    }
}

pub(crate) fn from_json_number(n: &serde_json::Number) -> Number {
    match n.as_i128() {
        Some(int) => int.into(),
        None => n.as_f64().unwrap_or(f64::NAN).into(),
    }
}

impl Record for serde_json::Map<String, serde_json::Value> {
    fn get(&self, key: &str) -> Option<ValueRef<'_>> {
        serde_json::Map::get(self, key).map(ValueRef::from)
    }
}

/// A value that is not an object has no keys.
impl Record for serde_json::Value {
    fn get(&self, key: &str) -> Option<ValueRef<'_>> {
        self.as_object()?.get(key).map(ValueRef::from)
    }
}

/// Any vector whose elements view as a value, a caller's own records included.
impl<T> List for Vec<T>
where
    for<'a> &'a T: Into<ValueRef<'a>>,
{
    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn at(&self, index: usize) -> Option<ValueRef<'_>> {
        <[T]>::get(self, index).map(Into::into)
    }
}

impl<'a> From<&'a String> for ValueRef<'a> {
    fn from(value: &'a String) -> Self {
        ValueRef::Str(Cow::Borrowed(value))
    }
}

impl<'a> From<&'a bool> for ValueRef<'a> {
    fn from(value: &'a bool) -> Self {
        ValueRef::Bool(*value)
    }
}

impl<'a> From<&'a DateTime<Utc>> for ValueRef<'a> {
    fn from(value: &'a DateTime<Utc>) -> Self {
        ValueRef::Time(*value)
    }
}

macro_rules! view_number {
    ($($t:ty),*) => {$(
        impl<'a> From<&'a $t> for ValueRef<'a> {
            fn from(value: &'a $t) -> Self {
                ValueRef::Number((*value).into())
            }
        }
    )*};
}
view_number!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, i128, f32, f64);
