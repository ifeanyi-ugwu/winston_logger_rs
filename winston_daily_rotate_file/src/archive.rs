//! Helpers for shipping rotated log files into a remote target.
//!
//! The legacy `Proxy<T>` pattern's atomic-rotate-and-archive role is split
//! across three primitives in the new architecture:
//!
//! 1. [`crate::DailyRotateRotationHandle::list_rotated_files`] — observe
//!    which files are no longer active and safe to read.
//! 2. [`winston_file::FileSource`] — open one of those files as a streaming
//!    source of `LogInfo`.
//! 3. [`winston_transport::DynIngestHandle`] — pump those entries into
//!    a target transport (HTTP, MongoDB, …) as batches.
//!
//! [`ship_rotated_files`] composes all three: list, drain each file into the
//! target, then delete the file on success. Run it on a timer for the legacy
//! `ProxyTransport`'s "every N seconds" behavior.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use winston_file::FileSource;
use winston_transport::{proxy::pipe_to_ingest, DynIngestHandle, DynQuerySource, LogQuery};

use crate::DailyRotateRotationHandle;

/// One pass: list rotated files, drain each into `target`, delete on success.
///
/// `batch_size` controls the per-`ingest` call size.
///
/// On a per-file failure, the file is left in place — no delete. The function
/// continues with the remaining files. Counts of successes and failures are
/// surfaced via [`ShipStats`]. Failed files will be retried on the next call,
/// which is the right behavior for periodic shipping.
///
/// A file holding a line that is not a log entry ships nothing and is reported
/// as a ship failure on every pass until the line is removed.
///
/// # Recommended periodic-shipping pattern
///
/// `ship_rotated_files` is one pass. For "every N seconds, ship whatever has
/// rotated since last time," wrap it in your own loop with whatever timer
/// fits your runtime. The shape is intentionally not packaged here —
/// runtime choice, retry policy, shutdown signal, and observability are all
/// caller-specific decisions that a one-size helper would prejudge.
///
/// ```ignore
/// use std::time::Duration;
/// use winston_daily_rotate_file::archive::ship_rotated_files;
///
/// // `rotation`: DailyRotateRotationHandle, `target`: &dyn DynIngestHandle.
/// loop {
///     match ship_rotated_files(&rotation, target, 100).await {
///         Ok(stats) => {
///             if stats.ship_failures > 0 || stats.delete_failures > 0 {
///                 eprintln!(
///                     "shipping: {} ok / {} ship-fail / {} delete-fail: {:?}",
///                     stats.files_shipped,
///                     stats.ship_failures,
///                     stats.delete_failures,
///                     stats.last_ship_error.as_deref().or(stats.last_delete_error.as_deref()),
///                 );
///             }
///         }
///         Err(e) => eprintln!("listing rotated files failed: {e}"),
///     }
///     tokio::time::sleep(Duration::from_secs(60)).await;
///     // ...or std::thread::sleep, or whatever timer your runtime uses.
/// }
/// ```
pub async fn ship_rotated_files(
    rotation: &DailyRotateRotationHandle,
    target: &dyn DynIngestHandle,
    batch_size: usize,
) -> std::io::Result<ShipStats> {
    let files = rotation.list_rotated_files()?;
    let mut stats = ShipStats::default();

    for path in files {
        match ship_one(&path, target, batch_size).await {
            Ok(n) => {
                stats.entries_shipped += n;
                match std::fs::remove_file(&path) {
                    Ok(()) => stats.files_shipped += 1,
                    Err(e) => {
                        // Entries are at the target but we couldn't delete the
                        // local file — next pass will reship them. Surface as
                        // a delete failure so callers know.
                        stats.delete_failures += 1;
                        stats.last_delete_error = Some(format!("{}: {e}", path.display()));
                    }
                }
            }
            Err(e) => {
                stats.ship_failures += 1;
                stats.last_ship_error = Some(format!("{}: {e}", path.display()));
            }
        }
    }

    Ok(stats)
}

async fn ship_one(
    path: &Path,
    target: &dyn DynIngestHandle,
    batch_size: usize,
) -> Result<usize, ShipError> {
    // A failed pass is repeated, so a file that would fail partway must fail
    // before any of it reaches the target.
    let mut check = open_rotated(path)?;
    while check
        .next_dyn()
        .await
        .map_err(|e| ShipError::Read(e.to_string()))?
        .is_some()
    {}

    let receipt = pipe_to_ingest(open_rotated(path)?, target, batch_size)
        .await
        .map_err(|e| ShipError::Pipe(e.to_string()))?;
    Ok(receipt.entries_shipped())
}

fn open_rotated(path: &Path) -> Result<Box<dyn DynQuerySource>, ShipError> {
    // `zipped_archive` rotated files arrive here as `.gz` — decompress on the
    // fly so they ship (and then get deleted) just like plain files. Anything
    // else is read as a plain JSON-lines file.
    let file = File::open(path).map_err(ShipError::Open)?;
    let reader: Box<dyn BufRead + Send> = if path.extension().and_then(|e| e.to_str()) == Some("gz")
    {
        Box::new(BufReader::new(GzDecoder::new(file)))
    } else {
        Box::new(BufReader::new(file))
    };
    Ok(Box::new(
        FileSource::from_reader(reader, LogQuery::all()).reject_unparseable(),
    ))
}

/// Outcome of one `ship_rotated_files` pass. Counters are independent — a
/// pass might successfully ship 3 files, hit a network failure on 1, and
/// fail to delete 1 of the successfully shipped ones.
#[derive(Debug, Default, Clone)]
pub struct ShipStats {
    /// Files for which both the ingest and the delete succeeded.
    pub files_shipped: usize,
    /// Total entries shipped across all successful files.
    pub entries_shipped: usize,
    /// Files where the ingest itself failed; the file is left in place.
    pub ship_failures: usize,
    /// Files that ingested cleanly but couldn't be deleted afterward; the
    /// next pass will reship them.
    pub delete_failures: usize,
    pub last_ship_error: Option<String>,
    pub last_delete_error: Option<String>,
}

#[derive(Debug)]
enum ShipError {
    Open(std::io::Error),
    Read(String),
    Pipe(String),
}

impl std::fmt::Display for ShipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShipError::Open(e) => write!(f, "open: {e}"),
            ShipError::Read(e) => write!(f, "read: {e}"),
            ShipError::Pipe(e) => write!(f, "pipe: {e}"),
        }
    }
}

/// Convenience reference to the rotated-files PathBuf list, in case a caller
/// wants to inspect what would be shipped without actually doing it.
#[doc(hidden)]
pub fn list_rotated_for_test(
    rotation: &DailyRotateRotationHandle,
) -> std::io::Result<Vec<PathBuf>> {
    rotation.list_rotated_files()
}

#[cfg(test)]
mod tests {
    use super::*;
    use logform::{json, timestamp, FinalizeExt, FormattedEntry, LogInfo};
    use std::sync::{Arc, Mutex};
    use std::{future::Future, pin::Pin};
    use tempfile::TempDir;
    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::TransportSink;
    use winston_transport::{DynIngestHandle, TransportResult};

    use crate::DailyRotateFile;

    /// Captures every batch passed to `ingest`.
    #[derive(Clone)]
    struct CaptureIngest(Arc<Mutex<Vec<LogInfo>>>);

    impl DynIngestHandle for CaptureIngest {
        fn ingest<'s>(
            &'s self,
            logs: Vec<LogInfo>,
        ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
            let store = Arc::clone(&self.0);
            Box::pin(async move {
                store.lock().unwrap().extend(logs);
                Ok(())
            })
        }
    }

    fn json_log(level: &str, msg: &str) -> FormattedEntry {
        timestamp()
            .finalize(json())
            .apply(LogInfo::new(level, msg))
            .unwrap()
    }

    /// Drives the transport through a real WritableStream, runs the closure
    /// against the writer, then closes so rotation/flush completes.
    fn drive<F, Fut>(transport: DailyRotateFile, body: F)
    where
        F: FnOnce(
            whatwg_streams::WritableStreamDefaultWriter<
                FormattedEntry,
                TransportSink<DailyRotateFile>,
            >,
        ) -> Fut,
        Fut: Future<Output = ()>,
    {
        // Re-borrow the spawner because Fn-not-FnOnce traverses ownership.
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(64))
            .spawn(|fut| {
                std::thread::spawn(move || futures::executor::block_on(fut));
            });
        futures::executor::block_on(async {
            let (_locked, writer) = stream.get_writer().expect("get_writer");
            body(writer).await;
        });
    }

    /// End-to-end: drive several rotations, ship the rotated files into a
    /// captured ingest, verify (a) entries arrived in order, (b) the
    /// rotated files are gone, (c) the active file is untouched.
    #[test]
    fn ship_rotated_files_drains_and_deletes() {
        let temp_dir = TempDir::new().expect("temp dir");
        let log_path = temp_dir.path().join("ship.log");

        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d_%H-%M-%S")
            .build()
            .expect("build transport");
        let rotation = transport.rotation_handle();

        // Force two rotations by writing across one-second boundaries.
        drive(transport, |writer| async move {
            writer
                .write(json_log("info", "first"))
                .await
                .expect("write 1");
            std::thread::sleep(std::time::Duration::from_secs(1));
            writer
                .write(json_log("info", "second"))
                .await
                .expect("write 2");
            std::thread::sleep(std::time::Duration::from_secs(1));
            writer
                .write(json_log("info", "third"))
                .await
                .expect("write 3");
            writer.close().await.expect("close");
        });

        // After close, three log files exist; two are "rotated".
        let captured = Arc::new(Mutex::new(Vec::<LogInfo>::new()));
        let target = CaptureIngest(Arc::clone(&captured));

        let stats = futures::executor::block_on(ship_rotated_files(
            &rotation, &target, /*batch_size*/ 10,
        ))
        .expect("ship_rotated_files");

        assert_eq!(stats.files_shipped, 2, "expected 2 rotated files shipped");
        assert_eq!(stats.entries_shipped, 2, "one entry per rotated file");
        assert_eq!(stats.ship_failures, 0);
        assert_eq!(stats.delete_failures, 0);

        // Captured entries match.
        let entries = captured.lock().unwrap();
        let messages: Vec<String> = entries.iter().map(|e| e.message.clone()).collect();
        assert!(messages.contains(&"first".to_string()));
        assert!(messages.contains(&"second".to_string()));
        assert!(!messages.contains(&"third".to_string()));

        // Active file remains; rotated files are gone.
        let remaining: Vec<_> = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .collect();
        assert_eq!(
            remaining.len(),
            1,
            "only the active file should remain, found {}",
            remaining.len()
        );
    }

    #[test]
    fn ship_rotated_files_ships_every_entry_before_deleting() {
        let temp_dir = TempDir::new().expect("temp dir");
        let log_path = temp_dir.path().join("all.log");
        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d")
            .build()
            .expect("build transport");
        let rotation = transport.rotation_handle();
        drive(transport, |writer| async move {
            writer.close().await.expect("close");
        });

        let lines: String = (0..100)
            .map(|i| format!("{{\"level\":\"info\",\"message\":\"{i}\"}}\n"))
            .collect();
        std::fs::write(temp_dir.path().join("all.log.2000-01-01"), lines).expect("seed");

        let captured = Arc::new(Mutex::new(Vec::<LogInfo>::new()));
        let target = CaptureIngest(Arc::clone(&captured));
        let stats = futures::executor::block_on(ship_rotated_files(&rotation, &target, 10))
            .expect("ship_rotated_files");

        assert_eq!(stats.files_shipped, 1);
        assert_eq!(captured.lock().unwrap().len(), 100);
    }

    #[test]
    fn ship_rotated_files_keeps_a_file_with_an_unparseable_line() {
        let temp_dir = TempDir::new().expect("temp dir");
        let log_path = temp_dir.path().join("bad.log");
        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d")
            .build()
            .expect("build transport");
        let rotation = transport.rotation_handle();
        drive(transport, |writer| async move {
            writer.close().await.expect("close");
        });

        let rotated = temp_dir.path().join("bad.log.2000-01-01");
        std::fs::write(
            &rotated,
            "{\"level\":\"info\",\"message\":\"ok\"}\nplain text\n",
        )
        .expect("seed");

        let captured = Arc::new(Mutex::new(Vec::<LogInfo>::new()));
        let target = CaptureIngest(Arc::clone(&captured));
        let stats = futures::executor::block_on(ship_rotated_files(&rotation, &target, 1))
            .expect("ship_rotated_files");

        assert_eq!(stats.ship_failures, 1);
        assert!(rotated.exists());
        assert!(captured.lock().unwrap().is_empty());
    }

    /// With `zipped_archive`, rotated files arrive as `.gz`. `ship_rotated_files`
    /// must decompress, ship, and delete them — not mangle or skip.
    #[test]
    fn ship_rotated_files_handles_gzipped_files() {
        let temp_dir = TempDir::new().expect("temp dir");
        let log_path = temp_dir.path().join("gz.log");

        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d")
            .max_size(100) // small enough that JSON lines trigger rotation fast
            .zipped_archive(true)
            .build()
            .expect("build transport");
        let rotation = transport.rotation_handle();

        // Write enough JSON-formatted entries to force several size rotations,
        // each producing a compressed `.gz` rotated file.
        drive(transport, |writer| async move {
            for i in 0..6 {
                writer
                    .write(json_log("info", &format!("gz-entry-{i}")))
                    .await
                    .expect("write");
            }
            writer.close().await.expect("close");
        });

        // Confirm there are .gz rotated files present before shipping.
        let gz_before: Vec<_> = rotation
            .list_rotated_files()
            .expect("list")
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("gz"))
            .collect();
        assert!(
            !gz_before.is_empty(),
            "expected at least one .gz rotated file, found none"
        );

        let captured = Arc::new(Mutex::new(Vec::<LogInfo>::new()));
        let target = CaptureIngest(Arc::clone(&captured));
        let stats = futures::executor::block_on(ship_rotated_files(&rotation, &target, 10))
            .expect("ship_rotated_files");

        assert_eq!(stats.ship_failures, 0, "no ship failures expected");
        assert!(
            stats.entries_shipped >= 1,
            "should have shipped entries from the gz files, shipped {}",
            stats.entries_shipped
        );

        // Every .gz file we saw before is now gone.
        for p in &gz_before {
            assert!(
                !p.exists(),
                "gz file should be deleted after shipping: {p:?}"
            );
        }

        // Captured entries are real LogInfos (decompressed + parsed), not garbage.
        let entries = captured.lock().unwrap();
        assert!(!entries.is_empty());
        for e in entries.iter() {
            assert!(
                e.message.starts_with("gz-entry-"),
                "decompressed entry has unexpected message: {:?}",
                e.message
            );
        }
    }

    /// End-to-end *pairing* test, no external deps: log into a DailyRotate,
    /// then `ship_rotated_files` into a real `winston_file::FileTransport`'s
    /// `ingest_handle` — i.e. two genuine transports composed through the
    /// proxy helper. Asserts the shipped entries land in the destination
    /// file, the rotated source files are deleted, the active source file
    /// survives, and a second ship pass is a no-op.
    #[test]
    fn ship_dailyrotate_into_real_file_transport_end_to_end() {
        use winston_file::FileTransport;
        use winston_transport::Ingestible as _;

        let temp_dir = TempDir::new().expect("temp dir");
        let src_path = temp_dir.path().join("src.log");
        let dst_path = temp_dir.path().join("archive.log");
        let _ = std::fs::remove_file(&dst_path);

        // Source: a daily-rotate file, small max_size so it rotates fast.
        let src = DailyRotateFile::builder()
            .filename(&src_path)
            .date_pattern("%Y-%m-%d")
            .max_size(120)
            .build()
            .expect("build src");
        let rotation = src.rotation_handle();

        // Produce JSON-formatted entries so the rotated lines round-trip
        // through FileSource.
        drive(src, |writer| async move {
            for i in 0..8 {
                writer
                    .write(json_log("info", &format!("paired-{i}")))
                    .await
                    .expect("write");
            }
            writer.close().await.expect("close");
        });

        // Target: a real FileTransport at a different path. Its ingest_handle
        // appends each entry as a line.
        let dst = FileTransport::builder().filename(&dst_path).build();
        let dst_ingest = dst.ingest_handle();

        let stats = futures::executor::block_on(ship_rotated_files(
            &rotation,
            &*dst_ingest,
            /*batch_size*/ 16,
        ))
        .expect("ship pass 1");
        assert_eq!(stats.ship_failures, 0);
        assert_eq!(stats.delete_failures, 0);
        assert!(stats.entries_shipped >= 1);
        assert!(stats.files_shipped >= 1);

        // The destination file holds exactly the shipped entries. (Not all 8
        // necessarily shipped — the last one or two may still be in the active
        // source file — but the destination count must match `entries_shipped`,
        // and every line must be a `paired-N` entry.)
        let dst_contents = std::fs::read_to_string(&dst_path).expect("read dst");
        let shipped_msgs: Vec<String> = dst_contents
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v.get("message").and_then(|m| m.as_str().map(str::to_owned)))
            .collect();
        assert_eq!(
            shipped_msgs.len(),
            stats.entries_shipped,
            "destination line count must match shipped count"
        );
        for m in &shipped_msgs {
            assert!(m.starts_with("paired-"), "unexpected shipped message: {m}");
        }

        // Rotated source files are gone; only the active one remains.
        let remaining_src: Vec<_> = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|s| s.to_str())
                        .map(|s| s.starts_with("src.log"))
                        .unwrap_or(false)
            })
            .collect();
        assert_eq!(
            remaining_src.len(),
            1,
            "only the active source file should remain, found {remaining_src:?}"
        );

        // Pass 2: nothing left to ship.
        let stats2 = futures::executor::block_on(ship_rotated_files(&rotation, &*dst_ingest, 16))
            .expect("ship pass 2");
        assert_eq!(stats2.files_shipped, 0);
        assert_eq!(stats2.entries_shipped, 0);
    }
}
