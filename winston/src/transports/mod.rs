use std::{
    fmt::Display,
    io::{self, Write},
    marker::PhantomData,
};

pub use winston_file::FileTransport as File;
pub use winston_transport::*;

/// Generic transport that forwards each log entry to an `io::Write` writer
/// via `Display`. The `WritableStream` the Logger spawns serializes calls,
/// so no `Mutex` is needed around the writer.
pub struct WriterTransport<W, L>
where
    W: Write + Send + Sync + 'static,
    L: Display + Send + Sync + 'static,
{
    writer: W,
    _phantom: PhantomData<fn() -> L>,
}

impl<W, L> WriterTransport<W, L>
where
    W: Write + Send + Sync + 'static,
    L: Display + Send + Sync + 'static,
{
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            _phantom: PhantomData,
        }
    }
}

impl<W> Transport for WriterTransport<W, FormattedEntry>
where
    W: Write + Send + Sync + 'static,
{
    const MEDIUM: Medium = Medium::Local;

    // Stdout/stderr/etc. don't keep history — query is unsupported.

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        writeln!(&mut self.writer, "{}", entry)?;
        Ok(())
    }

    async fn close(mut self) -> TransportResult<()> {
        self.writer.flush()?;
        Ok(())
    }
}

/// Convenience: `WriterTransport` that writes to standard output.
pub fn stdout() -> WriterTransport<io::Stdout, FormattedEntry> {
    WriterTransport::new(io::stdout())
}

/// Convenience: `WriterTransport` that writes to standard error.
pub fn stderr() -> WriterTransport<io::Stderr, FormattedEntry> {
    WriterTransport::new(io::stderr())
}
