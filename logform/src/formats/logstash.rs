use chrono::DateTime;
use chrono::Utc;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;

use crate::{Finalizer, LogInfo};

pub struct LogstashFormat;

impl Finalizer for LogstashFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        let mut logstash_object = json!({"@message": info.message});

        // The timestamp is expected to be a String in the meta map. It lands in
        // `@timestamp` and is excluded from `@fields` below.
        let ts = match info.meta.get("timestamp") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(num)) => {
                if let Some(epoch_secs) = num.as_i64() {
                    DateTime::<Utc>::from_timestamp(epoch_secs, 0)
                        .map(|dt| dt.to_rfc3339())
                        .unwrap_or_else(|| {
                            eprintln!("Invalid epoch_secs for timestamp: {}", epoch_secs);
                            Utc::now().to_rfc3339()
                        })
                } else {
                    eprintln!("Non-i64 number for timestamp: {}", num);
                    Utc::now().to_rfc3339()
                }
            }
            Some(other) => {
                eprintln!("Unexpected type for timestamp: {:?}", other);
                Utc::now().to_rfc3339()
            }
            None => Utc::now().to_rfc3339(),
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
