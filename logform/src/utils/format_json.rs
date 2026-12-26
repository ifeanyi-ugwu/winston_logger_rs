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

/// Characters that move or reorder text, or print as nothing, without being
/// control characters: line and paragraph separators, bidirectional controls,
/// zero-width and joiner characters, invisible operators, filler characters
/// and the tag block. Variation selectors are left alone because emoji need
/// them.
fn is_layout_control(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}'..='\u{1160}'
        | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}'
        | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

fn push_escaped(out: &mut String, s: &str, quoted: bool, sgr: bool) {
    let mut chars = s.char_indices();
    let mut open = false;
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' if quoted => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x1b' => match sgr.then(|| colour_sgr_len(&s[i..])).flatten() {
                Some(len) => {
                    open = s[i + 2..i + len - 1].rsplit(';').next() != Some("0");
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
    if open {
        out.push_str("\x1b[0m");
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
    fn a_colour_left_open_is_reset_at_the_end_of_the_value() {
        let open = json!({"message": "\x1b[31mred"});
        assert_eq!(
            format_json(&open, false, &["message"]),
            "{\n  message: '\x1b[31mred\x1b[0m'\n}"
        );
        let closed = json!({"message": "\x1b[31mred\x1b[0m"});
        assert_eq!(
            format_json(&closed, false, &["message"]),
            "{\n  message: '\x1b[31mred\x1b[0m'\n}"
        );
    }

    #[test]
    fn non_canonical_colour_codes_are_escaped() {
        let out = format_json(&json!({"message": "\x1b[031mx"}), false, &["message"]);
        assert!(out.contains("\\x1b[031mx"), "{out:?}");
    }

    #[test]
    fn invisible_characters_are_escaped_in_values_and_keys() {
        for c in [
            '\u{ad}',
            '\u{200c}',
            '\u{200d}',
            '\u{2060}',
            '\u{2064}',
            '\u{3164}',
            '\u{e0041}',
        ] {
            let escaped = format!("\\u{{{:04x}}}", c as u32);
            let value = format_json(&json!(format!("a{c}b")), false, &[]);
            assert_eq!(value, format!("'a{escaped}b'"));
            let keyed = format_json(&json!({ format!("a{c}b"): 1 }), false, &[]);
            assert!(keyed.contains(&format!("'a{escaped}b'")), "{keyed:?}");
        }
        assert_eq!(format_json(&json!("\u{fe0f}"), false, &[]), "'\u{fe0f}'");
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
