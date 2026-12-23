use logform::{Format, FormattedEntry, LogInfo};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use winston::{Logger, LoggerTransport};
use winston_transport::{Medium, Transport, TransportResult};

#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<LogInfo>>>);

impl Transport<LogInfo> for Records {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: LogInfo) -> TransportResult<()> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

impl Transport for Lines {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0.lock().unwrap().push(entry.to_string());
        Ok(())
    }
}

/// Counts how often the terminal step renders.
struct CountingRender(Arc<AtomicUsize>);

impl Format<LogInfo> for CountingRender {
    type Out = FormattedEntry;

    fn transform(&self, info: LogInfo) -> Option<FormattedEntry> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let line = format!("rendered:{}", info.message);
        Some(FormattedEntry::new(info, Some(line)))
    }
}

#[test]
fn structured_transport_receives_the_record() {
    let records = Records::default();
    let logger = Logger::builder()
        .transport(LoggerTransport::structured(records.clone()))
        .build();

    logger.log(LogInfo::new("warn", "disk low"));
    logger.flush().unwrap();

    let seen = records.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].level, "warn");
    assert_eq!(seen[0].message, "disk low");
}

#[test]
fn only_string_routes_pay_for_rendering() {
    let renders = Arc::new(AtomicUsize::new(0));
    let records = Records::default();
    let lines = Lines::default();
    let logger = Logger::builder()
        .format(CountingRender(Arc::clone(&renders)))
        .transport(LoggerTransport::structured(records.clone()))
        .transport(lines.clone())
        .build();

    logger.log(LogInfo::new("info", "hello"));
    logger.flush().unwrap();

    assert_eq!(
        renders.load(Ordering::SeqCst),
        1,
        "one render for one string route"
    );
    assert_eq!(lines.0.lock().unwrap().as_slice(), ["rendered:hello"]);
    assert_eq!(records.0.lock().unwrap().len(), 1);
}

#[test]
fn route_transforms_still_apply_to_a_structured_route() {
    use logform::{label, FinalizeExt};
    let records = Records::default();
    let route = LoggerTransport::structured(records.clone())
        .with_format(label().with_label("db").into_pipeline());
    let logger = Logger::builder().transport(route).build();

    logger.log(LogInfo::new("info", "q"));
    logger.flush().unwrap();

    assert_eq!(
        records.0.lock().unwrap()[0].meta.get("label"),
        Some(&serde_json::json!("db"))
    );
}
