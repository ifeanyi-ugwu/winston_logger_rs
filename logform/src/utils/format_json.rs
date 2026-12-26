use crate::utils::ansi::paint;
use serde_json::Value;

pub fn format_json_consistently(value: &Value, indent: usize, colorize: bool) -> String {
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
            if colorize {
                format!("'{}'", paint("green", s))
            } else {
                format!("'{}'", s)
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
                    let formatted_value = format_json_consistently(v, indent + 2, colorize);
                    result.push_str(&format!(
                        "{}  {}: {},\n",
                        indent_str,
                        k,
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
                        format_json_consistently(v, indent + 2, colorize).trim()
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

pub fn format_json(json: &Value, colorize: bool) -> String {
    format_json_consistently(json, 0, colorize)
}
