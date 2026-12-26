use super::Format;
use crate::utils::ansi::{self, Style};
use crate::{config, LogInfo};
use std::collections::HashMap;

/// Colours the level and, optionally, the message by level name.
///
/// Escape sequences are always emitted, whether or not stdout is a terminal and
/// regardless of `NO_COLOR`; wrap the format in a condition of your own, or
/// follow it with [`uncolorize`](crate::uncolorize), to drop them. Nothing
/// process-wide is touched.
///
/// A colour is a whitespace-separated list of names, such as `"bold red"`, or a
/// JSON array of such strings. The level is looked up with any colour already
/// on it removed, so a second `colorize` or a following `pad_levels` still
/// finds the original name.
#[derive(Clone)]
pub struct Colorizer {
    all_colors: HashMap<String, Style>,
    all: bool,
    level: bool,
    message: bool,
}

impl Default for Colorizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Colorizer {
    pub fn new() -> Self {
        let mut colorizer = Self {
            all_colors: HashMap::new(),
            all: false,
            level: true,
            message: false,
        };
        for (level, color) in config::common_colors() {
            colorizer.add(level, color.into());
        }
        colorizer
    }

    pub fn with_all(mut self, all: bool) -> Self {
        self.all = all;
        self
    }

    pub fn with_level(mut self, level: bool) -> Self {
        self.level = level;
        self
    }

    pub fn with_message(mut self, message: bool) -> Self {
        self.message = message;
        self
    }

    pub fn with_colors<L, C>(mut self, colors: impl IntoIterator<Item = (L, C)>) -> Self
    where
        L: Into<String>,
        C: Into<serde_json::Value>,
    {
        for (level, color) in colors {
            self.add(level.into(), color.into());
        }
        self
    }

    pub fn with_color(mut self, level: &str, color: impl Into<serde_json::Value>) -> Self {
        self.add(level.to_string(), color.into());
        self
    }

    fn add(&mut self, level: String, color: serde_json::Value) {
        let (style, rejected) = parse_color(&color);
        for part in &rejected {
            match part {
                Rejected::Name(name) => eprintln!(
                    "[logform::colorize] unknown color '{name}' for level '{level}'. Skipping."
                ),
                Rejected::Value(value) => eprintln!(
                    "[logform::colorize] invalid color for level '{level}': {value}. Skipping."
                ),
            }
        }
        // An empty spec removes the colour; one with nothing usable does not.
        if rejected.is_empty() || style != Style::default() {
            self.all_colors.insert(level, style);
        }
    }

    fn colorize(&self, level: &str, text: &str) -> String {
        match self.all_colors.get(ansi::strip(level).as_ref()) {
            Some(style) => style.paint(text),
            None => text.to_string(),
        }
    }
}

/// A part of a colour that cannot be applied.
#[derive(Debug, PartialEq)]
enum Rejected {
    Name(String),
    Value(String),
}

fn parse_color(color: &serde_json::Value) -> (Style, Vec<Rejected>) {
    let items = match color {
        serde_json::Value::Array(items) => items.as_slice(),
        other => std::slice::from_ref(other),
    };
    let mut names = Vec::new();
    let mut rejected = Vec::new();
    for item in items {
        match item.as_str() {
            Some(name) => names.push(name),
            None => rejected.push(Rejected::Value(item.to_string())),
        }
    }
    let (style, unknown) = Style::parse(&names.join(" "));
    rejected.extend(unknown.into_iter().map(Rejected::Name));
    (style, rejected)
}

impl Format<LogInfo> for Colorizer {
    type Out = LogInfo;

    fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
        let original_level = info.level.clone();
        if self.all || self.level {
            info.level = self.colorize(&original_level, &info.level);
        }
        if self.all || self.message {
            info.message = self.colorize(&original_level, &info.message);
        }
        Some(info)
    }
}

/// Wraps the level, and optionally the message, in the ANSI colour chosen for
/// the level name.
///
/// By default the level is coloured and the message is not, using the colours of
/// the [`cli`](crate::config::cli) and [`rust`](crate::config::rust) sets.
/// Configure it with these methods:
///
/// - `with_level(bool)` and `with_message(bool)` select what is coloured.
/// - `with_all(true)` colours both, whatever the other two say.
/// - `with_color(level, value)` and `with_colors(iter)` add or replace the
///   colours of individual levels and keep the other defaults.
///
/// A colour is a string of whitespace-separated names, such as `"bold red"`, or a
/// JSON array of strings. `with_color` and `with_colors` take anything that
/// converts into a `serde_json::Value`, so plain strings and the
/// [`config`](crate::config) colour tables can be passed as they are. Colour names are case-insensitive, and the
/// [crate root](crate) lists them. An unknown name is reported on stderr when it
/// is set and skipped, and a colour with no usable name leaves the level's colour
/// as it was. An empty string or array removes the level's colour.
///
/// The level lookup is case-sensitive: `ERROR` is not coloured by default. A
/// level with no colour is left unchanged. The message takes the level's colour.
/// Colour already on the level is ignored for the lookup.
///
/// Escape sequences are always emitted, whether or not the output is a terminal
/// and regardless of `NO_COLOR`. The entry's own level and message are
/// rewritten, so a later [`json`](crate::json) writes the escapes into its
/// output. [`cli`](crate::cli) colours its rendered line only.
pub fn colorize() -> Colorizer {
    Colorizer::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_colorizer_format() {
        let colors = json!({"info": "blue", "error": ["red", "bold"]})
            .as_object()
            .unwrap()
            .clone();
        let colorizer = Colorizer::new()
            .with_all(true)
            .with_color("warning", json!(["yellow", "italic"]))
            .with_colors(colors);

        let result = colorizer
            .transform(LogInfo::new("info", "Info message"))
            .unwrap();
        assert_eq!(result.level, "\x1b[34minfo\x1b[0m");
        assert_eq!(result.message, "\x1b[34mInfo message\x1b[0m");

        let result = colorizer.transform(LogInfo::new("error", "E")).unwrap();
        assert_eq!(result.level, "\x1b[1;31merror\x1b[0m");

        let result = colorizer.transform(LogInfo::new("warning", "W")).unwrap();
        assert_eq!(result.level, "\x1b[3;33mwarning\x1b[0m");
    }

    #[test]
    fn building_a_colorizer_leaves_the_hosts_colored_output_alone() {
        use colored::Colorize;
        colored::control::set_override(false);
        let _ = (colorize(), crate::cli(), crate::pretty_print());
        let host = "x".red().to_string();
        colored::control::unset_override();
        assert_eq!(host, "x", "a colorizer switched colour on for the process");
    }

    #[test]
    fn string_form_accepts_several_names_and_grey() {
        let c = Colorizer::new()
            .with_color("a", json!("bold red"))
            .with_color("b", json!("grey"));
        assert_eq!(
            c.transform(LogInfo::new("a", "")).unwrap().level,
            "\x1b[1;31ma\x1b[0m"
        );
        assert_eq!(
            c.transform(LogInfo::new("b", "")).unwrap().level,
            "\x1b[90mb\x1b[0m"
        );
    }

    #[test]
    fn every_built_in_level_has_a_colour() {
        let c = Colorizer::new();
        for level in config::common_levels().keys() {
            let out = c.transform(LogInfo::new(level.as_str(), "")).unwrap();
            assert!(out.level.contains("\x1b["), "{level} is uncoloured");
        }
    }

    #[test]
    fn a_second_colorize_still_finds_the_level() {
        let first = Colorizer::new().with_color("info", json!("green"));
        let second = Colorizer::new()
            .with_color("info", json!("bold"))
            .with_message(true);
        let info = first.transform(LogInfo::new("info", "m")).unwrap();
        let out = second.transform(info).unwrap();
        assert_eq!(out.message, "\x1b[1mm\x1b[0m");
        assert!(out.level.contains("\x1b[1m"));
    }

    #[test]
    fn built_in_colour_tables_are_accepted_as_they_are() {
        let c = colorize()
            .with_colors(crate::config::syslog::colors())
            .with_color("audit", "bold");
        assert_eq!(
            c.transform(LogInfo::new("notice", "")).unwrap().level,
            "\x1b[33mnotice\x1b[0m"
        );
        assert_eq!(
            c.transform(LogInfo::new("audit", "")).unwrap().level,
            "\x1b[1maudit\x1b[0m"
        );
    }

    fn painted_info(colorizer: Colorizer) -> String {
        colorizer.transform(LogInfo::new("info", "")).unwrap().level
    }

    #[test]
    fn a_colour_with_no_usable_name_keeps_the_current_one() {
        for bad in [
            json!("mauve"),
            json!("mauve puce"),
            json!(["mauve"]),
            json!(5),
        ] {
            let level = painted_info(colorize().with_color("info", bad.clone()));
            assert_eq!(level, "\x1b[32minfo\x1b[0m", "{bad}");
        }
        let custom = colorize()
            .with_color("info", "blue")
            .with_color("info", "mauve");
        assert_eq!(painted_info(custom), "\x1b[34minfo\x1b[0m");
        let partly = colorize().with_color("info", "bold mauve");
        assert_eq!(painted_info(partly), "\x1b[1minfo\x1b[0m");
    }

    #[test]
    fn an_empty_colour_removes_the_level_colour() {
        for empty in [json!([]), json!("")] {
            let level = painted_info(colorize().with_color("info", empty.clone()));
            assert_eq!(level, "info", "{empty}");
        }
    }

    #[test]
    fn non_string_items_in_a_colour_array_are_skipped() {
        for (color, expected) in [
            (json!([5]), "\x1b[32minfo\x1b[0m"),
            (json!(["red", 5]), "\x1b[31minfo\x1b[0m"),
        ] {
            let level = painted_info(colorize().with_color("info", color.clone()));
            assert_eq!(level, expected, "{color}");
        }
    }

    #[test]
    fn every_rejected_part_of_a_colour_is_reported() {
        let (style, rejected) = parse_color(&json!(["red", 5, null]));
        assert_eq!(style, Style::parse("red").0);
        assert_eq!(
            rejected,
            [
                Rejected::Value("5".to_string()),
                Rejected::Value("null".to_string())
            ]
        );
    }
}
