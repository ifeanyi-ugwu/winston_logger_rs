use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use logform::{FormattedEntry, LogInfo};
use parking_lot::Mutex;
use winston_transport::{
    DynIngestHandle, DynQueryHandle, Ingestible, Medium, Queryable, Transport, TransportResult,
};

use crate::drain::FileRotateHandle;
use crate::line_writer::LineWriter;
use crate::report;
use crate::shared::{is_deleted, is_in_place};
use crate::source::FileQueryHandle;

/// What [`FileTransport::new`] takes. [`FileTransport::builder`] is the other way
/// to give the same setting.
pub struct FileTransportOptions {
    /// The file to append to. It is created if missing, but its directory must already
    /// exist. A relative path is resolved against the working directory once, when the
    /// transport is created.
    pub filename: PathBuf,
}

/// Builds a [`FileTransport`]. The filename is the only setting and is required.
/// Finish with [`try_build`](Self::try_build), which returns errors, or
/// [`build`](Self::build), which panics on them.
pub struct FileTransportBuilder {
    filename: Option<PathBuf>,
}

impl Default for FileTransportBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTransportBuilder {
    /// A builder with no filename. Building it as it is fails.
    pub fn new() -> Self {
        Self { filename: None }
    }

    /// Required. The file to append to, as in [`FileTransportOptions::filename`].
    /// Nothing is checked or opened before the build, where an empty path is an
    /// [`InvalidInput`](io::ErrorKind::InvalidInput) error.
    pub fn filename<T: Into<PathBuf>>(mut self, filename: T) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// Open the file, creating it if needed.
    ///
    /// # Panics
    ///
    /// If no filename was given or the file cannot be opened. Use
    /// [`try_build`](Self::try_build) to handle those cases.
    pub fn build(self) -> FileTransport {
        self.try_build().expect("failed to open log file")
    }

    /// Open the file, creating it if needed. The parent directory must exist.
    pub fn try_build(self) -> io::Result<FileTransport> {
        let filename = self
            .filename
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a filename is required"))?;
        FileTransport::new(FileTransportOptions { filename })
    }
}

/// File-backed transport.
///
/// Each entry is written as the logger's format renders it, followed by a
/// newline, and is handed to the operating system before [`Transport::log`]
/// returns. Entries waiting in the queue go out together in one write. A written
/// entry survives a crash of the process and is visible to a query. A `Logger`
/// writes from a queue, so its `log` can return before that; its `flush` waits
/// for the queue. `flush` and `close` also wait for the disk, which is what
/// protects entries from a power loss; that wait can take milliseconds.
///
/// If a write fails part way, as on a full disk, `log` still returns `Ok`. The
/// rest is held in memory and goes out with the next write or `flush` that
/// succeeds. A crash before then loses it. An ingest handle instead returns an
/// error and keeps none of the batch.
///
/// An ingest handle also waits for the disk before it returns `Ok`, once per
/// batch, and returns an error if that fails.
///
/// Queries read only JSON lines with string `level` and `message` fields, and
/// skip anything else. A format such as `logform::json()` produces them.
///
/// The writer is shared with every [`FileRotateHandle`] and ingest handle taken
/// from the transport, so lines from them never interleave and a rotation never
/// leaves one of them writing to the old file. The lock is held only during
/// sync I/O, never across an `await`.
///
/// Several processes can append to one file, with two limits:
///
/// - Only one of them should drain it, or a tool like `logrotate` rename it. On
///   Unix the others notice on their next write and open the path again. Elsewhere
///   they notice only if the path is empty. An entry is lost, although `log`
///   returned `Ok`, if it is written after the drain read the end of the renamed
///   file and before that is deleted, or if the file is deleted between the check a
///   write starts with and the write itself.
/// - If one of them is cut short in the middle of a line, the next entry of another
///   is joined to it. Queries skip that line, and a drain saves it in `.torn`.
pub struct FileTransport {
    writer: Arc<Mutex<LineWriter>>,
    path: PathBuf,
}

impl FileTransport {
    /// Open `options.filename` for appending, creating it if needed. A relative
    /// path is resolved once, here, so a later change of working directory does
    /// not affect queries or rotation.
    ///
    /// A crash or a full disk can leave the file without a final newline. It is
    /// ended in place, so the next entry gets its own line, and nothing already in
    /// the file changes: another process may be writing to it. If the line cannot
    /// be ended now, the newline goes out ahead of the first entry. The end of a
    /// file that cannot be read is not checked.
    pub fn new(options: FileTransportOptions) -> std::io::Result<Self> {
        let path = std::path::absolute(&options.filename)?;
        let writer = open_log(&path)?;
        Ok(Self {
            writer: Arc::new(Mutex::new(writer)),
            path,
        })
    }

    /// The same as [`FileTransportBuilder::new`]. Nothing is opened yet.
    pub fn builder() -> FileTransportBuilder {
        FileTransportBuilder::new()
    }

    /// Extract a handle for out-of-band file rotation. Pull this off before
    /// handing the transport to a Logger; the handle keeps working after the
    /// Logger has taken the transport.
    ///
    /// See [`FileRotateHandle::rotate_and_drain`] for the destructive
    /// proxy pattern (atomic rename → drain into another sink → delete).
    pub fn rotate_handle(&self) -> FileRotateHandle {
        FileRotateHandle {
            writer: Arc::clone(&self.writer),
            path: self.path.clone(),
        }
    }
}

/// Open the log at `path`, and end a line that was cut short.
fn open_log(path: &Path) -> io::Result<LineWriter> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let mid_line = ends_mid_line(&file, path).unwrap_or_else(|e| {
        report(format_args!(
            "Failed to read the end of log file {}: {e}",
            path.display()
        ));
        false
    });
    let (writer, ended) = resume(file, mid_line);
    if let Err(e) = ended {
        report(format_args!(
            "Failed to end the last line of log file {}: {e}",
            path.display()
        ));
    }
    Ok(writer)
}

/// Point `writer` back at `path` if the open file is no longer there.
///
/// Another process can have drained and deleted the open file, and writes to it
/// would still succeed. A file that was only renamed stays in use if `path`
/// cannot be opened again.
fn follow_path(writer: &mut LineWriter, path: &Path) -> io::Result<()> {
    let regular = writer.get_ref().metadata()?.is_file();
    if regular && !is_in_place(writer.get_ref(), path)? {
        writer.drain()?;
        match open_log(path) {
            Ok(reopened) => {
                // The transport's next `flush` reaches only the new file.
                let _ = writer.sync();
                *writer = reopened;
            }
            Err(e) if is_deleted(writer.get_ref())? => return Err(e),
            Err(_) => {}
        }
    }
    Ok(())
}

fn ends_mid_line(file: &File, path: &Path) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Ok(false);
    }
    let mut reader = match File::open(path) {
        Ok(reader) => reader,
        // A log may be writable without being readable.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(false),
        Err(e) => return Err(e),
    };
    reader.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    reader.read_exact(&mut last)?;
    Ok(last != *b"\n")
}

/// A writer for a log that may end in the middle of a line. The newline is held
/// if it cannot be written, so the line is ended before anything follows it.
fn resume<W: Write>(out: W, mid_line: bool) -> (LineWriter<W>, io::Result<()>) {
    let mut writer = LineWriter::new(out);
    if mid_line {
        writer.defer(b"\n");
    }
    let ended = writer.drain();
    (writer, ended)
}

impl Transport for FileTransport {
    const MEDIUM: Medium = Medium::Local;

    const BATCHED: bool = true;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        let line = format!("{entry}\n");
        let mut writer = self.writer.lock();
        follow_path(&mut writer, &self.path)?;
        writer.append(line.as_bytes())?;
        Ok(())
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        let mut lines = Vec::new();
        for entry in entries {
            writeln!(lines, "{entry}")?;
        }
        let mut writer = self.writer.lock();
        follow_path(&mut writer, &self.path)?;
        writer.append(&lines)?;
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        self.writer.lock().sync()?;
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        self.writer.lock().sync()?;
        Ok(())
    }
}

impl Queryable for FileTransport {
    fn query_handle(&self) -> Box<dyn DynQueryHandle> {
        Box::new(FileQueryHandle {
            path: self.path.clone(),
        })
    }
}

impl Ingestible for FileTransport {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        Box::new(FileIngestHandle {
            writer: Arc::clone(&self.writer),
            path: self.path.clone(),
        })
    }
}

/// Out-of-band ingest target. A batch goes through the live writer, so it lands
/// whole between two live entries and follows a rotation to the new file.
struct FileIngestHandle {
    writer: Arc<Mutex<LineWriter>>,
    path: PathBuf,
}

impl DynIngestHandle for FileIngestHandle {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        Box::pin(async move {
            let mut lines = Vec::new();
            for entry in logs {
                // Ingested entries are structured `LogInfo`; write them as the
                // JSON line `parse_log_entry` reads back, so File -> File proxy
                // round-trips through the queryable on-disk format.
                writeln!(lines, "{}", entry.to_flat_value())?;
            }
            let mut writer = self.writer.lock();
            follow_path(&mut writer, &self.path)?;
            writer.append_all(&lines)?;
            writer.sync()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::syncs_on_this_thread;
    use crate::source::parse_log_entry;
    use crate::test_support::*;
    use winston_transport::LogQuery;

    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::{TransportSink, readable};

    #[test]
    fn writes_through_writable_stream() {
        let path = unique_path("write");
        let _ = std::fs::remove_file(&path);

        let transport = FileTransport::builder().filename(&path).build();
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(thread_spawner);

        futures::executor::block_on(async {
            let writer = stream.get_writer();
            writer.write(json_log("info", "alpha")).await.unwrap();
            writer.write(json_log("warn", "beta")).await.unwrap();
            writer.close().await.unwrap();
        });

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("alpha"));
        assert!(contents.contains("beta"));

        let _ = std::fs::remove_file(&path);
    }

    /// Round-trip: write three entries, query them back via `Transport::query`
    /// → `readable` → `ReadableStream`. Filter to `info` only.
    #[test]
    fn query_streams_results_with_level_filter() {
        let path = unique_path("query");
        let _ = std::fs::remove_file(&path);

        // Write
        {
            let transport = FileTransport::builder().filename(&path).build();
            let stream = WritableStream::builder(TransportSink(transport))
                .strategy(CountQueuingStrategy::new(8))
                .spawn(thread_spawner);

            futures::executor::block_on(async {
                let writer = stream.get_writer();
                writer.write(json_log("info", "first")).await.unwrap();
                writer.write(json_log("error", "second")).await.unwrap();
                writer.write(json_log("info", "third")).await.unwrap();
                writer.close().await.unwrap();
            });
        }

        // Query — extract the handle from a fresh transport. (In normal use
        // the Logger does this at registration time, before the transport is
        // consumed by its WritableStream.)
        let read_transport = FileTransport::builder().filename(&path).build();
        let handle = read_transport.query_handle();
        let mut q = LogQuery::new();
        q.levels = vec!["info".to_string()];
        let source = handle.query(&q).expect("query");

        let read_stream = readable(source, thread_spawner);

        let collected: Vec<LogInfo> = futures::executor::block_on(async {
            let reader = read_stream.get_reader();
            let mut out = Vec::new();
            while let Some(entry) = reader.read().await.expect("read") {
                out.push(entry);
            }
            out
        });

        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0].message, "third");
        assert_eq!(collected[1].message, "first");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_log_opens_on_a_full_disk_and_ends_the_torn_line_later() {
        struct Disk(Vec<u8>, bool);
        impl Write for &mut Disk {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.1 {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                self.0.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut disk = Disk(b"torn".to_vec(), true);
        let (mut writer, ended) = resume(&mut disk, true);
        assert!(ended.is_err());
        assert!(writer.append(b"refused\n").is_err());
        writer.with_output(|disk| disk.1 = false);
        writer.append(b"entry\n").unwrap();
        drop(writer);
        assert_eq!(disk.0, b"torn\nentry\n");
    }

    /// Each round starts from the file a crash leaves and has two writers, as two
    /// processes sharing a log have. Every acknowledged entry must be there.
    #[test]
    fn opening_a_torn_file_twice_at_once_loses_no_entry() {
        const ENTRIES: usize = 20;
        for round in 0..200 {
            let path = unique_path("two_writers");
            std::fs::write(&path, r#"{"level":"in"#).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for writer in 0..2 {
                    let (path, start) = (&path, &start);
                    scope.spawn(move || {
                        start.wait();
                        let mut file = FileTransport::builder().filename(path).build();
                        for i in 0..ENTRIES {
                            let entry = json_log("info", &format!("{writer}-{i}"));
                            futures::executor::block_on(file.log(entry)).unwrap();
                        }
                    });
                }
            });

            let content = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            let mut found = messages(content, LogQuery::all());
            found.sort();
            found.dedup();
            assert_eq!(found.len(), 2 * ENTRIES, "round {round}");
        }
    }

    #[test]
    fn a_complete_last_line_without_a_newline_is_kept() {
        let path = unique_path("unterminated");
        std::fs::write(&path, r#"{"level":"info","message":"whole"}"#).unwrap();

        // Opened twice: a file that ends in a newline is left as it is.
        for message in ["first", "second"] {
            let mut transport = FileTransport::builder().filename(&path).build();
            futures::executor::block_on(transport.log(json_log("info", message))).unwrap();
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            messages(&content, LogQuery::all()),
            ["whole", "first", "second"]
        );
        assert_eq!(content.lines().count(), 3);
    }

    #[test]
    fn try_build_reports_a_missing_filename_and_an_unopenable_path() {
        assert!(FileTransport::builder().try_build().is_err());
        let path = unique_path("no_such_dir").join("app.log");
        assert!(FileTransport::builder().filename(path).try_build().is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_write_follows_the_path_when_another_process_drained_the_file() {
        let path = unique_path("drained_by_another");
        let build = || FileTransport::builder().filename(&path).build();
        let (mut first, second) = (build(), build());
        let ingest = first.ingest_handle();
        let log = |transport: &mut FileTransport, message| {
            futures::executor::block_on(transport.log(json_log("info", message))).unwrap();
        };

        log(&mut first, "drained");
        second
            .rotate_handle()
            .rotate_and_drain()
            .unwrap()
            .discard()
            .unwrap();
        log(&mut first, "logged");
        second
            .rotate_handle()
            .rotate_and_drain()
            .unwrap()
            .discard()
            .unwrap();
        futures::executor::block_on(ingest.ingest(vec![LogInfo::new("info", "ingested")])).unwrap();

        let content = std::fs::read(&path).unwrap();
        // The path is taken by a file that was cut short.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "{\"lev").unwrap();
        futures::executor::block_on(first.log_batch(vec![json_log("info", "batch")])).unwrap();
        let replaced = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(messages(content, LogQuery::all()), ["ingested"]);
        assert_eq!(messages(replaced, LogQuery::all()), ["batch"]);
    }

    #[test]
    #[cfg(unix)]
    fn no_write_to_a_deleted_file_succeeds_when_its_path_cannot_be_read() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = unique_path("unreadable_dir");
        let path = dir.join("app.log");
        let write_after = |change: &dyn Fn()| {
            std::fs::create_dir(&dir).unwrap();
            let mut transport = FileTransport::builder().filename(&path).build();
            std::fs::remove_file(&path).unwrap();
            change();
            let unreadable =
                std::fs::metadata(&path).is_err_and(|e| e.kind() != io::ErrorKind::NotFound);
            let result = futures::executor::block_on(transport.log(json_log("info", "x")));
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            (unreadable, result)
        };

        let (unreadable, result) = write_after(&|| symlink("app.log", &path).unwrap());
        assert!(unreadable);
        assert!(result.is_err());

        let (unreadable, result) = write_after(&|| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        });
        // Permissions do not stop root.
        if unreadable {
            assert!(result.is_err());
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_write_goes_to_the_path_when_the_file_was_renamed() {
        let (path, moved) = (unique_path("renamed"), unique_path("renamed_to"));
        let mut transport = FileTransport::builder().filename(&path).build();
        let mut log = |message| {
            futures::executor::block_on(transport.log(json_log("info", message))).unwrap();
        };
        log("before");
        std::fs::rename(&path, &moved).unwrap();
        log("after");

        let contents = [&moved, &path].map(|path| std::fs::read(path).unwrap_or_default());
        let _ = std::fs::remove_file(&moved);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            contents.map(|content| messages(content, LogQuery::all())),
            [["before"], ["after"]]
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_write_fails_only_if_the_file_is_deleted_and_cannot_be_created() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_path("moved_dir");
        std::fs::create_dir(&dir).unwrap();
        let (path, moved) = (dir.join("app.log"), dir.join("moved"));
        let mut transport = FileTransport::builder().filename(&path).build();
        let mut log = |message| {
            let set_mode = |mode| {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            set_mode(0o555);
            let result = futures::executor::block_on(transport.log(json_log("info", message)));
            set_mode(0o755);
            result
        };

        std::fs::rename(&path, &moved).unwrap();
        let while_moved = log("moved");
        let content = std::fs::read(&moved).unwrap();
        std::fs::remove_file(&moved).unwrap();
        let while_deleted = log("deleted");
        std::fs::remove_dir_all(&dir).unwrap();

        while_moved.unwrap();
        assert_eq!(messages(content, LogQuery::all()), ["moved"]);
        assert!(while_deleted.is_err());
    }

    #[test]
    fn concurrent_live_and_ingested_lines_stay_whole() {
        let path = unique_path("interleave");
        let mut transport = FileTransport::builder().filename(&path).build();
        let ingest = transport.ingest_handle();
        // Longer than the 8 KiB a buffered writer splits its output at.
        let long = "x".repeat(20_000);

        let ingester = std::thread::spawn({
            let long = long.clone();
            move || {
                for _ in 0..200 {
                    let batch = vec![LogInfo::new("info", &long); 3];
                    futures::executor::block_on(ingest.ingest(batch)).unwrap();
                }
            }
        });
        for _ in 0..600 {
            futures::executor::block_on(transport.log(json_log("info", &long))).unwrap();
        }
        ingester.join().unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1200);
        assert!(
            content
                .lines()
                .all(|l| parse_log_entry(l.as_bytes()).is_some())
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_logged_entry_is_visible_without_a_flush() {
        let path = unique_path("unflushed");
        let mut transport = FileTransport::builder().filename(&path).build();
        futures::executor::block_on(async {
            transport.log(json_log("info", "one")).await.unwrap();
            let batch = vec![json_log("info", "two"), json_log("info", "three")];
            transport.log_batch(batch).await.unwrap();
        });

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(messages(&content, LogQuery::all()), ["one", "two", "three"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ingest_handle_appends_batch_to_file() {
        let path = unique_path("ingest");
        let _ = std::fs::remove_file(&path);

        let transport = FileTransport::builder().filename(&path).build();
        let handle = transport.ingest_handle();

        futures::executor::block_on(async {
            handle
                .ingest(vec![
                    json_log("info", "first").info,
                    json_log("warn", "second").info,
                ])
                .await
                .expect("ingest");
        });
        drop(transport);

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("first"));
        assert!(contents.contains("second"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ingest_syncs_before_returning() {
        let path = unique_path("ingest_sync");
        let transport = FileTransport::builder().filename(&path).build();
        let handle = transport.ingest_handle();

        let before = syncs_on_this_thread();
        futures::executor::block_on(handle.ingest(vec![json_log("info", "one").info])).unwrap();

        assert_eq!(syncs_on_this_thread() - before, 1);
        let _ = std::fs::remove_file(&path);
    }
}
