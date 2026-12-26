use std::io::{self, BufRead, ErrorKind};

/// The longest line that is read as a log entry, newline included.
///
/// A longer one is never held in memory. Queries pass over it, or fail on it with
/// [`FileSource::reject_unparseable`](crate::FileSource::reject_unparseable), and
/// a drain sets it aside like any line that is not an entry.
pub const MAX_LINE: usize = 16 * 1024 * 1024;

/// Reads a log line by line in memory bounded by [`MAX_LINE`].
pub struct LineReader<R> {
    reader: R,
    offset: u64,
    line: Vec<u8>,
}

pub struct Line<'a> {
    /// Where the line is in the file, its newline included.
    pub span: Span,
    /// `None` if the line is longer than [`MAX_LINE`].
    pub text: Option<&'a [u8]>,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub len: u64,
}

impl<R: BufRead> LineReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            offset: 0,
            line: Vec::new(),
        }
    }

    /// The next line, or `None` at the end of the file.
    pub fn next_line(&mut self) -> io::Result<Option<Line<'_>>> {
        self.line.clear();
        let start = self.offset;
        let mut fits = true;
        loop {
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if available.is_empty() {
                break;
            }
            let newline = available.iter().position(|b| *b == b'\n');
            let taken = newline.map_or(available.len(), |at| at + 1);
            fits &= self.line.len() + taken <= MAX_LINE;
            if fits {
                self.line.extend_from_slice(&available[..taken]);
            } else {
                self.line.clear();
            }
            self.reader.consume(taken);
            self.offset += taken as u64;
            if newline.is_some() {
                break;
            }
        }
        let len = self.offset - start;
        Ok((len > 0).then_some(Line {
            span: Span { start, len },
            text: fits.then_some(&self.line[..]),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Read};

    /// Counts what is read through it and never ends a line before `len`.
    struct Counted {
        len: u64,
        read: u64,
    }

    impl Read for Counted {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let n = buffer.len().min((self.len - self.read) as usize);
            buffer[..n].fill(b'x');
            self.read += n as u64;
            Ok(n)
        }
    }

    #[test]
    fn a_line_of_any_length_is_read_once_in_bounded_memory() {
        let len = 64 * 1024 * 1024;
        let mut reader = LineReader::new(BufReader::new(Counted { len, read: 0 }));

        let line = reader.next_line().unwrap().unwrap();
        assert_eq!(line.span, Span { start: 0, len });
        assert!(line.text.is_none());
        assert!(reader.next_line().unwrap().is_none());

        assert_eq!(reader.reader.get_ref().read, len);
        // A `Vec` doubles, so it can hold up to twice what was put in it.
        assert!(reader.line.capacity() <= 2 * MAX_LINE);
    }

    #[test]
    fn a_line_after_one_that_is_too_long_is_read_normally() {
        let mut content = vec![b'x'; MAX_LINE];
        content.extend_from_slice(b"\nnext");
        let mut reader = LineReader::new(&content[..]);

        assert!(reader.next_line().unwrap().unwrap().text.is_none());
        let next = reader.next_line().unwrap().unwrap();
        assert_eq!(next.text, Some(&b"next"[..]));
        assert_eq!(next.span.start, MAX_LINE as u64 + 1);
    }
}
