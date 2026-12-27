# winston for Rust

[![CI](https://github.com/ifeanyi-ugwu/winston_logger_rs/actions/workflows/ci.yml/badge.svg)](https://github.com/ifeanyi-ugwu/winston_logger_rs/actions/workflows/ci.yml)

A logging library modeled on [Winston.js](https://github.com/winstonjs/winston).
A logger fans each entry out to independent transports, each with its own level
and format. File and network transports also get their own queue and worker, so a
slow one does not delay the others until its queue fills. A full queue then blocks
the caller for a file and drops the newest entry for a network service.
This repository holds the logger, its transports and its formats.

## Install

```toml
[dependencies]
winston = "0.9"
```

Rust 1.88 or later.

## Quick start

```rust
use winston::{log, transports::stdout, Logger};

fn main() {
    let logger = Logger::builder().transport(stdout()).build();

    log!(logger, info, "application started", port = 8080);

    logger.close();
}
```

It prints:

```json
{"level":"info","message":"application started","port":8080}
```

The [`winston` README](winston/README.md) covers file output, querying, delivery
guarantees, async runtimes, optional features and custom transports. API docs are
on [docs.rs/winston](https://docs.rs/winston), and runnable programs are in
[`winston/examples`](winston/examples).

## Crates

| Crate | Use it to |
|---|---|
| [`winston`](winston/README.md) | log from an application |
| [`winston_file`](winston_file/README.md) | append to one file and query it back |
| [`winston_daily_rotate_file`](winston_daily_rotate_file/README.md) | start a new file by date or size |
| [`winston_http`](winston_http/README.md) | POST entries to an HTTP endpoint |
| [`winston_mongodb`](winston_mongodb/README.md) | store entries in MongoDB and query them back |
| [`winston_tracing`](winston_tracing/README.md) | send `tracing` events to winston transports |
| [`logform`](logform/README.md) | compose log formats |
| [`winston_transport`](winston_transport/README.md) | write your own transport |
| [`winston_streams`](winston_streams/README.md) | connect transports to WHATWG streams |
| [`record_filter`](record_filter/README.md) | filter records in memory, or translate the filter to a database query |

[`logmark`](logmark/README.md) benchmarks Rust loggers and is not published.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Each crate keeps its own `CHANGELOG.md`.

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
