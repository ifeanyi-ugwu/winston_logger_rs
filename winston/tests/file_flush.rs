use logform::{FinalizeExt, LogInfo};
use winston::{transports::File, LogQuery, Logger, LoggerTransport};

/// `Logger::flush` must push a buffered file transport's lines to disk, so a
/// query right after it sees them.
#[test]
fn flush_makes_file_entries_queryable() {
    let path = std::env::temp_dir().join(format!("winston-file-flush-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // The file's query reads JSON lines back and filters on `timestamp`, so the
    // format must emit both.
    let logger = Logger::builder()
        .format(logform::timestamp().finalize(logform::json()))
        .transport(LoggerTransport::queryable(
            File::builder().filename(&path).build(),
        ))
        .build();

    logger.log(LogInfo::new("warn", "buffered"));
    logger.flush().unwrap();

    let found: usize = logger
        .query_blocking(&LogQuery::new())
        .into_iter()
        .map(|r| r.result.unwrap().len())
        .sum();
    let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    assert_eq!(found, 1, "file: {on_disk:?}");
}
