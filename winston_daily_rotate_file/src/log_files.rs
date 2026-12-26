use std::collections::HashSet;
use std::fs::{create_dir_all, remove_file, rename, File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use parking_lot::Mutex;
use winston_file::{create_beside, is_at, report};

use crate::file_names::{FileNames, GeneratedName};

/// The files of one transport on disk, shared by the live writer and the
/// rotation handles.
///
/// Compression, retention and shipping all end in deleting a file. Each takes a
/// [`Claim`] on it first, so no two of them work on one file at a time.
pub(crate) struct LogFiles {
    names: FileNames,
    state: Mutex<State>,
}

struct State {
    active: PathBuf,
    /// Uncompressed names. A claim on one also covers its `.gz`.
    claimed: HashSet<PathBuf>,
}

/// Exclusive use of a rotated file until dropped.
pub(crate) struct Claim {
    files: Arc<LogFiles>,
    key: PathBuf,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.files.state.lock().claimed.remove(&self.key);
    }
}

impl LogFiles {
    /// Create the first active file.
    pub fn open(names: FileNames, now: &DateTime<Utc>) -> io::Result<(Arc<Self>, File)> {
        create_dir_all(names.dir())?;
        let (file, active) = create_file(&names, now)?;
        let files = Arc::new(Self {
            names,
            state: Mutex::new(State {
                active,
                claimed: HashSet::new(),
            }),
        });
        Ok((files, file))
    }

    pub fn names(&self) -> &FileNames {
        &self.names
    }

    pub fn active(&self) -> PathBuf {
        self.state.lock().active.clone()
    }

    /// Create the next file and make it the active one. The lock spans both, so
    /// a listing never sees the new file while the old one is still active.
    pub fn advance(&self, now: &DateTime<Utc>) -> io::Result<File> {
        create_dir_all(self.names.dir())?;
        let mut state = self.state.lock();
        let (file, path) = create_file(&self.names, now)?;
        state.active = path;
        Ok(file)
    }

    /// The rotated files nobody has claimed, oldest first, without the empty
    /// ones that [`may_be_unused_yet`].
    pub fn rotated(&self) -> io::Result<Vec<PathBuf>> {
        let current = self.names.period(&Utc::now());
        let files = self.rotated_by_name()?;
        Ok(files
            .into_iter()
            .filter(|(path, name)| !may_be_unused_yet(path, name, current))
            .map(|(path, _)| path)
            .collect())
    }

    fn rotated_by_name(&self) -> io::Result<Vec<(PathBuf, GeneratedName)>> {
        let state = self.state.lock();
        let mut files = self.names.scan()?;
        files.retain(|(path, _)| *path != state.active && !state.claimed.contains(&key(path)));
        drop(state);
        files.sort_by(|(_, a), (_, b)| a.cmp(b));
        Ok(files)
    }

    /// `None` if the file is active, claimed by someone else or gone.
    pub fn claim(self: &Arc<Self>, path: &Path) -> Option<Claim> {
        let key = key(path);
        let mut state = self.state.lock();
        if path == state.active || state.claimed.contains(&key) || !path.exists() {
            return None;
        }
        state.claimed.insert(key.clone());
        Some(Claim {
            files: Arc::clone(self),
            key,
        })
    }

    /// Delete the oldest rotated files until `max_files` are left, counting the
    /// active one, which is always kept.
    ///
    /// Empty files do not count: a process that starts and logs nothing leaves
    /// one, and must not push out a file with entries. They are deleted once
    /// their date has passed, see [`may_be_unused_yet`].
    pub fn prune(self: &Arc<Self>, max_files: u32, now: &DateTime<Utc>) {
        let rotated = match self.rotated_by_name() {
            Ok(rotated) => rotated,
            Err(e) => return report(format_args!("Failed to list old log files: {e}")),
        };
        let current = self.names.period(now);
        let (empty, filled): (Vec<_>, Vec<_>) =
            rotated.into_iter().partition(|(path, _)| is_empty(path));
        let empty = empty
            .into_iter()
            .filter(|(path, name)| !may_be_unused_yet(path, name, current));
        let kept = (max_files as usize).saturating_sub(1);
        for (path, _) in filled.into_iter().rev().skip(kept).chain(empty) {
            let Some(_claim) = self.claim(&path) else {
                continue;
            };
            if let Err(e) = remove_if_present(&path) {
                report(format_args!(
                    "Failed to remove old log file {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// Compress `rotated_out`, which this transport has stopped writing to, and
    /// every plain file of an earlier date.
    ///
    /// Any other file can be the one another process is writing to. A file that
    /// could not be compressed is therefore tried again only once its date has
    /// passed. Empty files are left alone, because an archive of one would count
    /// as a file with entries in [`prune`](Self::prune).
    pub fn compress_rotated(self: &Arc<Self>, rotated_out: Option<&Path>, now: &DateTime<Utc>) {
        let rotated = match self.rotated_by_name() {
            Ok(rotated) => rotated,
            Err(e) => return report(format_args!("Failed to list rotated log files: {e}")),
        };
        let current = self.names.period(now);
        let finished = rotated
            .iter()
            .filter(|(path, name)| Some(path.as_path()) == rotated_out || Some(name.date) < current)
            .map(|(path, _)| path);
        for path in finished.filter(|path| **path == key(path) && !is_empty(path)) {
            let Some(_claim) = self.claim(path) else {
                continue;
            };
            if let Err(e) = compress(path) {
                report(format_args!(
                    "Failed to compress log file {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// Undo what a crash during compression left behind: a partial archive, or
    /// a finished one whose original was not deleted yet.
    pub fn recover(self: &Arc<Self>) -> io::Result<()> {
        for entry in std::fs::read_dir(self.names.dir())? {
            let entry = entry?;
            let name = entry.file_name();
            let archive = name.to_str().and_then(|n| n.strip_suffix(PARTIAL_SUFFIX));
            if archive.is_some_and(|n| self.is_archive_name(n)) && !entry.file_type()?.is_dir() {
                remove_if_present(&entry.path())?;
            }
        }
        for (path, _) in self.rotated_by_name()? {
            if path != key(&path) {
                continue;
            }
            let archive = append_suffix(&path, ".gz");
            let Some(_claim) = self.claim(&path) else {
                continue;
            };
            // An unreadable archive is no copy of anything, so both files stay.
            if let Ok(Some((log, size))) = archived_in(&path, &archive) {
                remove_archived(&path, &log, size)?;
            }
        }
        Ok(())
    }

    fn is_archive_name(&self, name: &str) -> bool {
        matches!(
            self.names.parse(name),
            Some(GeneratedName {
                compressed: true,
                ..
            })
        )
    }
}

/// Not part of the name grammar, so a partial archive is never listed.
const PARTIAL_SUFFIX: &str = ".tmp";

fn create_file(names: &FileNames, now: &DateTime<Utc>) -> io::Result<(File, PathBuf)> {
    // Past every index in use for this date, even if lower ones are free: the
    // index is what orders the files of one date.
    let date = names.date(now);
    let period = names.period(now);
    let mut index = names
        .scan()?
        .into_iter()
        .filter(|(_, name)| Some(name.date) == period)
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

/// An empty file whose date has not passed can be the one of another transport
/// that has yet to log.
fn may_be_unused_yet(path: &Path, name: &GeneratedName, current: Option<NaiveDateTime>) -> bool {
    is_empty(path) && !(Some(name.date) < current)
}

fn is_empty(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.len() == 0)
}

fn key(path: &Path) -> PathBuf {
    if path.extension().is_some_and(|ext| ext == "gz") {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// For files that another process may be removing as well.
fn remove_if_present(path: &Path) -> io::Result<()> {
    match remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Replace `path` with `path.gz`. The archive gets its name only once it is
/// complete, and the original goes last.
///
/// Another process can be compressing the same file. The partial archive is
/// created as a new file, so only one of them gets past that.
fn compress(path: &Path) -> io::Result<()> {
    let archive = append_suffix(path, ".gz");
    let partial = append_suffix(&archive, PARTIAL_SUFFIX);
    let log = match File::open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        log => log?,
    };
    let output = match create_beside(&partial, &log.metadata()?) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
        output => output?,
    };
    // `recover` keeps a pair only when the two differ, so overwriting this one
    // would lose entries.
    if archive.exists() {
        return remove_file(&partial);
    }
    let written = write_archive(&log, &output);
    let size = name_archive(written, &output, &partial, &archive)?;
    remove_original(path, &log, size, &archive)
}

/// Rename `partial`, which `output` was opened as, to `archive` if it was
/// `written`, and delete it otherwise.
///
/// A process that starts takes the partial archives it finds for the remains of a
/// crash. `partial` can be gone, or be that of yet another process.
fn name_archive(
    written: io::Result<u64>,
    output: &File,
    partial: &Path,
    archive: &Path,
) -> io::Result<u64> {
    let own = is_at(output, partial)?;
    let named = written.and_then(|size| {
        if !own {
            return Err(io::Error::other("the partial archive was deleted"));
        }
        rename(partial, archive)?;
        Ok(size)
    });
    if named.is_err() && own {
        let _ = remove_file(partial);
    }
    named
}

/// Write `log` to `output` and return how much of `log` that was.
fn write_archive(mut log: &File, output: &File) -> io::Result<u64> {
    let mut encoder = GzEncoder::new(output, Compression::default());
    let size = io::copy(&mut log, &mut encoder)?;
    // The original, which a `flush` may have promised is on disk, is deleted
    // next.
    encoder.finish()?.sync_all()?;
    Ok(size)
}

/// Delete `log`, of which `archive` holds the first `size` bytes, from `path`. If
/// that fails the archive is deleted, since both copies would be shipped.
fn remove_original(path: &Path, log: &File, size: u64, archive: &Path) -> io::Result<()> {
    if !is_at(log, path)? {
        // Something else deleted it, so the archive is the only copy.
        return Ok(());
    }
    let removed = if log.metadata()?.len() == size {
        remove_if_present(path)
    } else {
        Err(io::Error::other("another process is writing to it"))
    };
    if removed.is_err() {
        let _ = remove_file(archive);
    }
    removed
}

/// The log at `path` and how much of it was read, if `archive` holds the same.
fn archived_in(path: &Path, archive: &Path) -> io::Result<Option<(File, u64)>> {
    let mut unpacked = BufReader::new(GzDecoder::new(File::open(archive)?)).bytes();
    let log = File::open(path)?;
    let mut size = 0;
    for byte in BufReader::new(&log).bytes() {
        if unpacked.next().transpose()? != Some(byte?) {
            return Ok(None);
        }
        size += 1;
    }
    let same = unpacked.next().transpose()?.is_none();
    Ok(same.then_some((log, size)))
}

/// Delete `log` from `path` if it still has the `size` that was compared.
///
/// The process that made the archive deletes it when the log grows, so the log
/// can be the only copy by now.
fn remove_archived(path: &Path, log: &File, size: u64) -> io::Result<()> {
    if is_at(log, path)? && log.metadata()?.len() == size {
        remove_if_present(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A log that has been archived as far as it was written, before the
    /// original is deleted.
    fn archived() -> (tempfile::TempDir, PathBuf, File, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let (path, archive) = (temp.path().join("log"), temp.path().join("log.gz"));
        std::fs::write(&path, "one\n").unwrap();
        std::fs::write(&archive, "archive").unwrap();
        let log = File::open(&path).unwrap();
        (temp, path, log, archive)
    }

    #[test]
    fn an_archive_stays_when_something_else_deleted_the_original() {
        let (_temp, path, log, archive) = archived();
        remove_file(&path).unwrap();
        remove_original(&path, &log, 4, &archive).unwrap();
        assert!(archive.exists());

        // A new log has the name now.
        std::fs::write(&path, "two\n").unwrap();
        remove_original(&path, &log, 4, &archive).unwrap();
        assert!(archive.exists());
        #[cfg(unix)]
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
    }

    #[test]
    fn a_log_that_grew_while_it_was_compressed_stays() {
        let (_temp, path, log, archive) = archived();
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(b"two\n").unwrap();
        assert!(remove_original(&path, &log, 4, &archive).is_err());
        assert!(!archive.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_archive_of_another_process_is_neither_named_nor_deleted() {
        let (_temp, path, _, archive) = archived();
        remove_file(&archive).unwrap();
        let partial = append_suffix(&archive, PARTIAL_SUFFIX);
        let output = create_beside(&partial, &path.metadata().unwrap()).unwrap();
        // Kept open, so that its inode is not reused.
        remove_file(&partial).unwrap();
        std::fs::write(&partial, "of another process").unwrap();

        for written in [Ok(4), Err(ErrorKind::StorageFull.into())] {
            assert!(name_archive(written, &output, &partial, &archive).is_err());
            assert!(!archive.exists());
            assert!(partial.exists());
        }
    }

    #[test]
    fn a_partial_archive_is_deleted_when_it_could_not_be_written() {
        let (_temp, path, _, archive) = archived();
        let partial = append_suffix(&archive, PARTIAL_SUFFIX);
        let output = create_beside(&partial, &path.metadata().unwrap()).unwrap();
        let failed = Err(ErrorKind::StorageFull.into());
        assert!(name_archive(failed, &output, &partial, &archive).is_err());
        assert!(!partial.exists());
        assert_eq!(std::fs::read_to_string(&archive).unwrap(), "archive");
    }

    #[test]
    fn the_cleanup_keeps_a_log_that_changed_after_it_was_compared() {
        let (_temp, path, _, archive) = archived();
        let mut encoder = GzEncoder::new(File::create(&archive).unwrap(), Compression::default());
        encoder.write_all(b"one\n").unwrap();
        encoder.finish().unwrap();
        let (log, size) = archived_in(&path, &archive).unwrap().unwrap();

        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(b"two\n").unwrap();
        remove_archived(&path, &log, size).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        assert!(archived_in(&path, &archive).unwrap().is_none());

        // The archive has more than the log.
        std::fs::write(&path, "on").unwrap();
        assert!(archived_in(&path, &archive).unwrap().is_none());
    }
}
