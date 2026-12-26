//! A service whose stderr goes to a pipe can outlive the reader. Held entries
//! must survive a report that cannot be written.
#![cfg(unix)]

mod common;

use std::io::Read;
use std::process::{Command, Stdio};

use common::MockTransport;
use logform::LogInfo;
use winston::Logger;

const CHILD: &str = "WINSTON_TEST_BROKEN_STDERR_CHILD";

#[test]
fn a_broken_stderr_does_not_panic_or_lose_held_entries() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--nocapture",
            "a_broken_stderr_does_not_panic_or_lose_held_entries",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    // The child starts once its stdin closes, after its stderr has lost its
    // reader.
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

fn child() {
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();

    let logger = Logger::new(None);
    for i in 0..1100 {
        logger.log(LogInfo::new("info", i.to_string()));
    }
    let transport = MockTransport::new();
    logger.add_transport(transport.clone()).unwrap();
    logger.flush().unwrap();
    assert_eq!(transport.log_count(), 1024);

    let dropped_while_holding = Logger::new(None);
    dropped_while_holding.log(LogInfo::new("info", "held"));
    drop(dropped_while_holding);
}
