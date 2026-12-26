use crate::{Finalizer, LogInfo};

/// The `level: message` terminal format, created by [`simple`](crate::simple()).
#[non_exhaustive]
pub struct SimpleFormat;

impl Finalizer for SimpleFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        let mut message = format!("{}: {}", info.level, info.message);
        let rest: serde_json::Map<String, serde_json::Value> = info
            .extra_meta()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        if !rest.is_empty() {
            message.push(' ');
            message.push_str(&serde_json::Value::Object(rest).to_string());
        }
        Some(message)
    }
}

/// Renders `level: message`, followed by a space and the metadata as compact JSON
/// when there is any.
///
/// The message is written as is, so a newline in it splits the line. A
/// `timestamp` entry appears inside the JSON, not as a prefix; for another layout
/// use [`printf`](crate::printf). Metadata entries named `level` or `message` are
/// omitted. The output is not the `[LEVEL] message {..}` text form that
/// [`LogInfo`](crate::LogInfo) parses.
pub fn simple() -> SimpleFormat {
    SimpleFormat
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_simple_format_no_padding_metadata() {
        let simple_formatter = SimpleFormat;

        let info = LogInfo::new("info", "User logged in")
            .with_meta("user_id", Value::Number(12345.into()))
            .with_meta("session_id", Value::String("abcde12345".to_string()));

        let result = simple_formatter.finalize(&info).unwrap();

        // Should start with 'info: User logged in '
        let expected_prefix = "info: User logged in ";
        assert!(result.starts_with(expected_prefix));

        // Extract and parse the JSON part
        let json_part = result.strip_prefix(expected_prefix).unwrap();
        let actual_json: Value = serde_json::from_str(json_part).unwrap();

        let expected_json = json!({
            "user_id": 12345,
            "session_id": "abcde12345"
        });
        assert_eq!(actual_json, expected_json);
    }

    #[test]
    fn test_simple_format_no_metadata_after_filtering() {
        let simple_formatter = SimpleFormat;

        let info = LogInfo::new("info", "User logged in");

        let result = simple_formatter.finalize(&info).unwrap();

        // Should match exactly since no metadata remains
        let expected_message = "info: User logged in";
        assert_eq!(result, expected_message);
    }
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn a_level_or_message_in_meta_does_not_reach_the_output() {
        let info = LogInfo::new("info", "m")
            .with_meta("level", "x")
            .with_meta("message", "y")
            .with_meta("k", 1);
        assert_eq!(SimpleFormat.finalize(&info).unwrap(), r#"info: m {"k":1}"#);
    }

    #[test]
    fn metadata_follows_the_message_as_json() {
        let info = LogInfo::new("info", "User logged in")
            .with_meta("user_id", 12345)
            .with_meta("session_id", "abcde12345");
        let result = SimpleFormat.finalize(&info).unwrap();
        let json_part = result.strip_prefix("info: User logged in ").unwrap();
        let actual: Value = serde_json::from_str(json_part).unwrap();
        assert_eq!(
            actual,
            json!({"user_id": 12345, "session_id": "abcde12345"})
        );
    }

    #[test]
    fn a_padding_entry_is_ordinary_metadata() {
        let info = LogInfo::new("info", "m").with_meta("padding", json!({"info": "    "}));
        assert_eq!(
            SimpleFormat.finalize(&info).unwrap(),
            r#"info: m {"padding":{"info":"    "}}"#
        );
    }
}
