//! The JSON form of a [`Filter`].

use std::{collections::HashSet, fmt};

use chrono::{DateTime, Datelike, SecondsFormat, Utc};
use serde::{
    de::{self, MapAccess, SeqAccess, Visitor},
    ser::{self, SerializeMap},
    Deserialize, Deserializer, Serialize, Serializer,
};

use crate::{CmpOp, FieldPath, Filter, Literal, Number, Ordered, Pattern, Test};

/// Levels of `And`, `Or` and `Not`. A level takes up to two levels of JSON, and
/// `serde_json` refuses to read past 128.
const MAX_DEPTH: usize = 32;

/// Fails for a filter nested past the depth the parser accepts, so that what
/// serializes also deserializes. Fails too for a NaN or infinite number, an
/// integer outside both `i64` and `u64`, and a time before year 0 or after 9999.
impl Serialize for Filter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        At(self, 0).serialize(serializer)
    }
}

/// A filter and its distance from the root.
struct At<'a>(&'a Filter, usize);

impl Serialize for At<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let At(filter, depth) = *self;
        if depth > MAX_DEPTH {
            return Err(ser::Error::custom("filter is nested too deeply"));
        }
        let below = |part| At(part, depth + 1);
        let mut map = serializer.serialize_map(Some(1))?;
        match filter {
            Filter::And(parts) => {
                map.serialize_entry("$and", &parts.iter().map(below).collect::<Vec<_>>())?
            }
            Filter::Or(parts) => {
                map.serialize_entry("$or", &parts.iter().map(below).collect::<Vec<_>>())?
            }
            Filter::Not(inner) => map.serialize_entry("$not", &below(inner))?,
            Filter::Field(path, test) => map.serialize_entry(&path.to_string(), test)?,
        }
        map.end()
    }
}

impl Serialize for Test {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            Test::Exists => map.serialize_entry("$exists", &true)?,
            Test::Eq(literal) => map.serialize_entry("$eq", literal)?,
            Test::In(literals) => map.serialize_entry("$in", literals)?,
            Test::Cmp(op, bound) => {
                let name = match op {
                    CmpOp::Gt => "$gt",
                    CmpOp::Gte => "$gte",
                    CmpOp::Lt => "$lt",
                    CmpOp::Lte => "$lte",
                };
                map.serialize_entry(name, bound)?;
            }
            Test::StartsWith(s) => map.serialize_entry("$startsWith", s)?,
            Test::EndsWith(s) => map.serialize_entry("$endsWith", s)?,
            Test::Contains(s) => map.serialize_entry("$contains", s)?,
            Test::Between(low, high) => map.serialize_entry("$between", &[low, high])?,
            Test::Regex(pattern) => map.serialize_entry("$regex", pattern.source())?,
        }
        map.end()
    }
}

impl Serialize for Literal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Literal::Null => serializer.serialize_unit(),
            Literal::Bool(b) => serializer.serialize_bool(*b),
            Literal::Ordered(value) => value.serialize(serializer),
        }
    }
}

impl Serialize for Ordered {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Ordered::Number(n) => n.serialize(serializer),
            Ordered::Str(s) => serializer.serialize_str(s),
            Ordered::Time(time) => {
                if !(0..=9999).contains(&time.year()) {
                    return Err(ser::Error::custom("RFC 3339 has no such year"));
                }
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("$date", &time.to_rfc3339_opts(SecondsFormat::AutoSi, true))?;
                map.end()
            }
        }
    }
}

impl Serialize for Number {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(int) = self.as_int() {
            if let Ok(int) = i64::try_from(int) {
                serializer.serialize_i64(int)
            } else if let Ok(int) = u64::try_from(int) {
                serializer.serialize_u64(int)
            } else {
                Err(ser::Error::custom("integer is too large for JSON"))
            }
        } else {
            match self.as_float() {
                Some(float) if float.is_finite() => serializer.serialize_f64(float),
                _ => Err(ser::Error::custom("JSON has no NaN or infinity")),
            }
        }
    }
}

impl<'de> Deserialize<'de> for Filter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let node = Node::deserialize(deserializer)?;
        filter(node, "", 0).map_err(de::Error::custom)
    }
}

/// A JSON value that keeps every object entry, so a repeated key is seen.
enum Node {
    Null,
    Bool(bool),
    Number(Number),
    Str(String),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

/// With `serde_json`'s `arbitrary_precision` feature, which any crate in a
/// build can turn on, a number arrives as a map from this key to its digits.
const ARBITRARY_PRECISION_NUMBER: &str = "$serde_json::private::Number";

fn exact_number(digits: &str) -> Result<Node, String> {
    if let Ok(int) = digits.parse::<i128>() {
        return Ok(Node::Number(int.into()));
    }
    match digits.parse::<f64>() {
        Ok(float) if float.is_finite() => Ok(Node::Number(float.into())),
        _ => Err(format!("number `{digits}` is out of range")),
    }
}

impl<'de> Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Node, E> {
        Ok(Node::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
        Ok(Node::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    fn visit_i128<E>(self, v: i128) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    // Past i128 a record reads the number as a float, and the filter must agree.
    fn visit_u128<E>(self, v: u128) -> Result<Node, E> {
        Ok(Node::Number(match i128::try_from(v) {
            Ok(int) => int.into(),
            Err(_) => (v as f64).into(),
        }))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Node, E> {
        Ok(Node::Number(v.into()))
    }

    fn visit_str<E>(self, v: &str) -> Result<Node, E> {
        Ok(Node::Str(v.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Node::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        while let Some((key, value)) = map.next_entry::<String, Node>()? {
            if key == ARBITRARY_PRECISION_NUMBER {
                return match value {
                    Node::Str(digits) => exact_number(&digits).map_err(de::Error::custom),
                    _ => Err(de::Error::custom("malformed number")),
                };
            }
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format_args!("duplicate key `{key}`")));
            }
            entries.push((key, value));
        }
        Ok(Node::Object(entries))
    }
}

fn error(at: &str, message: impl fmt::Display) -> String {
    let at = if at.is_empty() { "/" } else { at };
    format!("invalid filter at {at}: {message}")
}

/// An object with several entries is the `And` of its entries.
fn conjunction(mut parts: Vec<Filter>) -> Filter {
    if parts.len() == 1 {
        parts.remove(0)
    } else {
        Filter::And(parts)
    }
}

fn filter(node: Node, at: &str, depth: usize) -> Result<Filter, String> {
    if depth > MAX_DEPTH {
        return Err(error(at, "nested too deeply"));
    }
    let Node::Object(entries) = node else {
        return Err(error(at, "expected an object"));
    };
    let parts = entries
        .into_iter()
        .map(|(key, value)| {
            let at = format!("{at}/{key}");
            match key.as_str() {
                "$and" => list(value, &at, depth).map(Filter::And),
                "$or" => list(value, &at, depth).map(Filter::Or),
                "$not" => filter(value, &at, depth + 1).map(|inner| !inner),
                operator if operator.starts_with('$') => Err(error(&at, "unknown operator")),
                path => {
                    let path: FieldPath = path.parse().map_err(|e| error(&at, e))?;
                    condition(&path, value, &at, depth)
                }
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(conjunction(parts))
}

fn list(node: Node, at: &str, depth: usize) -> Result<Vec<Filter>, String> {
    let Node::Array(items) = node else {
        return Err(error(at, "expected an array"));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| filter(item, &format!("{at}/{i}"), depth + 1))
        .collect()
}

/// What follows a field: a literal, or an object of operators.
fn condition(path: &FieldPath, node: Node, at: &str, depth: usize) -> Result<Filter, String> {
    if depth > MAX_DEPTH {
        return Err(error(at, "nested too deeply"));
    }
    let entries = match node {
        Node::Object(entries) if !is_date(&entries) => entries,
        value => return Ok(Filter::Field(path.clone(), Test::Eq(literal(value, at)?))),
    };
    if entries.is_empty() {
        return Err(error(at, "object literals are not supported"));
    }
    let parts = entries
        .into_iter()
        .map(|(operator, value)| {
            let at = format!("{at}/{operator}");
            let field = |test| Filter::Field(path.clone(), test);
            let cmp = |op, value| ordered(value, &at).map(|bound| field(Test::Cmp(op, bound)));
            match operator.as_str() {
                "$exists" => match value {
                    Node::Bool(true) => Ok(field(Test::Exists)),
                    Node::Bool(false) => Ok(!field(Test::Exists)),
                    _ => Err(error(&at, "expected true or false")),
                },
                "$eq" => literal(value, &at).map(|v| field(Test::Eq(v))),
                "$ne" => literal(value, &at).map(|v| !field(Test::Eq(v))),
                "$in" => literals(value, &at).map(|v| field(Test::In(v))),
                "$nin" => literals(value, &at).map(|v| !field(Test::In(v))),
                "$gt" => cmp(CmpOp::Gt, value),
                "$gte" => cmp(CmpOp::Gte, value),
                "$lt" => cmp(CmpOp::Lt, value),
                "$lte" => cmp(CmpOp::Lte, value),
                "$between" => match value {
                    Node::Array(mut bounds) if bounds.len() == 2 => {
                        let high = ordered(bounds.remove(1), &at)?;
                        let low = ordered(bounds.remove(0), &at)?;
                        Ok(field(Test::Between(low, high)))
                    }
                    _ => Err(error(&at, "expected two bounds")),
                },
                "$startsWith" => string(value, &at).map(|s| field(Test::StartsWith(s))),
                "$endsWith" => string(value, &at).map(|s| field(Test::EndsWith(s))),
                "$contains" => string(value, &at).map(|s| field(Test::Contains(s))),
                "$regex" => string(value, &at).and_then(|source| {
                    Pattern::new(&source)
                        .map(|pattern| field(Test::Regex(pattern)))
                        .map_err(|e| error(&at, e))
                }),
                "$not" => match value {
                    Node::Object(ref entries) if !is_date(entries) => {
                        condition(path, value, &at, depth + 1).map(|inner| !inner)
                    }
                    _ => Err(error(&at, "expected an object of operators")),
                },
                "$and" | "$or" => {
                    let Node::Array(items) = value else {
                        return Err(error(&at, "expected an array"));
                    };
                    let parts = items
                        .into_iter()
                        .enumerate()
                        .map(|(i, item)| condition(path, item, &format!("{at}/{i}"), depth + 1))
                        .collect::<Result<_, _>>()?;
                    Ok(if operator == "$and" {
                        Filter::And(parts)
                    } else {
                        Filter::Or(parts)
                    })
                }
                _ => Err(error(&at, "unknown operator")),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(conjunction(parts))
}

fn is_date(entries: &[(String, Node)]) -> bool {
    matches!(entries, [(key, _)] if key == "$date")
}

fn string(node: Node, at: &str) -> Result<String, String> {
    match node {
        Node::Str(s) => Ok(s),
        _ => Err(error(at, "expected a string")),
    }
}

fn ordered(node: Node, at: &str) -> Result<Ordered, String> {
    match node {
        Node::Number(n) => Ok(Ordered::Number(n)),
        Node::Str(s) => Ok(Ordered::Str(s)),
        Node::Object(mut entries) if is_date(&entries) => {
            let source = string(entries.remove(0).1, at)?;
            DateTime::parse_from_rfc3339(&source)
                .map(|time| Ordered::Time(time.with_timezone(&Utc)))
                .map_err(|e| error(at, e))
        }
        _ => Err(error(at, "expected a number, a string or a $date")),
    }
}

fn literal(node: Node, at: &str) -> Result<Literal, String> {
    match node {
        Node::Null => Ok(Literal::Null),
        Node::Bool(b) => Ok(Literal::Bool(b)),
        Node::Array(_) => Err(error(at, "array literals are not supported")),
        Node::Object(entries) if !is_date(&entries) => {
            Err(error(at, "object literals are not supported"))
        }
        value => ordered(value, at).map(Literal::Ordered),
    }
}

fn literals(node: Node, at: &str) -> Result<Vec<Literal>, String> {
    let Node::Array(items) = node else {
        return Err(error(at, "expected an array"));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| literal(item, &format!("{at}/{i}")))
        .collect()
}
