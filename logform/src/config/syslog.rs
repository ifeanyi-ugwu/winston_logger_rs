//! The eight syslog severities.
//!
//! The names include `error` and `warning`, not `err` or `warn`. The format
//! defaults do not include this set, so a default
//! [`colorize`](crate::colorize) leaves `emerg`, `alert`, `crit`, `warning` and
//! `notice` uncoloured. Pass [`colors`] to its `with_colors` method.

use std::collections::HashMap;

/// Severity ranks from `emerg` (0, most severe) to `debug` (7): `emerg`,
/// `alert`, `crit`, `error`, `warning`, `notice`, `info`, `debug`.
///
/// To pad messages for these names, pass the keys to the `with_levels` method of
/// [`pad_levels`](crate::pad_levels):
/// `pad_levels().with_levels(syslog::levels().into_keys())`.
pub fn levels() -> HashMap<String, usize> {
    HashMap::from([
        ("emerg".to_string(), 0),
        ("alert".to_string(), 1),
        ("crit".to_string(), 2),
        ("error".to_string(), 3),
        ("warning".to_string(), 4),
        ("notice".to_string(), 5),
        ("info".to_string(), 6),
        ("debug".to_string(), 7),
    ])
}

/// A colour name for each level of [`levels`]: `emerg`, `crit`, `error` and
/// `warning` red, `alert` and `notice` yellow, `info` green, `debug` blue.
///
/// The `with_colors` method of [`colorize`](crate::colorize) and
/// [`cli`](crate::cli) takes `serde_json::Value` colours, so convert each one:
///
/// ```
/// use logform::{colorize, config::syslog, Format, LogInfo};
///
/// let format = colorize().with_colors(
///     syslog::colors()
///         .into_iter()
///         .map(|(level, color)| (level, color.into())),
/// );
///
/// let info = format.transform(LogInfo::new("notice", "x")).unwrap();
/// assert_eq!(info.level, "\x1b[33mnotice\x1b[0m");
/// ```
pub fn colors() -> HashMap<String, String> {
    HashMap::from([
        ("emerg".to_string(), "red".to_string()),
        ("alert".to_string(), "yellow".to_string()),
        ("crit".to_string(), "red".to_string()),
        ("error".to_string(), "red".to_string()),
        ("warning".to_string(), "red".to_string()),
        ("notice".to_string(), "yellow".to_string()),
        ("info".to_string(), "green".to_string()),
        ("debug".to_string(), "blue".to_string()),
    ])
}
