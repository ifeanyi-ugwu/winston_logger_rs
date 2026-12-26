//! A logger that sends each entry to several independent transports. Each can have
//! its own level, format and queue.
//!
//! A [`Logger`] is used directly, or installed as the global logger with [`init`]
//! or [`init_guarded`] and then written to with [`log!`], as in
//! `log!(info, "listening")`. The guard from `init_guarded` closes the global
//! logger when it drops. With `init` alone, call [`close()`] before the process
//! exits, because a `static` is never dropped.
//!
//! ```
//! use winston::{
//!     format::{json, timestamp, FinalizeExt},
//!     log,
//!     transports::{stdout, File},
//!     Logger, LoggerTransport,
//! };
//!
//! let path = std::env::temp_dir().join("winston-crate-docs.log");
//! let logger = Logger::builder()
//!     .level("info")
//!     .format(timestamp().finalize(json()))
//!     .transport(stdout())
//!     .transport(LoggerTransport::new(File::builder().filename(&path).build()).with_level("warn"))
//!     .build();
//!
//! log!(logger, info, "listening", port = 8080);
//! log!(logger, warn, "disk space low", used_percent = 92);
//! logger.close();
//! # std::fs::remove_file(&path).unwrap();
//! ```
//!
//! # Delivery
//!
//! A queued transport is written by a worker, and `log` can return before the
//! write. Entries still queued when the process exits are lost, so call
//! [`Logger::flush`] or [`Logger::close`] first. [`transports::stdout`] and
//! [`transports::stderr`] have no queue and write on the calling thread.
//!
//! By default a full queue blocks the caller for a [`Medium::Local`] transport and
//! drops the new entry for a [`Medium::Remote`] one. See [`OverflowPolicy`].
//!
//! `flush` and `close` block the thread. On an async runtime use
//! [`Logger::flush_async`] and [`Logger::close_async`].
//!
//! # Modules
//!
//! [`format`](mod@format) is the `logform` crate, re-exported. [`transports`]
//! holds the built-in transports. Implement [`Transport`] to write another.
//!
//! # Features
//!
//! All are off by default.
//!
//! - `async-log`: `log_async` and the async logging macros.
//! - `log-backend`: `register_with_log`, and `log::Log` for [`Logger`].
//! - `log-backend-kv`: key-values of `log` records become metadata. Turns on
//!   `log-backend`.

mod completion;
mod delivery;
mod global;
mod log_macros;
mod logger;
mod logger_builder;
mod logger_levels;
mod logger_options;
mod logger_transport;
mod mailbox;
mod pipeline;
mod queued;
mod sink;
#[cfg(test)]
mod test_support;
/// The built-in transports ([`stdout`](transports::stdout),
/// [`stderr`](transports::stderr), [`File`](transports::File) and
/// [`WriterTransport`](transports::WriterTransport)), and everything in
/// `winston_transport`.
pub mod transports;

pub use delivery::is_delivering;
#[cfg(feature = "async-log")]
pub use global::log_async;
#[cfg(feature = "log-backend")]
pub use global::register_with_log;
pub use global::{
    add_transport, clear_transports, close, close_async, configure, flush, flush_async, init,
    init_guarded, is_initialized, is_level_enabled, log, query, remove_transport, try_log, Guard,
};
/// Formats, from the `logform` crate.
pub use logform as format;
pub use logger::{FlushError, Logger, TransportHandle, TransportQueryResult};
pub use logger_options::{LoggerOptions, OverflowPolicy};
pub use logger_transport::{IntoLoggerTransport, LoggerTransport};
pub use pipeline::{
    default_spawner, pooled_spawner, single_threaded_spawner, BackpressureEvent, ErrorHook,
    SpawnFn, TransportOp, TransportStats,
};
pub use queued::{Queued, DEFAULT_TRANSPORT_QUEUE_CAPACITY};
pub use sink::{Fanout, Formatted, Offer, Pending, Settled, Sink, WriteSink};
pub use winston_transport::record_filter;
pub use winston_transport::{
    DrainReceipt, DynIngestHandle, DynQueryHandle, DynQuerySource, FanOutError, FanOutStats,
    LogQuery, Medium, Order, QueryError, QuerySource, Transport, TransportError, TransportResult,
};

// Re-exported so the exported macros can name `$crate::serde_json` and
// `$crate::paste` in crates that depend on neither.
#[cfg(feature = "async-log")]
#[doc(hidden)]
pub use paste;
#[doc(hidden)]
pub use serde_json;
