use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use dateparser::parse;
use logform::LogInfo;
use serde_json::Value;
use winston_transport::{
    DynQueryHandle, DynQuerySource, EntryView, LogQuery, Order, QuerySource, TransportError,
    TransportResult, record_filter::Filter,
};

use crate::line_reader::{Line, LineReader};

/// Read-only handle the Logger keeps after the transport has moved into its
/// worker. Holds the file path and opens a fresh `FileSource` per query.
pub(crate) struct FileQueryHandle {
    pub(crate) path: PathBuf,
}

impl DynQueryHandle for FileQueryHandle {
    fn query(&self, options: &LogQuery) -> TransportResult<Box<dyn DynQuerySource>> {
        Ok(Box::new(FileSource::open(&self.path, options.clone())?))
    }
}

impl Line<'_> {
    pub(crate) fn is_blank(&self) -> bool {
        self.text.is_some_and(|text| text.trim_ascii().is_empty())
    }

    pub(crate) fn is_entry(&self) -> bool {
        self.text
            .is_some_and(|text| parse_log_entry(text).is_some())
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
    /// is deleted unread. [`FileDrain`](crate::FileDrain) saves such lines beforehand instead.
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
        Ok(Some(self.query.project(entry)))
    }
}

/// Takes bytes, not a `str`: a line that is not UTF-8 is one bad line, and must
/// not end the read.
pub(crate) fn parse_log_entry(line: &[u8]) -> Option<LogInfo> {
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::*;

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
}
