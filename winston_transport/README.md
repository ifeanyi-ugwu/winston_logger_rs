# winston_transport

![Crates.io](https://img.shields.io/crates/v/winston_transport)
![docs.rs](https://img.shields.io/docsrs/winston_transport)

The traits a [winston](https://docs.rs/winston) log destination implements, plus the pieces that
build on them: query types, a retry wrapper and the helpers that copy entries from
one transport to another. It has no dependency on the logger or on a streams library.

## Install

```toml
[dependencies]
winston_transport = "0.8"
```

## Implement a transport

A transport writes the entries it is given. The logger owns queueing and threading: it
runs one worker per transport and calls `log`, then `flush` on request and `close` at
teardown. A transport with a bulk write sets `BATCHED` to `true`, and the worker passes
entries that are waiting together to `log_batch`.

```rust
use winston_transport::{FormattedEntry, Medium, Transport, TransportResult};

struct Stderr;

impl Transport for Stderr {
    const MEDIUM: Medium = Medium::Local;

    async fn log(&mut self, entry: FormattedEntry) -> TransportResult<()> {
        eprintln!("{entry}");
        Ok(())
    }
}
```

- `MEDIUM` is required. It sets the default for a full queue: `Local` blocks the caller,
  `Remote` drops the newest entry.
- `log` takes a `FormattedEntry` by default. Implement `Transport<LogInfo>` for a
  structured store that does not want a rendered line.
- An `Err` from `log`, `flush` or `close` is reported and counted. The transport
  keeps receiving entries.
- An `Err` means that nothing from the call was delivered and that the transport kept
  no part of it, so the same call can be repeated. Do not collect entries across `log`
  calls to send later; use `log_batch`. Two exceptions:
  the default `log_batch` stops at the first error and leaves the entries before it
  delivered, and a transport may deliver what it can and name the rejected entries in a
  permanent error.
- When only the acknowledgement was lost, as in a timeout, the destination may have stored
  the entry. Repeating the call then writes it twice, unless the destination deduplicates.
- Build an error with `TransportError::permanent` when repeating the call cannot help,
  such as a rejected payload, and with `TransportError::other` otherwise. An error hook
  reaches the original error through `downcast_ref`.
- There is no `start`. Open a connection on the first `log` and retry on the next.
- Set `BATCHED = true` and override `log_batch` when the store has a bulk write. Both
  are needed: without `BATCHED` the override is never called.
- `close` calls `flush` unless overridden.

## Capabilities

| Trait | Adds |
|---|---|
| `Queryable` | `query_handle()`, a read handle the logger keeps after the transport moves into its worker |
| `Ingestible` | `ingest_handle()`, a write handle for batches produced elsewhere |

Neither is part of `Transport`. `winston::LoggerTransport::queryable` requires
`Queryable`, so a write-only transport cannot be registered as queryable.

## Retry

`Retry::new(transport, limit)` re-runs a failed `log`, `flush` or `log_batch` with
doubling delays until it succeeds or `limit` passes, then returns the last error.

- `limit` covers a whole outage, not one call. Once it is spent, each call makes at most
  one attempt.
- A transient error built `with_retry_after` asks for a delay. `Retry` pauses that long, or
  for its backoff if longer. A delay longer than what is left of the window is not waited
  out. Until it has passed, later calls of that kind do not reach the transport: each waits
  out the rest if it fits its window, and otherwise returns the error. A call held back
  counts as a transient failure, so it does not end the outage. The entries of calls that
  return the error are lost and reported. A delay over one hour counts as one hour, and the
  attempt made by `close` is not held back.
- Writes and flushes have separate outages. An outage ends when a call of that kind
  succeeds, and any `Ok` from `flush` counts, whether or not there was something to flush.
- It also ends when more than `limit` of idle time passes between the last transient
  failure of that kind and the next call of that kind. Time inside a call is not idle,
  including a call of the other kind and one that ends in a permanent error. A call that
  its caller drops half-way is not counted as idle either. Time between calls is idle,
  including the time a logger's `on_error` hook takes.
- `Logger::close` waits for the queue to drain. While no call succeeds, that takes at most
  twice `limit`, plus at most one attempt per call and one closing attempt that is not
  retried, unless the time between calls (for example a slow `on_error` hook) adds up to
  more than `limit`. That restores a window, and so does each success, so an endpoint that
  fails on and off can take longer too.
- A `TransportError::permanent` error is never retried and does not change the outage.
- The wait works on any executor and does not block it. It does hold the transport's
  worker, so pair `Retry` with a `Remote` transport.
- `limit` does not cut an attempt short. A transport that can hang needs its own timeout.
- `initial_delay` (50 ms) and `max_delay` (5 s) tune the backoff. Neither shortens a delay
  the destination asks for.

## Copying between transports

`proxy::pipe_to_ingest` drains a query source into an ingest handle in batches and
returns a `DrainReceipt` on full success. `proxy::fan_out_to_ingests` broadcasts one
source to several targets and reports what each received, with its last error;
`FanOutStats::into_drain_receipt` yields a receipt when every target took everything.
Those two are the only sources of a receipt, which
`MongoDBConsumeToken::delete_consumed` requires before it deletes. `content_id` derives
a stable key so an idempotent target can absorb a re-ship. The delivery model is
at-least-once; see the [`proxy`](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/winston_transport/src/proxy.rs) module docs.

## Streams

Adapters to WHATWG streams live in [`winston_streams`](https://github.com/ifeanyi-ugwu/winston_logger_rs/tree/main/winston_streams).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
