use super::Format;
use crate::utils::ansi::strip;
use crate::LogInfo;

/// The colour-stripping transform, created by [`uncolorize`](crate::uncolorize()).
#[derive(Clone)]
pub struct Uncolorize {
    level: bool,
    message: bool,
}

impl Default for Uncolorize {
    fn default() -> Self {
        Self::new()
    }
}

impl Uncolorize {
    /// Same as [`uncolorize`](crate::uncolorize()).
    pub fn new() -> Self {
        Self {
            level: true,
            message: true,
        }
    }

    /// `false` leaves colour on the level. It is stripped by default.
    pub fn with_level(mut self, strip_level: bool) -> Self {
        self.level = strip_level;
        self
    }

    /// `false` leaves colour on the message. It is stripped by default.
    pub fn with_message(mut self, strip_message: bool) -> Self {
        self.message = strip_message;
        self
    }
}

impl Format<LogInfo> for Uncolorize {
    type Out = LogInfo;

    fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
        if self.level {
            info.level = strip(&info.level).into_owned();
        }
        if self.message {
            info.message = strip(&info.message).into_owned();
        }
        Some(info)
    }
}

/// Strips ANSI colour from the level and the message.
///
/// Both are stripped by default, and the methods of [`Uncolorize`] leave one
/// alone. Metadata is not touched.
///
/// Only `ESC [`, digits and semicolons, `m` sequences are removed. Cursor
/// movement, line erase and colon-separated parameters stay, so this does not
/// sanitize untrusted text. It edits the entry, so it cannot remove colour that
/// [`cli`](crate::cli()) or a colourizing [`pretty_print`](crate::pretty_print())
/// adds while rendering.
pub fn uncolorize() -> Uncolorize {
    Uncolorize::new()
}

#[cfg(test)]
mod tests {
    use super::super::colorize::colorize;
    use super::*;
    use serde_json::json;

    #[test]
    fn test_uncolorize_formatter() {
        let colors = vec![
            ("info".to_string(), json!(["blue"])),
            ("error".to_string(), json!(["red", "bold"])),
        ]
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
        let colorizer = colorize().with_colors(colors).with_all(true);

        let info = LogInfo::new("info", "This is an info message").with_meta("key", "value");
        let colorized_info = colorizer.transform(info).unwrap();

        let uncolorizer = uncolorize();
        let uncolorized_info = uncolorizer.transform(colorized_info.clone()).unwrap();

        assert_eq!(uncolorized_info.level, "info");
        assert_eq!(uncolorized_info.message, "This is an info message");
    }
}
