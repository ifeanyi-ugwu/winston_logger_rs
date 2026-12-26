//! A transport that appends log entries to one file, which can be queried back.
//!
//! The file grows without limit, and a query reads it from the start. For a new
//! file per day or per size, use `winston_daily_rotate_file`.
//!
//! [`FileTransport`] is the transport, which `winston` re-exports as
//! `winston::transports::File`. Its docs cover durability and the limits on sharing
//! a file between processes. To query it through a `Logger`, register it with
//! `LoggerTransport::queryable`.
//!
//! [`FileTransport::rotate_handle`] gives a [`FileRotateHandle`], which renames the
//! file and drains the old one as a [`FileDrain`]. Take it before the logger takes
//! the transport. [`FileSource`] reads any JSON-lines log, including one that no
//! transport wrote.
//!
//! Queries see only JSON lines with string `level` and `message` fields.
//! [`LogQuery::new`](winston_transport::LogQuery::new) selects the 50 newest
//! entries of the last 24 hours, so an entry without a `timestamp` field falls
//! outside it. A format such as `timestamp().finalize(json())` provides all three.
//! [`LogQuery::all`](winston_transport::LogQuery::all) has no time window.
//!
//! ```
//! use logform::{json, timestamp, FinalizeExt, LogInfo};
//! use winston_file::FileTransport;
//! use winston_transport::{LogQuery, Queryable, Transport};
//!
//! # futures::executor::block_on(async {
//! let path = std::env::temp_dir().join("winston-file-docs.log");
//! # let _ = std::fs::remove_file(&path);
//! let mut file = FileTransport::builder().filename(&path).try_build()?;
//!
//! let format = timestamp().finalize(json());
//! let entry = LogInfo::new("warn", "disk space low");
//! file.log(format.apply(entry).unwrap()).await?;
//!
//! let query = LogQuery::new().levels(vec!["warn"]);
//! let mut found = file.query_handle().query(&query)?;
//! assert_eq!(found.next_dyn().await?.unwrap().message, "disk space low");
//! file.close().await?;
//! # std::fs::remove_file(&path)?;
//! # Ok::<(), winston_transport::TransportError>(())
//! # }).unwrap();
//! ```

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use dateparser::parse;
use logform::{FormattedEntry, LogInfo};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use winston_transport::{
    DynIngestHandle, DynQueryHandle, DynQuerySource, Ingestible, LogQuery, Medium, Order,
    QuerySource, Queryable, Transport, TransportError, TransportResult,
};
use winston_transport::{EntryView, record_filter::Filter};

mod line_reader;
mod line_writer;
mod side_file;

#[doc(hidden)]
pub use line_reader::Span;
#[doc(hidden)]
pub use line_writer::LineWriter;
#[cfg(any(test, feature = "test-sync-count"))]
#[doc(hidden)]
pub use line_writer::syncs_on_this_thread;
#[doc(hidden)]
pub use side_file::{create_beside, set_aside};

pub use line_reader::MAX_LINE;
use line_reader::{Line, LineReader};

/// Write a problem to stderr. Unlike `eprintln!` this does not panic when stderr
/// is a pipe nobody reads any more, which must not take logging down with it.
#[doc(hidden)]
pub fn report(message: std::fmt::Arguments) {
    let _ = writeln!(io::stderr(), "{message}");
}

/// Whether `path` still leads to the open `file`. Another process can have
/// renamed or deleted it, and put a different file there.
#[doc(hidden)]
#[cfg(unix)]
pub fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let there = match std::fs::metadata(path) {
        Ok(there) => there,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let open = file.metadata()?;
    Ok((there.dev(), there.ino()) == (open.dev(), open.ino()))
}

#[doc(hidden)]
#[cfg(not(unix))]
pub fn is_at(_file: &File, path: &Path) -> io::Result<bool> {
    path.try_exists()
}

/// Whether nothing leads to `file` any more, so that what is written to it is
/// lost.
#[doc(hidden)]
#[cfg(unix)]
pub fn is_deleted(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    Ok(file.metadata()?.nlink() == 0)
}

#[doc(hidden)]
#[cfg(not(unix))]
pub fn is_deleted(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Whether writes to `file` can still be found through `path`.
///
/// If `path` cannot be read, for example because its directory became
/// unreadable, that depends on whether the file itself still exists.
#[doc(hidden)]
pub fn is_in_place(file: &File, path: &Path) -> io::Result<bool> {
    is_at(file, path).or_else(|_| is_deleted(file).map(|deleted| !deleted))
}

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

/// Read-only handle the Logger keeps after the transport has moved into its
/// worker. Holds the file path and opens a fresh `FileSource` per query.
struct FileQueryHandle {
    path: PathBuf,
}

impl DynQueryHandle for FileQueryHandle {
    fn query(&self, options: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
        Ok(Box::new(FileSource::open(&self.path, options.clone())?))
    }
}

/// Handle for atomically rotating the live file out of the way and reading
/// its contents.
///
/// The intended flow is the destructive-proxy pattern: rotate, drain the
/// renamed file into another sink (HTTP, MongoDB, …) via its `ingest_handle`,
/// then delete. See [`Self::rotate_and_drain`].
pub struct FileRotateHandle {
    writer: Arc<Mutex<LineWriter>>,
    path: PathBuf,
}

impl FileRotateHandle {
    /// Atomically rename the active file out of the way and open the renamed
    /// (now-frozen) file as a query source. The live writer
    /// continues uninterrupted at the original path — its internal file
    /// handle is swapped to a fresh file at the same path inside the same
    /// critical section as the rename, so no entries straddle the boundary.
    ///
    /// Returns a [`FileDrain`] holding the renamed path and the source.
    /// Drain the source (see `winston_transport::proxy::pipe_to_ingest`, or
    /// `winston_streams::readable` for a `ReadableStream`), then delete the
    /// renamed file, or keep it. [`FileDrain::into_parts`] gives its path.
    ///
    /// Lines that are not log entries, such as one a crash cut short, are first
    /// saved beside the renamed file, see [`FileDrain::open`].
    ///
    /// # Failure modes
    ///
    /// - The rename or the reopen could fail (disk full, permissions, …).
    ///   In that case the live writer is unchanged — no data lost. If the
    ///   reopen fails and the rename cannot be undone, the writer may go on
    ///   appending to the renamed file; the error says so.
    /// - The renamed file could conflict with an existing file. The renamed
    ///   path includes a timestamp + counter to make this practically
    ///   impossible.
    /// - After the rename, the file could fail to be opened, or its lines that
    ///   are not entries to be saved. It is then left for
    ///   [`Self::list_pending_drains`], and nothing has been yielded from it.
    pub fn rotate_and_drain(&self) -> std::io::Result<FileDrain> {
        let renamed_path = {
            let mut writer = self.writer.lock();
            // Entries still held go to the file they were accepted for.
            writer.drain()?;
            // The transport's next `flush` reaches only the new file. Some
            // filesystems reject a sync, which must not rule out rotation.
            let _ = writer.sync();
            let renamed = unique_renamed_path(&self.path)?;
            std::fs::rename(&self.path, &renamed)?;
            // Reopen at the original path so the live writer keeps going.
            // If this fails, the original path is now empty and the live
            // writer's still-open handle refers to the renamed inode — roll
            // the rename back so the path and the handle agree again.
            let new_file = match OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                Ok(f) => f,
                Err(open_err) => {
                    if let Err(rollback_err) = std::fs::rename(&renamed, &self.path) {
                        return Err(std::io::Error::other(format!(
                            "rotate_and_drain: reopen of {} failed ({open_err}) and \
                                 rollback rename {} -> {} also failed ({rollback_err}); \
                                 the live writer is now appending to {}, which is no longer \
                                 at the configured path",
                            self.path.display(),
                            renamed.display(),
                            self.path.display(),
                            renamed.display(),
                        )));
                    }
                    return Err(open_err);
                }
            };
            *writer = LineWriter::new(new_file);
            renamed
        };

        FileDrain::open(renamed_path)
    }

    /// List the files renamed by [`Self::rotate_and_drain`] that are still
    /// beside the log. These are the ones a crash or an error left behind, and
    /// also any that are being drained now or that the caller kept. The live
    /// writer has moved on to a fresh file at the original path, unless
    /// `rotate_and_drain` reported that it could not.
    ///
    /// Startup-recovery pattern: after building the transport but before
    /// handing it to a Logger, call this, re-ship each file via
    /// [`FileDrain::open`] + your target's `ingest_handle`, and delete it on
    /// success — so a crash mid-`rotate_and_drain` doesn't strand data.
    ///
    /// Returned in arbitrary order. Caveat — multi-process: if two processes
    /// proxy the same file, each could pick up the other's in-flight drain
    /// and double-ship it. Don't run two destructive proxies on one file.
    pub fn list_pending_drains(&self) -> std::io::Result<Vec<PathBuf>> {
        let stem = self
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("log");
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        let prefix = format!("{stem}.drain-");
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|s| s.to_str())
                && name.strip_prefix(&prefix).is_some_and(is_drain_suffix)
            {
                out.push(p);
            }
        }
        Ok(out)
    }
}

/// Outcome of [`FileRotateHandle::rotate_and_drain`]. Holds the renamed
/// (frozen) file path and an opened source over its contents. Typical usage:
/// split into parts, drain the source, then `remove_file(&path)`.
pub struct FileDrain {
    path: PathBuf,
    source: Box<dyn DynQuerySource>,
    side_file: Option<PathBuf>,
}

impl FileDrain {
    /// Open a file that no transport writes to any more, to be drained and then
    /// deleted.
    ///
    /// Lines that are not log entries would be deleted unread, so they are first
    /// saved in `<path>.torn`, or `<path>.torn.<n>` if that name is taken (see
    /// [`side_file`](Self::side_file)), and the source passes over them. If they
    /// cannot be saved this fails before any entry is yielded. Opening the file
    /// again saves them only once. A line longer than [`MAX_LINE`] counts as not
    /// an entry.
    pub fn open(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        let lines = non_entry_lines(BufReader::new(File::open(&path)?))?;
        let side_file = if lines.is_empty() {
            None
        } else {
            Some(set_aside(&path, || File::open(&path), &lines)?)
        };
        Ok(Self {
            source: Box::new(FileSource::open(&path, LogQuery::all())?),
            path,
            side_file,
        })
    }

    /// Where the lines that are not log entries were saved, if there were any.
    pub fn side_file(&self) -> Option<&Path> {
        self.side_file.as_deref()
    }

    /// Path of the renamed file on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Split into the renamed path and the source. Use this when you want to
    /// drain the source and then delete the file yourself (the common case).
    pub fn into_parts(self) -> (PathBuf, Box<dyn DynQuerySource>) {
        (self.path, self.source)
    }

    /// Discard the (possibly unread) source and delete the renamed file in
    /// one shot. Convenience for "I just want to drop the rotated logs."
    pub fn discard(self) -> std::io::Result<()> {
        drop(self.source);
        std::fs::remove_file(&self.path)
    }
}

/// The parts of a log that hold neither entries nor blank lines.
#[doc(hidden)]
pub fn non_entry_lines(log: impl BufRead) -> io::Result<Vec<Span>> {
    let mut reader = LineReader::new(log);
    let mut found: Vec<Span> = Vec::new();
    while let Some(line) = reader.next_line()? {
        if line.is_blank() || line.is_entry() {
            continue;
        }
        match found.last_mut() {
            // A log in another format is one part, not one per line.
            Some(last) if last.start + last.len == line.span.start => last.len += line.span.len,
            _ => found.push(line.span),
        }
    }
    Ok(found)
}

impl Line<'_> {
    fn is_blank(&self) -> bool {
        self.text.is_some_and(|text| text.trim_ascii().is_empty())
    }

    fn is_entry(&self) -> bool {
        self.text
            .is_some_and(|text| parse_log_entry(text).is_some())
    }
}

/// Whether `suffix` is the `<timestamp>-<counter>` that [`unique_renamed_path`]
/// generates.
fn is_drain_suffix(suffix: &str) -> bool {
    const TIMESTAMP_DIGITS: usize = "YYYYmmddHHMMSS".len() + "nnnnnnnnn".len();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    suffix.split_once('-').is_some_and(|(timestamp, counter)| {
        timestamp.len() == TIMESTAMP_DIGITS && digits(timestamp) && digits(counter)
    })
}

/// Produce a never-before-seen path adjacent to `path`. Uses a nanosecond
/// timestamp + a small counter so concurrent calls don't collide.
fn unique_renamed_path(path: &Path) -> std::io::Result<PathBuf> {
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("log");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let ts = chrono::Utc::now().format("%Y%m%d%H%M%S%f").to_string();
    for counter in 0u32..1000 {
        let candidate = parent.join(format!("{stem}.drain-{ts}-{counter}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not find a unique renamed path after 1000 attempts",
    ))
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

/// Reads a JSON-lines log file, yielding the entries that match a query.
///
/// File order is taken as time order. An ascending query streams, reading one
/// line at a time as it is pulled. A descending query reads the whole file
/// before its first entry, holding the newest `start + limit` matches, which is
/// every match when there is no limit.
pub struct FileSource {
    reader: Option<LineReader<Box<dyn BufRead + Send>>>,
    query: LogQuery,
    predicate: Filter,
    /// Matches still to pass over for `query.start`.
    skip: usize,
    /// Entries still to yield under `query.limit`.
    remaining: usize,
    /// The matches of a descending query, newest first. None until read.
    newest: Option<VecDeque<LogInfo>>,
    lines_read: usize,
    reject_unparseable: bool,
}

impl FileSource {
    /// Open `path` as a streaming source filtered by `query`. Used directly
    /// by callers that need to read JSON-lines-formatted log files outside
    /// the `FileTransport` lifecycle — e.g. shipping rotated files into a
    /// remote target.
    pub fn open(path: impl AsRef<Path>, query: LogQuery) -> std::io::Result<Self> {
        let file = File::open(path.as_ref())?;
        Ok(Self::from_reader(Box::new(BufReader::new(file)), query))
    }

    /// Build a source over an arbitrary line reader. Useful when the bytes
    /// aren't a plain file — e.g. wrap a `flate2::read::GzDecoder` to read a
    /// gzipped rotated log file. Here the lines are in memory:
    ///
    /// ```
    /// use std::io::Cursor;
    /// use winston_file::FileSource;
    /// use winston_transport::{LogQuery, QuerySource};
    ///
    /// let lines = Cursor::new(r#"{"level":"info","message":"ready"}"#);
    /// let mut source = FileSource::from_reader(Box::new(lines), LogQuery::all());
    /// let entry = futures::executor::block_on(source.next())?.unwrap();
    /// assert_eq!(entry.message, "ready");
    /// # Ok::<(), winston_transport::TransportError>(())
    /// ```
    pub fn from_reader(reader: Box<dyn BufRead + Send>, query: LogQuery) -> Self {
        Self {
            reader: Some(LineReader::new(reader)),
            predicate: query.predicate(),
            skip: query.start.unwrap_or(0),
            remaining: query.limit.unwrap_or(usize::MAX),
            query,
            newest: None,
            lines_read: 0,
            reject_unparseable: false,
        }
    }

    /// Fail on the first line that is not a JSON object with string `level`
    /// and `message` fields, in place of skipping it. Blank lines are still
    /// skipped. Use it when the file is deleted once read, since a skipped line
    /// is deleted unread. [`FileDrain`] saves such lines beforehand instead.
    pub fn reject_unparseable(mut self) -> Self {
        self.reject_unparseable = true;
        self
    }
}

impl FileSource {
    /// The next line that matches the query, ignoring `start` and `limit`.
    fn next_match(&mut self) -> TransportResult<Option<LogInfo>> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(None);
        };

        while let Some(line) = reader.next_line()? {
            self.lines_read += 1;

            let Some(entry) = line.text.and_then(parse_log_entry) else {
                if self.reject_unparseable && !line.is_blank() {
                    let line_number = self.lines_read;
                    self.reader = None;
                    // The line itself is left out: log content can be sensitive.
                    return Err(TransportError::other(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("line {line_number} is not a log entry"),
                    )));
                }
                continue;
            };
            if within_window(&self.query, &entry) && self.predicate.matches(&EntryView(&entry)) {
                return Ok(Some(entry));
            }
        }
        self.reader = None;
        Ok(None)
    }

    fn read_newest(&mut self) -> TransportResult<VecDeque<LogInfo>> {
        let kept = self.skip.saturating_add(self.remaining);
        let mut newest = VecDeque::new();
        while let Some(entry) = self.next_match()? {
            newest.push_front(entry);
            newest.truncate(kept);
        }
        newest.drain(..self.skip.min(newest.len()));
        Ok(newest)
    }

    fn next_selected(&mut self) -> TransportResult<Option<LogInfo>> {
        match self.query.order {
            Order::Ascending => loop {
                let entry = self.next_match()?;
                if entry.is_none() || self.skip == 0 {
                    return Ok(entry);
                }
                self.skip -= 1;
            },
            Order::Descending => {
                if self.newest.is_none() {
                    self.newest = Some(self.read_newest()?);
                }
                Ok(self.newest.as_mut().and_then(VecDeque::pop_front))
            }
        }
    }
}

impl QuerySource for FileSource {
    async fn next(&mut self) -> TransportResult<Option<LogInfo>> {
        let entry = if self.remaining == 0 {
            None
        } else {
            self.next_selected()?
        };
        let Some(entry) = entry else {
            self.reader = None;
            return Ok(None);
        };
        self.remaining -= 1;
        Ok(Some(if self.query.fields.is_empty() {
            entry
        } else {
            project_fields(entry, &self.query.fields)
        }))
    }
}

/// Takes bytes, not a `str`: a line that is not UTF-8 is one bad line, and must
/// not end the read.
fn parse_log_entry(line: &[u8]) -> Option<LogInfo> {
    let parsed: Value = serde_json::from_slice(line).ok()?;
    let level = parsed["level"].as_str()?;
    let message = parsed["message"].as_str()?;
    let meta = parsed
        .as_object()?
        .iter()
        .filter_map(|(k, v)| {
            if k != "level" && k != "message" {
                Some((k.clone(), v.clone()))
            } else {
                None
            }
        })
        .collect::<HashMap<_, _>>();
    Some(LogInfo::from_parts(level, message, meta))
}

fn extract_timestamp(entry: &LogInfo) -> Option<DateTime<Utc>> {
    entry.meta.get("timestamp").and_then(|value| match value {
        Value::String(ts) => parse(ts).ok().map(|dt| dt.with_timezone(&Utc)),
        _ => None,
    })
}

fn within_window(query: &LogQuery, entry: &LogInfo) -> bool {
    if let Some(from) = query.from {
        match extract_timestamp(entry) {
            Some(ts) if ts >= from => {}
            _ => return false,
        }
    }
    if let Some(until) = query.until {
        match extract_timestamp(entry) {
            Some(ts) if ts <= until => {}
            _ => return false,
        }
    }
    true
}

fn project_fields(entry: LogInfo, fields: &[String]) -> LogInfo {
    let wanted = |name: &str| fields.iter().any(|field| field == name);
    LogInfo::from_parts(
        if wanted("level") {
            entry.level
        } else {
            String::new()
        },
        if wanted("message") {
            entry.message
        } else {
            String::new()
        },
        entry
            .meta
            .into_iter()
            .filter(|(key, _)| wanted(key))
            .collect::<logform::Meta>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use logform::{FinalizeExt, json, timestamp};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::{TransportSink, readable};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn unique_path(stem: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "winston_file_{stem}_{}_{n}.log",
            std::process::id()
        ))
    }

    fn json_log(level: &str, msg: &str) -> FormattedEntry {
        let log = LogInfo::new(level, msg);
        timestamp().finalize(json()).apply(log).unwrap()
    }

    fn thread_spawner<F>(fut: F) -> std::thread::JoinHandle<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        std::thread::spawn(move || futures::executor::block_on(fut))
    }

    #[test]
    fn writes_through_writable_stream() {
        let path = unique_path("write");
        let _ = std::fs::remove_file(&path);

        let transport = FileTransport::builder().filename(&path).build();
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(thread_spawner);

        futures::executor::block_on(async {
            let (_locked, writer) = stream.get_writer().expect("get_writer");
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
                let (_locked, writer) = stream.get_writer().expect("get_writer");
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
            let (_locked, reader) = read_stream.get_reader().expect("get_reader");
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

    /// End-to-end destructive proxy: write some entries, rotate, drain the
    /// renamed file, delete it, then keep writing — the new entries land in
    /// a fresh active file at the original path with no stale data carried
    /// over.
    #[test]
    fn rotate_and_drain_freezes_and_reopens_atomically() {
        let path = unique_path("rotate");
        let _ = std::fs::remove_file(&path);

        // Build the transport + grab the rotate handle BEFORE the
        // WritableStream consumes it. (Same pattern as query/ingest handles.)
        let transport = FileTransport::builder().filename(&path).build();
        let rotate = transport.rotate_handle();

        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(thread_spawner);
        let (_locked, writer) = stream.get_writer().expect("get_writer");

        // Phase 1: write two entries, then rotate.
        futures::executor::block_on(async {
            writer
                .write(json_log("info", "before-rotate-1"))
                .await
                .unwrap();
            writer
                .write(json_log("info", "before-rotate-2"))
                .await
                .unwrap();
        });

        let drain = rotate.rotate_and_drain().expect("rotate_and_drain");
        let (renamed_path, drain_source) = drain.into_parts();
        let drain_stream = readable(drain_source, thread_spawner);

        let drained: Vec<LogInfo> = futures::executor::block_on(async {
            let (_locked_r, reader) = drain_stream.get_reader().expect("get_reader");
            let mut out = Vec::new();
            while let Some(entry) = reader.read().await.expect("read") {
                out.push(entry);
            }
            out
        });
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].message, "before-rotate-1");
        assert_eq!(drained[1].message, "before-rotate-2");

        // Delete the renamed file once we're done with its contents.
        assert!(renamed_path.exists(), "renamed file should exist on disk");
        std::fs::remove_file(&renamed_path).expect("remove renamed file");
        assert!(!renamed_path.exists(), "renamed file should be deleted");

        // Phase 2: live writer keeps going at the original path.
        futures::executor::block_on(async {
            writer
                .write(json_log("warn", "after-rotate"))
                .await
                .unwrap();
            writer.close().await.unwrap();
        });

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("after-rotate"),
            "active file should contain post-rotate entries: {after:?}"
        );
        assert!(
            !after.contains("before-rotate"),
            "active file should NOT contain pre-rotate entries (those were drained)"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Verifies `list_pending_drains`: after a `rotate_and_drain` whose
    /// `FileDrain` we deliberately *don't* clean up (simulating a crash),
    /// the renamed file is discoverable for startup recovery; once we delete
    /// it the list is empty again.
    #[test]
    fn list_pending_drains_finds_orphaned_drain_files() {
        let path = unique_path("orphan");
        let _ = std::fs::remove_file(&path);

        let transport = FileTransport::builder().filename(&path).build();
        let rotate = transport.rotate_handle();
        let stream = WritableStream::builder(TransportSink(transport))
            .strategy(CountQueuingStrategy::new(8))
            .spawn(thread_spawner);
        let (_locked, writer) = stream.get_writer().expect("get_writer");
        futures::executor::block_on(async {
            writer.write(json_log("info", "stranded")).await.unwrap();
        });

        // Rotate, but drop the FileDrain without draining/deleting it —
        // this is the "crashed mid-ship" state.
        let drain = rotate.rotate_and_drain().expect("rotate");
        let orphan_path = drain.path().to_path_buf();
        drop(drain);
        assert!(orphan_path.exists());

        // Startup recovery would call this:
        let pending = rotate.list_pending_drains().expect("list_pending_drains");
        assert_eq!(pending, vec![orphan_path.clone()]);

        // After cleanup, nothing pending.
        std::fs::remove_file(&orphan_path).unwrap();
        assert!(
            rotate
                .list_pending_drains()
                .expect("list_pending_drains")
                .is_empty()
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Verifies `ingest_handle`: extract a handle, ingest a batch, confirm
    /// the entries land in the file. Mirrors the legacy `Proxy::ingest`
    /// use case (out-of-band batch acceptance).
    #[test]
    fn rotate_and_drain_yields_every_entry_in_the_file() {
        let path = unique_path("drain_all");
        let mut lines = vec![
            r#"{"level":"info","message":"old","timestamp":"2000-01-01T00:00:00Z"}"#.to_string(),
            r#"{"level":"info","message":"untimed"}"#.to_string(),
        ];
        lines.extend((0..100).map(|i| format!(r#"{{"level":"info","message":"{i}"}}"#)));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let rotate = FileTransport::builder()
            .filename(&path)
            .build()
            .rotate_handle();
        let (renamed, mut source) = rotate.rotate_and_drain().unwrap().into_parts();

        let mut drained = 0;
        while futures::executor::block_on(source.next_dyn())
            .unwrap()
            .is_some()
        {
            drained += 1;
        }
        assert_eq!(drained, lines.len());

        let _ = std::fs::remove_file(&renamed);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_drain_saves_lines_that_are_not_entries_and_yields_the_rest() {
        let path = unique_path("drain_bad");
        std::fs::write(
            &path,
            "{\"level\":\"info\",\"message\":\"a\"}\n\nplain\ntext\n\
             {\"level\":\"info\",\"message\":\"b\"}\n\0\0",
        )
        .unwrap();
        let rotate = FileTransport::builder()
            .filename(&path)
            .build()
            .rotate_handle();

        let first = rotate.rotate_and_drain().unwrap();
        let side_file = first.side_file().unwrap().to_owned();
        // A drain that is interrupted is opened again, by a later process.
        let (renamed, _) = first.into_parts();
        assert_eq!(
            rotate.list_pending_drains().unwrap(),
            std::slice::from_ref(&renamed)
        );
        let again = FileDrain::open(&renamed).unwrap();
        assert_eq!(again.side_file(), Some(&*side_file));

        assert_eq!(drained(again).unwrap(), ["a", "b"]);
        assert_eq!(std::fs::read(&side_file).unwrap(), b"plain\ntext\n\0\0\n");
        let _ = std::fs::remove_file(&side_file);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn a_drain_yields_nothing_while_its_bad_lines_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_path("unsaved_dir");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("app.log.drain");
        std::fs::write(&path, "{\"level\":\"info\",\"message\":\"a\"}\nbad\n").unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o555);
        let refused = FileDrain::open(&path).is_err();
        set_mode(0o755);
        let drained = drained(FileDrain::open(&path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused);
        assert_eq!(drained.unwrap(), ["a"]);
    }

    #[test]
    fn a_line_too_long_for_an_entry_does_not_stop_a_drain() {
        let path = unique_path("long_line");
        let long = vec![b'x'; 4 * MAX_LINE];
        std::fs::write(&path, &long).unwrap();
        let mut transport = FileTransport::builder().filename(&path).build();
        futures::executor::block_on(transport.log(json_log("info", "after"))).unwrap();

        let drain = transport.rotate_handle().rotate_and_drain().unwrap();
        let side_file = drain.side_file().unwrap().to_owned();
        assert_eq!(drained(drain).unwrap(), ["after"]);
        assert_eq!(
            std::fs::metadata(&side_file).unwrap().len(),
            long.len() as u64 + 1
        );
        let _ = std::fs::remove_file(&side_file);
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

    #[test]
    fn a_source_applies_the_query_filter_before_limit() {
        let lines = [
            r#"{"level":"info","message":"a","user":{"age":10}}"#,
            r#"{"level":"info","message":"b","user":{"age":40}}"#,
            r#"{"level":"info","message":"c","user":{"age":50}}"#,
        ]
        .join("\n");
        let query = LogQuery::all()
            .limit(1)
            .filter(winston_transport::record_filter::field("user.age").gt(18));
        let mut source = FileSource::from_reader(Box::new(std::io::Cursor::new(lines)), query);

        futures::executor::block_on(async {
            let first = QuerySource::next(&mut source).await.unwrap().unwrap();
            assert_eq!(first.message, "b");
            assert!(QuerySource::next(&mut source).await.unwrap().is_none());
        });
    }

    fn messages(lines: impl AsRef<[u8]>, query: LogQuery) -> Vec<String> {
        let reader = std::io::Cursor::new(lines.as_ref().to_vec());
        let mut source = FileSource::from_reader(Box::new(reader), query);
        futures::executor::block_on(async {
            let mut messages = Vec::new();
            while let Some(entry) = QuerySource::next(&mut source).await.unwrap() {
                messages.push(entry.message);
            }
            messages
        })
    }

    #[test]
    fn a_descending_query_pages_from_the_newest_match() {
        let lines = ["a", "b", "c", "d", "e"]
            .map(|m| format!(r#"{{"level":"info","message":"{m}"}}"#))
            .join("\n");
        let newest = || LogQuery::all().order(Order::Descending);

        assert_eq!(messages(&lines, newest()), ["e", "d", "c", "b", "a"]);
        assert_eq!(messages(&lines, newest().limit(2)), ["e", "d"]);
        assert_eq!(messages(&lines, newest().start(1).limit(2)), ["d", "c"]);
        assert_eq!(messages(&lines, newest().start(4)), ["a"]);
        assert!(messages(&lines, newest().start(9).limit(2)).is_empty());
        assert!(messages(&lines, newest().limit(0)).is_empty());
    }

    #[test]
    fn querying_a_file_that_cannot_be_opened_is_an_error() {
        let path = unique_path("missing");
        let handle = FileQueryHandle { path };

        assert!(handle.query(&LogQuery::all()).is_err());
    }

    #[test]
    fn a_line_that_is_not_utf8_is_skipped_or_rejected_like_any_bad_line() {
        let mut lines = br#"{"level":"info","message":"a"}"#.to_vec();
        lines.extend_from_slice(b"\n{\"level\":\"info\",\"message\":\"\xff\"}\n");
        lines.extend_from_slice(br#"{"level":"info","message":"b"}"#);

        for (order, expected) in [
            (Order::Ascending, ["a", "b"]),
            (Order::Descending, ["b", "a"]),
        ] {
            assert_eq!(messages(&lines, LogQuery::all().order(order)), expected);
        }

        let reader = Box::new(std::io::Cursor::new(lines));
        let mut source = FileSource::from_reader(reader, LogQuery::all()).reject_unparseable();
        futures::executor::block_on(async {
            assert!(source.next_dyn().await.unwrap().is_some());
            let error = source.next_dyn().await.unwrap_err().to_string();
            assert!(error.contains("line 2"), "{error}");
        });
    }

    /// Everything the drain yields. Deletes the drained file.
    fn drained(drain: FileDrain) -> TransportResult<Vec<String>> {
        let (renamed, mut source) = drain.into_parts();
        let mut drained = Vec::new();
        let result = futures::executor::block_on(async {
            while let Some(entry) = source.next_dyn().await? {
                drained.push(entry.message);
            }
            Ok(())
        });
        let _ = std::fs::remove_file(renamed);
        result.map(|()| drained)
    }

    #[test]
    fn a_torn_last_line_is_ended_in_place_and_does_not_block_a_drain() {
        let path = unique_path("torn");
        let torn = r#"{"level":"in"#;
        let before = format!("{}\n{torn}", r#"{"level":"info","message":"before"}"#);
        std::fs::write(&path, &before).unwrap();

        let mut transport = FileTransport::builder().filename(&path).build();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{before}\n")
        );
        futures::executor::block_on(transport.log(json_log("info", "after"))).unwrap();

        let rotate = transport.rotate_handle();
        let drain = rotate.rotate_and_drain().unwrap();
        let side_file = drain.side_file().unwrap().to_owned();
        assert_eq!(drained(drain).unwrap(), ["before", "after"]);
        assert_eq!(
            std::fs::read_to_string(&side_file).unwrap(),
            format!("{torn}\n")
        );

        let next = rotate.rotate_and_drain().unwrap();
        assert!(next.side_file().is_none());
        assert!(drained(next).unwrap().is_empty());
        let _ = std::fs::remove_file(&side_file);
        let _ = std::fs::remove_file(&path);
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
    fn list_pending_drains_ignores_files_it_did_not_name() {
        let path = unique_path("drain_names");
        let transport = FileTransport::builder().filename(&path).build();
        let foreign = PathBuf::from(format!("{}.drain-notes.txt", path.display()));
        std::fs::write(&foreign, "keep me").unwrap();

        let pending = transport.rotate_handle().list_pending_drains().unwrap();

        let _ = std::fs::remove_file(&foreign);
        let _ = std::fs::remove_file(&path);
        assert!(pending.is_empty(), "{pending:?}");
    }

    #[test]
    fn an_ingest_racing_a_rotation_is_drained_or_kept() {
        const BATCHES: usize = 50;
        const BATCH: usize = 2000;
        let path = unique_path("ingest_race");
        let transport = FileTransport::builder().filename(&path).build();
        let ingest = transport.ingest_handle();
        let rotate = transport.rotate_handle();

        let ingester = std::thread::spawn(move || {
            for _ in 0..BATCHES {
                let batch = vec![LogInfo::new("info", "x"); BATCH];
                futures::executor::block_on(ingest.ingest(batch)).unwrap();
            }
        });
        let mut seen = 0;
        loop {
            let last = ingester.is_finished();
            let (renamed, mut source) = rotate.rotate_and_drain().unwrap().into_parts();
            while futures::executor::block_on(source.next_dyn())
                .unwrap()
                .is_some()
            {
                seen += 1;
            }
            std::fs::remove_file(&renamed).unwrap();
            if last {
                break;
            }
        }
        ingester.join().unwrap();

        assert_eq!(seen, BATCHES * BATCH);
        let _ = std::fs::remove_file(&path);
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
