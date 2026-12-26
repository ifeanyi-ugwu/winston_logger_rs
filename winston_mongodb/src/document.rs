//! How a log entry maps onto a stored document.
//!
//! An entry's meta is flattened beside `timestamp`, `level` and `message`, so a
//! meta key with one of those names is moved aside. Two keys of one name make a
//! document the driver cannot deserialize. `_id` is moved aside too: it belongs
//! to the document, and an entry queried with `fields` naming it carries the one
//! it was stored under, which the server rejects or which collides with a content
//! id. A key moved aside takes the prefix again while the metadata already has
//! the name, so the existing key keeps its value and the name filters refer to.
//!
//! BSON has no integer wider than `i64`. A wider one of up to 34 digits, such as
//! a hash or a trace id, is stored as a `Decimal128`, which holds it exactly and
//! which MongoDB compares with other numbers by value. A longer one, possible
//! only with serde_json's `arbitrary_precision`, is stored as the nearest double.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use logform::LogInfo;
use mongodb::bson::{self, Bson, Decimal128, Document, RawDocument, RawDocumentBuf};
use serde_json::{json, Value};
use winston_transport::{TransportError, TransportResult};

/// The largest document the server accepts.
const MAX_SIZE: usize = 16 * 1024 * 1024;

/// The deepest nesting MongoDB documents as supported. The server refuses a
/// whole message over one document that is too deep.
const MAX_DEPTH: usize = 100;

/// Why an entry has no document.
#[derive(Debug)]
pub(crate) struct Unstorable(pub String);

struct Fields {
    timestamp: DateTime<Utc>,
    level: String,
    message: String,
    meta: HashMap<String, Value>,
}

/// The document for `info` under `id`, dated `now` if the entry has no time of
/// its own.
pub(crate) fn to_document(
    id: Bson,
    info: LogInfo,
    now: DateTime<Utc>,
) -> Result<RawDocumentBuf, Unstorable> {
    let fields = to_fields(info, now);
    let mut doc = Document::new();
    doc.insert("_id", id);
    doc.insert("timestamp", bson::DateTime::from_chrono(fields.timestamp));
    doc.insert("level", fields.level);
    doc.insert("message", fields.message);
    for (key, value) in fields.meta {
        doc.insert(key, to_bson(value, 1)?);
    }
    let raw = RawDocumentBuf::from_document(&doc).map_err(|e| Unstorable(e.to_string()))?;
    let size = raw.as_bytes().len();
    if size > MAX_SIZE {
        return Err(Unstorable(format!(
            "a document of {size} bytes exceeds {MAX_SIZE}"
        )));
    }
    Ok(raw)
}

fn to_bson(value: Value, depth: usize) -> Result<Bson, Unstorable> {
    if depth > MAX_DEPTH {
        return Err(Unstorable(format!("nested deeper than {MAX_DEPTH} levels")));
    }
    Ok(match value {
        Value::Null => Bson::Null,
        Value::Bool(b) => Bson::Boolean(b),
        Value::Number(n) => match (n.as_i64(), n.as_i128().and_then(decimal)) {
            (Some(int), _) => Bson::Int64(int),
            (_, Some(wide)) => Bson::Decimal128(wide),
            _ => Bson::Double(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => Bson::String(s),
        Value::Array(items) => Bson::Array(
            items
                .into_iter()
                .map(|item| to_bson(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Bson::Document(
            map.into_iter()
                .map(|(key, value)| Ok((key, to_bson(value, depth + 1)?)))
                .collect::<Result<_, _>>()?,
        ),
    })
}

/// `int` as a `Decimal128`, if its 34 digits hold it exactly.
fn decimal(int: i128) -> Option<Decimal128> {
    (int.unsigned_abs() < 10u128.pow(34)).then(|| {
        int.to_string()
            .parse()
            .expect("a Decimal128 holds 34 digits")
    })
}

fn to_json(value: Bson) -> TransportResult<Value> {
    Ok(match value {
        // Written by `to_bson` if it is an integer beyond `i64`.
        Bson::Decimal128(decimal) => {
            let text = decimal.to_string();
            let wide = text.parse().ok().filter(|int| i64::try_from(*int).is_err());
            // `None` beyond `u64` without serde_json's `arbitrary_precision`.
            match wide.and_then(serde_json::Number::from_i128) {
                Some(int) => Value::Number(int),
                None => json!({ "$numberDecimal": text }),
            }
        }
        Bson::Array(items) => items.into_iter().map(to_json).collect::<Result<_, _>>()?,
        Bson::Document(doc) => Value::Object(
            doc.into_iter()
                .map(|(key, value)| Ok((key, to_json(value)?)))
                .collect::<TransportResult<_>>()?,
        ),
        value => bson::from_bson(value).map_err(TransportError::other)?,
    })
}

fn rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// Stores `value` as `prefix` and `name`, repeating the prefix until no other
/// metadata has that key.
fn set_aside(meta: &mut HashMap<String, Value>, prefix: &str, name: &str, value: Value) {
    let mut key = format!("{prefix}{name}");
    while meta.contains_key(&key) {
        key.insert_str(0, prefix);
    }
    meta.insert(key, value);
}

/// The entry's own RFC 3339 `timestamp` becomes the document's date. Any other
/// `timestamp` is kept as `original_timestamp` and the date is `now`.
fn to_fields(info: LogInfo, now: DateTime<Utc>) -> Fields {
    let mut meta: HashMap<String, Value> = info
        .meta
        .into_iter()
        .map(|(key, value)| (key.into_owned(), value))
        .collect();
    let timestamp = match meta.remove("timestamp") {
        Some(own) => own.as_str().and_then(rfc3339).unwrap_or_else(|| {
            set_aside(&mut meta, "original_", "timestamp", own);
            now
        }),
        None => now,
    };
    for key in ["_id", "level", "message"] {
        if let Some(value) = meta.remove(key) {
            set_aside(&mut meta, "meta_", key, value);
        }
    }
    Fields {
        timestamp,
        level: info.level,
        message: info.message,
        meta,
    }
}

/// Reads a document key by key, so one holding a name twice is still readable:
/// the first `level` and `message` are the entry's, and a string `timestamp`
/// beside the date is the entry's own.
///
/// `projected` allows `level` and `message` to be absent.
pub(crate) fn to_entry(raw: &RawDocument, projected: bool) -> TransportResult<LogInfo> {
    let mut date = None;
    let mut own_timestamp = None;
    let mut level = None;
    let mut message = None;
    let mut meta = Document::new();
    // Placed after the loop: a later element may hold the name they move to.
    let mut repeated = Vec::new();

    for element in raw.iter() {
        let (key, value) = element.map_err(TransportError::other)?;
        let value = Bson::try_from(value.to_raw_bson()).map_err(TransportError::other)?;
        match (key, value) {
            ("timestamp", Bson::DateTime(time)) if date.is_none() => date = Some(time.to_chrono()),
            ("timestamp", value) => own_timestamp = Some(value),
            ("level", Bson::String(text)) if level.is_none() => level = Some(text),
            ("message", Bson::String(text)) if message.is_none() => message = Some(text),
            (key @ ("level" | "message"), value) => repeated.push((key, value)),
            (key, value) => {
                meta.insert(key, value);
            }
        }
    }

    let missing = |name: &str| TransportError::from(format!("stored entry has no `{name}`"));
    let mut timestamp = date.ok_or_else(|| missing("timestamp"))?;
    let original_timestamp = match own_timestamp {
        Some(Bson::String(own)) if rfc3339(&own).is_some() => {
            timestamp = rfc3339(&own).unwrap_or(timestamp);
            None
        }
        own => own,
    };
    if !projected {
        level.as_ref().ok_or_else(|| missing("level"))?;
        message.as_ref().ok_or_else(|| missing("message"))?;
    }

    let mut meta = meta
        .into_iter()
        .map(|(key, value)| Ok((key, to_json(value)?)))
        .collect::<TransportResult<HashMap<_, _>>>()?;
    for (name, value) in repeated {
        set_aside(&mut meta, "meta_", name, to_json(value)?);
    }
    if let Some(own) = original_timestamp {
        set_aside(&mut meta, "original_", "timestamp", to_json(own)?);
    }
    meta.insert("timestamp".to_string(), Value::from(timestamp.to_rfc3339()));
    Ok(LogInfo::from_parts(
        level.unwrap_or_default(),
        message.unwrap_or_default(),
        meta,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()
    }

    fn entry(meta: &[(&'static str, Value)]) -> LogInfo {
        let mut info = LogInfo::new("info", "hi");
        for (key, value) in meta {
            info.meta.insert(*key, value.clone());
        }
        info
    }

    #[test]
    fn the_entrys_own_time_becomes_the_date() {
        let fields = to_fields(
            entry(&[("timestamp", json!("2020-01-01T01:00:00+01:00"))]),
            now(),
        );
        assert_eq!(
            fields.timestamp,
            Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap()
        );
        assert!(fields.meta.is_empty(), "{:?}", fields.meta);
    }

    #[test]
    fn a_time_that_is_not_rfc_3339_is_kept_beside_the_write_time() {
        for own in [json!("01/02/2020 10:00"), json!(1_577_836_800)] {
            let fields = to_fields(entry(&[("timestamp", own.clone())]), now());
            assert_eq!(fields.timestamp, now());
            assert_eq!(fields.meta.get("original_timestamp"), Some(&own));
        }
    }

    #[test]
    fn meta_named_like_a_field_is_moved_aside() {
        let fields = to_fields(
            entry(&[
                ("_id", json!("abc")),
                ("level", json!(3)),
                ("message", json!("inner")),
            ]),
            now(),
        );
        assert_eq!((fields.level, fields.message), ("info".into(), "hi".into()));
        assert_eq!(fields.meta.get("meta_level"), Some(&json!(3)));
        assert_eq!(fields.meta.get("meta_message"), Some(&json!("inner")));
        assert_eq!(fields.meta.get("meta__id"), Some(&json!("abc")));
        assert!(!fields.meta.contains_key("_id"));
    }

    fn stored(info: LogInfo) -> Result<RawDocumentBuf, Unstorable> {
        to_document(Bson::Int32(1), info, now())
    }

    proptest! {
        #[test]
        fn an_integer_reads_back_as_written(int in any::<u64>(), negative in any::<i64>()) {
            for value in [json!(int), json!(negative), json!({ "in": [int, negative] })] {
                let raw = stored(entry(&[("n", value.clone())])).unwrap();
                let read = to_entry(&raw, false).unwrap();
                prop_assert_eq!(read.meta.get("n"), Some(&value));
            }
        }
    }

    /// Can only fail with serde_json's `arbitrary_precision` feature on:
    /// `cargo test -p winston_mongodb --features serde_json/arbitrary_precision`.
    #[test]
    fn an_integer_beyond_u64_reads_back_as_written() {
        for digits in [
            "18446744073709551616",
            "-9223372036854775809",
            "9999999999999999999999999999999999",
            "-9999999999999999999999999999999999",
        ] {
            let int: Value = serde_json::from_str(digits).unwrap();
            for value in [int.clone(), json!({ "in": [int] })] {
                let raw = stored(entry(&[("n", value.clone())])).unwrap();
                let read = to_entry(&raw, false).unwrap();
                assert_eq!(read.meta.get("n"), Some(&value));
            }
        }
    }

    #[test]
    fn an_integer_no_decimal_holds_is_stored_as_the_nearest_double() {
        let int = serde_json::from_str("12345678901234567890123456789012345").unwrap();
        assert_eq!(
            to_bson(int, 1).unwrap(),
            Bson::Double(1.234_567_890_123_457e34)
        );
    }

    #[test]
    fn an_entry_the_server_would_refuse_a_batch_over_has_no_document() {
        let nested = |levels| (0..levels).fold(json!(1), |inner, _| json!([inner]));
        let long = |bytes| json!("x".repeat(bytes));

        for fits in [nested(MAX_DEPTH - 1), long(MAX_SIZE - 1000)] {
            assert!(stored(entry(&[("n", fits)])).is_ok());
        }
        for refused in [nested(MAX_DEPTH), long(MAX_SIZE)] {
            assert!(stored(entry(&[("n", refused)])).is_err());
        }
    }

    #[test]
    fn a_document_holding_names_twice_is_readable() {
        let mut raw = RawDocumentBuf::new();
        raw.append("timestamp", bson::DateTime::from_chrono(now()));
        raw.append("level", "info");
        raw.append("message", "hi");
        raw.append("timestamp", "2020-01-01T00:00:00Z");
        raw.append("message", "inner");

        let info = to_entry(&raw, false).unwrap();

        assert_eq!(info.message, "hi");
        assert_eq!(
            info.meta.get("timestamp"),
            Some(&json!("2020-01-01T00:00:00+00:00"))
        );
        assert_eq!(info.meta.get("meta_message"), Some(&json!("inner")));
    }

    #[test]
    fn metadata_already_under_the_moved_name_is_kept() {
        let fields = to_fields(
            entry(&[
                ("_id", json!("abc")),
                ("meta__id", json!("kept id")),
                ("level", json!(3)),
                ("meta_level", json!("kept level")),
                ("meta_meta_level", json!("kept too")),
                ("message", json!("inner")),
                ("meta_message", json!("kept message")),
                ("timestamp", json!("01/02/2020 10:00")),
                ("original_timestamp", json!("kept time")),
            ]),
            now(),
        );

        let expected: HashMap<String, Value> = [
            ("meta__id", json!("kept id")),
            ("meta_meta__id", json!("abc")),
            ("meta_level", json!("kept level")),
            ("meta_meta_level", json!("kept too")),
            ("meta_meta_meta_level", json!(3)),
            ("meta_message", json!("kept message")),
            ("meta_meta_message", json!("inner")),
            ("original_timestamp", json!("kept time")),
            ("original_original_timestamp", json!("01/02/2020 10:00")),
        ]
        .map(|(key, value)| (key.to_string(), value))
        .into();
        assert_eq!(fields.meta, expected);
    }

    #[test]
    fn a_name_held_twice_does_not_replace_other_metadata() {
        for plain_first in [true, false] {
            let mut raw = RawDocumentBuf::new();
            raw.append("timestamp", bson::DateTime::from_chrono(now()));
            raw.append("level", "info");
            raw.append("message", "hi");
            if plain_first {
                raw.append("meta_message", "kept");
                raw.append("original_timestamp", "kept time");
            }
            raw.append("message", "inner");
            raw.append("timestamp", "01/02/2020 10:00");
            if !plain_first {
                raw.append("meta_message", "kept");
                raw.append("original_timestamp", "kept time");
            }

            let info = to_entry(&raw, false).unwrap();

            assert_eq!(info.message, "hi");
            for (key, value) in [
                ("meta_message", "kept"),
                ("meta_meta_message", "inner"),
                ("original_timestamp", "kept time"),
                ("original_original_timestamp", "01/02/2020 10:00"),
            ] {
                assert_eq!(
                    info.meta.get(key),
                    Some(&json!(value)),
                    "{key}, plain first: {plain_first}"
                );
            }
        }
    }

    #[test]
    fn a_missing_field_is_an_error_unless_projected_away() {
        let mut raw = RawDocumentBuf::new();
        raw.append("timestamp", bson::DateTime::from_chrono(now()));

        assert!(to_entry(&raw, false).is_err());
        assert_eq!(to_entry(&raw, true).unwrap().message, "");
    }
}
