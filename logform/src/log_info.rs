#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::meta::{Meta, MetaKey};
use serde_json::Value;
use std::{fmt, str::FromStr};

#[cfg(feature = "serde")]
use std::io::Result as IoResult;

#[non_exhaustive]
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LogInfo {
    pub level: String,
    pub message: String,
    pub meta: Meta,
}

impl LogInfo {
    pub fn new<L: Into<String>, M: Into<String>>(level: L, message: M) -> Self {
        Self {
            level: level.into(),
            message: message.into(),
            meta: Meta::new(),
        }
    }

    pub fn from_parts<L, M>(level: L, message: M, meta: impl Into<Meta>) -> Self
    where
        L: Into<String>,
        M: Into<String>,
    {
        Self {
            level: level.into(),
            message: message.into(),
            meta: meta.into(),
        }
    }

    pub fn with_meta<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<MetaKey>,
        V: Into<Value>,
    {
        self.meta.insert(key, value.into());
        self
    }

    pub fn without_meta<K: AsRef<str>>(mut self, key: K) -> Self {
        self.meta.remove(key.as_ref());
        self
    }

    /// Convert LogInfo to JSON bytes
    #[cfg(feature = "serde")]
    pub fn to_bytes(&self) -> IoResult<Vec<u8>> {
        serde_json::to_vec(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Convert JSON bytes to LogInfo
    #[cfg(feature = "serde")]
    pub fn from_bytes(bytes: &[u8]) -> IoResult<Self> {
        serde_json::from_slice(bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Convert a JSON object to a `LogInfo`. Accepts the flat object `json()`
    /// writes and the nested `{level, message, meta}` object of [`to_value`].
    ///
    /// A `meta` key holding an object is read as the nested form when it is the
    /// only key besides `level` and `message`. A flat entry whose sole metadata
    /// key is `meta` (for example the output of `metadata().with_key("meta")`)
    /// therefore comes back with that object's keys as the metadata instead of
    /// a `meta` entry.
    ///
    /// [`to_value`]: LogInfo::to_value
    pub fn from_value(value: Value) -> Result<Self, String> {
        if let Value::Object(map) = value {
            let level = map
                .get("level")
                .and_then(Value::as_str)
                .ok_or("Missing or invalid 'level' field")?
                .to_string();

            let message = map
                .get("message")
                .and_then(Value::as_str)
                .ok_or("Missing or invalid 'message' field")?
                .to_string();

            // Both shapes this crate writes: the nested `meta` object of
            // `to_value` and the flat object of `json()`, whose extra keys sit
            // beside `level` and `message`. A `meta` key is the nested form
            // only when nothing else sits beside it; otherwise it is a user
            // field of a flat entry.
            let nested = map.len() == 3 && map.get("meta").is_some_and(Value::is_object);
            let mut meta = Meta::new();
            for (key, value) in &map {
                match (key.as_str(), value) {
                    ("level" | "message", _) => {}
                    ("meta", Value::Object(inner)) if nested => {
                        for (key, value) in inner {
                            meta.insert(key.clone(), value.clone());
                        }
                    }
                    _ => {
                        meta.insert(key.clone(), value.clone());
                    }
                }
            }

            Ok(Self {
                level,
                message,
                meta,
            })
        } else {
            Err("Input value is not a JSON object".to_string())
        }
    }

    /// The metadata entries that may be written beside `level` and `message`.
    /// An entry named `level` or `message` is excluded: the entry's own level
    /// and message always win, so every format renders the same fields.
    pub fn extra_meta(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.meta
            .iter()
            .filter(|(key, _)| *key != "level" && *key != "message")
    }

    pub fn to_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("level".to_string(), Value::String(self.level.clone()));
        obj.insert("message".to_string(), Value::String(self.message.clone()));
        obj.insert(
            "meta".to_string(),
            Value::Object(self.meta.to_json_object()),
        );
        Value::Object(obj)
    }

    /// Returns a flattened JSON representation where metadata fields are at the root level.
    /// This is used by transports for consistent serialization and querying.
    /// Users query fields directly without "meta." prefix.
    pub fn to_flat_value(&self) -> Value {
        let mut flat = serde_json::Map::new();
        flat.insert("level".to_string(), Value::String(self.level.clone()));
        flat.insert("message".to_string(), Value::String(self.message.clone()));

        for (key, value) in self.extra_meta() {
            flat.insert(key.to_string(), value.clone());
        }

        Value::Object(flat)
    }
}

#[macro_export]
macro_rules! log_info {
    // Without metadata
    ($level:ident, $msg:expr) => {{
        $crate::LogInfo::new(stringify!($level), $msg)
    }};

    // With metadata
    ($level:ident, $msg:expr, $($key:ident = $value:expr),*) => {{
        let mut log_entry = $crate::LogInfo::new(stringify!($level), $msg);
        $(
            log_entry = log_entry.with_meta(stringify!($key), $value);
        )*
        log_entry
    }};
}

impl fmt::Display for LogInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The structured rendering: level + message + meta. A rendered terminal
        // string lives on `FormattedEntry`, not here.
        if self.meta.is_empty() {
            write!(f, "{} {}", self.level, self.message)
        } else {
            write!(
                f,
                "{} {} {}",
                self.level,
                self.message,
                Value::Object(self.meta.to_json_object())
            )
        }
    }
}

impl FromStr for LogInfo {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Try to parse as JSON first
        if let Ok(value) = serde_json::from_str::<Value>(s) {
            return LogInfo::from_value(value);
        }

        // Fallback: Parse simple format "[LEVEL] message"
        let s = s.trim();

        // Check for bracketed level
        if !s.starts_with('[') {
            return Err("Expected log to start with '[LEVEL]'".to_string());
        }

        let end_bracket = s.find(']').ok_or("Missing closing bracket for level")?;

        let level = s[1..end_bracket].to_string();
        let rest = s[end_bracket + 1..].trim();

        match split_trailing_meta(rest) {
            Some((message, meta)) => Ok(LogInfo {
                level,
                message: message.to_string(),
                meta,
            }),
            None => Ok(LogInfo {
                level,
                message: rest.to_string(),
                meta: Meta::new(),
            }),
        }
    }
}

/// Split `message {key: value, ...}` where the braces close the string. The
/// block is the `{` that matches the final `}`; an earlier brace that does not
/// belong to it (as in `use {x} here`) stays part of the message.
///
/// The opener is found by counting braces alone, so a stray quote in the
/// message cannot hide the block. Quotes matter only inside the block, and
/// when a block with a brace inside a quoted value fails that first reading,
/// the braces are matched again with quotes honoured. Both passes are linear.
fn split_trailing_meta(rest: &str) -> Option<(&str, Meta)> {
    if !rest.ends_with('}') {
        return None;
    }
    let braces = rest
        .bytes()
        .enumerate()
        .filter(|(_, b)| matches!(b, b'{' | b'}'))
        .map(|(i, b)| (i, b as char));
    let quoted = structural(rest)
        .into_iter()
        .filter(|(_, c)| matches!(c, '{' | '}'));
    [match_final_brace(braces), match_final_brace(quoted)]
        .into_iter()
        .flatten()
        .find_map(|start| Some((rest[..start].trim(), parse_meta_block(&rest[start..])?)))
}

/// Offset of the `{` that closes at the last `}` of the sequence.
fn match_final_brace(braces: impl Iterator<Item = (usize, char)>) -> Option<usize> {
    let mut open = Vec::new();
    let mut matched = None;
    for (i, c) in braces {
        match c {
            '{' => open.push(i),
            _ => matched = open.pop(),
        }
    }
    matched
}

fn parse_meta_block(block: &str) -> Option<Meta> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(block) {
        return Some(map.into_iter().collect());
    }
    let inner = block.strip_prefix('{')?.strip_suffix('}')?;
    let mut meta = Meta::new();
    if inner.trim().is_empty() {
        return Some(meta);
    }
    for pair in split_top_level(inner, ',')? {
        let key_end = *split_top_level(pair, ':')?.first()?;
        let value = pair.get(key_end.len() + 1..)?.trim();
        let key = key_end.trim().trim_matches('"');
        if key.is_empty() || value.is_empty() {
            return None;
        }
        let value =
            serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_string()));
        meta.insert(key.to_string(), value);
    }
    Some(meta)
}

/// Offsets of `{ } [ ] , :` that sit outside string literals. A quote opens a
/// string only at the start of a value, after `,`, `:`, `{` or `[`, and only
/// when a matching quote follows, so an apostrophe inside a word (`O'Brien`)
/// or an unclosed quote is plain text.
fn structural(input: &str) -> Vec<(usize, char)> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    // A quote character with no closing partner after one position has none
    // after any later position either, so each is searched for at most once.
    let mut no_close = [false; 2];
    let mut previous = None::<u8>;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let at_value_start = matches!(previous, None | Some(b',' | b':' | b'{' | b'['));
        if (b == b'"' || b == b'\'') && at_value_start {
            let slot = usize::from(b == b'\'');
            if !no_close[slot] {
                match closing_quote(bytes, i + 1, b) {
                    Some(end) => {
                        previous = Some(b);
                        i = end + 1;
                        continue;
                    }
                    None => no_close[slot] = true,
                }
            }
        }
        previous = Some(b);
        if matches!(b, b'{' | b'}' | b'[' | b']' | b',' | b':') {
            out.push((i, b as char));
        }
        i += 1;
    }
    out
}

/// Offset of the quote that closes a string opened just before `from`.
fn closing_quote(bytes: &[u8], from: usize, quote: u8) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b if b == quote => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Split on `sep` outside string literals and nested brackets. `None` when the
/// brackets do not balance, which rejects blocks such as `{x} then {k` whose
/// closing brace belongs to an earlier opener.
fn split_top_level(input: &str, sep: char) -> Option<Vec<&str>> {
    let (mut parts, mut start, mut depth) = (Vec::new(), 0, 0i32);
    for (i, c) in structural(input) {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            c if c == sep && depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    parts.push(&input[start..]);
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "serde")]
    #[test]
    fn test_byte_serialization_and_deserialization() {
        let log = LogInfo::new("INFO", "Test message")
            .with_meta("user", "Alice")
            .with_meta("attempts", 3);

        let json_bytes = log.to_bytes().expect("Failed to serialize to JSON");
        let deserialized_log =
            LogInfo::from_bytes(&json_bytes).expect("Failed to deserialize JSON");

        assert_eq!(deserialized_log.level, "INFO");
        assert_eq!(deserialized_log.message, "Test message");
        assert_eq!(deserialized_log.meta["user"], json!("Alice"));
        assert_eq!(deserialized_log.meta["attempts"], json!(3));
    }

    #[test]
    fn test_from_value() {
        let json_value = json!({
            "level": "DEBUG",
            "message": "Another test message",
            "meta": {
                "id": 12345,
                "status": "pending"
            }
        });

        let log_info =
            LogInfo::from_value(json_value).expect("Failed to create LogInfo from Value");

        assert_eq!(log_info.level, "DEBUG");
        assert_eq!(log_info.message, "Another test message");
        assert_eq!(log_info.meta["id"], json!(12345));
        assert_eq!(log_info.meta["status"], json!("pending"));
    }
}

#[cfg(test)]
mod display_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_display_without_meta() {
        let log = LogInfo::new("INFO", "Test message");
        assert_eq!(format!("{}", log), "INFO Test message");
    }

    #[test]
    fn test_display_with_meta() {
        let log = LogInfo::new("ERROR", "Connection failed")
            .with_meta("retry", 3)
            .with_meta("host", "example.com");

        let display = format!("{}", log);
        // meta is a HashMap so key order isn't guaranteed — check parts separately
        assert!(display.starts_with("ERROR Connection failed "));
        let json_part = &display["ERROR Connection failed ".len()..];
        let parsed: serde_json::Value = serde_json::from_str(json_part).unwrap();
        assert_eq!(parsed["retry"], json!(3));
        assert_eq!(parsed["host"], json!("example.com"));
    }

    #[test]
    fn test_from_str_simple() {
        let log: LogInfo = "[WARN] Something happened".parse().unwrap();
        assert_eq!(log.level, "WARN");
        assert_eq!(log.message, "Something happened");
        assert!(log.meta.is_empty());
    }

    #[test]
    fn test_from_str_with_meta() {
        let input = r#"[DEBUG] Processing {user: "Alice", count: 5}"#;
        let log: LogInfo = input.parse().unwrap();
        assert_eq!(log.level, "DEBUG");
        assert_eq!(log.message, "Processing");
        assert_eq!(log.meta.get("count").unwrap(), &json!(5));
    }

    #[test]
    fn a_brace_inside_the_message_is_not_metadata() {
        let log: LogInfo = "[INFO] use {x} here".parse().unwrap();
        assert_eq!(log.message, "use {x} here");
        assert!(log.meta.is_empty());
    }

    #[test]
    fn commas_and_colons_inside_values_do_not_split_pairs() {
        let log: LogInfo = r#"[INFO] msg {a: "x, y: z", b: [1, 2], c: {"d": 1}}"#
            .parse()
            .unwrap();
        assert_eq!(log.message, "msg");
        assert_eq!(log.meta["a"], json!("x, y: z"));
        assert_eq!(log.meta["b"], json!([1, 2]));
        assert_eq!(log.meta["c"], json!({"d": 1}));
    }

    #[test]
    fn a_stray_quote_in_the_message_does_not_hide_the_block() {
        for input in [
            "[I] 'tis the season {k: 1}",
            "[I] \"unclosed {k: 1}",
            "[I] path: 'x {k: 1}",
            "[I] call f(a, 'b) {k: 1}",
            "[I] it's 'tis, {k: 1}",
        ] {
            let log: LogInfo = input.parse().unwrap();
            assert_eq!(log.meta.get("k"), Some(&json!(1)), "{input}");
            assert!(!log.message.contains('{'), "{input}");
        }
    }

    #[test]
    fn an_unclosed_quote_in_a_value_is_plain_text() {
        let log: LogInfo = "[I] m {a: 'tis, b: 2}".parse().unwrap();
        assert_eq!(log.message, "m");
        assert_eq!(log.meta["a"], json!("'tis"));
        assert_eq!(log.meta["b"], json!(2));
    }

    #[test]
    fn a_brace_inside_a_quoted_value_stays_in_the_value() {
        let log: LogInfo = r#"[I] m {a: "}", b: 1}"#.parse().unwrap();
        assert_eq!(log.message, "m");
        assert_eq!(log.meta["a"], json!("}"));
        assert_eq!(log.meta["b"], json!(1));
    }

    #[test]
    fn many_unclosed_quotes_are_parsed_in_linear_time() {
        let input = format!("[I] m {{{}}}", "a: 'x, ".repeat(50_000));
        let start = std::time::Instant::now();
        let _: LogInfo = input.parse().unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn an_apostrophe_inside_a_word_does_not_open_a_string() {
        let log: LogInfo = "[INFO] m {user: O'Brien, n: 5}".parse().unwrap();
        assert_eq!(log.meta["user"], json!("O'Brien"));
        assert_eq!(log.meta["n"], json!(5));
    }

    #[test]
    fn only_the_block_matching_the_final_brace_is_metadata() {
        let log: LogInfo = "[INFO] use {x} then {k: 1}".parse().unwrap();
        assert_eq!(log.message, "use {x} then");
        assert_eq!(log.meta.len(), 1);
        assert_eq!(log.meta["k"], json!(1));
    }

    #[test]
    fn a_long_run_of_open_braces_is_parsed_in_linear_time() {
        // A scan per candidate brace took quadratic time, which this input
        // turned into minutes. One pass finishes at once.
        let input = format!("[INFO] {}}}", "{".repeat(400_000));
        let start = std::time::Instant::now();
        let log: LogInfo = input.parse().unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert!(log.meta.is_empty());
    }

    #[test]
    fn a_user_field_named_meta_survives_a_json_round_trip() {
        let json_str = r#"{"id":1,"level":"info","message":"m","meta":{"id":2}}"#;
        let log: LogInfo = json_str.parse().unwrap();
        assert_eq!(log.meta["id"], json!(1));
        assert_eq!(log.meta["meta"], json!({"id": 2}));
    }

    #[test]
    fn json_format_output_keeps_its_custom_fields() {
        let json_str = r#"{"level":"info","message":"hi","user":"alice","n":3}"#;
        let log: LogInfo = json_str.parse().unwrap();
        assert_eq!(log.meta["user"], json!("alice"));
        assert_eq!(log.meta["n"], json!(3));
        assert!(!log.meta.contains_key("level"));
    }

    #[test]
    fn test_from_str_json() {
        let json_str = r#"{"level":"INFO","message":"Test","meta":{"id":123}}"#;
        let log: LogInfo = json_str.parse().unwrap();
        assert_eq!(log.level, "INFO");
        assert_eq!(log.message, "Test");
        assert_eq!(log.meta.get("id").unwrap(), &json!(123));
    }

    #[test]
    #[cfg(feature = "serde")]
    fn test_roundtrip() {
        let original = LogInfo::new("INFO", "Test message").with_meta("key", "value");

        let json_str = serde_json::to_string(&original).unwrap();
        let parsed: LogInfo = json_str.parse().unwrap();

        assert_eq!(parsed.level, original.level);
        assert_eq!(parsed.message, original.message);
        assert_eq!(parsed.meta, original.meta);
    }
}
