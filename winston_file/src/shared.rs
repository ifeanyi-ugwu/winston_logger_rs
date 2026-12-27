//! What `winston_daily_rotate_file` uses from this crate.
//!
//! Published versions of it accept any compatible release of `winston_file`, so
//! changing a signature or a behaviour here needs a breaking release.

use std::fs::File;
use std::io;
use std::path::Path;

pub use crate::line_reader::Span;
pub use crate::line_writer::LineWriter;
#[cfg(any(test, feature = "_test-sync-count"))]
pub use crate::line_writer::syncs_on_this_thread;
pub use crate::non_entry_lines;
pub use crate::side_file::{create_beside, set_aside};

/// Whether `path` still leads to the open `file`. Another process can have
/// renamed or deleted it, and put a different file there.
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

#[cfg(not(unix))]
pub fn is_at(_file: &File, path: &Path) -> io::Result<bool> {
    path.try_exists()
}

/// Whether nothing leads to `file` any more, so that what is written to it is
/// lost.
#[cfg(unix)]
pub fn is_deleted(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    Ok(file.metadata()?.nlink() == 0)
}

#[cfg(not(unix))]
pub fn is_deleted(_file: &File) -> io::Result<bool> {
    Ok(false)
}

/// Whether writes to `file` can still be found through `path`.
///
/// If `path` cannot be read, for example because its directory became
/// unreadable, that depends on whether the file itself still exists.
pub fn is_in_place(file: &File, path: &Path) -> io::Result<bool> {
    is_at(file, path).or_else(|_| is_deleted(file).map(|deleted| !deleted))
}
