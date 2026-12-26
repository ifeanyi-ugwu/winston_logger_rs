//! The traits a winston log destination implements, with query types, a retry
//! wrapper and helpers that copy entries between transports.
//!
//! This crate depends on neither the logger nor a streams library. To log, use
//! the `winston` crate. To write a transport, implement the traits here.
//!
//! - [`Transport`] is the write path. Its [error contract](Transport#errors)
//!   says what an `Err` promises.
//! - [`Queryable`] and [`Ingestible`] are optional capabilities: reading past
//!   entries with a [`LogQuery`], and accepting batches produced elsewhere.
//! - [`Retry`] wraps a transport and repeats failed writes and flushes.
//! - [`proxy`] copies entries from one transport to another, at least once.
//! - A [`TransportError`] is transient unless it is built with
//!   [`TransportError::permanent`].
//!
//! [`Format`], [`FormattedEntry`], [`LogInfo`] and [`Meta`] are re-exported from
//! `logform`. [`record_filter`] is re-exported so that a filter or pattern given
//! to a [`LogQuery`] comes from the version this crate uses.
//!
//! # Example
//!
//! ```
//! use winston_transport::{FormattedEntry, Medium, Transport, TransportResult};
//!
//! struct Stderr;
//!
//! impl Transport for Stderr {
//!     const MEDIUM: Medium = Medium::Local;
//!
//!     async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
//!         eprintln!("{entry}");
//!         Ok(())
//!     }
//! }
//! ```

mod entry_view;
mod log_query;
pub mod proxy;
mod query_time;
mod retry;
mod transport;

pub use entry_view::EntryView;
pub use log_query::{IntoQueryTime, LogQuery, Order, QueryError};
pub use logform::{Format, FormattedEntry, LogInfo, Meta};
pub use proxy::{content_id, DrainReceipt, FanOutError, FanOutStats};
pub use record_filter;
pub use retry::Retry;
pub use transport::{
    DynIngestHandle, DynQueryHandle, DynQuerySource, Ingestible, Medium, QuerySource, Queryable,
    Transport, TransportEntry, TransportError, TransportResult,
};
