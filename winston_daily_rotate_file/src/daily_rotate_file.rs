use chrono::{DateTime, Utc};
use flate2::{write::GzEncoder, Compression};
use logform::{FormattedEntry, LogInfo};
use std::fs::{create_dir_all, File, OpenOptions};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use winston_file::LineWriter;
use winston_transport::{DynIngestHandle, Ingestible, Medium, Transport, TransportResult};

use crate::file_names::FileNames;

pub struct DailyRotateFileOptions {
    pub filename: PathBuf,
    pub date_pattern: String,
    pub max_files: Option<u32>,
    pub max_size: Option<u64>,
    pub dirname: Option<PathBuf>,
    pub zipped_archive: bool,
    pub utc: bool,
}

/// How long a failed rotation waits before it is tried again.
const ROTATION_RETRY: Duration = Duration::from_secs(1);

/// Daily-rotating file transport.
///
/// Each entry is one line, handed to the operating system before `log` returns.
/// Entries waiting in the queue go out together in one write per file. `flush`
/// and `close` also wait for the disk.
///
/// A new file is started when the rendered date changes or the entry would take
/// the file to `max_size`. If the new file cannot be created, entries keep going
/// to the current one, the failure is reported on stderr, and the rotation is
/// tried again a second later. Compression and `max_files` retention run as part
/// of a rotation.
///
/// The open file is shared with the ingest handles taken from the transport, so
/// their batches are subject to the same rotation and never split a line.
pub struct DailyRotateFile {
    active: Arc<Mutex<ActiveFile>>,
    names: Arc<FileNames>,
    active_path_shared: Arc<RwLock<PathBuf>>,
}

struct ActiveFile {
    writer: LineWriter,
    options: DailyRotateFileOptions,
    names: Arc<FileNames>,
    /// The rendered date the file was opened for.
    date: String,
    retry_at: Option<Instant>,
    file_path: PathBuf,
    /// Shared with [`DailyRotateRotationHandle`]s for observing the current
    /// active file.
    active_path_shared: Arc<RwLock<PathBuf>>,
}

impl DailyRotateFile {
    pub fn new(options: DailyRotateFileOptions) -> std::io::Result<Self> {
        let now = Utc::now();
        let names = Arc::new(FileNames::new(&options)?);
        let (file, path) = ActiveFile::create_file(&names, &now)?;
        let active_path_shared = Arc::new(RwLock::new(path.clone()));

        Ok(DailyRotateFile {
            active: Arc::new(Mutex::new(ActiveFile {
                writer: LineWriter::new(file),
                options,
                date: names.date(&now),
                names: Arc::clone(&names),
                retry_at: None,
                file_path: path,
                active_path_shared: Arc::clone(&active_path_shared),
            })),
            names,
            active_path_shared,
        })
    }

    pub fn builder() -> DailyRotateFileBuilder {
        DailyRotateFileBuilder::new()
    }

    /// Extract a handle for observing rotation. Use it to list already-rotated
    /// (no longer active) log files for shipping/archiving — see
    /// [`DailyRotateRotationHandle::list_rotated_files`].
    ///
    /// Pull this off the transport before handing it to a Logger; once the
    /// Logger consumes the transport into its `WritableStream`, the transport
    /// instance is no longer accessible.
    pub fn rotation_handle(&self) -> DailyRotateRotationHandle {
        DailyRotateRotationHandle {
            names: Arc::clone(&self.names),
            active_path: Arc::clone(&self.active_path_shared),
        }
    }
}

impl ActiveFile {
    fn create_file(names: &FileNames, now: &DateTime<Utc>) -> std::io::Result<(File, PathBuf)> {
        create_dir_all(names.dir())?;

        // Past every index in use for this date, even if lower ones are free:
        // the index is what orders the files of one date.
        let date = names.date(now);
        let day = names.parse(&names.name(&date, 0)).map(|name| name.date);
        let mut index = names
            .scan()?
            .into_iter()
            .filter(|(_, name)| Some(name.date) == day)
            .map(|(_, name)| name.index.saturating_add(1))
            .max()
            .unwrap_or(0);

        loop {
            let path = names.dir().join(names.name(&date, index));
            match OpenOptions::new().append(true).create_new(true).open(&path) {
                Ok(file) => return Ok((file, path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => index += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Write `lines`, rotating wherever one is due. `Err` means none of them was
    /// taken.
    fn write(&mut self, lines: impl IntoIterator<Item = String>) -> std::io::Result<()> {
        let now = Utc::now();
        let date = self.names.date(&now);
        let mut size = self.writer.get_ref().metadata()?.len();
        let mut chunk = String::new();
        let mut delivered = false;

        for line in lines {
            let length = line.len() as u64;
            let full = self
                .options
                .max_size
                .is_some_and(|max| size + length >= max);
            if (full || self.date != date)
                && self.write_chunk(&mut chunk, &mut delivered)?
                && self.rotate(&now)
            {
                size = 0;
            }
            size += length;
            chunk.push_str(&line);
        }
        self.write_chunk(&mut chunk, &mut delivered)?;
        Ok(())
    }

    /// Move `chunk` to the file and return whether the file has all of it.
    ///
    /// Once an earlier chunk of the same call was `delivered`, the call can no
    /// longer be refused, and what does not fit stays with the writer.
    fn write_chunk(&mut self, chunk: &mut String, delivered: &mut bool) -> std::io::Result<bool> {
        if *delivered {
            self.writer.defer(chunk.as_bytes());
        } else {
            self.writer.append(chunk.as_bytes())?;
            *delivered = !chunk.is_empty();
        }
        chunk.clear();
        Ok(self.writer.drain().is_ok())
    }

    /// Start a new file. On failure the current one stays in use.
    fn rotate(&mut self, now: &DateTime<Utc>) -> bool {
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        // The transport's next `flush` reaches only the new file.
        let created = self
            .writer
            .sync()
            .and_then(|()| Self::create_file(&self.names, now));
        let (new_file, new_path) = match created {
            Ok(created) => created,
            Err(e) => {
                eprintln!(
                    "Failed to rotate log file, still writing to {}: {e}",
                    self.file_path.display()
                );
                self.retry_at = Some(Instant::now() + ROTATION_RETRY);
                return false;
            }
        };
        self.retry_at = None;
        self.writer = LineWriter::new(new_file);
        self.date = self.names.date(now);
        let previous_file_path = std::mem::replace(&mut self.file_path, new_path.clone());
        if let Ok(mut guard) = self.active_path_shared.write() {
            *guard = new_path;
        }

        if self.options.zipped_archive {
            if let Err(e) = Self::compress_file(&previous_file_path) {
                eprintln!("Failed to compress log file: {}", e);
            }
        }

        if let Some(max_files) = self.options.max_files {
            if let Err(e) = self.cleanup_old_files(max_files) {
                eprintln!("Failed to clean up old log files: {}", e);
            }
        }

        true
    }

    fn compress_file(file_path: &Path) -> std::io::Result<()> {
        let mut counter = 0;

        let base_name = file_path
            .file_stem()
            .unwrap_or_else(|| std::ffi::OsStr::new("compressed"));

        let original_ext = file_path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("");

        loop {
            let attempt_path = if counter == 0 {
                if original_ext.is_empty() {
                    file_path.with_file_name(format!("{}.gz", base_name.to_string_lossy()))
                } else {
                    file_path.with_file_name(format!(
                        "{}.{}.gz",
                        base_name.to_string_lossy(),
                        original_ext
                    ))
                }
            } else {
                let unique_filename = if original_ext.is_empty() {
                    format!("{}_{}.gz", base_name.to_string_lossy(), counter)
                } else {
                    format!(
                        "{}.{}_{}.gz",
                        base_name.to_string_lossy(),
                        original_ext,
                        counter
                    )
                };

                file_path.with_file_name(unique_filename)
            };

            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&attempt_path)
            {
                Ok(gz_file) => {
                    let input_file = File::open(file_path)?;
                    let mut encoder = GzEncoder::new(gz_file, Compression::default());

                    std::io::copy(&mut &input_file, &mut encoder)?;
                    encoder.finish()?;

                    std::fs::remove_file(file_path)?;

                    return Ok(());
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    counter += 1;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn cleanup_old_files(&self, max_files: u32) -> std::io::Result<()> {
        let mut log_files: Vec<PathBuf> = self
            .names
            .scan()?
            .into_iter()
            .map(|(path, _)| path)
            .collect();

        if log_files.len() <= max_files as usize {
            return Ok(());
        }

        // Newest first.
        log_files.sort_by(|a, b| {
            let a_time = a
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

            let b_time = b
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

            b_time.cmp(&a_time)
        });

        for old_file in log_files.iter().skip(max_files as usize) {
            if old_file == &self.file_path {
                continue;
            }

            if self.options.zipped_archive
                && old_file.extension().and_then(|e| e.to_str()) != Some("gz")
            {
                if let Err(e) = Self::compress_file(old_file) {
                    eprintln!("Failed to compress old file {}: {}", old_file.display(), e);
                }
            } else if let Err(e) = std::fs::remove_file(old_file) {
                eprintln!("Failed to remove old file {}: {}", old_file.display(), e);
            }
        }

        Ok(())
    }
}

impl Transport for DailyRotateFile {
    const MEDIUM: Medium = Medium::Local;

    const BATCHED: bool = true;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.active.lock().write([format!("{entry}\n")])?;
        Ok(())
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        let lines = entries.iter().map(|entry| format!("{entry}\n"));
        self.active.lock().write(lines)?;
        Ok(())
    }

    async fn flush(&mut self) -> TransportResult<()> {
        self.active.lock().writer.sync()?;
        Ok(())
    }

    async fn close(self) -> TransportResult<()> {
        self.active.lock().writer.sync()?;
        Ok(())
    }

    // Query is intentionally unsupported — the rotation/archive lifecycle
    // means past entries live in N files (and possibly .gz archives) that the
    // transport doesn't track centrally. If you need query, log to a regular
    // `winston_file::FileTransport` (which keeps a single file) alongside.
}

impl Ingestible for DailyRotateFile {
    fn ingest_handle(&self) -> Box<dyn DynIngestHandle> {
        Box::new(DailyRotateIngestHandle {
            active: Arc::clone(&self.active),
        })
    }
}

/// Out-of-band ingest target for a daily-rotate file. A batch goes through the
/// live writer, as JSON lines that [`winston_file::FileSource`] reads back.
struct DailyRotateIngestHandle {
    active: Arc<Mutex<ActiveFile>>,
}

impl DynIngestHandle for DailyRotateIngestHandle {
    fn ingest<'s>(
        &'s self,
        logs: Vec<LogInfo>,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + 's>> {
        Box::pin(async move {
            let lines = logs.iter().map(|log| format!("{}\n", log.to_flat_value()));
            self.active.lock().write(lines)?;
            Ok(())
        })
    }
}

/// Long-lived handle the user keeps after the transport is consumed by the
/// Logger's `WritableStream`. Use it to enumerate already-rotated (no longer
/// active) log files for shipping/archiving.
///
/// # Recommended pattern: ship rotated logs to a remote target
///
/// ```ignore
/// # use winston_daily_rotate_file::DailyRotateFile;
/// # use winston::Logger;
/// # use winston_transport::Transport;
/// let drf = DailyRotateFile::builder()
///     .filename("/var/log/app.log")
///     .max_files(10)
///     .build()
///     .unwrap();
/// let rotation = drf.rotation_handle();   // pull this off before...
/// let logger = Logger::builder().transport(drf).build();
/// // ...the transport is moved.
///
/// // Periodically (e.g. on a timer):
/// for path in rotation.list_rotated_files()? {
///     // open `path` as a stream of LogInfo, pipe into your target
///     // (HttpTransport / MongoDBTransport / etc.) via its ingest_handle,
///     // then std::fs::remove_file(&path)?;
/// }
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct DailyRotateRotationHandle {
    names: Arc<FileNames>,
    /// Shared with the live transport — `rotate()` updates this so the
    /// listing always excludes the current active file even after rotations.
    active_path: Arc<RwLock<PathBuf>>,
}

impl DailyRotateRotationHandle {
    /// Returns paths of every rotated log file (plain or `.gz`) the transport
    /// has produced and not yet been cleaned up by `max_files`. The currently
    /// active file is excluded.
    ///
    /// Files are returned in arbitrary order — sort by mtime if you want
    /// oldest-first shipping.
    pub fn list_rotated_files(&self) -> std::io::Result<Vec<PathBuf>> {
        let active = self.active_path.read().ok().map(|p| p.clone());
        Ok(self
            .names
            .scan()?
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| active.as_ref() != Some(path))
            .collect())
    }
}

pub struct DailyRotateFileBuilder {
    filename: Option<PathBuf>,
    date_pattern: String,
    max_files: Option<u32>,
    max_size: Option<u64>,
    dirname: Option<PathBuf>,
    zipped_archive: bool,
    utc: bool,
}

impl Default for DailyRotateFileBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DailyRotateFileBuilder {
    pub fn new() -> Self {
        Self {
            filename: None,
            date_pattern: String::from("%Y-%m-%d"),
            max_files: None,
            max_size: None,
            dirname: None,
            zipped_archive: false,
            utc: false,
        }
    }

    pub fn filename<T: Into<PathBuf>>(mut self, filename: T) -> Self {
        self.filename = Some(filename.into());
        self
    }

    pub fn date_pattern<T: Into<String>>(mut self, pattern: T) -> Self {
        self.date_pattern = pattern.into();
        self
    }

    pub fn max_files(mut self, count: u32) -> Self {
        self.max_files = Some(count);
        self
    }

    pub fn max_size(mut self, size: u64) -> Self {
        self.max_size = Some(size);
        self
    }

    pub fn dirname<T: Into<PathBuf>>(mut self, dirname: T) -> Self {
        self.dirname = Some(dirname.into());
        self
    }

    pub fn zipped_archive(mut self, zipped: bool) -> Self {
        self.zipped_archive = zipped;
        self
    }

    pub fn utc(mut self, utc: bool) -> Self {
        self.utc = utc;
        self
    }

    pub fn build(self) -> Result<DailyRotateFile, String> {
        let filename = self.filename.ok_or("Filename is required")?;

        let options = DailyRotateFileOptions {
            filename,
            date_pattern: self.date_pattern,
            max_files: self.max_files,
            max_size: self.max_size,
            dirname: self.dirname,
            zipped_archive: self.zipped_archive,
            utc: self.utc,
        };

        DailyRotateFile::new(options).map_err(|e| format!("Failed to open log file: {}", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use std::fs;
    use tempfile::TempDir;
    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::TransportSink;

    fn fe(level: &str, msg: impl Into<String>) -> FormattedEntry {
        FormattedEntry::new(LogInfo::new(level, msg), None)
    }

    fn setup_temp_dir() -> TempDir {
        TempDir::new().expect("Failed to create temp directory")
    }

    fn thread_spawner<F>(fut: F) -> std::thread::JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        std::thread::spawn(move || futures::executor::block_on(fut))
    }

    /// Wraps the transport in a real WritableStream, runs the given closure
    /// against its writer, then closes the stream so rotation/flush completes
    /// before assertions.
    fn drive<F, Fut>(transport: DailyRotateFile, body: F)
    where
        F: FnOnce(
            whatwg_streams::WritableStreamDefaultWriter<
                FormattedEntry,
                TransportSink<DailyRotateFile>,
            >,
        ) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(64))
            .spawn(thread_spawner);
        futures::executor::block_on(async {
            let (_locked, writer) = stream.get_writer().expect("get_writer");
            body(writer).await;
        });
    }

    #[test]
    fn a_rotation_that_cannot_empty_the_old_file_keeps_it_and_its_entries() {
        let temp_dir = setup_temp_dir();
        let path = temp_dir.path().join("test.log");
        let transport = DailyRotateFile::builder()
            .filename(&path)
            .max_size(1)
            .build()
            .unwrap();
        let mut active = transport.active.lock();
        let log_file = active.file_path.clone();

        // A read-only descriptor stands in for a full disk: every write fails.
        active.writer = LineWriter::new(File::open(&log_file).unwrap());
        active.writer.defer(b"accepted\n");
        assert!(active.write(["refused\n".to_owned()]).is_err());
        assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1);

        assert_eq!(active.file_path, log_file);
        // Draining succeeds only when nothing is held.
        assert!(active.writer.drain().is_err());
    }

    #[test]
    fn test_basic_logging() {
        let temp_dir = setup_temp_dir();
        let log_path = temp_dir.path().join("test.log");
        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d")
            .max_files(3)
            .max_size(1024)
            .build()
            .expect("Failed to create transport");

        drive(transport, |writer| async move {
            writer
                .write(fe("info", "Test message"))
                .await
                .expect("write");
            writer.close().await.expect("close");
        });

        let date_str = Local::now().format("%Y-%m-%d").to_string();
        let log_file = temp_dir.path().join(format!("test.log.{}", date_str));
        let contents = fs::read_to_string(log_file).expect("Failed to read log file");
        assert!(contents.contains("Test message"));
    }

    #[test]
    fn test_date_based_rotation() {
        let temp_dir = setup_temp_dir();
        let log_path = temp_dir.path().join("test.log");
        let transport = DailyRotateFile::builder()
            .filename(log_path)
            .date_pattern("%Y-%m-%d_%H-%M-%S")
            .build()
            .expect("Failed to create transport");

        drive(transport, |writer| async move {
            writer
                .write(fe("info", "log entry 1"))
                .await
                .expect("write");
            // Simulate date change — `should_rotate` looks at the formatted
            // current time vs. last rotation, so a 1s sleep with a per-second
            // pattern is enough to trigger.
            std::thread::sleep(std::time::Duration::from_secs(1));
            writer
                .write(fe("info", "log entry 2"))
                .await
                .expect("write");
            writer.close().await.expect("close");
        });

        let files: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(files.len(), 2, "Expected two log files after date rotation");
    }

    #[test]
    fn test_size_based_rotation() {
        let temp_dir = setup_temp_dir();
        let transport = DailyRotateFile::builder()
            .filename(temp_dir.path().join("test.log"))
            .max_size(100)
            .build()
            .expect("Failed to create transport");

        drive(transport, |writer| async move {
            let log_message = "This is a test log message that should exceed the max file size.";
            for _ in 0..10 {
                writer.write(fe("info", log_message)).await.expect("write");
            }
            writer.close().await.expect("close");
        });

        let files: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();

        assert_eq!(
            files.len(),
            10,
            "Expected 10 log files due to size rotation"
        );
    }

    #[test]
    fn test_compressed_archive() {
        let temp_dir = setup_temp_dir();
        let transport = DailyRotateFile::builder()
            .filename(temp_dir.path().join("test.log"))
            .max_size(80)
            .zipped_archive(true)
            .build()
            .expect("Failed to create transport");

        drive(transport, |writer| async move {
            for i in 0..5 {
                writer
                    .write(fe("info", format!("Test message {}", i)))
                    .await
                    .expect("write");
            }
            for i in 0..5 {
                writer
                    .write(fe("info", format!("Test message final {}", i)))
                    .await
                    .expect("write");
            }
            writer.close().await.expect("close");
        });

        let gz_files: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| ext == "gz")
                    .unwrap_or(false)
            })
            .collect();

        // Exact rotation count depends on per-line byte size (`info <msg>`
        // through Display); just verify zipping happened at all.
        assert!(
            !gz_files.is_empty(),
            "Expected at least one .gz file after size-driven rotations"
        );
    }

    #[test]
    fn test_max_files_cleanup() {
        let temp_dir = setup_temp_dir();
        let transport = DailyRotateFile::builder()
            .filename(temp_dir.path().join("test.log"))
            .date_pattern("%Y-%m-%d_%H-%M-%S")
            .max_files(2)
            .build()
            .expect("Failed to create transport");

        drive(transport, |writer| async move {
            for i in 0..5 {
                writer
                    .write(fe("info", format!("Message {}", i)))
                    .await
                    .expect("write");
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            writer.close().await.expect("close");
        });

        let files: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_file())
            .collect();

        assert_eq!(files.len(), 2, "Expected exactly 2 log files after cleanup");
    }

    /// Verifies `ingest_handle`: extract a handle, ingest a batch, confirm
    /// the entries land in the active file. (`X → DailyRotate` proxy target.)
    #[test]
    fn ingest_handle_appends_to_active_file() {
        use winston_transport::Ingestible as _;

        let temp_dir = setup_temp_dir();
        let log_path = temp_dir.path().join("ingest.log");
        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d")
            .build()
            .expect("build transport");

        let active = transport
            .rotation_handle()
            .active_path
            .read()
            .unwrap()
            .clone();
        let handle = transport.ingest_handle();

        futures::executor::block_on(async {
            handle
                .ingest(vec![
                    LogInfo::new("info", "ingested-1"),
                    LogInfo::new("warn", "ingested-2"),
                ])
                .await
                .expect("ingest");
        });
        drop(transport);

        let contents = std::fs::read_to_string(&active).unwrap();
        assert!(
            contents.contains("ingested-1"),
            "missing first: {contents:?}"
        );
        assert!(
            contents.contains("ingested-2"),
            "missing second: {contents:?}"
        );
    }

    /// Verifies that `rotation_handle().list_rotated_files()` returns every
    /// non-active log file produced by rotation, and that the active file
    /// (which is being written to) is excluded. The end-to-end shape:
    /// extract the handle, drive several rotations, list — confirm the
    /// listing matches the on-disk rotated files minus the active one.
    #[test]
    fn rotation_handle_lists_rotated_files() {
        let temp_dir = setup_temp_dir();
        let log_path = temp_dir.path().join("test.log");

        let transport = DailyRotateFile::builder()
            .filename(&log_path)
            .date_pattern("%Y-%m-%d_%H-%M-%S")
            .build()
            .expect("Failed to create transport");

        // Pull the handle off before the WritableStream consumes the transport.
        let rotation = transport.rotation_handle();

        // Force three rotations by writing across one-second boundaries.
        drive(transport, |writer| async move {
            writer.write(fe("info", "first")).await.expect("write");
            std::thread::sleep(std::time::Duration::from_secs(1));
            writer.write(fe("info", "second")).await.expect("write");
            std::thread::sleep(std::time::Duration::from_secs(1));
            writer.write(fe("info", "third")).await.expect("write");
            writer.close().await.expect("close");
        });

        // Three writes across two rotation boundaries → three log files on
        // disk (one per second). After `close()`, the most recently active
        // file is the third one.
        let on_disk: Vec<_> = fs::read_dir(temp_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .map(|e| e.path())
            .collect();
        assert_eq!(on_disk.len(), 3, "expected three rotated files on disk");

        // The handle should list two of those three — everything except the
        // last-active.
        let rotated = rotation.list_rotated_files().expect("list_rotated_files");
        assert_eq!(
            rotated.len(),
            2,
            "expected 2 rotated (non-active) files, got: {rotated:?}"
        );

        // None of the listed files should be the active path.
        let active = rotation.active_path.read().unwrap().clone();
        for path in &rotated {
            assert_ne!(path, &active, "list must exclude the active file");
        }
    }
}
