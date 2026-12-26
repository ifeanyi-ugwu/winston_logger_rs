mod common;

use common::MockTransport;
use logform::LogInfo;
use std::sync::{Arc, Barrier};
use winston::{AddTransportError, Logger, LoggerOptions, LoggerTransport};

fn entry(message: &str) -> LogInfo {
    LogInfo::new("info", message)
}

#[test]
fn clearing_the_transports_keeps_held_entries() {
    let logger = Logger::new(None);
    logger.log(entry("held"));

    logger.clear_transports();

    let transport = MockTransport::new();
    logger.add_transport(transport.clone()).unwrap();
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn a_transport_that_cannot_be_attached_keeps_held_entries() {
    // A `LoggerTransport` can be attached once; its clones share it.
    let used = LoggerTransport::new(MockTransport::new());
    Logger::builder().transport(used.clone()).build().close();

    let logger = Logger::new(None);
    logger.log(entry("held"));
    logger.configure(LoggerOptions::new().transport(used));

    let transport = MockTransport::new();
    logger.add_transport(transport.clone()).unwrap();
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn only_the_earliest_1024_entries_are_held() {
    let logger = Logger::new(None);
    for i in 0..3000 {
        logger.log(entry(&i.to_string()));
    }

    let transport = MockTransport::new();
    logger.add_transport(transport.clone()).unwrap();
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1024);
    assert!(transport.has_message("0"));
    assert!(transport.has_message("1023"));
    assert!(!transport.has_message("1024"));
}

#[test]
fn a_closed_logger_delivers_nothing_to_a_later_transport() {
    let logger = Logger::new(None);
    logger.log(entry("held"));
    logger.close();

    let added = MockTransport::new();
    assert_eq!(
        logger.add_transport(added.clone()),
        Err(AddTransportError::Closed)
    );
    let configured = MockTransport::new();
    logger.configure(LoggerOptions::new().transport(configured.clone()));
    std::thread::sleep(std::time::Duration::from_millis(100));

    assert_eq!(added.log_count(), 0);
    assert_eq!(configured.log_count(), 0);
}

#[test]
fn an_entry_racing_the_first_transport_is_delivered() {
    for _ in 0..5000 {
        let logger = Logger::new(None);
        let transport = MockTransport::new();
        let start = Arc::new(Barrier::new(2));

        let writer = {
            let (logger, start) = (logger.clone(), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                logger.log(entry("racing"));
            })
        };
        start.wait();
        logger.add_transport(transport.clone()).unwrap();
        writer.join().unwrap();
        logger.flush().unwrap();

        assert_eq!(transport.log_count(), 1);
    }
}
