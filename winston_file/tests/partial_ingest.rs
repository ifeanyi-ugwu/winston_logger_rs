//! An ingest that reaches the file only in part must fail, since its caller may
//! delete the source on `Ok`. A file size limit stands in for a full disk.
#![cfg(unix)]

use std::io::Cursor;
use std::process::Command;

use futures::executor::block_on;
use winston_file::{FileSource, FileTransport};
use winston_transport::proxy::pipe_to_ingest;
use winston_transport::{Ingestible, LogInfo, LogQuery};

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

/// Far more than the limit, whichever unit the shell counts it in.
fn batch() -> Vec<LogInfo> {
    (0..500)
        .map(|i| LogInfo::new("info", format!("{i:020}")))
        .collect()
}

fn child() {
    let dir = std::env::temp_dir().join(format!("winston_file_partial_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let target = |name| {
        FileTransport::builder()
            .filename(dir.join(name))
            .build()
            .ingest_handle()
    };
    let ingested = block_on(target("ingest.log").ingest(batch()));

    // In memory, since a source file would be under the same limit.
    let lines: String = batch()
        .iter()
        .map(|entry| format!("{}\n", entry.to_flat_value()))
        .collect();
    let source = FileSource::from_reader(Box::new(Cursor::new(lines)), LogQuery::all());
    let piped = block_on(pipe_to_ingest(Box::new(source), &*target("piped.log"), 500));

    std::fs::remove_dir_all(&dir).unwrap();
    assert!(ingested.is_err(), "{ingested:?}");
    assert!(piped.is_err(), "a receipt was issued");
}
