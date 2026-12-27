# winston_file

A [winston](https://docs.rs/winston) transport that appends log entries to one file, and can query
them back.

For a new file per day or per size, use
[`winston_daily_rotate_file`](https://docs.rs/winston_daily_rotate_file).

## Install

```toml
[dependencies]
winston = "0.9"
winston_file = "0.4"
```

`winston` also exports the transport as `winston::transports::File`.

## Quick start

```rust
use winston::{
    format::{json, timestamp, FinalizeExt},
    log, LogQuery, Logger, LoggerTransport,
};
use winston_file::FileTransport;

fn main() {
    let path = std::env::temp_dir().join("winston-file-quickstart.log");

    let file = FileTransport::builder()
        .filename(&path)
        .try_build()
        .expect("open the log file");
    let logger = Logger::builder()
        .format(timestamp().finalize(json()))
        .transport(LoggerTransport::queryable(file))
        .build();

    log!(logger, info, "application started", port = 8080);
    log!(logger, warn, "disk space low", used_percent = 92);
    logger.flush().unwrap();

    for result in logger.query_blocking(&LogQuery::new().levels(vec!["warn"])) {
        for entry in result.result.unwrap() {
            println!("[{}] {}", entry.level, entry.message);
        }
    }
    logger.close();
}
```

## What to know before you adopt it

**Format.** The file holds whatever line the logger's format renders. Queries read JSON
lines with string `level` and `message` fields and skip anything else, and a query with
a time window, which `LogQuery::new()` sets, also needs a `timestamp`. Use
`timestamp().finalize(json())` if the file is to be queried.

**Opening.** The file is created if it is missing, and its directory must exist.
`try_build` returns an error when the file cannot be opened; `build` panics.

**Durability.** A logged entry is with the operating system when the write returns. It
is visible to a query and survives a crash of the process. `flush` and `close` also wait
for the disk, which protects against a power loss and can take milliseconds.

If the disk fills up in the middle of a write, the rest of that write is held in memory
and goes out first once there is room. A crash before that loses it, although `log`
succeeded. An ingest through `ingest_handle` returns an error instead and holds none of
the batch, though part of it may be in the file.

An ingest through `ingest_handle` waits for the disk before it returns `Ok`, so that the
caller can delete its copy. On a filesystem that rejects a sync it returns an error, after
the entries have been appended.

**A line cut short.** A crash can leave the file without a final newline. Opening it again
ends that line in place and changes nothing else. Queries skip lines that are not
entries. A drain saves them beside the renamed file, in `<renamed file>.torn` (or
`<renamed file>.torn.<n>` if that name is taken), and yields the rest. A line longer than 16 MiB is treated as not an entry.
A crash while they are saved can leave a `<renamed file>.torn.<pid>-<n>.tmp` file, which
nothing reads or deletes.

**Several processes.** They can append to one file, with two limits.

- One process drains the file at most, or a tool like `logrotate` renames it. On Unix the
  others notice on their next write and open the path again. Two moments are not covered,
  and `log` returns `Ok` for an entry that is lost in them: after the drain has reached
  the end of the renamed file and before that is deleted, and between the check a write
  starts with and the write itself.
- If a process is cut short in the middle of a line, the next entry of another process is
  joined to that line. Queries skip it, and a drain saves it in `.torn`.

**Speed.** Each call to `log` is one write to the operating system. The logger groups
queued entries into one write. Code that drives the transport directly should pass
entries to `log_batch`.

**Size.** The file grows without limit, and a query reads it from the start.

## Moving entries elsewhere

- `ingest_handle()` accepts batches from another transport and appends them as JSON
  lines, whole and between live entries.
- `rotate_handle().rotate_and_drain()` renames the file, continues logging to a new one
  and returns the old entries as a source. Pass the source to
  `winston_transport::proxy::pipe_to_ingest`, then delete the file.
- `rotate_handle().list_pending_drains()` finds renamed files that are still there, such
  as those a crash left behind. It also lists any you kept. Check it at startup, and open
  each one with `FileDrain::open`.
- `FileSource` reads any JSON-lines log file.

Requires Rust 1.88. API docs: [docs.rs](https://docs.rs/winston_file).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
