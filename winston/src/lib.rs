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
