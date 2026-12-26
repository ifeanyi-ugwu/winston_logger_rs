//! Ready-made level tables and colour tables, keyed by level name.
//!
//! In each level table a lower number is more severe. A level table can be
//! passed as it is to the `levels` option of a `winston` logger. Each call
//! builds a new `HashMap`, so iteration order is arbitrary.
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
pub(crate) fn common_levels() -> HashMap<String, u8> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn level_tables_have_the_type_a_logger_takes() {
        let tables: [HashMap<String, u8>; 3] = [cli::levels(), rust::levels(), syslog::levels()];
        assert_eq!(tables[2]["emerg"], 0);
        assert_eq!(tables[0]["silly"], 9);
    }
}
