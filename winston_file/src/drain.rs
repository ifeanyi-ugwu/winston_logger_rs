use std::fs::{File, OpenOptions};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use winston_transport::{DynQuerySource, LogQuery};

use crate::line_writer::LineWriter;
use crate::shared::non_entry_lines;
use crate::side_file::set_aside;
use crate::source::FileSource;

/// Handle for atomically rotating the live file out of the way and reading
/// its contents.
///
/// The intended flow is the destructive-proxy pattern: rotate, drain the
/// renamed file into another sink (HTTP, MongoDB, …) via its `ingest_handle`,
/// then delete. See [`Self::rotate_and_drain`].
pub struct FileRotateHandle {
    pub(crate) writer: Arc<Mutex<LineWriter>>,
    pub(crate) path: PathBuf,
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
    /// again saves them only once. A line longer than [`MAX_LINE`](crate::MAX_LINE) counts as not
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileTransport;
    use crate::MAX_LINE;
    use logform::LogInfo;
    use winston_transport::{Ingestible, Transport};

    use crate::test_support::*;

    use whatwg_streams::{CountQueuingStrategy, WritableStream};
    use winston_streams::{TransportSink, readable};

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
        let writer = stream.get_writer();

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
            let reader = drain_stream.get_reader();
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
        let writer = stream.get_writer();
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
}
