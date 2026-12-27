//! A transport that starts a new log file when the rendered date changes or a size
//! limit is reached. It can gzip old files, delete them past a count, and ship them
//! to another transport.
//!
//! The first file of a date is named like `app.log.2026-01-31` and the next one
//! `app.log_1.2026-01-31`, with `.gz` added once compressed. Building a transport
//! always creates a new file and never appends to one from an earlier run.
//!
//! Rotation happens only as part of a write. If nothing is logged after midnight,
//! the old file stays the active one, and is not listed or shipped, until the next
//! entry.
//!
//! Give each logger its own filename, and each process too if `max_files` is set or
//! files are shipped. Otherwise a file can be deleted while it is being written to,
//! see [`DailyRotateFile`].
//!
//! The transport cannot be queried. To read entries back through a logger, use
//! [`winston_file::FileTransport`].
//!
//! [`DailyRotateFile::rotation_handle`] gives access to the rotated files. Take it
//! before the logger takes the transport.
//! [`ship_rotated_files`](archive::ship_rotated_files) sends them to another
//! transport and deletes them, and needs them to hold JSON lines.
//!
//! ```
//! use winston::{
//!     format::{json, timestamp, FinalizeExt},
//!     log, Logger,
//! };
//! use winston_daily_rotate_file::DailyRotateFile;
//!
//! let dir = std::env::temp_dir().join("winston-daily-rotate-docs");
//! let transport = DailyRotateFile::builder()
//!     .dirname(&dir)
//!     .filename("app.log")
//!     .max_size(10 * 1024 * 1024)
//!     .max_files(14)
//!     .zipped_archive(true)
//!     .build()?;
//!
//! let logger = Logger::builder()
//!     .format(timestamp().finalize(json()))
//!     .transport(transport)
//!     .build();
//! log!(logger, info, "application started", port = 8080);
//! logger.close();
//! # std::fs::remove_dir_all(&dir).unwrap();
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod archive;
mod daily_rotate_file;
mod file_names;
mod log_files;

pub use daily_rotate_file::{DailyRotateFile, DailyRotateFileBuilder, DailyRotateRotationHandle};

/// Write a problem to stderr. Unlike `eprintln!` this does not panic when stderr
/// is a pipe nobody reads any more, which must not take logging down with it.
fn report(message: std::fmt::Arguments) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{message}");
}
