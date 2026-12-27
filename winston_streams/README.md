# winston_streams

Adapters between [winston](https://docs.rs/winston) transports and
[WHATWG streams](https://crates.io/crates/whatwg_streams). The logger core does not
depend on streams; this crate connects the two at the edge.

## Install

```toml
[dependencies]
winston_streams = "0.1"
```

It requires exactly `whatwg_streams` 0.1.0-alpha.12, since a later alpha can change
the stream types. A direct dependency on `whatwg_streams` has to use that version.

## What it provides

| Item | Direction |
|---|---|
| `TransportSink` | a `Transport` driven through a `WritableStream` |
| `SinkTransport` | a `WritableSink` run as a `Transport` |
| `readable` | a query source exposed as a `ReadableStream` |
| `transform_stream` | a `Format<LogInfo>` run as a `TransformStream` |

A stream error is terminal. A `SinkTransport` whose sink fails therefore fails every
later write, where a native transport reports the error and carries on. Those errors are
permanent, so `Retry` does not repeat them.
`SinkTransport` is `Medium::Local`; override the overflow policy on its
`LoggerTransport` for a remote sink.

Both adapters take the entry type of what they wrap, `FormattedEntry` or `LogInfo`.
Register a `SinkTransport` over a `LogInfo` sink with `LoggerTransport::structured`.

Flushing a stream's writer does not reach `Transport::flush`. `TransportSink` flushes
its transport when the stream is closed, aborted or ended by a failed write. A
`SinkTransport` has no flush to offer, so `Logger::flush` does not empty a sink's own
buffer.

## Use an existing sink as a transport

```rust,ignore
use winston::{default_spawner, Logger};
use winston_streams::SinkTransport;

let logger = Logger::builder()
    .transport(SinkTransport::new(my_writable_sink, |fut| default_spawner()(fut)))
    .build();
```

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
