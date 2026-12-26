use crate::{utils::format_json::format_json, Finalizer, LogInfo};
use serde_json::{Map, Value};

/// The multi-line terminal format, created by
/// [`pretty_print`](crate::pretty_print()).
#[derive(Clone)]
pub struct PrettyPrinter {
    colorize: bool,
}

impl Default for PrettyPrinter {
    fn default() -> Self {
        Self::new()
    }
}

impl PrettyPrinter {
    /// Same as [`pretty_print`](crate::pretty_print()).
    pub fn new() -> Self {
        PrettyPrinter { colorize: false }
    }

    /// `true` colours values by type: strings green, numbers blue, booleans yellow
    /// and `null` red. It is off by default.
    pub fn with_colorize(mut self, colorize: bool) -> Self {
        self.colorize = colorize;
        self
    }

    fn render(&self, info: &LogInfo) -> String {
        let mut json_output = Map::new();
        json_output.insert("level".to_string(), Value::String(info.level.clone()));
        json_output.insert("message".to_string(), Value::String(info.message.clone()));

        for (key, value) in info.extra_meta() {
            json_output.insert(key.to_string(), value.clone());
        }

        let json_value = Value::Object(json_output);
        format_json(&json_value, self.colorize, &["level", "message"])
    }
}

impl Finalizer for PrettyPrinter {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        Some(self.render(info))
    }
}

/// Renders the entry over several lines in the style of Node's `util.inspect`,
/// for people to read. The output is not JSON: strings are in single quotes and
/// plain keys are unquoted.
///
/// [`PrettyPrinter::with_colorize`] turns on colour. Metadata entries named
/// `level` or `message` are omitted.
///
/// Control, invisible and bidirectional characters are escaped, so a value cannot
/// add a line. Colour that [`colorize`](crate::colorize()) wrote passes through in
/// the level and message only. The [crate root](crate) has the escaping rules.
pub fn pretty_print() -> PrettyPrinter {
    PrettyPrinter::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Format;
    use regex::Regex;
    use serde_json::{json, Value};

    #[test]
    fn test_pretty_print_json_structure() {
        let formatter = pretty_print();

        let info = LogInfo::new("info", "User logged in")
            .with_meta("user_id", 12345)
            .with_meta("session_id", "abcde12345")
            .with_meta(
                "extra_info",
                json!({
                    "null": null,
                    "number": 1,
                    "boolean": true,
                    "inner_object": {
                        "null": null,
                        "number": 1,
                        "boolean": true
                    }
                }),
            )
            .with_meta("empty object", json!({}))
            .with_meta("empty array", json!([]));

        let result = formatter.finalize(&info).unwrap();

        // Check for overall structure
        let message = result.as_str();

        // Check for proper JSON-like structure
        assert!(message.starts_with("{"), "Message should start with '{{'");
        assert!(message.ends_with("}"), "Message should end with '}}'");

        // Ensure key-value pairs exist correctly
        assert!(
            message.contains("level: 'info'"),
            "Missing or incorrect level field"
        );
        assert!(
            message.contains("message: 'User logged in'"),
            "Missing or incorrect message field"
        );
        assert!(
            message.contains("session_id: 'abcde12345'"),
            "Missing or incorrect session_id"
        );
        assert!(
            message.contains("user_id: 12345"),
            "Missing or incorrect user_id"
        );

        // Check special values
        assert!(
            message.contains("null: null"),
            "Null values should be formatted correctly"
        );
        assert!(
            message.contains("boolean: true"),
            "Boolean values should be formatted correctly"
        );

        // Ensure empty structures are formatted properly
        assert!(
            message.contains("'empty object': {}"),
            "Empty objects should be formatted as '{{}}'"
        );
        assert!(
            message.contains("'empty array': []"),
            "Empty arrays should be formatted as '[]'"
        );

        // Check for nested objects
        assert!(
            message.contains("extra_info: {"),
            "Should contain 'extra_info' object"
        );
        assert!(
            message.contains("inner_object: {"),
            "Should contain 'inner_object' object"
        );

        // Check for presence of keys rather than order (HashMap doesn't guarantee ordering)
        println!("Actual message: {}", message);
        assert!(
            message.contains("inner_object: {"),
            "Should have inner_object"
        );
        assert!(message.contains("boolean: true"), "Should have boolean");
        assert!(message.contains("null: null"), "Should have null");
        assert!(message.contains("number: 1"), "Should have number");
        assert!(message.contains("extra_info: {"), "Should have extra_info");
    }

    #[test]
    fn escape_characters_in_metadata_are_escaped_even_when_they_look_like_colour() {
        let info = LogInfo::new("info", "m")
            .with_meta("k\x1b[8mey", "v\x1b[8malue")
            .with_meta("plain", "\x1b[31mred");
        let out = pretty_print().finalize(&info).unwrap();
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(out.contains("v\\x1b[8malue") && out.contains("k\\x1b[8mey"));
    }

    #[test]
    fn colour_on_the_level_and_message_passes_through() {
        let info = crate::colorize()
            .with_all(true)
            .transform(LogInfo::new("info", "m"))
            .unwrap();
        let out = pretty_print().finalize(&info).unwrap();
        assert!(out.contains("level: '\x1b[32minfo\x1b[0m'"), "{out:?}");
        assert!(out.contains("message: '\x1b[32mm\x1b[0m'"), "{out:?}");
    }

    #[test]
    fn bidi_and_separator_characters_are_escaped_in_every_field() {
        for c in [
            '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{2028}', '\u{2029}',
        ] {
            let info =
                LogInfo::new("info", format!("a{c}b")).with_meta(format!("k{c}"), format!("v{c}"));
            let out = pretty_print().finalize(&info).unwrap();
            assert!(!out.contains(c), "U+{:04X} passed through", c as u32);
            assert!(out.contains(&format!("\\u{{{:04x}}}", c as u32)));
        }
    }

    #[test]
    fn a_key_that_could_pass_for_two_fields_is_quoted() {
        let info = LogInfo::new("info", "m")
            .with_meta("a: 1,  b", 2)
            .with_meta("two words", 3)
            .with_meta("plain_key-1.x", 4)
            .with_meta("", 5);
        let out = pretty_print().finalize(&info).unwrap();
        assert!(out.contains("'a: 1,  b': 2"), "{out}");
        assert!(out.contains("'two words': 3"), "{out}");
        assert!(out.contains("\n  plain_key-1.x: 4"), "{out}");
        assert!(out.contains("'': 5"), "{out}");
    }

    #[test]
    fn zero_width_and_byte_order_characters_are_escaped_in_every_field() {
        for c in ['\u{200b}', '\u{feff}'] {
            let info =
                LogInfo::new("info", format!("a{c}b")).with_meta(format!("k{c}"), format!("v{c}"));
            let out = pretty_print().finalize(&info).unwrap();
            assert!(!out.contains(c), "U+{:04X} passed through", c as u32);
        }
    }

    #[test]
    fn only_the_codes_colorize_writes_pass_through_in_the_message() {
        for (input, passes) in [
            ("\x1b[31mred\x1b[0m", true),
            ("\x1b[1;4;90mx\x1b[0m", true),
            ("\x1b[8mhidden", false),
            ("\x1b[38;5;196mx", false),
            ("\x1b[m", false),
            ("\x1b[999m", false),
        ] {
            let out = pretty_print()
                .finalize(&LogInfo::new("info", input))
                .unwrap();
            assert_eq!(out.contains(input), passes, "{input:?} in {out:?}");
        }
    }

    #[test]
    fn the_real_level_wins_over_a_meta_entry() {
        let info = LogInfo::new("info", "m").with_meta("level", "x");
        let out = pretty_print().finalize(&info).unwrap();
        assert!(
            out.contains("level: 'info'") && !out.contains("'x'"),
            "{out}"
        );
    }

    #[test]
    fn test_pretty_print_colorization() {
        let formatter = pretty_print().with_colorize(true);

        let info = LogInfo::new("info", "Test message")
            .with_meta("string_value", "test string")
            .with_meta("number_value", 12345)
            .with_meta("bool_value", true)
            .with_meta("null_value", Value::Null);

        let result = formatter.finalize(&info).unwrap();
        let message = result.as_str();

        let re_info = Regex::new(r"level: '\x1b\[32minfo\x1b\[0m'").unwrap();
        let re_message = Regex::new(r"message: '\x1b\[32mTest message\x1b\[0m'").unwrap();
        let re_string = Regex::new(r"string_value: '\x1b\[32mtest string\x1b\[0m'").unwrap();
        let re_number = Regex::new(r"number_value: \x1b\[34m12345\x1b\[0m").unwrap();
        let re_bool = Regex::new(r"bool_value: \x1b\[33mtrue\x1b\[0m").unwrap();
        let re_null = Regex::new(r"null_value: \x1b\[31mnull\x1b\[0m").unwrap();

        // Check if colored output matches
        assert!(re_info.is_match(message), "Missing green color for 'info'");
        assert!(
            re_message.is_match(message),
            "Missing green color for 'Test message'"
        );
        assert!(
            re_string.is_match(message),
            "Missing green color for 'test string'"
        );
        assert!(
            re_number.is_match(message),
            "Missing blue color for number 12345"
        );
        assert!(
            re_bool.is_match(message),
            "Missing yellow color for boolean true"
        );
        assert!(re_null.is_match(message), "Missing red color for null");
    }
}
