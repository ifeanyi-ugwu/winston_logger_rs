use std::fs::File;
use std::io::{self, ErrorKind, Write};

/// Appends whole lines, each call in as few writes as the device allows.
///
/// Nothing is held back for batching: when a call returns `Ok`, its bytes are
/// normally with the operating system. The exception is a device that takes
/// part of a call and then fails, such as a full disk. [`append`](Self::append)
/// keeps the rest, which goes out ahead of the next write, so the line that was
/// cut is completed rather than run into another.
/// [`append_all`](Self::append_all) reports the failure and keeps only the
/// newline that ends the cut line.
#[doc(hidden)]
pub struct LineWriter<W: Write = File> {
    out: W,
    unwritten: Vec<u8>,
}

impl<W: Write> LineWriter<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            unwritten: Vec::new(),
        }
    }

    /// Append `lines`, which must end at a line boundary.
    ///
    /// `Err` means none of `lines` was taken, so the same call can be repeated.
    /// Once any byte has been written the call is accepted and returns `Ok`; a
    /// device that is still failing is reported by the next call.
    pub fn append(&mut self, lines: &[u8]) -> io::Result<()> {
        self.drain()?;
        let (written, result) = write_from(&mut self.out, lines);
        if written == 0 {
            return result;
        }
        self.unwritten.extend_from_slice(&lines[written..]);
        Ok(())
    }

    /// Append `lines`, which must end at a line boundary, for a caller that
    /// keeps its copy until all of them are written.
    ///
    /// `Err` means some of `lines` may be in the file and none of the rest is
    /// held. A line that was cut short is ended before anything follows it.
    pub fn append_all(&mut self, lines: &[u8]) -> io::Result<()> {
        self.drain()?;
        let (written, result) = write_from(&mut self.out, lines);
        if result.is_err() && lines[..written].last().is_some_and(|&b| b != b'\n') {
            self.defer(b"\n");
        }
        result
    }

    /// Take `lines` without writing them, for a caller that has already
    /// delivered part of its input and can no longer refuse the rest.
    pub fn defer(&mut self, lines: &[u8]) {
        self.unwritten.extend_from_slice(lines);
    }

    /// Write out whatever an earlier call left behind.
    pub fn drain(&mut self) -> io::Result<()> {
        let (written, result) = write_from(&mut self.out, &self.unwritten);
        self.unwritten.drain(..written);
        result
    }

    pub fn get_ref(&self) -> &W {
        &self.out
    }

    #[cfg(test)]
    pub(crate) fn with_output(&mut self, change: impl FnOnce(&mut W)) {
        change(&mut self.out);
    }
}

impl LineWriter<File> {
    /// Drain, then wait for the device to store the data.
    pub fn sync(&mut self) -> io::Result<()> {
        self.drain()?;
        // A pipe or terminal has nothing to sync and rejects the call.
        if self.out.metadata()?.is_file() {
            self.out.sync_data()?;
            #[cfg(any(test, feature = "_test-sync-count"))]
            SYNCS.set(SYNCS.get() + 1);
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "_test-sync-count"))]
thread_local! {
    static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Syncs completed by this thread. A test has no other way to see one.
#[cfg(any(test, feature = "_test-sync-count"))]
#[doc(hidden)]
pub fn syncs_on_this_thread() -> usize {
    SYNCS.get()
}

impl<W: Write> Drop for LineWriter<W> {
    fn drop(&mut self) {
        let _ = self.drain();
    }
}

fn write_from(out: &mut impl Write, bytes: &[u8]) -> (usize, io::Result<()>) {
    let mut written = 0;
    while written < bytes.len() {
        match out.write(&bytes[written..]) {
            Ok(0) => return (written, Err(ErrorKind::WriteZero.into())),
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return (written, Err(e)),
        }
    }
    (written, Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accepts `room` bytes, then fails like a full disk.
    struct Disk {
        content: Vec<u8>,
        room: usize,
    }

    impl Write for Disk {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.room == 0 {
                return Err(ErrorKind::StorageFull.into());
            }
            let n = bytes.len().min(self.room);
            self.content.extend_from_slice(&bytes[..n]);
            self.room -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn writer(room: usize) -> LineWriter<Disk> {
        LineWriter::new(Disk {
            content: Vec::new(),
            room,
        })
    }

    #[test]
    fn a_refused_append_can_be_repeated_without_a_duplicate() {
        let mut writer = writer(0);
        assert!(writer.append(b"one\n").is_err());
        assert!(writer.append(b"one\n").is_err());

        writer.out.room = 100;
        writer.append(b"one\n").unwrap();
        assert_eq!(writer.out.content, b"one\n");
    }

    #[test]
    fn a_cut_append_is_completed_before_the_next_line() {
        let mut writer = writer(6);
        writer.append(b"one\ntwo\n").unwrap();
        assert_eq!(writer.out.content, b"one\ntw");
        assert!(writer.append(b"three\n").is_err());
        assert!(writer.drain().is_err());

        writer.out.room = 100;
        writer.append(b"three\n").unwrap();
        assert_eq!(writer.out.content, b"one\ntwo\nthree\n");
    }

    #[test]
    fn a_cut_append_all_keeps_only_the_end_of_the_cut_line() {
        let mut writer = writer(6);
        assert!(writer.append_all(b"one\ntwo\n").is_err());

        writer.out.room = 100;
        writer.append(b"three\n").unwrap();
        assert_eq!(writer.out.content, b"one\ntw\nthree\n");
    }

    #[test]
    fn an_append_all_cut_between_lines_adds_no_blank_line() {
        let mut writer = writer(4);
        assert!(writer.append_all(b"one\ntwo\n").is_err());

        writer.out.room = 100;
        writer.append(b"three\n").unwrap();
        assert_eq!(writer.out.content, b"one\nthree\n");
    }

    #[test]
    fn a_refused_append_all_can_be_repeated_without_a_duplicate() {
        let mut writer = writer(0);
        assert!(writer.append_all(b"one\n").is_err());

        writer.out.room = 100;
        writer.append_all(b"one\n").unwrap();
        assert_eq!(writer.out.content, b"one\n");
    }
}
