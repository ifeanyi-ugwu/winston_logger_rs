use chrono::{DateTime, Utc};
use logform::{FormattedEntry, LogInfo};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use winston_file::{is_at, is_deleted, is_in_place, report, LineWriter};
use winston_transport::{DynIngestHandle, Ingestible, Medium, Transport, TransportResult};

use crate::file_names::FileNames;
use crate::log_files::{Claim, LogFiles};

/// What [`DailyRotateFile::new`] takes. [`DailyRotateFile::builder`] fills in
/// the defaults.
pub struct DailyRotateFileOptions {
    /// Name the files are built from. It may include a directory.
    pub filename: PathBuf,
    /// [strftime pattern](chrono::format::strftime). A new file starts when its
    /// output changes. It must include the year and every unit from there down to
    /// the smallest one, and have no path separator.
    pub date_pattern: String,
    /// Files to keep, counting the current one. Empty files are not counted, and
    /// are deleted once their date has passed.
    pub max_files: Option<u32>,
    /// Bytes at which a new file starts. An entry of that size or more gets a
    /// file of its own.
    pub max_size: Option<u64>,
    /// Directory `filename` is resolved in, the working directory if `None`. An
    /// absolute `filename` ignores it.
    pub dirname: Option<PathBuf>,
    /// Compress a file with gzip once it is rotated.
    pub zipped_archive: bool,
    /// Take dates in UTC in place of local time.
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
/// If a write fails part way, as on a full disk, `log` still returns `Ok`. The
/// rest is held in memory and goes out with the next write or `flush` that
/// succeeds. A crash before then loses it. An ingest handle instead returns an
/// error and keeps none of the batch, part of which may be in the files.
///
/// An ingest handle also waits for the disk before it returns `Ok`, for each
/// batch and again wherever a batch is split between files, and returns an error
/// if that fails.
///
/// A new file is started when the rendered date changes, when the entry would
/// take a file that is not empty to `max_size`, or when the file was deleted or
/// renamed. Outside Unix, a deletion or rename is noticed only while nothing is
/// at the file's path. If the new file cannot be created, entries keep going to
/// the current one, the failure is reported on stderr, and the rotation is tried
/// again a second later. On Unix, with the current one deleted, `log` fails until
/// then. Compression and `max_files` retention run as part of a rotation, and
/// retention also when the transport is built.
///
/// The open file is shared with the ingest handles taken from the transport, so
/// their batches are subject to the same rotation and never split a line.
///
/// Give each logger its own filename, and each process too if `max_files` is set
/// or files are shipped. Retention and shipping treat a file that another logger
/// or process is writing to as rotated, and can delete it. An empty file is
/// spared until its date has passed.
pub struct DailyRotateFile {
    active: Arc<Mutex<ActiveFile>>,
    files: Arc<LogFiles>,
}

/// What a write owes its caller when the device takes only part of it.
#[derive(Clone, Copy)]
enum Delivery {
    /// The call is accepted and the writer holds the rest.
    Accept,
    /// The call fails and nothing is held, since the caller keeps its copy.
    Confirm,
}

struct ActiveFile {
    writer: LineWriter,
    options: DailyRotateFileOptions,
    files: Arc<LogFiles>,
    /// The rendered date the file was opened for.
    date: String,
    retry_at: Option<Instant>,
}

impl DailyRotateFile {
    /// Create the directory if it is missing, and a new file for the current date,
    /// numbered past every one in use for that date. A relative path is resolved
    /// against the working directory once, here.
    ///
    /// This also removes what an interrupted compression left behind and applies
    /// `max_files`, so **building a transport can delete old files**. Nothing is
    /// compressed before a rotation.
    ///
    /// Use this in place of the builder when the [`std::io::ErrorKind`] matters.
    ///
    /// # Errors
    ///
    /// [`InvalidInput`](std::io::ErrorKind::InvalidInput) if the filename does not end
    /// in a UTF-8 file name or the
    /// [date pattern](DailyRotateFileOptions::date_pattern) cannot be used. Otherwise
    /// the I/O error from resolving a relative path, creating the directory, listing it
    /// or creating the file. A failed cleanup or retention is reported on stderr and
    /// does not fail the call.
    pub fn new(options: DailyRotateFileOptions) -> std::io::Result<Self> {
        let now = Utc::now();
        let (files, file) = LogFiles::open(FileNames::new(&options)?, &now)?;
        if let Err(e) = files.recover() {
            report(format_args!(
                "Failed to clean up after an interrupted compression: {e}"
            ));
        }
        if let Some(max_files) = options.max_files {
            files.prune(max_files, &now);
        }

        Ok(DailyRotateFile {
            active: Arc::new(Mutex::new(ActiveFile {
                writer: LineWriter::new(file),
                date: files.names().date(&now),
                options,
                files: Arc::clone(&files),
                retry_at: None,
            })),
            files,
        })
    }

    /// The same as [`DailyRotateFileBuilder::new`].
    pub fn builder() -> DailyRotateFileBuilder {
        DailyRotateFileBuilder::new()
    }

    /// Extract a handle for observing rotation. Use it to list already-rotated
    /// (no longer active) log files for shipping/archiving — see
    /// [`DailyRotateRotationHandle::list_rotated_files`].
    ///
    /// Pull this off the transport before handing it to a Logger, which takes
    /// ownership of the transport.
    pub fn rotation_handle(&self) -> DailyRotateRotationHandle {
        DailyRotateRotationHandle {
            files: Arc::clone(&self.files),
        }
    }
}

impl ActiveFile {
    /// Write `lines`, rotating wherever one is due. Under [`Delivery::Accept`],
    /// `Err` means none of them was taken. Under [`Delivery::Confirm`], some of
    /// them may be in the files.
    fn write(
        &mut self,
        lines: impl IntoIterator<Item = String>,
        delivery: Delivery,
    ) -> std::io::Result<()> {
        let now = Utc::now();
        let date = self.files.names().date(&now);
        // The retention of another process can delete the file, and a later one
        // can take its name. Writes to it would still succeed.
        let in_place = is_in_place(self.writer.get_ref(), &self.files.active())?;
        if !in_place && !self.rotate(&now) && is_deleted(self.writer.get_ref())? {
            return Err(std::io::Error::other(
                "the log file was deleted and a new one could not be created",
            ));
        }
        let mut size = self.writer.get_ref().metadata()?.len();
        let mut chunk = String::new();
        let mut delivered = false;

        for line in lines {
            let length = line.len() as u64;
            // A new file would be as full as an empty one.
            let full = size > 0
                && self
                    .options
                    .max_size
                    .is_some_and(|max| size + length >= max);
            if (full || self.date != date)
                && self.write_chunk(&mut chunk, &mut delivered, delivery)?
                && self.rotate(&now)
            {
                size = 0;
            }
            size += length;
            chunk.push_str(&line);
        }
        self.write_chunk(&mut chunk, &mut delivered, delivery)?;
        Ok(())
    }

    /// Move `chunk` to the file and return whether the file has all of it.
    ///
    /// Under [`Delivery::Accept`], once an earlier chunk of the same call was
    /// `delivered`, the call can no longer be refused, and what does not fit
    /// stays with the writer.
    fn write_chunk(
        &mut self,
        chunk: &mut String,
        delivered: &mut bool,
        delivery: Delivery,
    ) -> std::io::Result<bool> {
        match delivery {
            // Synced per chunk: `rotate` only reports a failed sync.
            Delivery::Confirm => {
                self.writer.append_all(chunk.as_bytes())?;
                self.writer.sync()?;
            }
            Delivery::Accept if *delivered => self.writer.defer(chunk.as_bytes()),
            Delivery::Accept => {
                self.writer.append(chunk.as_bytes())?;
                *delivered = !chunk.is_empty();
            }
        }
        chunk.clear();
        Ok(self.writer.drain().is_ok())
    }

    /// Start a new file. On failure the current one stays in use.
    fn rotate(&mut self, now: &DateTime<Utc>) -> bool {
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        // Another file can have taken the name of one that was deleted.
        let active = self.files.active();
        let rotated_out = is_at(self.writer.get_ref(), &active)
            .unwrap_or(false)
            .then_some(active);
        let new_file = match self.writer.drain().and_then(|()| self.files.advance(now)) {
            Ok(file) => file,
            Err(e) => {
                self.retry_at = Some(Instant::now() + ROTATION_RETRY);
                report(format_args!(
                    "Failed to rotate log file, still writing to {}: {e}",
                    self.files.active().display()
                ));
                return false;
            }
        };
        self.retry_at = None;
        // The transport's next `flush` reaches only the new file. Some
        // filesystems reject a sync, which must not rule out rotation.
        if let Err(e) = self.writer.sync() {
            report(format_args!("Failed to sync a rotated log file: {e}"));
        }
        self.writer = LineWriter::new(new_file);
        self.date = self.files.names().date(now);

        if let Some(max_files) = self.options.max_files {
            self.files.prune(max_files, now);
        }
        if self.options.zipped_archive {
            self.files.compress_rotated(rotated_out.as_deref(), now);
        }
        true
    }
}

impl Transport for DailyRotateFile {
    const MEDIUM: Medium = Medium::Local;

    const BATCHED: bool = true;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        let line = format!("{entry}\n");
        self.active.lock().write([line], Delivery::Accept)?;
        Ok(())
    }

    async fn log_batch(&mut self, entries: Vec<FormattedEntry>) -> TransportResult<()> {
        let lines = entries.iter().map(|entry| format!("{entry}\n"));
        self.active.lock().write(lines, Delivery::Accept)?;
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
            self.active.lock().write(lines, Delivery::Confirm)?;
            Ok(())
        })
    }
}

/// Handle for finding and shipping rotated log files. It outlives the transport,
/// which the Logger consumes, so take it first.
///
/// [`ship_rotated_files`](crate::archive::ship_rotated_files) sends each rotated
/// file to another transport and deletes it.
pub struct DailyRotateRotationHandle {
    files: Arc<LogFiles>,
}

impl DailyRotateRotationHandle {
    /// Paths of the rotated files, plain or `.gz`, oldest first by the date and
    /// index in their name. The active file is left out, and so is one that is
    /// being compressed, pruned or shipped at the moment. A file that another
    /// process with the same filename is writing to is listed like any other,
    /// unless it is empty: an empty file is left out until its date has passed.
    ///
    /// A listed file can still be compressed or pruned before the caller opens
    /// it. `ship_rotated_files` reserves each file against that.
    pub fn list_rotated_files(&self) -> std::io::Result<Vec<PathBuf>> {
        self.files.rotated()
    }

    pub(crate) fn claim(&self, path: &std::path::Path) -> Option<Claim> {
        self.files.claim(path)
    }
}

/// Sets the options of a [`DailyRotateFile`]. Only the filename is required.
///
/// By default the date pattern is `%Y-%m-%d`, dates are local, the directory is the
/// working directory, and nothing is compressed. Files have no size limit and old
/// ones are kept. Nothing is checked or created before [`build`](Self::build).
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
    /// A builder with the [defaults](DailyRotateFileBuilder) and no filename.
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

    /// Required. The name the files are built from, to which the date and a number are
    /// added: `app.log` gives `app.log.2026-01-31`, then `app.log_1.2026-01-31`. It
    /// must end in a UTF-8 file name. It may include a directory, which is resolved
    /// inside [`dirname`](Self::dirname), and an absolute path ignores `dirname`.
    pub fn filename<T: Into<PathBuf>>(mut self, filename: T) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// The strftime pattern for the date in the name, `%Y-%m-%d` by default. It also
    /// sets how often a file starts: `%Y-%m-%d_%H` gives one per hour.
    /// [`DailyRotateFileOptions::date_pattern`] has the rules. In addition, `%p` must
    /// accompany a 12-hour `%I`, and `%Z` needs [`utc`](Self::utc). A pattern that
    /// breaks them fails at [`build`](Self::build).
    pub fn date_pattern<T: Into<String>>(mut self, pattern: T) -> Self {
        self.date_pattern = pattern.into();
        self
    }

    /// The number of files to keep, counting the current one. By default all are kept.
    /// This counts files, not days: with [`max_size`](Self::max_size), one day can use
    /// several.
    ///
    /// It is applied when the transport is built and at each rotation, also to files
    /// left by earlier runs. `0` behaves as `1`, since the current file is always kept.
    /// A `.gz` file counts, a `.torn` file does not. Empty rotated files do not count,
    /// and are deleted once their date has passed.
    pub fn max_files(mut self, count: u32) -> Self {
        self.max_files = Some(count);
        self
    }

    /// The size in bytes, before compression, at which a new file starts. There is no
    /// limit by default.
    ///
    /// A new file starts before an entry that would bring a file that is not empty to
    /// `size` or past it, counting the newline, so a file stays below `size`. An entry
    /// of `size` or more gets a file of its own, and `0` gives every entry its own
    /// file. The limit is exceeded while a new file cannot be created.
    pub fn max_size(mut self, size: u64) -> Self {
        self.max_size = Some(size);
        self
    }

    /// The directory the [`filename`](Self::filename) is resolved in, the working
    /// directory by default. An absolute filename ignores it. A missing directory is
    /// created, with its parents, when the transport is built and at each rotation.
    pub fn dirname<T: Into<PathBuf>>(mut self, dirname: T) -> Self {
        self.dirname = Some(dirname.into());
        self
    }

    /// Whether to gzip a file to `<name>.gz` and delete the original as part of the
    /// rotation. Off by default. Compression runs inside the write that rotates, and
    /// nothing is written to the new file until it is done.
    ///
    /// A file left by an earlier run is not compressed at startup, but at the first
    /// rotation after its date has passed. Empty files are not compressed. A failure is
    /// reported on stderr and leaves the file as it is, to be tried again at a rotation
    /// after its date has passed.
    pub fn zipped_archive(mut self, zipped: bool) -> Self {
        self.zipped_archive = zipped;
        self
    }

    /// Whether dates are taken in UTC. The default is `false`, for local time.
    /// This decides both the date in the name and when it changes, at UTC or local
    /// midnight for a daily pattern. It is needed for `%Z` in the date pattern. It does
    /// not affect timestamps inside entries, which come from the format.
    ///
    /// When local clocks go back, files started in the repeated time keep the last
    /// date before the change and are numbered on, so that names stay in order. A new
    /// file still starts whenever the pattern's output changes. With `%z` in the
    /// pattern, such a name can also show the offset from before the change. UTC dates
    /// avoid this.
    pub fn utc(mut self, utc: bool) -> Self {
        self.utc = utc;
        self
    }

    /// Create the transport, with the effects of [`DailyRotateFile::new`], which
    /// include deleting old files.
    ///
    /// # Errors
    ///
    /// `Filename is required` if none was set. Otherwise `Failed to open log file:`
    /// followed by the cause, for whatever [`DailyRotateFile::new`] returns.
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
    use std::fs::{self, File};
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

    /// With a pattern of one second, an empty file is left as well if a second
    /// passes before the first write.
    fn files_with_entries(dir: &std::path::Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.metadata().unwrap().len() > 0)
            .collect()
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
        let log_file = active.files.active();

        // A read-only descriptor stands in for a full disk: every write fails.
        active.writer = LineWriter::new(File::open(&log_file).unwrap());
        active.writer.defer(b"accepted\n");
        assert!(active
            .write(["refused\n".to_owned()], Delivery::Accept)
            .is_err());
        assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 1);

        assert_eq!(active.files.active(), log_file);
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

        let files = files_with_entries(temp_dir.path());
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

        let active = transport.files.active();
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

    #[test]
    fn ingest_syncs_before_returning() {
        use winston_transport::Ingestible as _;

        let temp_dir = setup_temp_dir();
        let transport = DailyRotateFile::builder()
            .filename(temp_dir.path().join("sync.log"))
            .build()
            .expect("build transport");
        let handle = transport.ingest_handle();

        let before = winston_file::syncs_on_this_thread();
        futures::executor::block_on(handle.ingest(vec![LogInfo::new("info", "one")])).unwrap();

        assert_eq!(winston_file::syncs_on_this_thread() - before, 1);
    }

    /// A sync per chunk and one per rotation. A single sync at the end would
    /// leave the earlier files to `rotate`, which does not fail the call.
    #[test]
    fn ingest_syncs_each_file_of_a_split_batch() {
        use winston_transport::Ingestible as _;

        let temp_dir = setup_temp_dir();
        let transport = DailyRotateFile::builder()
            .filename(temp_dir.path().join("split.log"))
            .max_size(0)
            .build()
            .expect("build transport");
        let handle = transport.ingest_handle();
        let batch = ["one", "two", "three"].map(|m| LogInfo::new("info", m));

        let before = winston_file::syncs_on_this_thread();
        futures::executor::block_on(handle.ingest(batch.into())).unwrap();

        assert_eq!(winston_file::syncs_on_this_thread() - before, 5);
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

        // The last file is still the active one after `close()`.
        let on_disk = files_with_entries(temp_dir.path());
        assert_eq!(on_disk.len(), 3, "{on_disk:?}");
        let rotated = rotation.list_rotated_files().expect("list_rotated_files");
        let listed = on_disk.iter().filter(|path| rotated.contains(path));
        assert_eq!(listed.count(), 2, "{rotated:?}");

        // None of the listed files should be the active path.
        let active = rotation.files.active();
        for path in &rotated {
            assert_ne!(path, &active, "list must exclude the active file");
        }
    }
}
