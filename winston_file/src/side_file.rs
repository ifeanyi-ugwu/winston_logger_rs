use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::line_reader::Span;

/// How many side files one log can have before saving another is refused.
const MAX_SIDE_FILES: u32 = 1000;

/// Create `path`, on Unix with the permissions of the log it holds content from.
///
/// Fails if anything is at `path`, a symlink included: a name that can be
/// predicted must not lead a write out of the log directory. The check and the
/// creation are one system call, so nothing can be put there in between.
#[doc(hidden)]
pub fn create_beside(path: &Path, log: &Metadata) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // The umask narrows this. The exact mode follows once the file exists.
        options.mode(log.permissions().mode() & 0o777);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    if let Err(e) = file.set_permissions(log.permissions()) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    #[cfg(not(unix))]
    let _ = log;
    Ok(file)
}

/// Save parts of the log at `path` in `<path>.torn`, or in `<path>.torn.<n>` if
/// that is taken, and return the name used. `spans` are in file order and refer
/// to what `open` reads.
///
/// Saving the same parts again changes nothing, so a caller that is interrupted
/// can start over. The name appears only once the copy is complete. A process
/// that is killed while copying leaves a `<path>.torn.<pid>-<n>.tmp` file.
#[doc(hidden)]
pub fn set_aside<R: Read>(
    path: &Path,
    open: impl Fn() -> io::Result<R>,
    spans: &[Span],
) -> io::Result<PathBuf> {
    let log = fs::metadata(path)?;
    let size: u64 = spans.iter().map(|span| span.len).sum();
    let mut partial = None;
    for n in 0..MAX_SIDE_FILES {
        let mut name = path.as_os_str().to_owned();
        name.push(".torn");
        if n > 0 {
            name.push(format!(".{n}"));
        }
        let side = PathBuf::from(name);
        loop {
            match fs::symlink_metadata(&side) {
                // Only a file of the same size is read.
                Ok(there) => {
                    if there.is_file() && there.len() == size && holds_spans(&side, open()?, spans)?
                    {
                        return Ok(side);
                    }
                    break;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let copy = match &partial {
                Some(copy) => copy,
                None => partial.insert(Partial::write(path, &log, open()?, spans)?),
            };
            match publish(&copy.0, &side) {
                Ok(()) => return Ok(side),
                // The name was taken just now, so it is looked at again.
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "{} already has {MAX_SIDE_FILES} .torn files",
            path.display()
        ),
    ))
}

/// A copy that does not have its final name yet. Dropping it removes it.
struct Partial(PathBuf);

impl Partial {
    fn write(path: &Path, log: &Metadata, from: impl Read, spans: &[Span]) -> io::Result<Self> {
        // Unique per attempt, so no process has to delete a file it finds, which
        // could be a copy another one is still writing.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let (partial, mut file) = loop {
            let mut name = path.as_os_str().to_owned();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            name.push(format!(".torn.{}-{n}.tmp", std::process::id()));
            let name = PathBuf::from(name);
            match create_beside(&name, log) {
                Ok(file) => break (Self(name), file),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        };
        copy_spans(from, spans, &mut file)?;
        file.sync_all()?;
        Ok(partial)
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Give the finished copy at `partial` the name `side`, without replacing
/// anything there.
fn publish(partial: &Path, side: &Path) -> io::Result<()> {
    match fs::hard_link(partial, side) {
        // Some filesystems have no hard links. A rename would replace what is at
        // `side`, so the name is checked first.
        Err(e) if e.kind() != ErrorKind::AlreadyExists => match fs::symlink_metadata(side) {
            Ok(_) => Err(ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(partial, side),
            Err(e) => Err(e),
        },
        linked => linked,
    }
}

fn copy_spans(mut log: impl Read, spans: &[Span], out: &mut impl Write) -> io::Result<()> {
    let mut at = 0;
    for span in spans {
        io::copy(&mut (&mut log).take(span.start - at), &mut io::sink())?;
        let copied = io::copy(&mut (&mut log).take(span.len), out)?;
        if copied != span.len {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        at = span.start + span.len;
    }
    Ok(())
}

fn holds_spans(side: &Path, log: impl Read, spans: &[Span]) -> io::Result<bool> {
    let mut compare = Compare {
        saved: BufReader::new(File::open(side)?),
        same: true,
    };
    copy_spans(log, spans, &mut compare)?;
    Ok(compare.same)
}

/// Compares what is written to it with a file.
struct Compare {
    saved: BufReader<File>,
    same: bool,
}

impl Write for Compare {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut saved = vec![0; bytes.len()];
        if self.same {
            self.saved.read_exact(&mut saved)?;
            self.same = saved == bytes;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("winston_side_{name}_{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn save(log: &Path, start: u64, len: u64) -> io::Result<PathBuf> {
        set_aside(log, || File::open(log), &[Span { start, len }])
    }

    #[test]
    fn a_part_is_saved_once_and_a_different_one_gets_its_own_name() {
        let dir = Dir::new("once");
        let log = dir.0.join("log");
        fs::write(&log, "abcd").unwrap();

        let first = save(&log, 1, 2).unwrap();
        assert_eq!(fs::read(&first).unwrap(), b"bc");
        assert_eq!(save(&log, 1, 2).unwrap(), first);
        // Same size, other content.
        let second = save(&log, 2, 2).unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read(&second).unwrap(), b"cd");
    }

    #[test]
    fn the_number_of_side_files_is_limited() {
        let dir = Dir::new("limit");
        let log = dir.0.join("log");
        fs::write(&log, "abcd").unwrap();
        fs::write(dir.0.join("log.torn"), "").unwrap();
        for n in 1..MAX_SIDE_FILES {
            fs::write(dir.0.join(format!("log.torn.{n}")), "").unwrap();
        }

        let error = save(&log, 0, 4).unwrap_err().to_string();
        assert!(error.contains("1000 .torn files"), "{error}");
        assert_eq!(
            fs::read_dir(&dir.0).unwrap().count(),
            MAX_SIDE_FILES as usize + 1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_is_never_created_through_a_symlink() {
        let dir = Dir::new("symlink");
        let (victim, link) = (dir.0.join("victim"), dir.0.join("link"));
        fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let error = create_beside(&link, &fs::metadata(&victim).unwrap()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_the_same_content_does_not_count_as_saved() {
        let dir = Dir::new("symlink_same");
        let (log, elsewhere) = (dir.0.join("log"), dir.0.join("elsewhere"));
        fs::write(&log, "abcd").unwrap();
        fs::write(&elsewhere, "bc").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.0.join("log.torn")).unwrap();

        assert_eq!(save(&log, 1, 2).unwrap(), dir.0.join("log.torn.1"));
    }

    fn names(dir: &Dir) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Reads from `log`, but first checks that `side` has not been created.
    struct Unpublished {
        log: File,
        side: PathBuf,
    }

    impl Read for Unpublished {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(!self.side.exists(), "the name exists during the copy");
            self.log.read(bytes)
        }
    }

    #[test]
    fn a_side_file_gets_its_name_only_once_it_is_complete() {
        let dir = Dir::new("complete");
        let log = dir.0.join("log");
        fs::write(&log, "abcd").unwrap();
        let open = || {
            Ok(Unpublished {
                log: File::open(&log)?,
                side: dir.0.join("log.torn"),
            })
        };

        let side = set_aside(&log, open, &[Span { start: 0, len: 4 }]).unwrap();
        assert_eq!(side, dir.0.join("log.torn"));
        assert_eq!(fs::read(&side).unwrap(), b"abcd");
        assert_eq!(names(&dir), ["log", "log.torn"]);
    }

    /// Yields one byte and then fails.
    struct Failing(bool);

    impl Read for Failing {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if std::mem::replace(&mut self.0, true) {
                return Err(ErrorKind::Other.into());
            }
            bytes[0] = b'a';
            Ok(1)
        }
    }

    #[test]
    fn a_copy_that_fails_leaves_nothing_behind() {
        let dir = Dir::new("failed");
        let log = dir.0.join("log");
        fs::write(&log, "abcd").unwrap();

        let open = || Ok(Failing(false));
        assert!(set_aside(&log, open, &[Span { start: 0, len: 4 }]).is_err());
        assert_eq!(names(&dir), ["log"]);
    }
}
