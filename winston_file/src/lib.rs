//! A transport that appends log entries to one file, which can be queried back.
//!
//! The file grows without limit, and a query reads it from the start. For a new
//! file per day or per size, use `winston_daily_rotate_file`.
//!
//! [`FileTransport`] is the transport, which `winston` re-exports as
//! `winston::transports::File`. Its docs cover durability and the limits on sharing
//! a file between processes. To query it through a `Logger`, register it with
//! `LoggerTransport::queryable`.
//!
//! [`FileTransport::rotate_handle`] gives a [`FileRotateHandle`], which renames the
//! file and drains the old one as a [`FileDrain`]. Take it before the logger takes
//! the transport. [`FileSource`] reads any JSON-lines log, including one that no
//! transport wrote.
//!
//! Queries see only JSON lines with string `level` and `message` fields.
//! [`LogQuery::new`](winston_transport::LogQuery::new) selects the 50 newest
//! entries of the last 24 hours, so an entry without a `timestamp` field falls
//! outside it. A format such as `timestamp().finalize(json())` provides all three.
//! [`LogQuery::all`](winston_transport::LogQuery::all) has no time window.
//!
//! ```
//! use logform::{json, timestamp, FinalizeExt, LogInfo};
//! use winston_file::FileTransport;
//! use winston_transport::{LogQuery, Queryable, Transport};
//!
//! # futures::executor::block_on(async {
//! let path = std::env::temp_dir().join("winston-file-docs.log");
//! # let _ = std::fs::remove_file(&path);
//! let mut file = FileTransport::builder().filename(&path).try_build()?;
//!
//! let format = timestamp().finalize(json());
//! let entry = LogInfo::new("warn", "disk space low");
//! file.log(format.apply(entry).unwrap()).await?;
//!
//! let query = LogQuery::new().levels(vec!["warn"]);
//! let mut found = file.query_handle().query(&query)?;
//! assert_eq!(found.next_dyn().await?.unwrap().message, "disk space low");
//! file.close().await?;
//! # std::fs::remove_file(&path)?;
//! # Ok::<(), winston_transport::TransportError>(())
//! # }).unwrap();
//! ```

use std::io::{self, Write};

mod drain;
mod line_reader;
mod line_writer;
mod side_file;
mod source;
#[cfg(test)]
mod test_support;
mod transport;

#[doc(hidden)]
pub mod shared;

pub use drain::{FileDrain, FileRotateHandle};
pub use line_reader::MAX_LINE;
pub use source::FileSource;
pub use transport::{FileTransport, FileTransportBuilder, FileTransportOptions};

/// Write a problem to stderr. Unlike `eprintln!` this does not panic when stderr
/// is a pipe nobody reads any more, which must not take logging down with it.
fn report(message: std::fmt::Arguments) {
    let _ = writeln!(io::stderr(), "{message}");
}
