//! One timed measurement: one logger, one scenario, in its own process.

use std::env;
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use crate::adapters::{with_adapter, Adapter, Setup};
use crate::probe::ProbeWriter;
use crate::schema::{Measurement, Scenario, Target};
use crate::verify;
use crate::workload::Pool;

/// Records a queued logger may hold before its producers block.
pub const QUEUE_CAPACITY: usize = 8_192;
const WARMUP_RECORDS: u64 = 10_000;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs the cell in this process and writes the outcome to `result`, never to
/// stdout, which belongs to the logger under test.
pub fn run(name: &str, scenario: Scenario, records: u64, result: &Path) -> i32 {
    let outcome: Result<Measurement, String> = match with_adapter!(name, A => measure::<A>(scenario, records))
    {
        Some(outcome) => outcome,
        None => Err(format!("unknown logger {name}")),
    };
    let json = serde_json::to_string(&outcome).expect("a measurement serializes");
    match fs::write(result, json) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("could not write {}: {error}", result.display());
            1
        }
    }
}

fn measure<A: Adapter>(scenario: Scenario, records: u64) -> Result<Measurement, String> {
    let path = env::temp_dir().join(format!("logmark-run-{}.log", std::process::id()));
    let result = timed::<A>(scenario, records, &path);
    // Best effort: the file may not exist, and a leftover changes no result.
    let _ = fs::remove_file(&path);
    result
}

fn timed<A: Adapter>(scenario: Scenario, records: u64, path: &Path) -> Result<Measurement, String> {
    let pool = Pool::new();
    let probe = match scenario.target() {
        Target::File => ProbeWriter::file(path, None).map_err(|e| e.to_string())?,
        Target::Null => ProbeWriter::null(),
    };
    let logger = A::install(Setup {
        output: probe.clone(),
        queue_capacity: QUEUE_CAPACITY,
    });

    for seq in 0..WARMUP_RECORDS {
        logger.event(&pool.event(seq));
    }
    if !probe.wait_for(WARMUP_RECORDS, DELIVERY_TIMEOUT) {
        return Err(format!(
            "warm-up: {} of {WARMUP_RECORDS} records delivered",
            probe.records()
        ));
    }

    let total = WARMUP_RECORDS + records;
    let writes_before = probe.writes();
    let bytes_before = probe.bytes();
    probe.time_arrival_of(total);

    let producers = scenario.producers();
    let barrier = Barrier::new(producers as usize);
    let spans: Vec<(Instant, Instant)> = thread::scope(|scope| {
        let handles: Vec<_> = (0..producers)
            .map(|producer| {
                let (logger, pool, barrier) = (&logger, &pool, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let start = Instant::now();
                    for seq in (WARMUP_RECORDS + producer..total).step_by(producers as usize) {
                        logger.event(&pool.event(seq));
                    }
                    (start, Instant::now())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a producer panicked"))
            .collect()
    });
    logger.finish();

    if !probe.wait_for(total, DELIVERY_TIMEOUT) {
        return Err(format!(
            "INCOMPLETE: {} of {total} records delivered",
            probe.records()
        ));
    }
    let start = spans.iter().map(|span| span.0).min().expect("a producer");
    let returned = spans.iter().map(|span| span.1).max().expect("a producer");
    let arrived = probe.arrived().ok_or("the last record was not timed")?;

    if scenario.target() == Target::File {
        verify::check(path, &pool, total)?;
    } else if probe.records() != total {
        return Err(format!("{} records for {total}", probe.records()));
    }

    Ok(Measurement {
        records,
        delivered_ns: arrived.duration_since(start).as_nanos() as u64,
        callers_ns: returned.duration_since(start).as_nanos() as u64,
        os_writes: probe.writes() - writes_before,
        bytes: probe.bytes() - bytes_before,
    })
}
