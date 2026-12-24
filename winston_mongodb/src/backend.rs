use mongodb::bson::{self, doc, Bson, Document};
use record_filter::{Backend, CmpOp, FieldPath, Literal, Number, Ordered, Test};

/// Translates a [`record_filter::Filter`] into a MongoDB filter over the
/// documents this transport writes.
///
/// A test is translated only where MongoDB decides it as
/// [`record_filter::Filter::matches`] does on the entry read back. The rest is
/// left for the client:
///
/// - regular expressions beyond plain text and `|`, whose dialects differ
/// - times outside the top-level `timestamp`, which are stored as strings
/// - anything but a time bound or equality on `timestamp`, stored as a date
/// - paths MongoDB would read differently: `_id`, an all-digit key, and a key
///   holding a dot or starting with `$`
///
/// A document holding two `timestamp` keys is filtered by its stored date.
/// Assumes the collection has no collation, under which strings would not
/// compare by their bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct MongoBackend;

impl Backend for MongoBackend {
    type Query = Document;

    fn test(&self, path: &FieldPath, test: &Test) -> Option<Document> {
        let name = field_name(path)?;
        if path.segments()[0] == "timestamp" {
            return (path.segments().len() == 1)
                .then(|| timestamp_test(test))
                .flatten();
        }
        Some(match test {
            Test::Exists => doc! { name: { "$exists": true } },
            Test::Eq(literal) => equals(&name, literal)?,
            // `$in` with a null also selects documents without the field.
            Test::In(literals) if literals.is_empty() => doc! { name: { "$in": [] } },
            Test::In(literals) => {
                let branches = literals
                    .iter()
                    .map(|literal| equals(&name, literal))
                    .collect::<Option<Vec<_>>>()?;
                doc! { "$or": branches }
            }
            Test::Cmp(op, bound) => {
                let bound = match bound {
                    Ordered::Number(n) => number(n)?,
                    Ordered::Str(s) => Bson::String(s.clone()),
                    _ => return None,
                };
                doc! { name: { operator(*op): bound } }
            }
            Test::StartsWith(prefix) => text(&name, "^", prefix, "")?,
            // `$` would also match before a final newline.
            Test::EndsWith(suffix) => text(&name, "", suffix, "\\z")?,
            Test::Contains(part) => text(&name, "", part, "")?,
            // Plain text and alternations of it mean the same in both dialects.
            Test::Regex(pattern)
                if pattern.source().split('|').all(|s| regex::escape(s) == s)
                    && !pattern.source().contains('\0') =>
            {
                doc! { name: { "$regex": pattern.source() } }
            }
            _ => return None,
        })
    }

    fn and(&self, parts: Vec<Document>) -> Document {
        doc! { "$and": parts }
    }

    fn or(&self, parts: Vec<Document>) -> Document {
        doc! { "$or": parts }
    }

    fn not(&self, inner: Document) -> Document {
        doc! { "$nor": [inner] }
    }
}

fn field_name(path: &FieldPath) -> Option<String> {
    let segments = path.segments();
    let readable = segments.iter().all(|segment| {
        !segment.starts_with('$')
            && !segment.contains(['.', '\0'])
            && !segment.bytes().all(|b| b.is_ascii_digit())
    });
    (readable && segments[0] != "_id").then(|| segments.join("."))
}

fn operator(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Gt => "$gt",
        CmpOp::Gte => "$gte",
        CmpOp::Lt => "$lt",
        CmpOp::Lte => "$lte",
    }
}

fn equals(name: &str, literal: &Literal) -> Option<Document> {
    let value = match literal {
        // `$eq: null` also selects documents without the field.
        Literal::Null => return Some(doc! { name: { "$type": 10 } }),
        Literal::Bool(b) => Bson::Boolean(*b),
        Literal::Ordered(Ordered::Number(n)) => number(n)?,
        Literal::Ordered(Ordered::Str(s)) => Bson::String(s.clone()),
        _ => return None,
    };
    Some(doc! { name: { "$eq": value } })
}

/// MongoDB holds NaN equal to NaN, and has no integer wider than `i64`.
fn number(n: &Number) -> Option<Bson> {
    match n.as_int() {
        Some(int) => i64::try_from(int).ok().map(Bson::Int64),
        None => n.as_float().filter(|f| !f.is_nan()).map(Bson::Double),
    }
}

fn text(name: &str, before: &str, literal: &str, after: &str) -> Option<Document> {
    // A BSON regular expression cannot hold a NUL.
    (!literal.contains('\0')).then(|| {
        let pattern = format!("{before}{}{after}", regex::escape(literal));
        doc! { name: { "$regex": pattern } }
    })
}

fn timestamp_test(test: &Test) -> Option<Document> {
    // A BSON date holds whole milliseconds.
    let date = |bound: &Ordered| match bound {
        Ordered::Time(time) if time.timestamp_subsec_nanos() % 1_000_000 == 0 => {
            Some(bson::DateTime::from_millis(time.timestamp_millis()))
        }
        _ => None,
    };
    let condition = match test {
        Test::Eq(Literal::Ordered(time)) => doc! { "$eq": date(time)? },
        Test::Cmp(op, time) => doc! { operator(*op): date(time)? },
        Test::Between(low, high) => doc! { "$gte": date(low)?, "$lte": date(high)? },
        _ => return None,
    };
    Some(doc! { "timestamp": condition })
}
