# winston_http

![Crates.io](https://img.shields.io/crates/v/winston_http)
![docs.rs](https://img.shields.io/docsrs/winston_http)

A [winston](https://docs.rs/winston) transport that POSTs log entries to an HTTP endpoint as JSON.

```toml
[dependencies]
winston = "0.9"
winston_http = "0.5"
winston_transport = "0.8"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

Rust 1.88 or later: `winston_transport` depends on a crate that requires it.

## Quick start

The transport needs a tokio runtime. Build the Logger with `tokio_spawner()` so its
per-transport task runs there too, and wrap the transport in `Retry` to ride out an
endpoint that is briefly down.

```rust
use std::time::Duration;
use winston::{log, Logger};
use winston_http::{tokio_spawner, HttpTransport};
use winston_transport::Retry;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let logger = Logger::builder()
        .spawner(tokio_spawner())
        .transport(Retry::new(
            HttpTransport::builder()
                .url("http://localhost:8080/logs")
                .build()?,
            Duration::from_secs(30),
        ))
        .build();

    log!(logger, info, "service started", port = 8080);
    logger.close_async().await;
    Ok(())
}
```

Start a receiver first. This one prints each body it gets and answers 200:

```sh
python3 -c "from http.server import *; H=type('H',(BaseHTTPRequestHandler,),{'do_POST':lambda s:(print(s.rfile.read(int(s.headers['Content-Length'])).decode(),flush=True),s.send_response(200),s.send_header('Content-Length','0'),s.end_headers())}); HTTPServer(('127.0.0.1',8080),H).serve_forever()"
```

In your own setup, point the URL at your collector.

## What is sent

- One entry is a JSON object and several are a JSON array, with
  `Content-Type: application/json` unless `headers` sets its own `Content-Type`.
- Each entry is the flattened record plus an `_id` derived from its content. An
  endpoint that deduplicates on `_id` absorbs a repeated POST. An entry with its
  own `_id` field is sent with that value instead.
- The Logger's queue batches the entries that are waiting, so a burst is one
  request and a quiet service sends each entry as it arrives. The transport holds
  no buffer of its own.
- A batch is always an array. A receiver that accepts only objects answers 400,
  which is permanent, and the batch of up to 64 entries is lost. There is no
  object-only mode.

## Configuration

| Builder method | Meaning |
|---|---|
| `url` | Endpoint. Required. |
| `headers` | Extra request headers, such as an API key. An `Authorization` entry replaces the credentials in the URL, which are otherwise sent as basic authentication. |
| `timeout` | Per-request timeout. Defaults to 10 seconds. Keep it well below the `Retry` limit; see [Timeouts and Retry](#timeouts-and-retry). |
| `configure_client` | A closure that adjusts the `reqwest::ClientBuilder`, for a private CA or a proxy. It is `reqwest` 0.12's type, so add that version to your dependencies. The transport applies it first, then turns redirects off and sets the timeout, so the closure cannot change either. |

The transport is `Medium::Remote`: when its queue is full, the newest entry is
dropped instead of stalling the application.

## Errors

`build` returns a `BuildError` when the URL is missing, does not parse, or is not
`http` or `https`, such as `localhost:8080/logs`, or when the `reqwest` client cannot
be built from the `configure_client` settings; the client's error is its `source()`.

An `Err` from a write means the transport kept nothing from that call, so repeating
it is safe. It does not mean the endpoint stored nothing: when a request times out or
its answer is lost, the endpoint may have accepted it, and a repeat delivers the
entry twice. A request in flight when its runtime shuts down is sent again on the
runtime that is running, which can deliver it twice without any `Retry`. Each entry
carries an `_id`, derived from its level, message and fields unless it has an `_id`
field of its own. Every repeat of one entry has the same `_id`, and a receiver can
deduplicate on it. Two entries with identical level, message and
fields share an `_id` as well. The transport sends no other identifier.

A non-2xx answer is an `HttpError { status, retry_after }`:

```rust
if let Some(http) = err.downcast_ref::<winston_http::HttpError>() {
    eprintln!("endpoint answered {}", http.status);
}
```

- A 3xx, and a 4xx other than 408 and 429, is permanent and `Retry` does not repeat
  it. A request that cannot be built, such as one with an invalid header name, is
  permanent too. Other failures are transient, apart from the runtime failures
  below.
- Redirects are never followed, whatever `configure_client` sets. A followed
  redirect turns the POST into a GET and drops the body, so a 3xx is an error.
  Point the URL at the final address.
- `retry_after` holds a `Retry-After` given in seconds; a date is ignored. On a
  transient answer `Retry` waits that long if it fits in what is left of its
  window; see [Timeouts and Retry](#timeouts-and-retry). A delay over one hour
  counts as one hour.
- A write fails permanently when no tokio runtime is running, when the runtime it
  used has shut down and none other is running, and when the runtime lacks its
  time and IO drivers. Build runtimes with `enable_all`, which `#[tokio::main]`
  does.
- Error text never contains the URL, so a token in the query string does not reach
  error reporting.

## Timeouts and Retry

`Retry` bounds the waiting between attempts, not the attempts. A `Retry-After`
longer than what is left of its window stops requests until it has passed, and the
batches written meanwhile are lost and reported: with a 30 s limit, a 60 s delay
loses what is logged during it, unless logging pauses for longer than the limit.
Once the window is spent, each queued batch still gets one attempt of up to
`timeout` unless a requested delay is still running, so closing the Logger against
an endpoint that hangs takes roughly the `Retry` limit plus the number of queued
batches times `timeout`. Set `timeout` well below the `Retry` limit, and expect a
longer `close` when the queue is full.

## Runtimes

- A current-thread runtime runs a request only while its thread is driving the
  runtime. A write awaited while that thread is blocked, as with the synchronous
  `Logger::close` and `Logger::flush`, or idle, never progresses, and the request
  timeout cannot fire. Use `close_async` there, or a multi-thread runtime.
- The runtime needs its time and IO drivers (`enable_all`).

## License

Licensed under either the [Apache License, Version 2.0](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-APACHE) or the
[MIT license](https://github.com/ifeanyi-ugwu/winston_logger_rs/blob/main/LICENSE-MIT), at your option.
