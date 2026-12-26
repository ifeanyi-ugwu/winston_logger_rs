use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;

use crate::{Finalizer, LogInfo};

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

impl Finalizer for LogstashFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        let mut logstash_object = json!({"@message": info.message});

        // `@timestamp` comes from the `timestamp` entry: a string as is, an
        // epoch number in seconds or milliseconds converted. Anything else
        // falls back to the current time.
        let ts = match info.meta.get("timestamp") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(num)) => num
                .as_i64()
                .or_else(|| num.as_f64().map(|f| f as i64))
                .and_then(epoch_to_rfc3339)
                .unwrap_or_else(|| rfc3339(Utc::now())),
            _ => rfc3339(Utc::now()),
        };

        logstash_object["@timestamp"] = json!(ts);

        let mut fields = HashMap::new();
        fields.insert("level".to_string(), json!(info.level.clone()));

        for (key, value) in info.extra_meta() {
            if key == "timestamp" {
                continue;
            }
            fields.insert(key.to_string(), value.clone());
        }

        logstash_object["@fields"] = json!(fields);

        // Handle serialization errors gracefully
        match serde_json::to_string(&logstash_object) {
            Ok(serialized) => Some(serialized),
            Err(e) => {
                eprintln!("LogstashFormat: failed to serialize logstash object: {}", e);
                None
            }
        }
    }
}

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
    use serde_json::Value;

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
    fn the_real_level_wins_over_a_metadata_entry() {
        let info = LogInfo::new("info", "m").with_meta("level", "x");
        let out: Value = serde_json::from_str(&LogstashFormat.finalize(&info).unwrap()).unwrap();
        assert_eq!(out["@fields"]["level"], "info");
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
}
