use crate::utils::ansi;
use crate::LogInfo;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use super::Format;

/// The message-padding transform, created by [`pad_levels`](crate::pad_levels()).
#[derive(Clone)]
pub struct Padder {
    levels: HashSet<String>,
    filler: String,
    paddings: HashMap<String, String>,
}

impl Default for Padder {
    fn default() -> Self {
        Self::new()
    }
}

impl Padder {
    /// Same as [`pad_levels`](crate::pad_levels()).
    pub fn new() -> Self {
        let levels: HashSet<String> = crate::config::common_levels().into_keys().collect();
        let filler = " ".to_string();
        let paddings = Self::padding_for_levels(&levels, &filler);

        Padder {
            levels,
            filler,
            paddings,
        }
    }

    /// Replaces the set of known levels. The longest one sets the column.
    pub fn with_levels(mut self, levels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.levels = levels.into_iter().map(Into::into).collect();
        self.paddings = Self::padding_for_levels(&self.levels, &self.filler);
        self
    }

    /// Replaces the default single space. A longer filler is repeated and cut to the
    /// width, and an empty one pads nothing.
    pub fn with_filler(mut self, filler: impl Into<String>) -> Self {
        self.filler = filler.into();
        self.paddings = Self::padding_for_levels(&self.levels, &self.filler);
        self
    }

    fn get_longest_level(levels: &HashSet<String>) -> usize {
        levels
            .iter()
            .map(|level| level.chars().count())
            .max()
            .unwrap_or(0)
    }

    fn padding_for_levels(levels: &HashSet<String>, filler: &str) -> HashMap<String, String> {
        let max_length = Self::get_longest_level(levels);
        levels
            .iter()
            .map(|level| {
                let padding = Self::padding_for_level(level, filler, max_length);
                (level.clone(), padding)
            })
            .collect()
    }

    fn padding_for_level(level: &str, filler: &str, max_length: usize) -> String {
        // A level outside the set can be longer than every level in it.
        let target_len = (max_length + 1)
            .saturating_sub(level.chars().count())
            .max(1);
        filler.repeat(target_len).chars().take(target_len).collect()
    }
}

impl Format<LogInfo> for Padder {
    type Out = LogInfo;

    fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
        let level = ansi::strip(&info.level);
        let padding = match self.paddings.get(level.as_ref()) {
            Some(padding) => Cow::Borrowed(padding.as_str()),
            None => {
                let longest = Self::get_longest_level(&self.levels);
                Cow::Owned(Self::padding_for_level(&level, &self.filler, longest))
            }
        };
        info.message = format!("{}{}", padding, info.message);
        Some(info)
    }
}

/// Pads the start of the message, so that messages line up after levels of
/// different length. The level itself is not changed.
///
/// The column is set by the longest known level: that level gets one filler
/// character and shorter ones get more. By default the known levels are those of
/// the [`cli`](crate::config::cli) and [`rust`](crate::config::rust) sets. The
/// methods of [`Padder`] replace the levels and the filler.
///
/// A level outside the set is padded to the same column, with at least one filler
/// character. Colour on the level is ignored when measuring it.
///
/// Width is counted in characters, so a wide (CJK) or combining character can
/// still shift the column.
pub fn pad_levels() -> Padder {
    Padder::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LogInfo;
    use std::collections::HashMap;

    #[test]
    fn padding_finds_a_level_that_colorize_already_coloured() {
        let padder = Padder::new().with_levels(["info", "error"]);
        let info = crate::colorize()
            .transform(LogInfo::new("error", "m"))
            .unwrap();
        assert_eq!(padder.transform(info).unwrap().message, " m");
        let info = crate::colorize()
            .transform(LogInfo::new("info", "m"))
            .unwrap();
        assert_eq!(padder.transform(info).unwrap().message, "  m");
    }

    #[test]
    fn default_levels_cover_trace_and_the_cli_set() {
        let padder = Padder::new();
        for level in ["trace", "verbose", "silly", "info"] {
            let out = padder.transform(LogInfo::new(level, "m")).unwrap();
            assert_eq!(out.message.len(), 1 + 7 - level.len() + 1, "{level}");
        }
    }

    #[test]
    fn a_level_outside_the_set_is_padded_to_the_same_column() {
        let padder = Padder::new()
            .with_levels(["info", "error"])
            .with_filler("-");
        for (level, expected) in [("abc", "---m"), ("critical", "-m"), ("error", "-m")] {
            let out = padder.transform(LogInfo::new(level, "m")).unwrap();
            assert_eq!(out.message, expected, "{level}");
        }
    }

    #[test]
    fn test_padder_with_padding() {
        let levels = ["info".to_string(), "error".to_string()];
        let padder = Padder::new().with_levels(levels.iter());

        let log_info = LogInfo::new("error", "Test message");
        let transformed = padder.transform(log_info).unwrap();

        assert_eq!(transformed.message, " Test message");
    }

    #[test]
    fn test_padder_with_custom_filler() {
        let levels = [
            "info".to_string(),
            "debug".to_string(),
            "critical".to_string(),
        ];
        let padder = Padder::new()
            .with_levels(levels.iter())
            .with_filler("#".to_string());

        let log_info = LogInfo::new("debug", "Test message");
        let transformed = padder.transform(log_info).unwrap();

        let log_info = LogInfo::new("info", "Test message");
        let transformed_2 = padder.transform(log_info).unwrap();

        assert_eq!(transformed.message, "####Test message");
        assert_eq!(transformed_2.message, "#####Test message");
    }

    #[test]
    fn test_padlevels_function() {
        let levels = HashMap::from([
            ("info".to_string(), "info".to_string()),
            ("error".to_string(), "error".to_string()),
            ("critical".to_string(), "critical".to_string()),
        ]);
        let padder = Padder::new()
            .with_levels(levels.keys())
            .with_filler("-".to_string());

        let info = LogInfo::new("info", "Custom filler message");
        let result_info = padder.transform(info).unwrap();

        let error = LogInfo::new("error", "Error message");
        let result_error = padder.transform(error).unwrap();

        let critical = LogInfo::new("critical", "Critical issue");
        let result_critical = padder.transform(critical).unwrap();

        assert_eq!(result_info.message, "-----Custom filler message");
        assert_eq!(result_error.message, "----Error message");
        assert_eq!(result_critical.message, "-Critical issue");
    }

    fn assert_padded(levels: &[&str], expected: &[(&str, &str)]) {
        let padder = Padder::new()
            .with_levels(levels.iter().copied())
            .with_filler("-");
        for (level, message) in expected {
            let out = padder.transform(LogInfo::new(*level, "m")).unwrap();
            assert_eq!(out.message, *message, "{level}");
        }
    }

    #[test]
    fn width_is_counted_in_characters() {
        assert_padded(
            &["été", "info", "error"],
            &[
                ("été", "---m"),
                ("info", "--m"),
                ("error", "-m"),
                ("dé", "----m"),
            ],
        );
        assert_padded(&["ééé", "info"], &[("info", "-m"), ("ééé", "--m")]);
    }
}
