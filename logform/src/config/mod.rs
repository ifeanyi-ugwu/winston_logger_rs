use std::collections::HashMap;

pub mod cli;
pub mod rust;
pub mod syslog;

/// Every level name the built-in `cli` and `rust` sets define, so formats that
/// default to "the usual levels" cover both vocabularies.
pub(crate) fn common_levels() -> HashMap<String, usize> {
    let mut levels = cli::levels();
    levels.extend(rust::levels());
    levels
}

/// Colours for [`common_levels`]; where both sets name a level, `rust` wins.
pub(crate) fn common_colors() -> HashMap<String, String> {
    let mut colors = cli::colors();
    colors.extend(rust::colors());
    colors
}
