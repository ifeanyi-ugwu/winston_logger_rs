//! Ready-made level tables and colour tables, keyed by level name.
//!
//! In each level table a lower number is more severe. Each call builds a new
//! `HashMap`, so iteration order is arbitrary.
//!
//! [`colorize`](crate::colorize), [`pad_levels`](crate::pad_levels) and
//! [`cli`](crate::cli) default to the names of the [`mod@cli`] and
//! [`rust`] sets combined. [`syslog`] is not part of those defaults.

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
