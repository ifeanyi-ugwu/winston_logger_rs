use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

use crate::{Finalizer, LogInfo};

/// The Logstash terminal format, created by [`logstash`](crate::logstash()).
#[non_exhaustive]
pub struct LogstashFormat;

/// Epoch values at or above this are milliseconds, below it seconds. As
/// seconds it is the year 5138, as milliseconds 1973, so real log timestamps
/// fall on the right side of it either way.
const EPOCH_MILLIS_THRESHOLD: u64 = 100_000_000_000;

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn epoch_to_rfc3339(value: i64) -> Option<String> {
    let at = if value.unsigned_abs() >= EPOCH_MILLIS_THRESHOLD {
        DateTime::<Utc>::from_timestamp_millis(value)
    } else {
        DateTime::<Utc>::from_timestamp(value, 0)
    };
    at.map(rfc3339)
}

fn epoch_float_to_rfc3339(value: f64) -> Option<String> {
    let millis = if value.abs() >= EPOCH_MILLIS_THRESHOLD as f64 {
        value
    } else {
        value * 1000.0
    };
    // Rounded because a decimal fraction times 1000 can fall just short of the
    // whole millisecond.
    DateTime::<Utc>::from_timestamp_millis(millis.round() as i64).map(rfc3339)
}

impl Finalizer for LogstashFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        // `@timestamp` comes from the `timestamp` entry: a string as is, an
        // epoch number in seconds or milliseconds converted. Anything else
        // falls back to the current time.
        let ts = match info.meta.get("timestamp") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(num)) => num
                .as_i64()
                .map_or_else(
                    || num.as_f64().and_then(epoch_float_to_rfc3339),
                    epoch_to_rfc3339,
                )
                .unwrap_or_else(|| rfc3339(Utc::now())),
            _ => rfc3339(Utc::now()),
        };

        // Inserting in sorted order gives the same output whether or not another
        // crate in the build turns on serde_json's `preserve_order`.
        let level = Value::String(info.level.clone());
        let mut entries: Vec<(&str, &Value)> = info
            .extra_meta()
            .filter(|(key, _)| *key != "timestamp")
            .collect();
        entries.push(("level", &level));
        entries.sort_unstable_by_key(|&(key, _)| key);
        let fields: Map<String, Value> = entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();

        let mut object = Map::new();
        object.insert("@fields".to_string(), Value::Object(fields));
        object.insert("@message".to_string(), json!(info.message));
        object.insert("@timestamp".to_string(), json!(ts));
        serde_json::to_string(&Value::Object(object)).ok()
    }
}

/// Renders one compact line of the form
/// `{"@fields":{..},"@message":..,"@timestamp":..}`.
///
/// `@fields` holds `level` and the metadata other than `timestamp`; metadata
/// entries named `level` or `message` are omitted.
///
/// `@timestamp` comes from the `timestamp` metadata entry:
///
/// - A string is copied without validation, so a custom
///   [`Timestamp`](crate::Timestamp) pattern may not be a date Logstash parses.
/// - A number is a Unix epoch, read as seconds when its magnitude is below
///   100,000,000,000 and as milliseconds from there up, and written as RFC 3339 in
///   UTC. A fractional number is kept to the nearest millisecond.
/// - A missing entry, another type or an out-of-range number gives the current
///   time.
///
/// The current time is read at each rendering, so transports that share an entry
/// can differ. Put [`timestamp`](crate::timestamp) before
/// [`finalize`](crate::FinalizeExt::finalize) to give them one value.
pub fn logstash() -> LogstashFormat {
    LogstashFormat
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_logstash_format_with_timestamp() {
        let logstash_format = LogstashFormat;
        let mut info = LogInfo::new("info", "Test message");
        let timestamp_value = "2025-09-05T12:34:56Z";
        info.meta
            .insert("timestamp".to_string(), json!(timestamp_value));

        let result = logstash_format.finalize(&info).unwrap();
        let parsed: Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["@timestamp"], timestamp_value);
        assert_eq!(parsed["@message"], "Test message");
        assert_eq!(parsed["@fields"]["level"], "info");
    }
    use super::*;

    fn stamp_of(timestamp: Value) -> String {
        let mut info = LogInfo::new("info", "m");
        info.meta.insert("timestamp", timestamp);
        let out: Value = serde_json::from_str(&LogstashFormat.finalize(&info).unwrap()).unwrap();
        out["@timestamp"].as_str().unwrap().to_string()
    }

    #[test]
    fn the_extreme_epoch_values_do_not_overflow() {
        for value in [
            json!(i64::MIN),
            json!(i64::MAX),
            json!(-1e300),
            json!(1e300),
        ] {
            stamp_of(value);
        }
    }

    #[test]
    fn epoch_seconds_and_milliseconds_name_the_same_instant() {
        assert_eq!(stamp_of(json!(1_714_564_800)), "2024-05-01T12:00:00.000Z");
        assert_eq!(
            stamp_of(json!(1_714_564_800_123_i64)),
            "2024-05-01T12:00:00.123Z"
        );
    }

    #[test]
    fn fields_are_sorted_and_the_real_level_wins() {
        let info = LogInfo::new("info", "m")
            .with_meta("zeta", 1)
            .with_meta("level", "x")
            .with_meta("alpha", 2);
        let out = LogstashFormat.finalize(&info).unwrap();
        assert!(
            out.contains(r#""@fields":{"alpha":2,"level":"info","zeta":1}"#),
            "{out}"
        );
    }

    #[test]
    fn test_logstash_format() {
        let logstash_format = LogstashFormat;

        let info = LogInfo::new("info", "Test message");
        let result = logstash_format.finalize(&info).unwrap();

        let parsed: Value = serde_json::from_str(&result).unwrap();
        assert!(parsed.get("@message").is_some());
        assert!(parsed.get("@fields").is_some());
        assert_eq!(parsed["@message"], "Test message");
        assert_eq!(parsed["@fields"]["level"], "info");
    }

    #[test]
    fn test_logstash_format_with_metadata() {
        let logstash_format = LogstashFormat;
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("user_id".to_string(), json!("1234"));
        info.meta
            .insert("transaction_id".to_string(), json!("abcd1234"));

        let result = logstash_format.finalize(&info).unwrap();
        let parsed: Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["@fields"]["user_id"], "1234");
        assert_eq!(parsed["@fields"]["transaction_id"], "abcd1234");
        assert_eq!(parsed["@fields"]["level"], "info");
    }

    #[test]
    fn test_logstash_format_with_no_timestamp_in_meta() {
        let logstash_format = LogstashFormat;
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("user_id".to_string(), json!("1234"));

        let result = logstash_format.finalize(&info).unwrap();
        let parsed: Value = serde_json::from_str(&result).unwrap();

        // @timestamp should exist and be a valid ISO8601 string
        assert!(parsed.get("@timestamp").is_some());
        let ts = parsed["@timestamp"].as_str().unwrap();
        assert!(DateTime::parse_from_rfc3339(ts).is_ok());

        assert_eq!(parsed["@fields"]["user_id"], "1234");
    }

    #[test]
    fn a_fractional_epoch_keeps_its_milliseconds() {
        for (value, expected) in [
            (json!(1_714_564_800.123), "2024-05-01T12:00:00.123Z"),
            (json!(1_714_564_800_123.7), "2024-05-01T12:00:00.124Z"),
            (json!(-1.5), "1969-12-31T23:59:58.500Z"),
            (json!(1_714_564_800.0), "2024-05-01T12:00:00.000Z"),
        ] {
            assert_eq!(stamp_of(value.clone()), expected, "{value}");
        }
    }
}
