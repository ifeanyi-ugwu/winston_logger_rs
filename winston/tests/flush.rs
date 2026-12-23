use logform::{FormattedEntry, LogInfo};
use std::sync::{Arc, Mutex};
use winston::Logger;
use winston_transport::{Transport, TransportResult};

/// Buffers entries and publishes them only on `flush` or `close`, like a
/// `BufWriter`-backed file transport.
#[derive(Clone, Default)]
struct BufferedTransport {
    pending: Arc<Mutex<Vec<String>>>,
    durable: Arc<Mutex<Vec<String>>>,
}

impl BufferedTransport {
    fn durable(&self) -> Vec<String> {
        self.durable.lock().unwrap().clone()
    }

    fn publish(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.durable.lock().unwrap().extend(pending.drain(..));
    }
}

impl Transport for BufferedTransport {
    const MEDIUM: winston_transport::Medium = winston_transport::Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.pending.lock().unwrap().push(entry.info.message);
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        self.publish();
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        self.publish();
        Ok(())
    }
}

#[test]
fn logger_flush_reaches_the_transport_buffer() {
    let transport = BufferedTransport::default();
    let logger = Logger::builder().transport(transport.clone()).build();

    logger.log(LogInfo::new("info", "a"));
    logger.log(LogInfo::new("info", "b"));
    logger.flush().unwrap();

    assert_eq!(
        transport.durable(),
        vec!["a", "b"],
        "Logger::flush returned while the transport still held buffered entries"
    );
}

#[test]
fn close_publishes_what_flush_did_not() {
    let transport = BufferedTransport::default();
    let logger = Logger::builder().transport(transport.clone()).build();

    logger.log(LogInfo::new("info", "a"));
    logger.close();

    assert_eq!(transport.durable(), vec!["a"]);
}
