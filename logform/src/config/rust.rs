//! The five level names of the Rust `log` and `tracing` crates, in lowercase.

use std::collections::HashMap;

/// Severity ranks: `error` 0 (most severe), `warn` 1, `info` 2, `debug` 3,
/// `trace` 4.
pub fn levels() -> HashMap<String, usize> {
    HashMap::from([
        ("error".to_string(), 0),
        ("warn".to_string(), 1),
        ("info".to_string(), 2),
        ("debug".to_string(), 3),
        ("trace".to_string(), 4),
    ])
}

/// A colour name for each level of [`levels`]: `error` red, `warn` yellow,
/// `info` green, `debug` blue, `trace` magenta.
pub fn colors() -> HashMap<String, String> {
    HashMap::from([
        ("error".to_string(), "red".to_string()),
        ("warn".to_string(), "yellow".to_string()),
        ("info".to_string(), "green".to_string()),
        ("debug".to_string(), "blue".to_string()),
        ("trace".to_string(), "magenta".to_string()),
    ])
}
