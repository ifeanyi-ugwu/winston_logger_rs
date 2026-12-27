use crate::{
    logger::TransportHandle,
    logger_levels::LoggerLevels,
    logger_transport::{IntoLoggerTransport, LoggerTransport},
};
use logform::{FormatPipeline, IntoFormatPipeline};
use std::{collections::HashMap, sync::Arc};

/// Settings for a new logger, or changes to a running one.
///
/// Every setting starts unset. A new logger gives an unset level `info`, an
/// unset format JSON, unset levels the standard table, and no transports.
/// [`Logger::configure`](crate::Logger::configure) leaves whatever is unset as it
/// is.
#[derive(Default)]
pub struct LoggerOptions {
    pub(crate) levels: Option<LoggerLevels>,
    pub(crate) format: Option<Arc<FormatPipeline>>,
    pub(crate) level: Option<String>,
    pub(crate) transports: Option<Vec<(TransportHandle, LoggerTransport)>>,
}

impl LoggerOptions {
    /// Options with every setting unset.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the logging level for the logger.
    ///
    /// A name the level table lacks is reported on stderr and counts as unset:
    /// the logger then uses `info` if the table has it, and the table's least
    /// severe level if not. The name is kept, so it applies again under a table
    /// that has it.
    ///
    /// # Arguments
    ///
    /// * `level` - A string slice that represents the logging level.
    pub fn level<T: Into<String>>(mut self, level: T) -> Self {
        self.level = Some(level.into());
        self
    }

    /// Sets the log format for the logger.
    ///
    /// # Arguments
    ///
    /// * `format` - The log format to be used.
    pub fn format<F>(mut self, format: F) -> Self
    where
        F: IntoFormatPipeline,
    {
        self.format = Some(Arc::new(format.into_format_pipeline()));
        self
    }

    /// Append a transport to the list in these options.
    ///
    /// Given to [`Logger::configure`](crate::Logger::configure), the list
    /// replaces the logger's transports. To add one to a running logger, use
    /// [`Logger::add_transport`](crate::Logger::add_transport). Each transport is
    /// assigned a unique [`TransportHandle`].
    ///
    /// This method accepts either a raw transport or a pre-configured
    /// [`LoggerTransport`].
    ///
    /// # Example
    /// ```no_run
    /// use winston::{
    ///     format::json,
    ///     transports::{stdout, File},
    ///     LoggerOptions, LoggerTransport,
    /// };
    ///
    /// // Raw transport
    /// let options = LoggerOptions::new()
    ///     .transport(stdout())
    ///     .transport(File::builder().filename("app.log").build());
    ///
    /// // Pre-configured transport
    /// let options = LoggerOptions::new().transport(
    ///     LoggerTransport::new(File::builder().filename("debug.log").build())
    ///         .with_level("debug")
    ///         .with_format(json()),
    /// );
    /// ```
    ///
    /// Each call to [`transport`](Self::transport) appends a new transport,
    /// allowing multiple outputs (e.g. console + file + network) to be used simultaneously.
    pub fn transport(mut self, transport: impl IntoLoggerTransport) -> Self {
        self.transports
            .get_or_insert_with(Vec::new)
            .push((TransportHandle::new(), transport.into_logger_transport()));
        self
    }

    /// Adds a transport whose history [`Logger::query`](crate::Logger::query)
    /// can read. Equivalent to `transport(LoggerTransport::queryable(t))`.
    pub fn queryable_transport<T>(self, transport: T) -> Self
    where
        T: winston_transport::Transport + winston_transport::Queryable,
    {
        self.transport(LoggerTransport::queryable(transport))
    }

    /// Set the list of transports, replacing any added to these options so far.
    ///
    /// Given to [`Logger::configure`](crate::Logger::configure), the list
    /// replaces the logger's transports. Each is assigned a unique
    /// [`TransportHandle`].
    ///
    /// ```no_run
    /// use winston::{transports::File, LoggerOptions};
    ///
    /// let file_a = File::builder().filename("a.log").build();
    /// let file_b = File::builder().filename("b.log").build();
    /// let options = LoggerOptions::new().transports(vec![file_a, file_b]);
    /// ```
    pub fn transports<I>(mut self, transports: I) -> Self
    where
        I: IntoIterator,
        I::Item: IntoLoggerTransport,
    {
        self.transports = Some(
            transports
                .into_iter()
                .map(|t| (TransportHandle::new(), t.into_logger_transport()))
                .collect(),
        );
        self
    }

    /// Sets custom logging levels for the logger.
    ///
    /// # Arguments
    ///
    /// * `levels` - A `HashMap` where the key is the level name and the value is its severity.
    ///   A lower number is more severe. A level admits every level whose number is
    ///   equal to its own or lower.
    ///
    /// With no level set, or one the table lacks, the logger uses `info` if the
    /// table has it, and the table's least severe level if not. An empty table
    /// admits nothing and is reported on stderr.
    pub fn levels(mut self, levels: HashMap<String, u8>) -> Self {
        self.levels = Some(LoggerLevels::new(levels));
        self
    }
}

impl std::fmt::Debug for LoggerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoggerOptions")
            .field("levels", &self.levels)
            .field("level", &self.level)
            .field("transports", &self.transports)
            .field("format", &"<Format trait object>")
            .finish()
    }
}

/// Per-transport policy applied when the slot's mailbox is full.
///
/// `Block` propagates pressure end-to-end: a saturated `Block` slot parks
/// the calling thread on the slot's mailbox `Condvar` until room appears. The
/// transport wakes parked callers once per batch of entries it takes, or after
/// about a millisecond, rather than on every entry. A `log` call on the thread
/// that is delivering another entry does not wait: its entry is dropped when the
/// mailbox is full (see [`is_delivering`](crate::is_delivering)).
/// `Logger::log_async`, from the `async-log` feature, waits there too, and yields
/// the task instead of parking the thread.
/// Pick `Block` for durability sinks (file, daily-rotate) where dropping is
/// unacceptable. Under sustained pressure a `Block` slot will slow the
/// producer to the sink's rate — that's the design ("slowest pipe sets
/// the pace"); pick a Drop policy on a transport where you don't want
/// that to happen.
///
/// `DropNewest` short-circuits at the mailbox boundary: the new entry is
/// dropped, the slot never parks the caller. Pick this for telemetry
/// lanes (HTTP, Mongo) where not stalling the caller matters more than
/// completeness.
///
/// `DropOldest` evicts the head of the mailbox and pushes the new entry —
/// a sliding window of the most recent N entries. Pick this when freshness
/// matters more than completeness *and* the most recent entries are the
/// useful ones (metrics, dashboards, last-known-state telemetry).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum OverflowPolicy {
    /// The caller waits until the queue has room. This is the `Default` value of the
    /// enum; a transport's default follows its
    /// [`MEDIUM`](winston_transport::Transport::MEDIUM).
    #[default]
    Block,
    /// The entry being logged is discarded and counted in
    /// [`dropped_total`](crate::TransportStats::dropped_total).
    DropNewest,
    /// The oldest queued entry is discarded to make room and counted in
    /// [`dropped_total`](crate::TransportStats::dropped_total), as well as in
    /// `dispatched_total` from when it was queued. A pending flush is never evicted;
    /// if nothing else is queued, the new entry is dropped.
    DropOldest,
}
