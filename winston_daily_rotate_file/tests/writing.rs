mod common;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::time::Duration;

use common::{entry, line, messages, names, today, Capture};
use futures::executor::block_on;
use tempfile::TempDir;
use winston_daily_rotate_file::{
    archive::ship_rotated_files, DailyRotateFile, DailyRotateFileBuilder,
};
use winston_transport::{Ingestible, LogInfo, Transport};

#[test]
fn a_live_write_after_an_ingest_keeps_the_ingested_entries() {
    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .build()
        .unwrap();
    let ingest = transport.ingest_handle();

    block_on(async {
        transport.log(entry("live-1")).await.unwrap();
        transport.flush().await.unwrap();
        ingest
            .ingest(vec![entry("ingested-1").info, entry("ingested-2").info])
            .await
            .unwrap();
        transport.log(entry("live-2")).await.unwrap();
        transport.flush().await.unwrap();
    });

    assert_eq!(
        messages(&temp.path().join(today("app.log"))),
        ["live-1", "ingested-1", "ingested-2", "live-2"]
    );
}

#[test]
fn an_ingested_entry_can_be_shipped_after_rotation() {
    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(40)
        .build()
        .unwrap();
    let rotation = transport.rotation_handle();
    let target = Capture::default();

    block_on(async {
        transport
            .ingest_handle()
            .ingest(vec![
                LogInfo::new("info", "ingested").with_meta("source", "elsewhere")
            ])
            .await
            .unwrap();
        transport.log(entry("live")).await.unwrap();
        transport.flush().await.unwrap();
        let stats = ship_rotated_files(&rotation, &target, 10).await.unwrap();
        assert_eq!(stats.ship_failures, 0, "{:?}", stats.last_ship_error);
    });

    assert!(target.0.lock().unwrap().contains(&"ingested".to_owned()));
}

#[test]
fn a_logged_entry_is_on_disk_without_a_flush() {
    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .build()
        .unwrap();
    block_on(async {
        transport.log(entry("one")).await.unwrap();
        transport
            .log_batch(vec![entry("two"), entry("three")])
            .await
            .unwrap();
    });
    assert_eq!(
        messages(&temp.path().join(today("app.log"))),
        ["one", "two", "three"]
    );
}

#[test]
fn a_batch_rotates_between_its_entries() {
    let temp = TempDir::new().unwrap();
    let mut transport = DailyRotateFile::builder()
        .filename(temp.path().join("app.log"))
        .max_size(2 * line("0").len() as u64 + 1)
        .build()
        .unwrap();
    let batch = (0..6).map(|i| entry(&i.to_string())).collect();
    block_on(transport.log_batch(batch)).unwrap();

    let written: BTreeMap<String, Vec<String>> = names(temp.path())
        .into_iter()
        .map(|n| (n.clone(), messages(&temp.path().join(n))))
        .collect();
    assert_eq!(written.len(), 3, "{written:?}");
    assert!(written.values().all(|m| m.len() == 2), "{written:?}");
}

#[cfg(unix)]
#[test]
fn a_failed_rotation_keeps_writing_to_the_open_file_and_is_retried() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let dir = temp.path().join("logs");
    let mut transport = DailyRotateFile::builder()
        .filename(dir.join("app.log"))
        .max_size(1)
        .build()
        .unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    set_mode(0o555);
    let first = block_on(transport.log(entry("one")));
    let second = block_on(transport.log(entry("two")));
    set_mode(0o755);
    first.unwrap();
    second.unwrap();
    assert_eq!(messages(&dir.join(today("app.log"))), ["one", "two"]);

    std::thread::sleep(Duration::from_millis(1100));
    block_on(transport.log(entry("three"))).unwrap();
    assert_eq!(names(&dir).len(), 2);
    assert_eq!(messages(&dir.join(today("app.log"))), ["one", "two"]);
}

#[test]
fn the_builder_can_be_named() {
    let temp = TempDir::new().unwrap();
    let builder: DailyRotateFileBuilder = DailyRotateFile::builder();
    let mut transport = builder
        .filename(temp.path().join("app.log"))
        .build()
        .unwrap();
    block_on(transport.log(entry("one"))).unwrap();
    assert_eq!(messages(&temp.path().join(today("app.log"))), ["one"]);
}

#[test]
fn a_failed_build_reports_the_kind_of_error() {
    let temp = TempDir::new().unwrap();
    let kind = |builder: DailyRotateFileBuilder| builder.build().err().map(|e| e.kind());

    assert_eq!(
        kind(DailyRotateFile::builder()),
        Some(ErrorKind::InvalidInput)
    );

    let not_a_directory = temp.path().join("file");
    std::fs::write(&not_a_directory, "").unwrap();
    let under_a_file = DailyRotateFile::builder().filename(not_a_directory.join("app.log"));
    assert!(matches!(
        kind(under_a_file),
        Some(found) if found != ErrorKind::InvalidInput
    ));
}
