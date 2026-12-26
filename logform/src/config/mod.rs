use std::collections::HashMap;

pub mod cli;
pub mod rust;
pub mod syslog;

/// Colours for [`common_levels`]; where both sets name a level, `rust` wins.
pub(crate) fn common_colors() -> HashMap<String, String> {
    let mut colors = cli::colors();
    colors.extend(rust::colors());
    colors
}
