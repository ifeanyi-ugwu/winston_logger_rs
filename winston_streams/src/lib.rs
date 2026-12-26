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

/// Adapts a [`Transport`] into a `WritableSink` of the entry type the transport
/// takes: `FormattedEntry` for a string sink, `LogInfo` for a structured one.
///
/// A stream has no call that reaches [`Transport::flush`]. Flushing the stream's
/// writer waits for queued writes and leaves the transport's buffers alone. They
/// are flushed when the stream ends: by the transport's `close` when it is
/// closed, and by `flush` when it is aborted or a write fails. `close` does not
/// run in the last two cases, since the stream drops the sink. Dropping every
/// handle to the stream without closing or aborting it calls neither `flush` nor
/// `close`.
pub struct TransportSink<T>(pub T);

impl<E, T> WritableSink<E> for TransportSink<T>
where
    E: Send + 'static,
    T: Transport<E>,
{
    async fn write(
        &mut self,
        entry: E,
        _controller: &mut WritableStreamDefaultController,
    ) -> StreamResult<()> {
        let written = self.0.log(entry).await;
        if written.is_err() {
            // A failed write ends the stream without a call to `abort`. The
            // write's own error is the one to report.
            let _ = self.0.flush().await;
        }
        written.map_err(stream_error)
    }

    async fn abort(&mut self, _reason: Option<String>) -> StreamResult<()> {
        self.0.flush().await.map_err(stream_error)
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
/// recover on the next entry. Its errors are therefore
/// [permanent](TransportError::permanent), and `Retry` does not repeat them.
///
/// Each `log` waits for the sink to finish the write, so the stream never queues
/// an entry. `flush` does nothing, because a `WritableSink` has no flush: a sink
/// that buffers empties its buffer in its own `close`. A failed write drops the
/// sink without calling `close` or `abort`.
///
/// `E` is the entry type the sink takes. A sink of `LogInfo` is registered with
/// `LoggerTransport::structured`.
///
/// The adapter is [`Medium::Local`], so a full queue blocks the caller. Override
/// it with `LoggerTransport::with_overflow_policy` for a remote sink.
pub struct SinkTransport<S: WritableSink<E>, E: Send + 'static = FormattedEntry> {
    _lock: WritableStream<E, S, Locked>,
    writer: WritableStreamDefaultWriter<E, S>,
}

impl<E: Send + 'static, S: WritableSink<E>> SinkTransport<S, E> {
    /// Start `sink` on `spawn`, the same kind of spawner you give a `Logger`.
    pub fn new<F, R>(sink: S, spawn: F) -> Self
    where
        F: FnOnce(Pin<Box<dyn Future<Output = ()> + Send + 'static>>) -> R,
    {
        let stream = WritableStream::builder(sink).spawn(spawn);
        let (_lock, writer) = stream
            .get_writer()
            .expect("a new stream has no writer lock");
        Self { _lock, writer }
    }
}

impl<E, S> Transport<E> for SinkTransport<S, E>
where
    E: Send + 'static,
    S: WritableSink<E> + Sync,
{
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: E) -> TransportResult<()> {
        self.writer
            .write(entry)
            .await
            .map_err(TransportError::permanent)
    }

    async fn close(self) -> TransportResult<()> {
        self.writer.close().await.map_err(TransportError::permanent)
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
///
/// The readable side buffers nothing. A write waits until the other side is
/// reading, even for an entry the format drops. Drive the writer and the reader
/// together.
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

    struct StructuredSink(Arc<Mutex<Vec<String>>>);

    impl WritableSink<LogInfo> for StructuredSink {
        async fn write(
            &mut self,
            info: LogInfo,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            self.0.lock().unwrap().push(info.message);
            Ok(())
        }
    }

    #[test]
    fn a_structured_sink_runs_as_a_structured_transport() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let logger = winston::Logger::builder()
            .transport(winston::LoggerTransport::structured(SinkTransport::new(
                StructuredSink(Arc::clone(&seen)),
                thread_spawner,
            )))
            .build();

        logger.log(LogInfo::new("info", "one"));
        logger.close();

        assert_eq!(seen.lock().unwrap().as_slice(), ["one"]);
    }

    struct BrokenSink;

    impl WritableSink<FormattedEntry> for BrokenSink {
        async fn write(
            &mut self,
            _: FormattedEntry,
            _: &mut WritableStreamDefaultController,
        ) -> StreamResult<()> {
            Err("broken".into())
        }
    }

    struct Counted<T>(T, Arc<Mutex<usize>>);

    impl<T: Transport> Transport for Counted<T> {
        const MEDIUM: Medium = T::MEDIUM;

        async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
            *self.1.lock().unwrap() += 1;
            self.0.log(entry).await
        }
    }

    #[test]
    fn a_dead_sink_is_a_permanent_failure_that_retry_does_not_repeat() {
        let attempts = Arc::new(Mutex::new(0));
        let sink = Counted(
            SinkTransport::new(BrokenSink, thread_spawner),
            Arc::clone(&attempts),
        );
        let mut transport =
            winston_transport::Retry::new(sink, std::time::Duration::from_millis(200));

        for calls in 1..=2 {
            let entry = FormattedEntry::new(LogInfo::new("info", "x"), None);
            let err = futures::executor::block_on(transport.log(entry)).unwrap_err();
            assert!(err.is_permanent());
            assert_eq!(*attempts.lock().unwrap(), calls);
        }
    }

    /// Holds entries in a write buffer until it is flushed. Fails to write
    /// `bad`.
    struct Buffered {
        buffer: Vec<String>,
        store: Arc<Mutex<Vec<String>>>,
    }

    impl Transport<LogInfo> for Buffered {
        const MEDIUM: Medium = Medium::Local;

        async fn log(&mut self, info: LogInfo) -> TransportResult<()> {
            if info.message == "bad" {
                return Err("rejected".into());
            }
            self.buffer.push(info.message);
            Ok(())
        }

        async fn flush(&mut self) -> TransportResult<()> {
            self.store.lock().unwrap().append(&mut self.buffer);
            Ok(())
        }
    }

    #[test]
    fn aborting_the_stream_flushes_the_transport() {
        let store = Arc::new(Mutex::new(Vec::new()));
        let stream = WritableStream::builder(TransportSink(Buffered {
            buffer: Vec::new(),
            store: Arc::clone(&store),
        }))
        .spawn(thread_spawner);
        let (_locked, writer) = stream.get_writer().unwrap();

        futures::executor::block_on(async {
            writer.write(LogInfo::new("info", "kept")).await.unwrap();
            writer.abort(None).await.unwrap();
        });

        assert_eq!(store.lock().unwrap().as_slice(), ["kept"]);
    }

    #[test]
    fn a_failed_write_flushes_the_entries_before_it() {
        let store = Arc::new(Mutex::new(Vec::new()));
        let stream = WritableStream::builder(TransportSink(Buffered {
            buffer: Vec::new(),
            store: Arc::clone(&store),
        }))
        .spawn(thread_spawner);
        let (_locked, writer) = stream.get_writer().unwrap();

        futures::executor::block_on(async {
            writer.write(LogInfo::new("info", "kept")).await.unwrap();
            let err = writer.write(LogInfo::new("info", "bad")).await.unwrap_err();
            assert!(err.to_string().contains("rejected"), "{err}");
        });

        assert_eq!(store.lock().unwrap().as_slice(), ["kept"]);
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
