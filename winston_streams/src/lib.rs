//! Adapters between winston transports and WHATWG streams.
//!
//! The logger core does not depend on streams. This crate connects it to them
//! at the edge:
//!
//! - [`TransportSink`] drives a [`Transport`] through a `WritableStream`.
//! - [`readable`] exposes a transport's query results as a `ReadableStream`.
//!
//! Stream errors are terminal, so a failed `log` ends a `WritableStream` that
//! drives a [`TransportSink`]. The logger itself reports the error and keeps
//! writing.

use std::future::Future;
use std::pin::Pin;

use logform::{FormattedEntry, LogInfo};
use whatwg_streams::{
    CountQueuingStrategy, DefaultStream, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamError, StreamResult, Unlocked, WritableSink,
    WritableStreamDefaultController,
};
use winston_transport::{DynQuerySource, Transport, TransportError};

fn stream_error(e: TransportError) -> StreamError {
    StreamError::other(e)
}

/// Adapts a [`Transport`] into a `WritableSink<FormattedEntry>`.
pub struct TransportSink<T>(pub T);

impl<T: Transport> WritableSink<FormattedEntry> for TransportSink<T> {
    async fn write(
        &mut self,
        entry: FormattedEntry,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        self.0.log(entry).await.map_err(stream_error)
    }

    async fn close(self) -> StreamResult<()> {
        self.0.close().await.map_err(stream_error)
    }
}

/// Adapts a query source into the `ReadableSource<LogInfo>` a `ReadableStream`
/// drives. A pull yields one entry, or closes the stream when the source is
/// exhausted.
pub struct BoxedQuerySource(pub Box<dyn DynQuerySource>);

impl ReadableSource<LogInfo> for BoxedQuerySource {
    async fn pull(
        &mut self,
        controller: &mut ReadableStreamDefaultController<LogInfo>,
    ) -> StreamResult<()> {
        match self.0.next_dyn().await.map_err(stream_error)? {
            Some(entry) => {
                let _ = controller.enqueue(entry);
            }
            None => {
                let _ = controller.close();
            }
        }
        Ok(())
    }
}

/// The stream type [`readable`] returns.
pub type LogStream = ReadableStream<LogInfo, BoxedQuerySource, DefaultStream, Unlocked>;

/// Entries the stream reads ahead of its consumer.
const READ_AHEAD: usize = 64;

/// Expose `source` as a `ReadableStream`, driven on `spawn`. `spawn` takes the
/// same kind of spawner you give a `Logger`: it runs the future to completion.
pub fn readable<F, R>(source: Box<dyn DynQuerySource>, spawn: F) -> LogStream
where
    F: FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) -> R,
{
    ReadableStream::builder(BoxedQuerySource(source))
        .strategy(CountQueuingStrategy::new(READ_AHEAD))
        .spawn(spawn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use whatwg_streams::WritableStream;
    use winston_transport::{Medium, QuerySource, TransportResult};

    fn thread_spawner(fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>>) {
        std::thread::spawn(move || futures::executor::block_on(fut));
    }

    struct VecSource(std::vec::IntoIter<LogInfo>);

    impl QuerySource for VecSource {
        async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
            Ok(self.0.next())
        }
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    impl Transport for Capture {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            self.0.lock().unwrap().push(entry.info.message);
            Ok(())
        }
    }

    #[test]
    fn readable_yields_every_entry_then_closes() {
        let source =
            VecSource(vec![LogInfo::new("info", "a"), LogInfo::new("info", "b")].into_iter());
        let stream = readable(Box::new(source), thread_spawner);
        let (_locked, reader) = stream.get_reader().unwrap();

        let got = futures::executor::block_on(async {
            let mut out = Vec::new();
            while let Some(entry) = reader.read().await.unwrap() {
                out.push(entry.message);
            }
            out
        });

        assert_eq!(got, ["a", "b"]);
    }

    #[test]
    fn transport_sink_delivers_writes_in_order() {
        let capture = Capture::default();
        let stream = WritableStream::builder(TransportSink(capture.clone()))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(thread_spawner);
        let (_locked, writer) = stream.get_writer().unwrap();

        futures::executor::block_on(async {
            for m in ["x", "y", "z"] {
                writer
                    .write(FormattedEntry::new(LogInfo::new("info", m), None))
                    .await
                    .unwrap();
            }
            writer.close().await.unwrap();
        });

        assert_eq!(capture.0.lock().unwrap().as_slice(), ["x", "y", "z"]);
    }
}
