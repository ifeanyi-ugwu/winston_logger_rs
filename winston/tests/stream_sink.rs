use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use logform::{FormattedEntry, LogInfo};
use whatwg_streams::{StreamResult, WritableSink, WritableStreamDefaultController};
use winston_streams::SinkTransport;

fn thread_spawner(fut: Pin<Box<dyn Future<Output = ()> + Send + 'static>>) {
    std::thread::spawn(move || futures::executor::block_on(fut));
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
