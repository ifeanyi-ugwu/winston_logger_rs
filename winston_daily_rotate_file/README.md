# winston_daily_rotate_file

A [winston](https://docs.rs/winston) transport that starts a new log file every day, hour or other
period, or when the current one reaches a size. It can compress old files, delete them
past a count, and ship them to another transport.

For a single log file that can be queried, use [`winston_file`](https://docs.rs/winston_file).

## Install

```toml
[dependencies]
winston = "0.9"
winston_daily_rotate_file = "0.5"
```

## Quick start

```rust
use winston::{
    format::{json, timestamp, FinalizeExt},
    log, Logger,
};
use winston_daily_rotate_file::DailyRotateFile;

fn main() {
    let dir = std::env::temp_dir().join("winston-daily-rotate");

    let transport = DailyRotateFile::builder()
        .dirname(&dir)
        .filename("app.log")
        .max_size(10 * 1024 * 1024)
        .max_files(14)
        .zipped_archive(true)
        .build()
        .expect("open the log file");
    let rotation = transport.rotation_handle();

    let logger = Logger::builder()
        .format(timestamp().finalize(json()))
        .transport(transport)
        .build();

    log!(logger, info, "application started", port = 8080);
    logger.close();

    println!("logs are in {}", dir.display());
    println!("rotated so far: {:?}", rotation.list_rotated_files().unwrap());
}
```

## Options

| Option | Default | Effect |
|---|---|---|
| `filename` | required | Name the files are built from. May include a directory. |
| `dirname` | working directory | Directory `filename` is resolved in. An absolute `filename` ignores it. |
| `date_pattern` | `%Y-%m-%d` | [strftime pattern](https://docs.rs/chrono/latest/chrono/format/strftime/). A new file starts when its output changes. |
| `max_size` | none | Bytes at which a new file starts. An entry of that size or more gets a file of its own. |
| `max_files` | none | Files to keep, counting the current one. Empty files are not counted, and are deleted once their date has passed. |
| `zipped_archive` | `false` | Compress a file with gzip once it is rotated. |
| `utc` | `false` | Take dates in UTC in place of local time. |

`build` returns an error if the file cannot be created or the date pattern is not
usable. Files are ordered by the date in their name, so what the pattern renders must be
readable back as a date: include the year and every unit from there down to the smallest
one, use `%p` with a 12-hour `%I`, and use `%Z` only with `utc(true)`. It cannot contain a
path separator.

## What to know before you adopt it

**File names.** The first file of a date is `app.log.2026-01-31`, the next ones are
`app.log_1.2026-01-31` and so on, and a compressed one ends in `.gz`. Each start of the
process begins a new file. Only names of exactly this form, or the form an earlier
release gave them, are deleted or shipped, so other files can share the directory.
When clocks go back, files started in the repeated time keep the last date before the
change and are numbered on, so that names stay in order. `utc(true)` avoids this.

**One filename per logger.** Two loggers with the same filename in one directory take
each other's files for their own, even if their date patterns differ: an hourly
`app.2026-01-31_10.gz` is also the name of a daily archive. The same goes for a filename
that is another one plus `_<number>`, such as `app` and `app_1`. Give those loggers
different names or separate directories.

**One process per filename.** Processes that log to the same filename and directory
each write a file of their own, and compression leaves the others' alone until their
date has passed. Retention and shipping do not: they treat another process's current
file as rotated, and can delete it while that process writes. They spare an empty file
until its date has passed.

On Unix a process whose file was deleted notices on its next write and starts a new one.
`log` returns `Ok` for an entry that is lost in these moments:

- after shipping has read the end of the file and before it deletes it,
- between the check a write starts with and the write itself, if the file is deleted
  then,
- when a process is still writing to a file of a date that has passed: between the last
  look at its size and its deletion, by compression or by the cleanup at startup.

**Durability.** A logged entry is with the operating system when the write returns, and
survives a crash of the process. `flush` and `close` also wait for the disk, which
protects against a power loss and can take milliseconds.

If the disk fills up in the middle of a write, the rest of that write is held in memory
and goes out first once there is room. A crash before that loses it, although `log`
succeeded. An ingest through `ingest_handle` returns an error instead and holds none of
the batch, though part of it may be in the files.

An ingest through `ingest_handle` waits for the disk before it returns `Ok`, so that the
caller can delete its copy. On a filesystem that rejects a sync it returns an error, after
the entries have been appended.

**Failures.** If a new file cannot be created, entries keep going to the current one,
which grows past `max_size` for as long as that lasts. The rotation is tried again once a
second. Problems with rotation, compression and retention are reported on stderr. A file that
could not be compressed stays as it is and is tried again once its date has passed.

**Blocking.** Compression runs on the transport's worker as part of the rotation.
Entries logged meanwhile wait in the queue. A call to an ingest handle waits too, and
blocks the thread its executor runs it on.

**Speed.** Each call to `log` is one write to the operating system. The logger groups
queued entries into one write. Code that drives the transport directly should pass
entries to `log_batch`.

**No queries.** Entries cannot be read back through the logger.

## Shipping rotated files

`archive::ship_rotated_files` sends each rotated file to another transport and deletes
it. The files must hold JSON lines, so log with the `json` format. Call it on a timer;
[`examples/ship_to_mongodb.rs`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston_daily_rotate_file/examples/ship_to_mongodb.rs) shows one pass into
MongoDB.

Delivery is at least once. A pass that fails partway leaves the file, and the next one
sends all of it again.

Lines that are not entries never hold a file up. They are saved in `<file>.torn` (or
`<file>.torn.<n>` if that name is taken), which `max_files` does not count, and the rest
ships. That covers a line a crash cut short, one in another format, and any line longer
than 16 MiB, even a valid entry. A crash while they are saved can leave a
`<file>.torn.<pid>-<n>.tmp` file, which nothing reads or deletes.

Requires Rust 1.88. API docs: [docs.rs](https://docs.rs/winston_daily_rotate_file).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
