//! An ingest that reaches the files only in part must fail, since its caller may
//! delete the source on `Ok`. A file size limit stands in for a full disk.
#![cfg(unix)]

mod common;

use std::process::Command;

use common::{entry, messages, today};
use futures::executor::block_on;
use tempfile::TempDir;
use winston_daily_rotate_file::DailyRotateFile;
use winston_transport::{Ingestible, LogInfo, TransportResult};

const CHILD: &str = "WINSTON_TEST_PARTIAL_INGEST_CHILD";

#[test]
fn an_ingest_cut_short_is_an_error() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    // With SIGXFSZ ignored, a write over the limit comes back short, then fails.
    let output = Command::new("sh")
        .args(["-c", r#"trap '' XFSZ; ulimit -f 8; exec "$0" "$@""#])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture", "an_ingest_cut_short_is_an_error"])
        .env(CHILD, "1")
        // The limit would also cut a file that the output is redirected to.
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// Ingest into a new transport that starts a file for every entry.
fn ingest(temp: &TempDir, messages: &[&str]) -> TransportResult<()> {
    let transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(1)
        .build()
        .unwrap();
    let batch = messages
        .iter()
        .map(|m| entry(m).info)
        .collect::<Vec<LogInfo>>();
    block_on(transport.ingest_handle().ingest(batch))
}

fn child() {
    // Far more than the limit, whichever unit the shell counts it in.
    let large = "x".repeat(100_000);

    let later = TempDir::new().unwrap();
    let result = ingest(&later, &["small", &large, "last"]);
    assert!(result.is_err(), "cut in a later file: {result:?}");
    assert_eq!(messages(&later.path().join(today("app.log"))), ["small"]);

    let first = TempDir::new().unwrap();
    let result = ingest(&first, &[&large]);
    assert!(result.is_err(), "cut in the first file: {result:?}");
}
