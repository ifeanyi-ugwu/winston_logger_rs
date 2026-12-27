//! Fails to compile when a signature in `winston_file::shared` changes, which
//! published versions of `winston_daily_rotate_file` would not survive.

use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use winston_file::shared::{
    LineWriter, Span, create_beside, is_at, is_deleted, is_in_place, non_entry_lines, set_aside,
};

#[test]
// The types are written out so that each signature is pinned in full.
#[allow(clippy::type_complexity)]
fn shared_signatures_are_unchanged() {
    let _: fn(&File, &Path) -> io::Result<bool> = is_at;
    let _: fn(&File) -> io::Result<bool> = is_deleted;
    let _: fn(&File, &Path) -> io::Result<bool> = is_in_place;
    let _: fn(&Path, &Metadata) -> io::Result<File> = create_beside;
    let _: fn(&Path, fn() -> io::Result<File>, &[Span]) -> io::Result<PathBuf> = set_aside::<File>;
    let _: fn(BufReader<File>) -> io::Result<Vec<Span>> = non_entry_lines;

    let _ = Span {
        start: 0u64,
        len: 0u64,
    };

    let _: fn(File) -> LineWriter = LineWriter::new;
    let _: fn(&mut LineWriter, &[u8]) -> io::Result<()> = LineWriter::append;
    let _: fn(&mut LineWriter, &[u8]) -> io::Result<()> = LineWriter::append_all;
    let _: fn(&mut LineWriter, &[u8]) = LineWriter::defer;
    let _: fn(&mut LineWriter) -> io::Result<()> = LineWriter::drain;
    let _: for<'a> fn(&'a LineWriter) -> &'a File = LineWriter::get_ref;
    let _: fn(&mut LineWriter) -> io::Result<()> = LineWriter::sync;

    // `new` also takes writers other than a file.
    let _: fn(Box<dyn Write>) -> LineWriter<Box<dyn Write>> = LineWriter::new;
}

/// Compiles only while the generic functions accept what daily rotate passes
/// them: a reader that is not `Sync`, and a closure that borrows.
#[allow(dead_code)]
fn daily_rotate_calls(path: &Path) -> io::Result<()> {
    let open = || -> io::Result<Box<dyn BufRead + Send>> {
        Ok(Box::new(BufReader::new(File::open(path)?)))
    };
    let lines = non_entry_lines(open()?)?;
    set_aside(path, open, &lines)?;
    Ok(())
}
