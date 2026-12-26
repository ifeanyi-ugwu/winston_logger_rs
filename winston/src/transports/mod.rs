//! Built-in destinations and the traits for writing others.
//!
//! - [`stdout`] and [`stderr`] write on the calling thread, with no queue.
//! - [`File`] writes to a file and can be queried.
//! - [`WriterTransport`] queues entries for any [`std::io::Write`].
//!
//! Everything public in `winston_transport` is re-exported here, so
//! implementing [`Transport`], [`Queryable`] or [`Ingestible`], or using
//! [`Retry`] and [`proxy`], needs no other dependency. HTTP, MongoDB and daily
//! rotating file transports are separate crates.

use std::{
    fmt::Display,
    io::{self, Write},
    marker::PhantomData,
};

use crate::{LoggerTransport, WriteSink};

pub use winston_file::FileTransport as File;
pub use winston_transport::*;

/// Generic transport that forwards each log entry to an `io::Write` writer
/// via `Display`. The transport's worker owns the writer and makes one call at
/// a time, so the writer needs neither a `Mutex` nor `Sync`.
pub struct WriterTransport<W, L>
where
    W: Write + Send + 'static,
    L: Display + Send + Sync + 'static,
{
    writer: W,
    _phantom: PhantomData<fn() -> L>,
}

impl<W, L> WriterTransport<W, L>
where
    W: Write + Send + 'static,
    L: Display + Send + Sync + 'static,
{
    /// Takes ownership of `writer`. Pass the result to the `transport` method
    /// of [`Logger::builder`](crate::Logger::builder) or to
    /// [`LoggerTransport::new`]. `L` is then inferred as `FormattedEntry`, the one
    /// entry type with a [`Transport`] implementation.
    ///
    /// The transport's [`MEDIUM`](Transport::MEDIUM) is `Local`, so by default a full
    /// queue blocks the caller. Each entry is written followed by a newline. The writer is
    /// flushed only when the logger flushes or closes, so a buffering writer holds
    /// lines until then. The transport cannot be queried.
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            _phantom: PhantomData,
        }
    }
}

impl<W> Transport for WriterTransport<W, FormattedEntry>
where
    W: Write + Send + 'static,
{
    const MEDIUM: Medium = Medium::Local;

    // Stdout/stderr/etc. don't keep history — query is unsupported.

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        writeln!(&mut self.writer, "{}", entry)?;
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        self.writer.flush()?;
        Ok(())
    }

    async fn close(mut self) -> TransportResult<()> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Standard output, written on the calling thread. The line is out before
/// `log` returns, so it is not lost if the process exits next. Wrap a custom or
/// buffered writer in [`WriterTransport`] to get a queue and a worker instead.
pub fn stdout() -> LoggerTransport {
    LoggerTransport::from_sink(WriteSink::new(io::stdout()))
}

/// Standard error, written on the calling thread. See [`stdout`].
pub fn stderr() -> LoggerTransport {
    LoggerTransport::from_sink(WriteSink::new(io::stderr()))
}
