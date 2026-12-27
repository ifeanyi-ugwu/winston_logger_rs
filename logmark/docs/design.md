# logmark design

logmark answers one question: for the same JSON records, delivered to the same
place with none lost, what does each Rust logger cost the caller and the machine?

It serves a reader choosing a logger, who has reason to suspect a harness written
by winston's author, and a winston maintainer checking for regressions. It does
not produce a composite score, and it does not measure disk durability, network
transports or terminal speed. `winston/benches` keeps the winston-internal
microbenchmarks.

Built: `logmark verify`, and `logmark run` with the `file`, `file-mt` and `null`
scenarios, delivered throughput, caller time, the statistics, the terminal report
and the saved JSON. Latency, disabled calls, allocations, `compare`, `--against`,
`report` and the remaining scenarios are not.

## Equal work

### The harness owns the writer

Adapters never open files. Each receives a `ProbeWriter` that:

- counts records, bytes and write calls to the OS;
- applies one buffering policy to every logger;
- writes to a file or a null device. The null device sits under the line buffer,
  so formatting still runs.

The default policy is one write per record (`LineWriter`). An 8 KiB buffer is a
separate opt-in scenario, limited to loggers that do not flush every record.

### Record contract

One line of valid JSON per record: an RFC 3339 UTC timestamp with at least
microsecond precision, level, message, `seq`, `user`, `path`, `status` and
`elapsed_ms`. Values come from a pre-generated pool of 1,024 events with varying
lengths. One in 16 needs escaping.

Each logger uses its own JSON encoder where it documents one (winston, tracing,
slog). env_logger and fern share one `serde_json` encoder. The report labels each
row `native` or `shared`.

### Verification

`logmark verify` runs each logger in its own process, with 1 and with 4
producer threads, against a queue of 64 records and a first write that stalls for
200 ms. The producers have to block on a full queue, so a logger configured to
drop fails. It checks that:

- every record arrives: one line of valid JSON for each `seq`, and no others;
- decoded fields equal the source event, and debug calls write nothing;
- the run made one write per record.

`logmark run` verifies each logger before timing it, and one that fails is not
timed. Every timed file run gets the same content checks, outside the clock. A
`null` run checks the record count. A failed run prints `FAILED: <reason>` in
place of a result.

## Metrics

| Metric | Definition |
|---|---|
| Delivered throughput (ranked) | start barrier until record N has reached the OS |
| Caller time per record | start barrier until the last producer returns, times threads, over N |
| Latency | paced at 20,000 calls/s; return time minus scheduled time; p50, p99, p99.9, max |
| Disabled call | mean cost of a debug call at info level, shown beside the empty loop |
| Allocations and peak heap | separate untimed pass with a counting system allocator |

Async loggers get the same queue: 8,192 records, block when full, with 500,000
records per run. The probe's count ends the clock, not the library's shutdown
call. A run that has not delivered within 30 s is `INCOMPLETE`. Warm-up is
10,000 records in the same process.

Measuring from the scheduled time charges a stall to the calls that should have
happened during it (coordinated omission).

## Statistics

- One process per measurement.
- 10 rounds, each running every cell once in a random order with a recorded seed.
- Median and full range.
- Loggers are compared by the 10 per-round ratios. The 2nd to 9th ordered ratios
  cover the true median 97.9% of the time.
- A difference is reported only if that interval excludes 1.0 and the median
  ratio differs by at least 5%.
- winston runs twice under two labels as an A/A control. A larger gap between
  them, in any scenario, replaces the 5% threshold for that run.
- Fewer than 6 rounds have no 95% interval, and nothing is compared.
- Results are grouped in tiers, not numbered ranks.
- The report names any round that ran more than 20% from the typical speed
  across loggers, and records the load average before the run.

## Scenarios

| Scenario | Target | Threads | Default | Quick |
|---|---|---|---|---|
| `file` | file, one write per record | 1 | yes | yes |
| `file-mt` | same | 4 | yes | no |
| `null` | null device | 1 | yes | yes |
| `latency` | file, paced | 1 | yes | yes |
| `disabled` | none | 1 | yes | no |
| `buffered` | file, 8 KiB buffer | 1 | no | no |
| `context` | file, fields bound to a child logger or span | 1 | no | no |
| `fanout` | 1, 2 and 4 outputs | 1 | no | no |
| `defaults` | file, each library's own queue and overflow policy, delivered % | 4 | no | no |

`defaults` is never ranked by speed. There is no stdout scenario: under a parent
process it measures a pipe.

Estimated wall time is 12 to 15 minutes for a full run and about 1 minute for a
quick run. A quick run is 3 rounds of 100,000 records and prints no tiers.

## Loggers

env_logger, fern, slog, slog-async, tracing, tracing-appender, winston and
winston-direct (`LoggerTransport::from_sink`, the synchronous peer of slog and
tracing). spdlog-rs and flexi_logger follow.

```rust
pub struct Spec {
    pub name: &'static str,
    pub delivery: Delivery, // Caller | Worker
    pub encoder: Encoder,   // Native | Shared
}

pub trait Adapter: Sized + Send + Sync + 'static {
    const SPEC: Spec;
    /// Called once per process, so it may install a global logger.
    fn install(setup: Setup) -> Self;
    fn event(&self, event: &Event<'_>);
    fn disabled(&self, event: &Event<'_>);
    /// Hands over everything accepted. The probe shows when delivery is done.
    fn finish(self);
}
```

`Setup` carries the output and the queue capacity. The runner is generic over
`Adapter`, so the timed loop has no virtual call. A new logger is an `Adapter`
impl and a line in `registry!`.

## Reporting

The terminal report prints the machine, rustc, git SHA, seed and a line saying
winston's author wrote the harness. Each row shows tier, delivered records/s,
range, caller ns/record, writes/record, bytes/record and encoder. With at least
6 rounds, a summary prints for `winston` and for `winston-direct`, whichever ran,
losses first.

- A run saves `results/<time>.json`, ignored by git. It holds every round, under
  a `schema` version and an environment block (CPU, core layout, OS, power source,
  rustc, debug flag, git SHA, dirty flag, timer resolution, crate versions).
- `RESULTS.md` is generated from one published JSON file.
- `report --publish` refuses a dirty tree, a quick run, a debug build, or any
  failed or missing cell.

## CLI and layout

```
logmark run [--quick] [--only a,b] [--scenario s,..] [--rounds N] [--records N]
            [--seed N] [--save FILE] [--against BIN]
logmark verify
logmark compare OLD NEW
logmark report FILE [--publish]
```

`compare` refuses results from different machines, toolchains or settings, and
reports `inconclusive` if unchanged competitors moved more than 5%. `--against`
interleaves an older logmark binary with the current one, so drift hits both.

```
src/
  main.rs  runner.rs  cell.rs  workload.rs  probe.rs
  verify.rs  stats.rs  report.rs  schema.rs  env_info.rs
  adapters/{mod,log_facade,slog_drains,tracing_fmt,winston_logger}.rs
```

The child writes its result to a file, never to stdout. Loggers allocate through
the system allocator. CI runs `verify` and a short `run` that checks the pipeline,
not the numbers.

## Stages

1. Adapters, `ProbeWriter`, workload, `verify`.
2. `file`, `file-mt`, `null`, rounds, tiers, A/A control, JSON output, terminal
   report. The old harness is deleted.
3. `compare` and `--against`.
4. `latency`, `disabled`, allocation pass.
5. Methodology page, `report --publish`, first committed results.
6. `context`, `fanout`, `buffered`, `defaults`, more loggers.

## Limits

- The shared writer needs a lock that tracing and a raw `File` would not
  otherwise take. It affects `file-mt` most.
- The probe adds a fixed cost to every logger, which compresses ratios on `null`.
- macOS has no core pinning. Four producers plus a worker on four performance
  cores will be noisy.
