# Investigation — should an idle worker wait before parking?

**Status:** Investigation log / measured and declined

## In short

Waiting before parking makes winston score better in one artificial test, the
one that discards its output, and costs a little in normal use. Parking at once
loses nothing an application would notice.

## Summary

A queued transport's worker parks as soon as its queue empties. Waiting up to
50 µs first raises delivered throughput by 1.46x when output is discarded, and
not at all when output goes to a file. Entries reach the transport later and
sparse logging costs more CPU. The worker parks at once.

All figures are from one Apple M5 laptop (4 performance and 6 efficiency cores).
Absolute times are specific to it.

## The observation

With output discarded, queued winston delivers about 40% fewer records per second
than `winston-direct`, which formats and writes on the caller's thread. Both
format on the caller's thread, so the queued worker only writes and frees.

The queue does not fill, and the caller never parks. The caller's CPU time per
record is its wall time, so the difference is work the caller does. Identical
formatting code takes about 630 ns of the caller's time per record when queued
and 400 ns direct.

## The cause

The worker drains faster than the caller formats. It empties the queue and parks
about once every five records, the next record wakes it, and it reads that record
while the caller is building the one after.

The likely mechanism is that both cores keep touching the same cache lines. The
variants below fit it, but cache misses were not counted.

## Variants

Measured in a throwaway harness around logmark's probe writer: one producer
thread, output discarded, median nanoseconds per record.

| Variant | ns/record |
|---|---|
| direct | 875 |
| direct, with an unrelated busy thread | 927 |
| queued | 1451 |
| queued, worker spins and never sleeps | 1298 |
| queued, worker polls every 100 µs | 1058 |
| queued, record freed on the caller and only the line queued | 1266 |

- Waking the worker is a small part. The wake call is about 73 ns per record, and
  a worker that never sleeps is still slow because it follows close behind the
  caller.
- Freeing memory across threads is a minor part. A separate run that never freed
  the records closed about a third of the gap.
- A second busy core alone does not explain it.

Waiting once before parking, in a second run of the same harness:

| Wait | ns/record |
|---|---|
| none | 1421 |
| 10 µs | 1198 |
| 100 µs | 978 |
| 1 ms | 869 |
| direct, for comparison | 964 |

## The design that was measured

PR #31 holds the implementation (commit `024477c`).

- Only a `default_spawner` worker waits, marked by a thread-local. The wait blocks
  the thread, and on a shared executor it would stall the other workers.
- The wait is a condition variable, not a sleep. It ends once the queue is half
  full, so a small queue does not block or drop while the worker waits.

## What it costs and what it buys

logmark, median delivered records per second, 50 µs wait:

| Scenario | Parks at once | Waits |
|---|---|---|
| Output discarded, 1 thread | 870K | 1,266K |
| File, 1 thread | 613K | 596K |
| File, 4 threads | 553K | 553K |

Time from `log!` to the write, in µs, median of 5 runs:

| Traffic | Parks at once, p50 / p99 | Waits, p50 / p99 |
|---|---|---|
| One entry every 2 ms | 21.8 / 84 | 21.5 / 55 |
| Second entry 10 µs after the first | 17.7 / 52 | 58.9 / 107 |
| Steady, 10 µs apart | 5.2 / 10 | 33.4 / 66 |
| Steady, 1 µs apart | 2.9 / 7 | 34.5 / 66 |
| `flush()` after an entry | 12.8 / 34 | 19.2 / 35 |

At one entry per millisecond the process uses 41 µs of CPU per entry when the
worker waits and 30 µs when it parks at once.

## Why it was declined

The gain needs a destination that costs less per record than formatting does.
Discarded output is such a destination and no application writes to it. A file is
not: in the harness the worker used 3.6 µs of CPU per record against the caller's
1.1 µs, and the caller parked on a full queue. The costs apply at any rate of
logging.

A setting to turn the wait on would expose a microsecond timer with no measured
use. It can be added later without breaking callers.

## What would reopen it

A real destination that shows a gain in delivered throughput, for example a fast
pipe or an in-memory sink that an application ships with. None was measured. A
setting for it would be opt-in.
