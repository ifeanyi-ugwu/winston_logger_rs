use crate::{Finalizer, LogInfo};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use smallvec::SmallVec;

/// The JSON terminal format, created by [`json`](crate::json()).
#[non_exhaustive]
pub struct JsonFormat;

impl Finalizer for JsonFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        serde_json::to_string(&Flat(info)).ok()
    }
}

/// A [`LogInfo`] as one object with the metadata beside `level` and `message`,
/// serialized from borrows. A metadata entry named `level` or `message` is
/// dropped in favour of the real one.
struct Flat<'a>(&'a LogInfo);

enum Field<'a> {
    Text(&'a str),
    Value(&'a Value),
}

impl Serialize for Flat<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let info = self.0;
        let mut fields: SmallVec<[(&str, Field); 12]> = info
            .extra_meta()
            .map(|(key, value)| (key, Field::Value(value)))
            .collect();
        fields.push(("level", Field::Text(&info.level)));
        fields.push(("message", Field::Text(&info.message)));
        // Sorted keys keep the output the same whether or not another crate in
        // the build turns on serde_json's `preserve_order`.
        fields.sort_unstable_by_key(|&(key, _)| key);

        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (key, field) in &fields {
            match field {
                Field::Text(text) => map.serialize_entry(key, text)?,
                Field::Value(value) => map.serialize_entry(key, value)?,
            }
        }
        map.end()
    }
}

/// Renders the entry as one compact JSON object on a single line, with the
/// metadata beside `level` and `message` and the top-level keys sorted.
///
/// A metadata entry named `level` or `message` is omitted. The output parses back
/// into a [`LogInfo`](crate::LogInfo), with the exception noted at the
/// [crate root](crate).
///
/// Use it as the last step, with [`finalize`](crate::FinalizeExt::finalize).
pub fn json() -> JsonFormat {
    JsonFormat
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_json_format_empty_metadata() {
        let json_formatter = JsonFormat;
        let info = LogInfo::new("info", "User logged in");
        let result = json_formatter.finalize(&info).unwrap();
        let expected_value = json!({
            "level": "info",
            "message": "User logged in"
        });
        let actual_value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(actual_value, expected_value);
    }

    #[test]
    fn test_json_format_special_characters() {
        let json_formatter = JsonFormat;
        let info = LogInfo::new("info", "Special chars: \" \n \t ")
            .with_meta("weird\nkey", Value::String("strange\tvalue".to_string()));
        let result = json_formatter.finalize(&info).unwrap();
        let expected_value = json!({
            "level": "info",
            "message": "Special chars: \" \n \t ",
            "weird\nkey": "strange\tvalue"
        });
        let actual_value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(actual_value, expected_value);
    }

    #[test]
    fn test_json_format_large_metadata() {
        let json_formatter = JsonFormat;
        let mut info = LogInfo::new("info", "Bulk meta test");
        for i in 0..1000 {
            info.meta
                .insert(format!("key_{}", i), Value::Number(i.into()));
        }
        let result = json_formatter.finalize(&info).unwrap();
        let mut expected = serde_json::Map::new();
        expected.insert("level".to_string(), Value::String("info".to_string()));
        expected.insert(
            "message".to_string(),
            Value::String("Bulk meta test".to_string()),
        );
        for i in 0..1000 {
            expected.insert(format!("key_{}", i), Value::Number(i.into()));
        }
        let expected_value = Value::Object(expected);

        // Compare as parsed values to avoid HashMap key ordering issues
        let actual_value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(actual_value, expected_value);
    }

    #[test]
    fn test_json_format_empty_level_and_message() {
        let json_formatter = JsonFormat;
        let info = LogInfo::new("", "");
        let result = json_formatter.finalize(&info).unwrap();
        let expected_value = json!({
            "level": "",
            "message": ""
        });
        let actual_value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(actual_value, expected_value);
    }
    use serde_json::json;

    use super::*;

    #[test]
    fn keys_are_sorted_and_the_real_level_and_message_win() {
        let info = LogInfo::new("info", "replaced")
            .with_meta("zeta", 1)
            .with_meta("message", "from meta")
            .with_meta("level", "from meta")
            .with_meta("alpha", 2);

        assert_eq!(
            JsonFormat.finalize(&info).unwrap(),
            r#"{"alpha":2,"level":"info","message":"replaced","zeta":1}"#
        );
    }

    #[test]
    fn test_json_format() {
        let json_formatter = JsonFormat;

        let info = LogInfo::new("info", "User logged in")
            .with_meta("user_id", Value::Number(12345.into()))
            .with_meta("session_id", Value::String("abcde12345".to_string()));

        let result = json_formatter.finalize(&info).unwrap();
        let expected_value = json!({
            "level": "info",
            "message": "User logged in",
            "user_id": 12345,
            "session_id": "abcde12345"
        });

        let actual_value: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(actual_value, expected_value);
    }
}
