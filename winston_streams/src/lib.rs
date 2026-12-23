//! Adapters between winston transports and WHATWG streams.
//!
//! The logger core does not depend on streams. This crate connects it to them
//! at the edge:
//!
//! - [`TransportSink`] drives a [`Transport`] through a `WritableStream`.
//! - [`SinkTransport`] is the reverse: it runs a `WritableSink` as a [`Transport`].
//! - [`readable`] exposes a transport's query results as a `ReadableStream`.
//! - [`transform_stream`] runs a [`Format`] as a `TransformStream`.
//!
//! Stream errors are terminal, so a failed `log` ends a `WritableStream` that
//! drives a [`TransportSink`]. The logger itself reports the error and keeps
//! writing.

use std::future::Future;
use std::pin::Pin;

use logform::{FormattedEntry, LogInfo};
use whatwg_streams::{
    CountQueuingStrategy, DefaultStream, Locked, ReadableSource, ReadableStream,
    ReadableStreamDefaultController, StreamError, StreamResult, TransformStream,
    TransformStreamDefaultController, Transformer, Unlocked, WritableSink, WritableStream,
    WritableStreamDefaultController, WritableStreamDefaultWriter,
};
use winston_transport::{
    DynQuerySource, Format, Medium, Transport, TransportError, TransportResult,
};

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

/// Runs a `WritableSink` as a [`Transport`].
///
/// The sink needs a `WritableStreamDefaultController`, which only a running
/// stream can supply, so the adapter builds a `WritableStream` around the sink
/// on `spawn` and writes through its writer. A stream error is terminal: once
/// the sink fails, every later `log` fails too, where a native transport would
/// recover on the next entry.
///
/// The adapter is [`Medium::Local`], so a full queue blocks the caller. Override
/// it with `LoggerTransport::with_overflow_policy` for a remote sink.
pub struct SinkTransport<S: WritableSink<FormattedEntry>> {
    _lock: WritableStream<FormattedEntry, S, Locked>,
    writer: WritableStreamDefaultWriter<FormattedEntry, S>,
}

impl<S: WritableSink<FormattedEntry>> SinkTransport<S> {
    /// Start `sink` on `spawn`, the same kind of spawner you give a `Logger`.
    pub fn new<F, R>(sink: S, spawn: F) -> Self
    where
        F: FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) -> R,
    {
        let stream = WritableStream::builder(sink)
            .strategy(CountQueuingStrategy::new(READ_AHEAD))
            .spawn(spawn);
        let (_lock, writer) = stream
            .get_writer()
            .expect("a new stream has no writer lock");
        Self { _lock, writer }
    }
}

impl<S> Transport for SinkTransport<S>
where
    S: WritableSink<FormattedEntry> + Send + Sync,
{
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.writer
            .write(entry)
            .await
            .map_err(TransportError::other)
    }

    async fn close(self) -> TransportResult<()> {
        self.writer.close().await.map_err(TransportError::other)
    }
}

struct FormatTransformer<F>(F);

impl<F> Transformer<LogInfo, F::Out> for FormatTransformer<F>
where
    F: Format<LogInfo> + Send + 'static,
    F::Out: Send + 'static,
{
    async fn transform(
        &mut self,
        chunk: LogInfo,
        controller: &mut TransformStreamDefaultController<F::Out>,
    ) -> StreamResult<()> {
        if let Some(out) = Format::transform(&self.0, chunk) {
            controller.enqueue(out)?;
        }
        Ok(())
    }
}

/// Run `format` as a `TransformStream`: each written `LogInfo` is transformed
/// and the result is readable on the other side. An entry the format drops
/// produces no output.
pub fn transform_stream<F, R>(
    format: F,
    spawn: impl FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) -> R,
) -> TransformStream<LogInfo, F::Out>
where
    F: Format<LogInfo> + Send + 'static,
    F::Out: Send + 'static,
{
    TransformStream::builder(FormatTransformer(format)).spawn(spawn)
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

    struct CaptureSink(Arc<Mutex<Vec<String>>>);

    impl WritableSink<FormattedEntry> for CaptureSink {
        async fn write(
            &mut self,
            entry: FormattedEntry,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.0.lock().unwrap().push(entry.info.message);
            Ok(())
        }
    }

    #[test]
    fn a_writable_sink_runs_as_a_logger_transport() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let logger = winston::Logger::builder()
            .transport(SinkTransport::new(
                CaptureSink(Arc::clone(&seen)),
                thread_spawner,
            ))
            .build();

        logger.log(LogInfo::new("info", "one"));
        logger.log(LogInfo::new("info", "two"));
        logger.close();

        assert_eq!(seen.lock().unwrap().as_slice(), ["one", "two"]);
    }

    struct Upper;
    impl Format<LogInfo> for Upper {
        type Out = LogInfo;

        fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
            if info.message == "drop" {
                return None;
            }
            info.message = info.message.to_uppercase();
            Some(info)
        }
    }

    #[test]
    fn a_format_runs_as_a_transform_stream() {
        let (readable, writable) = transform_stream(Upper, thread_spawner).split();
        let (_w_lock, writer) = writable.get_writer().unwrap();
        let (_r_lock, reader) = readable.get_reader().unwrap();

        // Write and read together: the readable side buffers little, so a
        // writer that finishes first would wait on a reader that never starts.
        let (_, got) = futures::executor::block_on(futures::future::join(
            async {
                for m in ["a", "drop", "b"] {
                    writer.write(LogInfo::new("info", m)).await.unwrap();
                }
                writer.close().await.unwrap();
            },
            async {
                let mut out = Vec::new();
                while let Some(info) = reader.read().await.unwrap() {
                    out.push(info.message);
                }
                out
            },
        ));

        assert_eq!(got, ["A", "B"]);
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
