# logmark

A benchmark that logs the same events as JSON through several Rust loggers to the
same output, with none lost, and compares their throughput and the time each call
takes from the caller. The loggers are `env_logger`, `fern`, `slog`, `slog-async`,
`tracing`, `tracing-appender` and `winston`, which runs both queued and direct
(`winston-direct`). winston's author wrote the harness.

It is not published to crates.io. Run it from the repository root:

```sh
# check that each logger delivers every record intact
cargo run -p logmark -- verify

# a short run: prints rates, with too few rounds to compare loggers
cargo run --release -p logmark -- run --quick

# the full run: groups loggers into tiers, in an estimated 12 to 15 minutes
cargo run --release -p logmark -- run
```

Each run is saved to `logmark/results/<time>.json`, which git ignores.

[`docs/design.md`](docs/design.md) defines equal work, the metrics and the
statistics, and marks which parts are built.
