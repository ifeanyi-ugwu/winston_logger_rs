use super::{colorize::Colorizer, pad_levels::Padder, Format};
use crate::{config, Finalizer, LogInfo};
use std::collections::HashSet;

#[derive(Clone)]
pub struct CliFormat {
    colorizer: Colorizer,
    padder: Padder,
}

impl Default for CliFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl CliFormat {
    pub fn new() -> Self {
        let levels: HashSet<String> = config::common_levels().into_keys().collect();
        let padder = Padder::new().with_levels(levels);
        let colorizer = Colorizer::new();

        CliFormat { colorizer, padder }
    }

    pub fn with_levels(mut self, levels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.padder = self.padder.with_levels(levels);
        self
    }

    pub fn with_filler(mut self, filler: impl Into<String>) -> Self {
        self.padder = self.padder.with_filler(filler);
        self
    }

    pub fn with_all(mut self, all: bool) -> Self {
        self.colorizer = self.colorizer.with_all(all);
        self
    }

    pub fn with_level(mut self, level: bool) -> Self {
        self.colorizer = self.colorizer.with_level(level);
        self
    }

    pub fn with_message(mut self, message: bool) -> Self {
        self.colorizer = self.colorizer.with_message(message);
        self
    }

    pub fn with_colors<L, C>(mut self, colors: impl IntoIterator<Item = (L, C)>) -> Self
    where
        L: Into<String>,
        C: Into<serde_json::Value>,
    {
        self.colorizer = self.colorizer.with_colors(colors);
        self
    }

    pub fn with_color(mut self, level: &str, color: impl Into<serde_json::Value>) -> Self {
        self.colorizer = self.colorizer.with_color(level, color);
        self
    }
}

impl Finalizer for CliFormat {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        // Pad and colorize a working copy so the rendered terminal line carries
        // the filler + ANSI codes while the structured `level`/`message` a
        // structured sink reads stay clean.
        let mut work = self.padder.transform(info.clone())?;
        work = self.colorizer.transform(work)?;
        Some(format!("{}:{}", work.level, work.message))
    }
}

/// Renders a padded, coloured `level:message` line for a terminal, such as
/// `info:    ready`. The space after the colon is the padding. Metadata is not
/// printed.
///
/// It combines [`pad_levels`](crate::pad_levels) and
/// [`colorize`](crate::colorize) with their defaults: the level is coloured and
/// the message is not.
///
/// - `with_levels` and `with_filler` affect padding only, so a custom level also
///   needs a colour.
/// - `with_color`, `with_colors`, `with_level`, `with_message` and `with_all`
///   affect colour.
///
/// Colour does not depend on `NO_COLOR` or on whether the output is a terminal.
/// The entry's own level and message stay unmodified, so structured transports
/// receive them without padding or colour.
pub fn cli() -> CliFormat {
    CliFormat::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_cli_format() {
        let levels = HashMap::from([
            ("info".to_string(), "info".to_string()),
            ("error".to_string(), "error".to_string()),
        ]);

        let cli_format = CliFormat::new().with_levels(levels.keys());

        let log_info = LogInfo::new("error", "Test message");
        let transformed = cli_format.finalize(&log_info).unwrap();

        assert_eq!(
            transformed,
            "\x1b[31merror\x1b[0m: Test message".to_string()
        );
    }

    #[test]
    fn a_level_outside_the_padding_set_is_still_separated_from_the_message() {
        let cli_format = CliFormat::new();
        for (level, expected) in [("notice", "notice:  m"), ("critical", "critical: m")] {
            let out = cli_format.finalize(&LogInfo::new(level, "m")).unwrap();
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn test_cli_format_with_options() {
        let levels = HashMap::from([
            ("info".to_string(), "info".to_string()),
            ("error".to_string(), "error".to_string()),
        ]);

        let colors = serde_json::json!({
            "info": "blue",
            "error": ["red", "bold"]
        })
        .as_object()
        .unwrap()
        .clone();

        let cli_format = CliFormat::new()
            .with_levels(levels.keys())
            .with_filler("*")
            .with_all(true)
            .with_colors(colors);

        let log_info = LogInfo::new("error", "Test message");
        let transformed = cli_format.finalize(&log_info).unwrap();
        assert_eq!(
            transformed,
            "\x1b[1;31merror\x1b[0m:\x1b[1;31m*Test message\x1b[0m".to_string()
        );

        let log_info = LogInfo::new("info", "Another test message");
        let transformed = cli_format.finalize(&log_info).unwrap();
        assert_eq!(
            transformed,
            "\x1b[34minfo\x1b[0m:\x1b[34m**Another test message\x1b[0m".to_string()
        );
    }

    #[test]
    fn built_in_colour_tables_are_accepted_as_they_are() {
        let out = cli()
            .with_colors(crate::config::syslog::colors())
            .finalize(&LogInfo::new("alert", "m"))
            .unwrap();
        assert!(out.contains("\x1b[33malert\x1b[0m"), "{out:?}");
    }
}
