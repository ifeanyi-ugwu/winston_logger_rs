use std::collections::HashSet;
use std::fs::{create_dir_all, remove_file, rename, File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use parking_lot::Mutex;
use winston_file::{create_beside, report};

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

    /// Every rotated file nobody has claimed, oldest first.
    pub fn rotated(&self) -> io::Result<Vec<PathBuf>> {
        let files = self.rotated_by_name()?;
        Ok(files.into_iter().map(|(path, _)| path).collect())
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
    /// their date has passed. Until then one can be the file of another transport
    /// that has yet to log.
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
            .filter(|(_, name)| Some(name.date) < current);
        let kept = (max_files as usize).saturating_sub(1);
        for (path, _) in filled.into_iter().rev().skip(kept).chain(empty) {
            let Some(_claim) = self.claim(&path) else {
                continue;
            };
            if let Err(e) = remove_file(&path) {
                report(format_args!(
                    "Failed to remove old log file {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// Compress every rotated file that is not compressed yet, which includes
    /// any that an earlier attempt failed on. An archive of an empty file would
    /// count as one with entries in [`prune`](Self::prune).
    pub fn compress_rotated(self: &Arc<Self>) {
        let rotated = match self.rotated() {
            Ok(rotated) => rotated,
            Err(e) => return report(format_args!("Failed to list rotated log files: {e}")),
        };
        for path in rotated
            .iter()
            .filter(|path| **path == key(path) && !is_empty(path))
        {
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
                remove_file(entry.path())?;
            }
        }
        for path in self.rotated()? {
            if path != key(&path) {
                continue;
            }
            let archive = append_suffix(&path, ".gz");
            let Some(_claim) = self.claim(&path) else {
                continue;
            };
            // An unreadable archive is no copy of anything, so both files stay.
            if archive.exists() && holds_same_content(&path, &archive).unwrap_or(false) {
                remove_file(&path)?;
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

/// Replace `path` with `path.gz`. The archive gets its name only once it is
/// complete, and the original goes last.
fn compress(path: &Path) -> io::Result<()> {
    let archive = append_suffix(path, ".gz");
    // `recover` keeps a pair only when the two differ, so overwriting this one
    // would lose entries.
    if archive.exists() {
        return Ok(());
    }
    let partial = append_suffix(&archive, PARTIAL_SUFFIX);
    let result = write_archive(path, &partial).and_then(|()| rename(&partial, &archive));
    if result.is_err() {
        let _ = remove_file(&partial);
        return result;
    }
    let result = remove_file(path);
    if result.is_err() {
        // Both copies would be shipped.
        let _ = remove_file(&archive);
    }
    result
}

fn write_archive(path: &Path, partial: &Path) -> io::Result<()> {
    let mut input = File::open(path)?;
    match remove_file(partial) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let output = create_beside(partial, &input.metadata()?)?;
    let mut encoder = GzEncoder::new(output, Compression::default());
    io::copy(&mut input, &mut encoder)?;
    // The original, which a `flush` may have promised is on disk, is deleted
    // next.
    encoder.finish()?.sync_all()
}

fn holds_same_content(path: &Path, archive: &Path) -> io::Result<bool> {
    let mut plain = BufReader::new(File::open(path)?).bytes();
    let mut unpacked = BufReader::new(GzDecoder::new(File::open(archive)?)).bytes();
    loop {
        match (plain.next().transpose()?, unpacked.next().transpose()?) {
            (None, None) => return Ok(true),
            (a, b) if a != b => return Ok(false),
            _ => {}
        }
    }
}
