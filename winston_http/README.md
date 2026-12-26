# winston_http

![Crates.io](https://img.shields.io/crates/v/winston_http)
![docs.rs](https://img.shields.io/docsrs/winston_http)

A [winston](../winston) transport that POSTs log entries to an HTTP endpoint as JSON.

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
async fn main() {
    let logger = Logger::builder()
        .spawner(tokio_spawner())
        .transport(Retry::new(
            HttpTransport::builder()
                .url("http://localhost:8080/logs")
                .build(),
            Duration::from_secs(30),
        ))
        .build();

    log!(logger, info, "service started", port = 8080);
    logger.close_async().await;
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
  endpoint that deduplicates on `_id` absorbs a repeated POST.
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
| `headers` | Extra request headers, such as an API key. |
| `timeout` | Per-request timeout. Defaults to 10 seconds and applies to a supplied client too. |
| `client` | A `reqwest::Client` to send with, for a private CA, a proxy or a shared pool. It is `reqwest` 0.12's type, so add that version to your dependencies. |

The transport is `Medium::Remote`: when its queue is full, the newest entry is
dropped instead of stalling the application.

## Errors

An `Err` from a write means the transport kept nothing from that call, so repeating
it is safe. It does not mean the endpoint stored nothing: when a request times out or
its answer is lost, the endpoint may have accepted it, and a repeat delivers the
entry twice. Each entry carries an `_id` derived from its level, message and
fields, so every repeat of one entry has the same `_id` and a receiver can
deduplicate on it. Two entries with identical level, message and fields share an
`_id` as well. The transport sends no other identifier.

A non-2xx answer is an `HttpError { status, retry_after }`:

```rust
if let Some(http) = err.downcast_ref::<winston_http::HttpError>() {
    eprintln!("endpoint answered {}", http.status);
}
```

- A 3xx, and a 4xx other than 408 and 429, is permanent and `Retry` does not repeat
  it. Everything else is transient.
- Redirects are not followed. A followed redirect turns the POST into a GET and
  drops the body, so a 3xx is an error, and so is an answer from a different URL
  than the one requested. Point the URL at the final address.
- `retry_after` holds a `Retry-After` given in seconds. `Retry` does not read it.
- A failed write because no tokio runtime is running is permanent.
- Error text never contains the URL, so a token in the query string does not reach
  error reporting.

## License

MIT
