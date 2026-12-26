use crate::utils::ansi::{colour_sgr_len, paint};
use serde_json::Value;

/// Quote a string the way `util.inspect` does: single quotes, with the quote,
/// the backslash, control characters and Unicode line and bidi controls
/// escaped so a value cannot start a new line or reorder the text around it.
/// ESC is escaped too, except that `sgr` lets the colour sequences `colorize`
/// writes through for the fields it writes.
fn quote(s: &str, sgr: bool) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    push_escaped(&mut out, s, true, sgr);
    out.push('\'');
    out
}

/// Characters that move or reorder text without being control characters:
/// the line and paragraph separators and the bidirectional controls.
fn is_layout_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn push_escaped(out: &mut String, s: &str, quoted: bool, sgr: bool) {
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' if quoted => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x1b' => match sgr.then(|| colour_sgr_len(&s[i..])).flatten() {
                Some(len) => {
                    out.push_str(&s[i..i + len]);
                    chars.nth(len - 2);
                }
                None => out.push_str("\\x1b"),
            },
            c if is_layout_control(c) => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
}

/// A key prints bare when it is a plain identifier-like word, and quoted
/// otherwise, so a key such as `a: 1,  b` cannot read as two fields.
fn key(k: &str) -> String {
    let bare = !k.is_empty()
        && !k.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || is_layout_control(c)
                || matches!(c, ':' | ',' | '\'' | '"' | '\\' | '{' | '}' | '[' | ']')
        });
    if bare {
        k.to_string()
    } else {
        quote(k, false)
    }
}

fn render(value: &Value, indent: usize, colorize: bool, sgr: bool, sgr_keys: &[&str]) -> String {
    let indent_str = " ".repeat(indent);
    let leaf = |text: String, color: &str| {
        if colorize {
            paint(color, &text)
        } else {
            text
        }
    };
    match value {
        Value::String(s) => {
            let quoted = quote(s, sgr);
            if colorize {
                format!("'{}'", paint("green", &quoted[1..quoted.len() - 1]))
            } else {
                quoted
            }
        }
        Value::Number(n) => leaf(n.to_string(), "blue"),
        Value::Bool(b) => leaf(b.to_string(), "yellow"),
        Value::Null => leaf("null".to_string(), "red"),
        Value::Object(map) => {
            if map.is_empty() {
                "{}".to_string()
            } else {
                let mut result = String::from("{\n");
                for (k, v) in map {
                    let child_sgr = sgr_keys.contains(&k.as_str());
                    let formatted_value = render(v, indent + 2, colorize, child_sgr, &[]);
                    result.push_str(&format!(
                        "{}  {}: {},\n",
                        indent_str,
                        key(k),
                        formatted_value.trim()
                    ));
                }
                result.pop();
                result.pop();
                result.push_str(&format!("\n{}}}", indent_str));
                result
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else {
                let mut result = String::from("[\n");
                for v in arr {
                    result.push_str(&format!(
                        "{}  {},\n",
                        indent_str,
                        render(v, indent + 2, colorize, false, &[]).trim()
                    ));
                }
                result.pop();
                result.pop();
                result.push_str(&format!("\n{}]", indent_str));
                result
            }
        }
    }
}

/// Render `json` in the `util.inspect` style. Colour sequences pass through
/// only in the string values of the top-level keys named in `sgr_keys`.
pub fn format_json(json: &Value, colorize: bool, sgr_keys: &[&str]) -> String {
    render(json, 0, colorize, false, sgr_keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strings_cannot_forge_lines_or_close_the_quote() {
        let out = format_json(&json!({"k\nx": "a'b\nINFO forged\r\\"}), false, &[]);
        assert_eq!(out, "{\n  'k\\nx': 'a\\'b\\nINFO forged\\r\\\\'\n}");
        assert_eq!(out.lines().count(), 3);
    }

    #[test]
    fn cursor_and_erase_sequences_are_escaped() {
        assert_eq!(format_json(&json!("\x1bE"), false, &[]), "'\\x1bE'");
        assert_eq!(
            format_json(&json!("\x1b[1A\x1b[2K"), false, &[]),
            "'\\x1b[1A\\x1b[2K'"
        );
    }

    #[test]
    fn colour_sequences_survive_only_in_the_listed_top_level_keys() {
        let value = json!({"message": "\x1b[31mred\x1b[0m", "other": "\x1b[31mred", "nested": {"message": "\x1b[1m"}});
        let out = format_json(&value, false, &["message"]);
        assert!(out.contains("message: '\x1b[31mred\x1b[0m'"), "{out:?}");
        assert!(out.contains("other: '\\x1b[31mred'"), "{out:?}");
        assert!(out.contains("message: '\\x1b[1m'"), "{out:?}");
    }

    #[test]
    fn other_control_characters_are_hex_escaped() {
        assert_eq!(format_json(&json!("\u{7}"), false, &[]), "'\\x07'");
    }

    #[test]
    fn colour_wraps_the_escaped_text_inside_the_quotes() {
        assert_eq!(
            format_json(&json!("a\nb"), true, &[]),
            "'\x1b[32ma\\nb\x1b[0m'"
        );
    }
}
