use crate::{
    logger_options::LoggerOptions,
    logger_transport::IntoLoggerTransport,
    pipeline::{self, SpawnFn},
    Logger,
};
use logform::IntoFormatPipeline;
use std::collections::HashMap;

/// Builds a [`Logger`]. Get one from [`Logger::builder`].
#[must_use = "no logger is made until `build` is called"]
pub struct LoggerBuilder {
    options: LoggerOptions,
    spawn_fn: Option<SpawnFn>,
}

impl Default for LoggerBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl LoggerBuilder {
    /// Every setting unset; `build` fills in the defaults of [`Logger::new`].
    pub fn new() -> Self {
        LoggerBuilder {
            options: LoggerOptions::default(),
            spawn_fn: None,
        }
    }

    /// Where workers run, by default one OS thread per queued transport. See
    /// [`Logger::new_with_spawner`].
    pub fn spawner(mut self, spawn_fn: SpawnFn) -> Self {
        self.spawn_fn = Some(spawn_fn);
        self
    }

    /// The least severe level logged, `info` by default. A transport with its own
    /// level uses that instead. A name the level table lacks is reported on stderr
    /// and counts as unset.
    pub fn level<T: Into<String>>(mut self, level: T) -> Self {
        self.options = self.options.level(level);
        self
    }

    /// The logger's format, JSON without a timestamp by default. End a chain with
    /// `finalize`, not `chain`, so that its transforms run once per entry.
    pub fn format<F>(mut self, format: F) -> Self
    where
        F: IntoFormatPipeline,
    {
        self.options = self.options.format(format);
        self
    }

    /// Adds one transport after those already given: a bare transport, or a
    /// [`LoggerTransport`](crate::LoggerTransport) with settings of its own.
    pub fn transport(mut self, transport: impl IntoLoggerTransport) -> Self {
        self.options = self.options.transport(transport);
        self
    }

    /// Appends a transport that [`Logger::query`] can read.
    pub fn queryable_transport<T>(mut self, transport: T) -> Self
    where
        T: winston_transport::Transport + winston_transport::Queryable,
    {
        self.options = self.options.queryable_transport(transport);
        self
    }

    /// Replaces every transport added so far.
    pub fn transports<I>(mut self, transports: I) -> Self
    where
        I: IntoIterator,
        I::Item: IntoLoggerTransport,
    {
        self.options = self.options.transports(transports);
        self
    }

    /// Replaces the standard level table. A lower number is more severe.
    pub fn levels(mut self, levels: HashMap<String, u8>) -> Self {
        self.options = self.options.levels(levels);
        self
    }

    /// Makes the logger and starts its workers. A
    /// [`LoggerTransport`](crate::LoggerTransport) that is already attached is
    /// skipped and reported on stderr.
    pub fn build(self) -> Logger {
        let spawn_fn = self.spawn_fn.unwrap_or_else(pipeline::default_spawner);
        Logger::new_with_spawner(Some(self.options), spawn_fn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_builder_default_construction() {
        let builder = LoggerBuilder::new();
        let logger = builder.build();

        assert!(logger.is_level_enabled("info"));
        assert!(!logger.is_level_enabled("debug"));
    }

    #[test]
    fn test_builder_with_level() {
        let logger = LoggerBuilder::new().level("debug").build();

        let state = logger.core.routing();
        assert_eq!(state.global_level.as_deref(), Some("debug"));
    }

    #[test]
    fn test_builder_with_custom_levels() {
        let mut custom_levels = HashMap::new();
        custom_levels.insert("critical".to_string(), 0);
        custom_levels.insert("normal".to_string(), 5);

        let logger = LoggerBuilder::new().levels(custom_levels.clone()).build();

        let state = logger.core.routing();
        let levels = &state.levels;
        assert_eq!(levels.get_severity("critical"), Some(0));
        assert_eq!(levels.get_severity("normal"), Some(5));
    }

    #[test]
    fn test_builder_chaining() {
        let logger = LoggerBuilder::new().level("warn").build();

        let state = logger.core.routing();
        assert_eq!(state.global_level.as_deref(), Some("warn"));
    }
}
