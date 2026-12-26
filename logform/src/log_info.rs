#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::meta::{Meta, MetaKey};
use serde_json::Value;
use std::{fmt, str::FromStr};

#[cfg(feature = "serde")]
use std::io::Result as IoResult;

/// One log entry: a level, a message and ordered metadata. Transforms take and
/// return it.
///
/// The struct is `#[non_exhaustive]`, so other crates build it with
/// [`new`](LogInfo::new), [`from_parts`](LogInfo::from_parts) or
/// [`log_info!`](crate::log_info) instead of a struct literal. The fields can be
/// read and assigned.
///
/// [`Display`](fmt::Display) writes `level message {json metadata}`, or
/// `level message` when there is no metadata.
/// [`FromStr`](#impl-FromStr-for-LogInfo) does not read that form back, because
/// its text form needs `[LEVEL]`.
#[non_exhaustive]
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LogInfo {
    /// The level name, free text that this type neither validates nor normalises.
    /// `colorize` can wrap it in ANSI escape codes, so compare levels before that
    /// step.
    pub level: String,
    /// The message text. `align`, `pad_levels` and `label` can prefix it, and
    /// `colorize` can wrap it in ANSI escape codes.
    pub message: String,
    /// Structured fields, in insertion order. An entry named `level` or `message`
    /// is stored here but never replaces the field of that name; see
    /// [`extra_meta`](LogInfo::extra_meta).
    pub meta: Meta,
}

impl LogInfo {
    /// An entry with empty metadata. Add fields with
    /// [`with_meta`](LogInfo::with_meta).
    pub fn new<L: Into<String>, M: Into<String>>(level: L, message: M) -> Self {
        Self {
            level: level.into(),
            message: message.into(),
            meta: Meta::new(),
        }
    }

    /// An entry with metadata that is already built. A `HashMap<String, Value>` is
    /// accepted, but its entry order is arbitrary; collect into [`Meta`] from an
    /// ordered source to choose the order.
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

    /// Sets a metadata field and returns the entry. An existing key keeps its
    /// position and takes the new value.
    ///
    /// A `None` value, a NaN or an infinite float is stored as JSON null, and the
    /// key is still present. For a type that only implements `Serialize`, convert
    /// it with `serde_json::to_value` first. With only a `&mut LogInfo`, use
    /// [`meta.insert`](Meta::insert).
    pub fn with_meta<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<MetaKey>,
        V: Into<Value>,
    {
        self.meta.insert(key, value.into());
        self
    }

    /// Removes a metadata field, if present, and returns the entry. The remaining
    /// fields keep their order. The `level` and `message` fields of the entry are
    /// not affected.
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
    ///
    /// Reads the nested `{level, message, meta}` object that
    /// [`to_bytes`](LogInfo::to_bytes) writes. All three keys are required and
    /// any other key is ignored. The flat object `json()` writes is not in this
    /// form; read it with [`str::parse`].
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
    /// and message always win, so a format built on this cannot write either
    /// field twice.
    pub fn extra_meta(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.meta
            .iter()
            .filter(|(key, _)| *key != "level" && *key != "message")
    }

    /// The nested object `{"level", "message", "meta": {...}}`, built from clones
    /// of the values. `meta` is present even when empty, and it keeps entries named
    /// `level` or `message`, which [`to_flat_value`](LogInfo::to_flat_value) drops.
    /// [`from_value`](LogInfo::from_value) reads it back.
    ///
    /// Metadata keys come out sorted unless the build enables serde_json's
    /// `preserve_order` feature. A round trip can therefore reorder them, and the
    /// two [`Meta`] values then compare unequal.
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
    /// Users query fields directly without "meta." prefix. Entries named `level`
    /// or `message` are left out, as in [`extra_meta`](LogInfo::extra_meta).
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

/// Builds a [`LogInfo`] from a level name, a message and optional `key = value`
/// pairs. It only builds the entry and does not log it.
///
/// The level is a plain identifier that becomes the level string; it is not
/// checked against any level set. The message is any `Into<String>` and takes no
/// format arguments, so use `format!` for those. Each value is any
/// `Into<serde_json::Value>`. Keys are plain identifiers; use
/// [`with_meta`](LogInfo::with_meta) for a key such as `"user.id"` or
/// `"request-id"`. A raw identifier drops its `r#` in the level and in a key, so
/// `r#type = 1` sets the key `type`. A repeated key keeps the last value.
///
/// ```
/// use logform::log_info;
///
/// let entry = log_info!(warn, "disk almost full", free_mb = 120);
/// assert_eq!(entry.level, "warn");
/// assert_eq!(entry.meta["free_mb"], 120);
/// ```
#[macro_export]
macro_rules! log_info {
    // Without metadata
    ($level:ident, $msg:expr $(,)?) => {{
        $crate::LogInfo::new(stringify!($level).trim_start_matches("r#"), $msg)
    }};

    // With metadata
    ($level:ident, $msg:expr, $($key:ident = $value:expr),+ $(,)?) => {{
        let mut log_entry =
            $crate::LogInfo::new(stringify!($level).trim_start_matches("r#"), $msg);
        $(
            log_entry = log_entry.with_meta(stringify!($key).trim_start_matches("r#"), $value);
        )+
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

/// Parses the flat or nested JSON object that [`from_value`](LogInfo::from_value)
/// reads, or the text form `[LEVEL] message {key: value, ...}`.
///
/// In the text form the metadata block is the last `{...}` on the line. Each
/// `{`, from the left, is tried as the start of the block, and the first one
/// that reads cleanly to the end of the line wins; the message is the trimmed
/// text before it. If none does, the whole text is the message and the
/// metadata is empty. The candidates are the first 16 braces, the last 16 and
/// the brace closed by the last `}`, so the cost stays linear in the line's
/// length.
///
/// Reading a block:
///
/// - Keys are bare or quoted. Values are quoted strings (`'` or `"`, with
///   backslash escapes), numbers, `true`, `false`, `null`, nested `{...}` and
///   `[...]`, or bare text up to the next `,` or the closing `}`.
/// - A quote starts a string only at the start of a key or value and only when
///   its partner is on the line; `O'Brien` and a lone `'tis` are plain text.
/// - A valid JSON object is read as JSON, keeping the order of its top-level
///   keys.
/// - In any other block, `{...}` and `[...]` values are read up to 16 levels
///   deep. One nested further is bare text unless it is valid JSON.
/// - Balanced brackets inside a bare array item belong to the item
///   (`[a[1], 2]` has two). A bare value directly under a key ends at the
///   first comma, inside brackets or not.
/// - A damaged pair never discards the block. A trailing comma is ignored, an
///   empty value is the empty string, a pair without a colon is dropped, and a
///   value that is not followed by `,` or `}` is read again as bare text, as
///   is a `[` or `{` that is never closed (`a: [1, 5)` is the text `[1`).
/// - A missing final `}` is tolerated: the end of the line closes the block.
/// - A block with no readable pair is not a block unless it is `{}`, so
///   `fn {x}` keeps its braces in the message.
/// - After the block only whitespace and the characters `. ; , }` may follow.
///   They are discarded, so `m {a: 1}.` yields `a`. Any other trailing text
///   means the candidate was not the block: `m {a: 1} and more` is all
///   message.
///
/// A message that ends in `{...}` with readable pairs is read as metadata; the
/// text form cannot tell them apart.
///
/// Known limits:
///
/// - Braces inside a bare value are fine when they balance (`path: /users/{id}`,
///   `dir: ${HOME}`), but a lone `}` ends the block early. In `m {a: x}, b: 2}`
///   the text after the first `}` is not a valid tail, so the line has no block.
/// - Past 32 braces, only the first 16, the last 16 and the brace closed by the
///   last `}` on the line are tried. A block that starts elsewhere is missed.
/// - A line that is a complete JSON value but not an object, such as `[1]` or
///   `[true]`, is an error rather than a level. `[main]` is not JSON and reads
///   as the level `main`.
/// - With an unclosed `{` and a colon in the message (`cfg {name: x {a: 1}`),
///   the first brace that reads to the end of the line wins, so the block is
///   `name` with the value `x {a: 1`.
/// - A quote opens a string whenever a partner exists later on the line, even
///   in another pair: `{a: 'tis, b: dogs'}` is one value, `tis, b: dogs`.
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

        match crate::text_meta::split_trailing_meta(rest) {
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

    #[test]
    fn log_info_drops_the_raw_identifier_prefix() {
        let entry = log_info!(r#try, "m", r#type = "x", plain = 1);
        assert_eq!(entry.level, "try");
        assert_eq!(entry.meta.keys().collect::<Vec<_>>(), ["type", "plain"]);
    }

    #[test]
    fn log_info_accepts_a_trailing_comma() {
        let entry = log_info!(info, "m", a = 1, b = 2,);
        assert_eq!(entry.meta.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert!(log_info!(info, "m",).meta.is_empty());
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
        // serde_json sorts the keys unless the build enables its preserve_order
        // feature, so compare parsed values.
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

    fn meta_of(input: &str) -> (String, Vec<(String, Value)>) {
        let log: LogInfo = input.parse().unwrap();
        let meta = log
            .meta
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        (log.message, meta)
    }

    fn pairs(items: &[(&str, Value)]) -> Vec<(String, Value)> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn balanced_braces_inside_a_bare_value_belong_to_the_value() {
        let cases: Vec<(&str, Vec<(String, Value)>)> = vec![
            (
                "[I] m {path: /users/{id}, n: 1}",
                pairs(&[("path", json!("/users/{id}")), ("n", json!(1))]),
            ),
            (
                "[I] m {path: /users/{id}}",
                pairs(&[("path", json!("/users/{id}"))]),
            ),
            ("[I] m {tpl: {name}}", pairs(&[("tpl", json!("{name}"))])),
            (
                "[I] m {dir: ${HOME}, n: 1}",
                pairs(&[("dir", json!("${HOME}")), ("n", json!(1))]),
            ),
            (
                "[I] m {re: a{2}b, n: 1}",
                pairs(&[("re", json!("a{2}b")), ("n", json!(1))]),
            ),
            (
                "[I] m {err: Foo { code: 5 }, n: 1}",
                pairs(&[("err", json!("Foo { code: 5 }")), ("n", json!(1))]),
            ),
        ];
        let failures: Vec<String> = cases
            .into_iter()
            .filter(|(input, expected)| meta_of(input) != ("m".into(), expected.clone()))
            .map(|(input, _)| input.to_string())
            .collect();
        assert!(failures.is_empty(), "misread: {failures:#?}");
    }

    #[test]
    fn balanced_brackets_inside_a_bare_array_item_belong_to_the_item() {
        let cases: Vec<(&str, Vec<(String, Value)>)> = vec![
            ("[I] m {x: [a[1], 2]}", pairs(&[("x", json!(["a[1]", 2]))])),
            ("[I] m {x: [a[1], 2]", pairs(&[("x", json!(["a[1]", 2]))])),
            (
                "[I] m {x: [f(a[i][j]), {n: 1}, 3], y: 4}",
                pairs(&[("x", json!(["f(a[i][j])", {"n": 1}, 3])), ("y", json!(4))]),
            ),
            (
                "[I] m {x: [a [1, 2] b, 3]}",
                pairs(&[("x", json!(["a [1, 2] b", 3]))]),
            ),
            (
                "[I] m {x: [[1, 2] z, 3], y: 4}",
                pairs(&[("x", json!(["[1, 2] z", 3])), ("y", json!(4))]),
            ),
        ];
        let failures: Vec<String> = cases
            .into_iter()
            .filter(|(input, expected)| meta_of(input) != ("m".into(), expected.clone()))
            .map(|(input, _)| format!("{input} -> {:?}", meta_of(input)))
            .collect();
        assert!(failures.is_empty(), "misread: {failures:#?}");
    }

    #[test]
    fn a_bracket_in_a_bare_value_under_a_key_does_not_hide_the_comma() {
        assert_eq!(
            meta_of("[I] m {x: x[, y: z], w: 2}"),
            (
                "m".into(),
                pairs(&[("x", json!("x[")), ("y", json!("z]")), ("w", json!(2))])
            )
        );
    }

    #[test]
    fn a_brace_in_the_message_before_a_key_is_not_a_key() {
        assert_eq!(
            meta_of("[I] unexpected token '{' {line: 3}"),
            ("unexpected token '{'".into(), pairs(&[("line", json!(3))]))
        );
    }

    #[test]
    fn an_empty_nested_block_is_an_empty_object_and_a_nameless_one_is_text() {
        assert_eq!(
            meta_of("[I] m {a: {}}"),
            ("m".into(), pairs(&[("a", json!({}))]))
        );
        assert_eq!(
            meta_of("[I] m {a: {x}, b: 1}"),
            ("m".into(), pairs(&[("a", json!("{x}")), ("b", json!(1))]))
        );
    }

    #[test]
    fn unicode_whitespace_is_whitespace_where_the_block_skips_it() {
        for ws in ['\u{a0}', '\u{2003}', '\u{3000}'] {
            let input = format!("[I] m {{a:{ws}{{}}, b:{ws}'x', c:{ws}{{d:{ws}1}}}}");
            assert_eq!(
                meta_of(&input),
                (
                    "m".into(),
                    pairs(&[("a", json!({})), ("b", json!("x")), ("c", json!({"d": 1}))])
                ),
                "U+{:04X}",
                ws as u32
            );
        }
    }

    #[test]
    fn a_template_in_a_quoted_value_does_not_start_a_block() {
        let expected = pairs(&[("tpl", json!("hi {name: x")), ("id", json!(3))]);
        assert_eq!(
            meta_of(r#"[I] m {tpl: "hi {name: x", id: 3}"#),
            ("m".into(), expected.clone())
        );
        assert_eq!(
            meta_of(r#"[I] m {"tpl": "hi {name: x", "id": 3}"#),
            ("m".into(), expected)
        );
    }

    #[test]
    fn escapes_and_braces_inside_quoted_values() {
        assert_eq!(
            meta_of(r#"[I] m {a: "{", b: "c:\\"}"#),
            (
                "m".into(),
                pairs(&[("a", json!("{")), ("b", json!("c:\\"))])
            )
        );
        assert_eq!(
            meta_of("[I] 'tis {k: '{'}"),
            ("'tis".into(), pairs(&[("k", json!("{"))]))
        );
    }

    #[test]
    fn a_damaged_pair_does_not_discard_the_block() {
        let a1 = pairs(&[("a", json!(1))]);
        let ab = |a: Value, b: Value| pairs(&[("a", a), ("b", b)]);
        let cases: Vec<(&str, Vec<(String, Value)>)> = vec![
            ("[I] m {a: 1, b: {c: 2}", ab(json!(1), json!({"c": 2}))),
            ("[I] m {a: 1,}", a1.clone()),
            ("[I] m {a: 1, b: }", ab(json!(1), json!(""))),
            ("[I] m {a: 1, flag}", a1.clone()),
            ("[I] m {a: [1, 5), b: 2}", ab(json!("[1"), json!(2))),
            ("[I] m {a: x], b: 2}", ab(json!("x]"), json!(2))),
            ("[I] m {a: x{, b: 2}", ab(json!("x{"), json!(2))),
            ("[I] m {a: 1, b: 2}}", ab(json!(1), json!(2))),
            (r#"[I] m {a: "open, b: ""}"#, ab(json!("\"open"), json!(""))),
            (
                "[I] m {user: Smith, John, id: 3}",
                pairs(&[("user", json!("Smith")), ("id", json!(3))]),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(meta_of(input), ("m".into(), expected), "{input}");
        }
    }

    #[test]
    fn sentence_punctuation_after_the_block_is_discarded() {
        assert_eq!(
            meta_of("[I] m {a: 1}."),
            ("m".into(), pairs(&[("a", json!(1))]))
        );
        assert_eq!(
            meta_of("[I] m {a: 1};"),
            ("m".into(), pairs(&[("a", json!(1))]))
        );
    }

    #[test]
    fn text_after_the_block_means_it_was_not_the_block() {
        let (message, meta) = meta_of("[I] m {a: 1} and more");
        assert_eq!(message, "m {a: 1} and more");
        assert!(meta.is_empty());
    }

    #[test]
    fn a_block_without_a_single_pair_stays_in_the_message() {
        assert_eq!(meta_of("[I] fn {x}"), ("fn {x}".into(), vec![]));
        assert_eq!(meta_of("[I] hello {world"), ("hello {world".into(), vec![]));
        assert_eq!(meta_of("[I] m {}"), ("m".into(), vec![]));
    }

    #[test]
    fn single_quoted_values_are_unquoted() {
        assert_eq!(
            meta_of(r#"[I] m {a: 'x, y', b: "p\"q"}"#),
            (
                "m".into(),
                pairs(&[("a", json!("x, y")), ("b", json!("p\"q"))])
            )
        );
    }

    #[test]
    fn json_blocks_keep_their_key_order() {
        let (_, meta) = meta_of(r#"[I] m {"b": 1, "a": 2}"#);
        assert_eq!(meta, pairs(&[("b", json!(1)), ("a", json!(2))]));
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
        crate::text_meta::within(30, "unclosed quotes", move || {
            input.parse::<LogInfo>().unwrap()
        });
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
        let log =
            crate::text_meta::within(30, "open braces", move || input.parse::<LogInfo>().unwrap());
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
