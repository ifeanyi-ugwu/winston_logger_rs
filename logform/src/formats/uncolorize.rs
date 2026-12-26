use super::Format;
use crate::utils::ansi::strip;
use crate::LogInfo;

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
    pub fn new() -> Self {
        Self {
            level: true,
            message: true,
        }
    }

    pub fn with_level(mut self, strip_level: bool) -> Self {
        self.level = strip_level;
        self
    }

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
