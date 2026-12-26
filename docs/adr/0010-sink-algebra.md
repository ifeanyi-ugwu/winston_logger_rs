# ADR 0010 — Sink algebra

**Status:** Accepted. Migration steps 1 to 6 are implemented. Supersedes [ADR 0004](0004-two-tasks-per-transport.md) and
[ADR 0007](0007-shallow-writablestream-high-water-mark.md) when step 2 of the
[Migration](#migration) ships. Amends [ADR 0002](0002-direct-dispatch-backpressure.md)
(the per-slot mailbox stays; its owner changes) and [ADR 0005](0005-loginfo-data-model-and-formattedentry-boundary.md)
(format output becomes a type, not a field).

## Context

The logger has no seams. Formatting, level filtering, queueing, overflow, stats and
lifecycle meet inside `Routing` and `TransportSlot`, both private. The public pieces are
`Format`, `Transport` and a monolithic `Logger`, so nothing between them can be
reused, wrapped or tested alone.

In JS winston every piece is a stream, so any piece composes with any other. The Rust
port needs the same property, not the same mechanism.

Symptoms:

- Transports, levels and format are stored in both `SharedState` and `Routing`
  (`logger.rs:77-83`, `pipeline.rs:457`) under two locks.
- Two level filters exist (`logger.rs:235-280`, `pipeline.rs:501-518`) and can disagree.
- `dispatch_entry` and `dispatch_entry_async` (`pipeline.rs:570`, `613`) differ only in how
  they wait.
- `Flush` and `Close` travel in the data queue (`pipeline.rs:312`), so `DropOldest`
  can evict them.
- `winston_tracing`'s `DirectLayer` rebuilds format, stream and fan-out because the
  logger's parts cannot be reused.
- `Transport` carries write, lifecycle, query and ingest. `ingest_handle` is never
  called by `winston`.
- `TransportResult` aliases the streams crate's result, and a sink error is terminal by
  stream semantics. `slot_pump` discards it (`pipeline.rs:370`).
- `Transport` has no `flush`, so `flush()` waits for `log` calls to return and does not
  flush a buffered writer.
- The generic payload (`Transport<L>` on `main`) is replaced by `FormattedEntry` and
  `LogInfo`.

Requirements the design must keep:

- The dominant caller is synchronous application code.
- Block and drop overflow, chosen per transport.
- Per-transport level and format.
- Query and proxying while a writer is live.
- Log-anything: the transport and format path keeps free type parameters.

The streams crate cannot carry the hot path. It has no atomic try-enqueue, no hard bound
(the command channel is unbounded and the backpressure flag is stale while a sink is
blocked in `write`), no eviction, no way to park a thread, and sink errors are terminal.
The gaps are recorded in the streams repository.

## Decision

One object-safe `Sink<E>` trait. Queues, filters, formats, fan-out and the logger are
all `Sink`s or wrap one. Layers, bottom to top; each knows nothing above it.

| Layer | Crate | Responsibility |
|---|---|---|
| L0 Record | `logform` | `LogInfo`, `Meta`, `Levels`, `Leveled` |
| L1 Format | `logform` | Type-changing transforms |
| L2 Transport | `winston_transport` | Write, flush, close to one destination |
| L3 Queue | `winston` | Bounded buffer with an overflow policy |
| L4 Sink | `winston` | Routing, queueing, filtering, fan-out |
| L5 Logger | `winston` | Handle over one fan-out; `child()` |
| L6 Edges | various | Builder, global, macros, `log`/`tracing` adapters, proxying, `winston_streams` |

Signatures are sketches. Names and exact bounds are settled at implementation.

### L1 Format

```rust
trait Format<In> { type Out; fn transform(&self, input: In) -> Option<Self::Out>; }
// timestamp(): LogInfo -> LogInfo      json(): LogInfo -> FormattedEntry
```

`chain` requires each step's output to be the next step's input. A structured
transport takes `LogInfo` and a string transport takes `FormattedEntry`, so a
structured sink never pays to render.

`Finalizer` remains as a convenience for steps that only render a string: every
`Finalizer` is a `Format<LogInfo, Out = FormattedEntry>`. `FormatPipeline` and
`FinalizeExt::finalize` remain. They keep the shared transform stage apart from the
per-transport terminal stage, so a logger runs `timestamp` once per entry
([ADR 0008](0008-two-pass-format-composition.md)). `timestamp().chain(json())` is a
complete format too, but it fuses the stages and runs the transform per transport.

### L2 Transport

```rust
trait Transport<E = FormattedEntry>: Send + 'static {
    const MEDIUM: Medium;                       // Local | Remote, required
    fn log(&mut self, entry: E) -> impl Future<Output = Result<(), TransportError>> + Send;
    fn log_batch(&mut self, entries: Vec<E>) -> impl Future<Output = Result<(), TransportError>> + Send;
    fn flush(&mut self) -> impl Future<Output = Result<(), TransportError>> + Send;
    fn close(self) -> impl Future<Output = Result<(), TransportError>> + Send;
}
trait Queryable    { fn query_handle(&self) -> Box<dyn DynQueryHandle>; }
trait Ingestible   { fn ingest_handle(&self) -> Box<dyn DynIngestHandle>; }
```

- `TransportError` is winston's own type. An `Err` from `log` is reported and the
  transport continues. `source()` and `downcast_ref` give the wrapped error, and
  `TransportError::permanent` marks a failure that repeating the call cannot clear, and
  `with_retry_after` carries the delay a destination asks for.
- `Err` from `log`, `log_batch` or `flush` means that nothing from that call was delivered
  and that the transport holds no partial state from it. Repeating the call with the same
  input neither loses nor duplicates an entry, as far as the backend allows. A transport
  does not collect entries across `log` calls; batching belongs to the queue. `flush`
  empties write buffers only. There are two exceptions:
  - `log_batch` on a transport without `BATCHED`. The default writes entry by entry, so its
    `Err` leaves the entries before the failed one delivered, also through `Retry`. The
    Logger calls `log_batch` only on a `BATCHED` transport, so only direct callers see this.
  - A transport may deliver the entries it can and return a permanent error that names the
    rejected ones, such as `RejectedEntries` in `winston_mongodb`. The transport documents
    this and whether a repeat would write the delivered entries again. `Retry` never repeats
    a permanent error, so it adds no duplicates.
- `DynIngestHandle::ingest` is at least once. `Ok` means the store acknowledged every
  entry. After an `Err` any part of the batch may have been written, so the caller keeps its
  copy and repeats the whole batch.
- A network transport sets `BATCHED`, makes `log_batch` all or nothing from the caller's
  view apart from rejected entries, classifies its failures as permanent or transient, and
  never fails a write because of optional setup such as an index.
- There is no `start`. A transport that needs a connection opens it lazily on the first
  `log` and retries on the next, so a failed startup recovers.
- `Queryable` and `Ingestible` are optional capabilities. `Transport` carries neither.
  `LoggerTransport::queryable(t)` requires `T: Queryable`.
- `E` is `FormattedEntry` or `LogInfo` (`TransportEntry`). A route feeding a
  `Transport<LogInfo>`, registered with `LoggerTransport::structured`, skips the
  terminal format.
- `log_batch` receives the entries that were already queued when the worker woke, up to
  64. It applies only to a transport that sets `BATCHED = true`, which a store with a bulk
  path does. Every other transport gets one `log` call per entry, so each failure is
  reported on its own and the worker does no extra queue read. The default `log_batch`
  stops at the first error.
- The default `close` calls `flush`.
- `winston_transport` has no streams dependency.

### L3 Queue

```rust
fn bounded<T>(capacity: usize, overflow: Overflow) -> (Producer<T>, Consumer<T>);
enum Push<T> { Accepted, Evicted(T), Rejected(T), Full(T), Closed(T) }
// Producer: push (non-blocking), push_blocking, push_async
```

The current `mailbox.rs`, public and generic. It carries data only. Flush and close use
a separate control lane with the contract "everything up to sequence N is written or
evicted".

### L4 Sink

```rust
trait Sink<E>: Send + Sync {
    fn offer<'a>(&'a self, entry: &E) -> Offer<'a>;
    fn enabled(&self, level: &str) -> bool;
    fn flush(&self) -> BoxFuture<'_, Result<(), SinkError>>;
    fn close(&self) -> BoxFuture<'_, Result<(), SinkError>>;
}
enum Offer<'a> { Accepted, Filtered, Dropped, Closed, Pending(Box<dyn Pending + 'a>) }
trait Pending { fn block(self: Box<Self>); fn wait<'a>(self: Box<Self>) -> BoxFuture<'a, ()> where Self: 'a; }
```

`flush` and `close` never park the calling thread. `Queued` puts its flush and close
messages in the mailbox without waiting for room, so both finish when the worker shares the
caller's thread, and a full queue does not delay its siblings' flush. The mailbox exceeds
its capacity by at most one message per waiting caller, and a flush that a caller gave up on
is removed by the next one.

`Pending` lets one dispatch function serve `log` and `log_async`. It allocates only when a
queue is saturated, and dispatch is two-phase: offer to every sink, then wait on the
pending ones, so a slow `Block` sink does not delay the others.

A thread that is delivering an entry never waits to log another. Workers and `WriteSink`
writers are marked with a thread-local flag (`is_delivering`), and while it is set `block`
drops an entry that finds a full queue. Comparing the target with the transport's own queue
is not enough: workers can share a thread, and two transports can log into each other.
There, `Logger::flush` and `query_blocking` return an error, and `close`,
`remove_transport`, `configure` and the drop of the last handle return at once: each worker
drains its queue and closes its transport when its route is dropped, and a direct sink's
unfinished `close` moves to the spawner. The logger tracks these closes, and the next
`flush` or `close` that can wait does. That `close` seals the queue, so a
suspended `log_async` cannot keep the worker alive. Dropping the last handle does not wait,
so a caller that gave up on a hung transport is not held.

Combinators:

- `Queued<E>`: transport, queue and one worker task. The only combinator that spawns. The
  worker takes whatever is waiting, up to a batch limit, with no timer.
- `WriteSink<W: io::Write>`: a mutex around a writer, implementing `Sink<FormattedEntry>`
  directly. No queue, no task, no async. A thread already inside a writer only tries the
  lock, and the entry is dropped and counted when it is taken.
- `Formatted<F, S>`, `LevelFilter<S>`, `Fanout<R>`, `Observed<S>` (stats and events).

`LevelFilter` and `Fanout` require `E: Leveled`. `Queue` and `Transport` do not.

### L5 Logger

```rust
struct Logger { core: Arc<Core>, bindings: Meta }     // fixed to LogInfo
fn child(&self, bindings: Meta) -> Logger;
fn log(&self, r: LogInfo);   async fn log_async(&self, r: LogInfo);
impl Sink<LogInfo> for Logger                         // loggers nest
```

`Core` holds one `ArcSwap<Fanout<LogInfo>>` and is the only source of truth for routes,
levels and format. The logger runs the shared enrichment format once, then offers to
every route. A queryable transport's reader is stored with its route in the same
snapshot.

`Logger` is fixed to `LogInfo`. The macros call `LogInfo::new`, the global logger is a
`static OnceLock<Logger>`, and query reads level, message and metadata. A custom
record type uses `Fanout<MyEvent>` directly and implements `Leveled`.

### Defaults

| Transport | Path | Overflow | Failed write | Batching |
|---|---|---|---|---|
| Console | `WriteSink`, caller's thread | none | report, continue | no |
| File, daily rotate | `Queued` | `Block` | report, continue | worker drains what is waiting |
| HTTP, Mongo | `Queued` | `DropNewest` | report, continue | on by default |

- **Overflow follows `Transport::MEDIUM`.** `Remote` defaults to `DropNewest` because a
  hung endpoint under `Block` parks every logging thread and ties application uptime to
  the log server. The builder rejects an overflow setting on a `WriteSink`.
- **Drops are visible.** Counters (`dropped_total`, `failed_total`), a rate-limited stderr
  line, and an "N entries dropped" record on recovery.
- **Errors go to an `on_error` hook**, defaulting to rate-limited stderr, and never
  through the logger. A failing console counts its own failure and does not report it.
- **`Retry` is an opt-in wrapper** with a time limit per outage. The window opens at the
  first failure and every call shares it. Once it is spent, each call makes at most one
  attempt, so a full queue behind a dead endpoint does not hold `close` for the limit once
  per entry.
  - A delay asked for by a transient error is waited out in full, up to one hour. One that
    does not fit the window ends the call at once, and calls of that kind are answered with
    the error, without an attempt, until it has passed. Giving up without remembering it
    would send the whole queue at an endpoint that asked to be left alone. The one-hour cap
    keeps one bad value from stopping the log.
  - Writes and flushes have separate windows, because a write into a buffer or a flush of
    an empty one returns `Ok` while the endpoint is down.
  - An outage ends when a call of that kind succeeds. Any `Ok` from `flush` counts, since
    `Retry` cannot tell whether there was anything to flush.
  - It also ends when `Retry` is idle for longer than the limit between the last transient
    failure of that kind and the next call of that kind. Time inside a call is not idle,
    including a call of the other kind and one that ends in a permanent error. A call that
    its caller drops half-way is not counted as idle either. Time between calls is idle,
    including the time the `on_error` hook takes on the worker. A draining queue therefore
    leaves no such gap, unless the time between calls adds up to more than the limit.
  - A permanent error is never retried and does not change the outage: a transport may raise
    it before any I/O, so it says nothing about the endpoint.
  - While no call succeeds, `close` waits for at most two windows, plus at most one attempt
    per call and one closing attempt that is not retried, unless the time between calls (for
    example a slow `on_error` hook) adds up to more than the limit. That restores a window, and so
    does each success, so an endpoint that fails on and off can hold it for longer too.
  - The wait does not block the executor and needs no particular runtime. The worker is held
    during it, so under `Block` a producer waits for the rest of the window. Nothing checks
    for that pairing.
- **`init_guarded` returns a `#[must_use]` guard** that flushes and closes on drop. A
  static is never dropped, so without the guard queued lines and buffered writer
  contents are lost at exit. `init` keeps returning `()`: a guard returned from it would
  close the logger at once for callers that ignore the result. `process::exit` and abort
  are not covered.
- **`Logger::query` returns results per transport**, each with its own `Result`, and a
  blocking variant for sync callers. Results are not concatenated, so an entry present
  in two stores is not duplicated and one failing reader does not discard the rest.
- **`queryable_transport(t)` requires `T: Queryable`.** Querying a transport that cannot
  be queried is a compile error.

### Streams

No crate except `winston_streams` depends on `whatwg_streams` at run time. Crates that
test through a `WritableStream` use it as a dev-dependency. `winston_streams` provides:

- `TransportSink`: drives a `Transport` through a `WritableStream`. A stream has no call
  that reaches `Transport::flush`, so the sink flushes the transport when the stream is
  aborted or a write fails.
- `BoxedQuerySource` and `readable`: expose a query source as a `ReadableStream`.
- `SinkTransport`: runs a `WritableSink` as a `Transport`. A `WritableSink` needs a
  controller that only a running stream can supply, so the adapter builds a
  `WritableStream` around the sink and writes through its writer. A stream error is
  terminal, so a failed sink fails every later write, with a permanent error.
- `transform_stream`: runs a `Format<LogInfo>` as a `TransformStream`.

`Logger::query` pulls each source directly. The proxy drains (`pipe_to_ingest`,
`fan_out_to_ingests`, `ship_rotated_files`) are plain async loops that read one entry,
batch and ingest, so they take no spawner. They no longer read ahead of the target. The
receipt types (`DrainReceipt`, `FanOutStats`) and `content_id` stay in `winston_transport`.
Only a completed drain yields a `DrainReceipt`. `FanOutStats` keeps each target's last
error, and a source that fails part-way returns a `FanOutError` holding the stats so far.
`FileRotateHandle::rotate_and_drain` returns a `FileDrain` holding a query source, and
`winston_streams::readable` turns it into a stream.

## Consequences

- Each layer is testable alone. L0 to L3 need no `Logger` and L3 needs no async runtime.
- `DirectLayer` becomes a tracing layer over any `Sink<LogInfo>` and loses its private
  pipeline.
- One thread and one queue fewer per transport with the default spawner.
- Breaking changes: `Format`, `Transport<E>`, `init`'s return type, `Logger::query`'s
  return type, `Transport::MEDIUM`.
- Public `Sink` and `Offer` must be right early. Nested combinator types produce long
  compiler errors, and each route costs one virtual call.
- HTTP and Mongo need batching and lazy connect before `DropNewest` is a safe default.
  Today each sends one request per entry.
- The streams crate gains an upstream backlog (`try_enqueue`, a hard bound, last-writer
  semantics) that no longer blocks the logger.

## Alternatives considered and rejected

- **A. Cleaned-up fixed pipeline.** Smallest change and fastest hot path, but still
  closed: no direct sinks, nesting or custom wrappers, and `DirectLayer` stays a
  duplicate.
- **B. Streams-native.** Logger as a `TransformStream`, transports as `WritableStream`s.
  Sync `log()` still needs a mailbox in front, overflow cannot live at the transport
  boundary, errors are terminal, and each transport needs more tasks.
- **`Logger<R>`.** Gives custom record types the full logger API, but the macros, the
  global logger, query and `child()` each need another trait (`FromParts`, `MergeMeta`),
  and a static cannot be generic.
- **`Block` everywhere.** One simple rule and no silent loss, at the cost of a log-server
  outage freezing the application.
- **Forced explicit overflow.** Deliberate choices, but friction in the first five
  minutes and `Block` gets copied.
- **Retry by default.** Survives brief outages, but retries run in the worker so the queue
  fills behind them, `E: Clone` is required, and non-idempotent endpoints see duplicates.
  Needs a time source in the core.
- **Disable after N failures.** Less noise, but turns a temporary outage into permanent
  silence.
- **Queued console.** Lower caller latency under high volume, and available as an opt-in.
  The default loses the final lines before a panic or exit and breaks ordering against
  `println!`.
- **`reader()` on `Transport`.** Automatic discovery, but keeps query in the core
  contract and a non-queryable transport silently returns nothing.
- **Remove `Logger::query`.** Smallest logger, but a visible winston feature that is
  cheap to keep.
- **Streams-backed `Sink`.** Cannot meet the `Sink` contract even with `try_enqueue`:
  terminal errors and no eviction. A comparison benchmark belongs in the streams
  repository.

## Verification before implementation

The Context rests on a code read. Each item needs a failing test before its fix, and an
item the test does not reproduce is dropped from the Context.

- A failed `write` ends the transport and `dispatched_total` keeps rising.
- `flush()` leaves a `BufWriter` unflushed.
- `DropOldest` evicts a `Flush` or `Close` message.
- `log()` after `close()` enters the unbounded no-transport buffer.
- `add_transport`/`configure` interleaving leaves a slot `remove_transport` cannot find.
- With no global level and one transport at `error`, the pre-filter and `passes_level`
  disagree.
- Dropping a `DirectLayer` loses queued entries.

Step 2 benchmark. Criterion (`logger_benchmark`, alternating A/B, medians of 3) showed one
worker per transport 17% faster with the default spawner at 16 transports, neutral for the
file transport, and 15-37% slower on the shared-executor spawners at fan-out of 2 or more.
A direct probe (6 alternating rounds of 1000 logs plus a flush, release build) did not
reproduce the slowdown: wall time on `single` is -14% to +1% for 1 to 8 transports and -10%
at 16, and on `pooled(4)` it is within noise except +16% at 16. The probe does show the
cost. The worker is faster than the producer, so it drains its mailbox and parks on 12-87% of
entries at 4 or more transports, where the old pump parked on about 1%. Each park costs a
cross-thread wake: `single` uses 35-38% more CPU at 8 and 16 transports, and `pooled(4)`
shows 10-20x the involuntary context switches and system time. Spinning before parking
removes the system time but multiplies user CPU and does not reduce wall time, so the worker
parks directly. The `queue_depth` benchmark swept the removed high-water mark and was deleted.

Step 3 prototype and benchmark. `Sink`, `Offer` and `Pending` carry `Queued` (a queue and
worker), `Fanout`, `Formatted`, `WriteSink` and the Logger's own level gate and two-pass
format stage without change, and `DirectLayer` is a `Formatted` stage over a `Fanout` of
sinks. Against the step 2 commit (alternating probe, medians): within noise on `single` and
`pooled(4)` up to 4 transports, `pooled(4)` +10% and +14% wall at 8 and 16 transports with
CPU +8-10%, and the default spawner +3% at one transport and +13% at four. The added cost is
the per-route `Staged` clone and two virtual calls.

## Migration

Each step compiles and ships.

1. Failing tests, then fixes on the current code. Add `Transport::flush` with a default.
2. Remove `WritableStream` from the hot path: one worker per transport, `TransportError`.
   Retire `with_ws_high_water_mark`.
3. Extract L3 and L4 inside `winston`. Rebuild `TransportSlot` from the combinators,
   merge the two dispatch functions, and port `DirectLayer`.
4. Collapse logger state into one `ArcSwap`. Add `child()`, async `flush`/`close`, the
   exit guard and per-transport query.
5. Breaking: `Format<In>`, `Transport<E>`, `MEDIUM`, `Queryable`. Move `logform` and the
   transport crates together.
6. Add `winston_streams` and move proxying and the file drain's public `ReadableStream`
   onto it. Remove streams from every other crate.

## References

- [ADR 0002](0002-direct-dispatch-backpressure.md), [0004](0004-two-tasks-per-transport.md),
  [0005](0005-loginfo-data-model-and-formattedentry-boundary.md),
  [0007](0007-shallow-writablestream-high-water-mark.md),
  [0008](0008-two-pass-format-composition.md), [0009](0009-async-logging-door.md)
- [docs/mailbox-concurrency-investigation.md](../mailbox-concurrency-investigation.md)
- [docs/backpressure-prior-art.md](../backpressure-prior-art.md)
