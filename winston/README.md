# winston

![Crates.io](https://img.shields.io/crates/v/winston)
![docs.rs](https://img.shields.io/docsrs/winston)

A logging library for Rust modeled on [Winston.js](https://github.com/winstonjs/winston).
A logger fans each entry out to independent transports, each with its own level
and format. File and network transports also get their own queue and worker, so a
slow one does not delay the others until its queue fills. A full queue then blocks
the caller for a file and drops the newest entry for a network service.

## Install

```toml
[dependencies]
winston = "0.9"
```

| Feature | Enable it to |
|---|---|
| `async-log` | `log_async` and the `log_async!`-style macros, which yield instead of parking the thread when a queue is full |
| `log-backend` | route the [`log`](https://crates.io/crates/log) facade through winston |
| `log-backend-kv` | carry `log` key-value pairs as metadata (needs `log-backend`) |

## Quick start

Console and file output, then a query. This is
[`examples/quickstart.rs`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston/examples/quickstart.rs); run it with
`cargo run -p winston --example quickstart`.

```rust
use winston::{
    format::{json, timestamp, FinalizeExt},
    log,
    transports::{stdout, File},
    LogQuery, Logger, LoggerTransport,
};

fn main() {
    let path = std::env::temp_dir().join("winston-quickstart.log");
    let _ = std::fs::remove_file(&path);

    let logger = Logger::builder()
        .level("info")
        .format(timestamp().finalize(json()))
        .transport(stdout())
        .transport(LoggerTransport::queryable(
            File::builder().filename(&path).build(),
        ))
        .build();

    log!(logger, info, "application started", port = 8080);
    log!(logger, warn, "disk space low", used_percent = 92);
    log!(logger, debug, "filtered out: below the info level");

    logger.flush().unwrap();

    let errors_and_warnings = LogQuery::new().levels(vec!["warn", "error"]);
    for result in logger.query_blocking(&errors_and_warnings) {
        for entry in result.result.unwrap() {
            println!("queried: [{}] {}", entry.level, entry.message);
        }
    }

    logger.close();
}
```

## What to know before you adopt it

**Delivery.** `log` hands the entry to each transport's queue and returns. A worker
per transport writes it. `flush()` returns once every earlier entry is written and
the transport has flushed; `close()` does that and shuts the workers down. Call one
of them before the process exits, or queued entries are lost. `winston::init_guarded`
returns a guard that closes the global logger when it drops.

**Async runtimes.** `flush` and `close` block the calling thread, and so do
`remove_transport`, `configure` when it replaces transports, and dropping the last
handle of an open logger. `flush_async` and `close_async` yield instead, also while a
queue is full, so they finish on a current-thread runtime that runs the workers. Await
`close_async` before the last handle drops. The default spawner gives each worker its
own thread; `Logger::builder().spawner(..)` puts workers on a runtime. Inside a
`futures` executor, such as `futures::executor::block_on`, the blocking calls panic.

**Console is direct.** `stdout()` and `stderr()` write on the calling thread, so the
line is out before `log` returns.

**A full queue.** Each transport declares a `MEDIUM`. A `Local` transport (file,
`WriterTransport`) blocks the caller when its queue is full. A `Remote` transport (HTTP,
MongoDB) drops the newest entry, so an unreachable service cannot stall the
application. Override either with `LoggerTransport::with_overflow_policy`. Drops and
failed writes are counted in `Logger::transport_stats`.

**Logging from a transport.** A transport may log, directly or through a library that
emits `log` or `tracing` events. An entry it logs on its worker's thread is dropped and
counted if the target queue is full, because the worker could be waiting for itself.
`winston::is_delivering` tells a bridge that the current thread is a worker, or is inside
a direct sink's writer, so that it can leave such entries out. On that thread `flush`
and `query_blocking` return an error, and `close` returns at once while the workers
finish on their own. The next `flush` or `close` that can wait, or the guard from
`init_guarded`, waits for them.

Work that a transport moves to another thread, such as `spawn_blocking`, is not covered.
It blocks on a full queue, and a transport that waits for work logging into its own full
queue hangs. A transport also hangs if it waits for a thread that flushes or closes the
logger that feeds it, for example a helper thread that its `close` joins.

A transport that forwards entries to another logger should await `log_async` (feature
`async-log`) and `flush_async`. Forwarding with `log` drops whatever the other queue has
no room for. Its `flush` must await `flush_async` on that logger and its `close` must
await `close_async`, or closing the outer logger returns before the inner one has
written its entries. It must never await either on the logger that feeds it.

**Failed writes.** An error from a transport is counted and reported, and the
transport keeps receiving entries. By default the report is a rate-limited line on
stderr. Replace it with `LoggerTransport::on_error`. Wrap a transport in
`winston_transport::Retry` to retry a failed write for a bounded time.

**Querying.** `Logger::query` returns one result per queryable transport, each with
its own `Result`, so a failing reader does not hide the others. Register a transport
with `LoggerTransport::queryable`, which requires it to implement `Queryable`. The
file transport reads its lines back as JSON and filters on `timestamp`, so give it
`timestamp().finalize(json())` as above.

**Formats.** Formats come from [logform](https://docs.rs/logform). `timestamp().finalize(json())`
runs `timestamp` once per entry and renders per transport. `timestamp().chain(json())`
is also a complete format, but as the logger's format it runs `timestamp` again for each
transport that renders with it. A structured transport, or one with its own format,
receives no timestamp from it. A transport that implements `Transport<LogInfo>`
(registered with `LoggerTransport::structured`) receives the record without a rendered
line, and its route skips rendering.

**Child loggers.** `logger.child(bindings)` returns a handle that adds the bindings to
every entry that lacks the key. It shares the parent's transports, and dropping it
does not close them while another handle remains.

## Write a transport

A transport implements `log`. `flush`, `close` and `log_batch` have defaults. This is
[`examples/custom_transport.rs`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston/examples/custom_transport.rs).

```rust
use std::sync::{Arc, Mutex};

use winston::{
    format::{FormattedEntry, LogInfo},
    log, Logger, LoggerTransport, Medium, Transport, TransportResult,
};

/// Collects rendered lines in memory.
#[derive(Clone, Default)]
struct Memory(Arc<Mutex<Vec<String>>>);

impl Transport for Memory {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        self.0.lock().unwrap().push(entry.to_string());
        Ok(())
    }
}

fn main() {
    let memory = Memory::default();
    let logger = Logger::builder()
        .transport(
            LoggerTransport::new(memory.clone())
                .with_level("warn")
                .on_error(|op, err| eprintln!("memory transport {op:?} failed: {err}")),
        )
        .build();

    logger.log(LogInfo::new("info", "below the transport's level"));
    log!(logger, error, "reaches the transport", code = 7);
    logger.flush().unwrap();

    for line in memory.0.lock().unwrap().iter() {
        println!("{line}");
    }
}
```

A transport that connects to a service opens the connection on its first `log` and
retries on the next, so a failed connection recovers. A transport with a bulk write
path overrides `log_batch` and sets `BATCHED = true`. A transport that overrides
`close` flushes there too, since `close` can run without a `flush` before it. A
transport that can be read back implements `Queryable`; one that accepts batches from
another implements `Ingestible`.

## Crates

| Crate | Purpose |
|---|---|
| `winston_transport` | the `Transport`, `Queryable` and `Ingestible` traits, `Retry`, and the proxy drains |
| `winston_file`, `winston_daily_rotate_file` | file transports |
| `winston_http`, `winston_mongodb` | network transports |
| `winston_tracing` | `tracing` layers |
| `winston_streams` | adapters to WHATWG streams |
| `logform` | formats |

## More

- API docs: [docs.rs/winston](https://docs.rs/winston), or `cargo doc --open`.
- Design: [ADR 0010](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/docs/adr/0010-sink-algebra.md).
- Examples: [`examples/`](https://github.com/ifeanyi-ugwu/winston_logger_rs/tree/main/winston/examples).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
