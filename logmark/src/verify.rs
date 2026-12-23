//! Checks that a logger wrote every record it was given, unchanged, before any
//! timing of it can mean something.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use chrono::DateTime;
use serde_json::Value;

use crate::adapters::{with_adapter, Adapter, Delivery, Encoder, Setup, NAMES};
use crate::probe::ProbeWriter;
use crate::workload::Pool;

const RECORDS: u64 = 20_000;
/// Far below [`RECORDS`], so the producers have to block on a full queue.
const QUEUE_CAPACITY: usize = 64;
const STALL: Duration = Duration::from_millis(200);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);
const PRODUCERS: [u64; 2] = [1, 4];

const CELL_COMMAND: &str = "verify-cell";

/// Handles the `verify` commands. `None` if `args` names something else.
pub fn command(args: &[String]) -> Option<i32> {
    match args.first().map(String::as_str)? {
        "verify" => Some(verify_all(&args[1..])),
        CELL_COMMAND => Some(cell_command(&args[1..])),
        _ => None,
    }
}

fn verify_all(args: &[String]) -> i32 {
    let names: Vec<&str> = match args {
        [] => NAMES.to_vec(),
        [flag, list] if flag == "--only" => list.split(',').collect(),
        _ => {
            eprintln!("usage: logmark verify [--only name,name]");
            return 2;
        }
    };
    if let Some(unknown) = names.iter().find(|name| !NAMES.contains(name)) {
        eprintln!("unknown logger {unknown}; known: {}", NAMES.join(", "));
        return 2;
    }

    let mut failed = false;
    for name in names {
        for (producers, result) in verify_logger(name) {
            match result {
                Ok(summary) => println!("ok      {name:<17} {producers} producer(s)  {summary}"),
                Err(reason) => {
                    failed = true;
                    println!("FAILED  {name:<17} {producers} producer(s)  {reason}");
                }
            }
        }
    }
    i32::from(failed)
}

/// Verifies `name` with each producer count, a process each because most
/// loggers install a global.
pub fn verify_logger(name: &str) -> Vec<(u64, Result<String, String>)> {
    let exe = env::current_exe().expect("path of the running binary");
    PRODUCERS
        .into_iter()
        .map(|producers| {
            let output = Command::new(&exe)
                .args([CELL_COMMAND, name, &producers.to_string()])
                .output()
                .expect("spawn a verification process");
            let report = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let result = if output.status.success() {
                Ok(report)
            } else {
                Err(report)
            };
            (producers, result)
        })
        .collect()
}

// Reports on stderr, so nothing a logger might print on stdout is mistaken for
// the result.
fn cell_command(args: &[String]) -> i32 {
    let [name, producers] = args else {
        eprintln!("usage: logmark {CELL_COMMAND} <logger> <producers>");
        return 2;
    };
    let Ok(producers) = producers.parse::<u64>() else {
        eprintln!("producers must be a number");
        return 2;
    };
    let path = env::temp_dir().join(format!("logmark-verify-{}.log", std::process::id()));
    let result = with_adapter!(name.as_str(), A => cell::<A>(&path, producers.max(1)));
    // Best effort: a leftover in the temp directory does not affect the result.
    let _ = fs::remove_file(&path);
    match result {
        Some(Ok(summary)) => {
            eprintln!("{summary}");
            0
        }
        Some(Err(reason)) => {
            eprintln!("{reason}");
            1
        }
        None => {
            eprintln!("unknown logger {name}");
            2
        }
    }
}

fn cell<A: Adapter>(path: &Path, producers: u64) -> Result<String, String> {
    let pool = Pool::new();
    let probe = ProbeWriter::file(path, Some(STALL)).map_err(|e| e.to_string())?;
    let logger = A::install(Setup {
        output: probe.clone(),
        queue_capacity: QUEUE_CAPACITY,
    });

    thread::scope(|scope| {
        for producer in 0..producers {
            let (logger, pool) = (&logger, &pool);
            scope.spawn(move || {
                for seq in (producer..RECORDS).step_by(producers as usize) {
                    let event = pool.event(seq);
                    if seq % 100 == 0 {
                        logger.disabled(&event);
                    }
                    logger.event(&event);
                }
            });
        }
    });
    logger.finish();

    if !probe.wait_for(RECORDS, DELIVERY_TIMEOUT) {
        return Err(format!(
            "{} of {RECORDS} records delivered",
            probe.records()
        ));
    }
    check(path, &pool, RECORDS)?;
    if probe.writes() != probe.records() {
        return Err(format!(
            "{} writes for {} records",
            probe.writes(),
            probe.records()
        ));
    }

    let delivery = match A::SPEC.delivery {
        Delivery::Caller => "caller",
        Delivery::Worker => "worker",
    };
    let encoder = match A::SPEC.encoder {
        Encoder::Native => "native",
        Encoder::Shared => "shared",
    };
    Ok(format!(
        "{RECORDS} records, {delivery} delivery, {encoder} JSON"
    ))
}

/// `path` holds one JSON line for each of the first `records` events of `pool`,
/// in any order, and nothing else.
pub fn check(path: &Path, pool: &Pool, records: u64) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut seen = vec![false; records as usize];
    let mut lines = 0_u64;
    let mut finest_fraction = 0;

    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        lines += 1;
        let at = |problem: &str| format!("line {lines}: {problem}");

        let record: Value = serde_json::from_str(&line).map_err(|_| at("not JSON"))?;
        let field = |names: &[&str]| names.iter().find_map(|name| record.get(name));

        let seq = field(&["seq"])
            .and_then(Value::as_u64)
            .ok_or_else(|| at("no seq"))?;
        let slot = seen
            .get_mut(seq as usize)
            .ok_or_else(|| at("seq was never logged"))?;
        if std::mem::replace(slot, true) {
            return Err(at("seq written twice"));
        }

        let event = pool.event(seq);
        let text = |names: &[&str]| field(names).and_then(Value::as_str);
        if text(&["message", "msg"]) != Some(event.message) {
            return Err(at("message differs"));
        }
        if !text(&["level"]).is_some_and(|level| level.eq_ignore_ascii_case("info")) {
            return Err(at("level is not info"));
        }
        if text(&["user"]) != Some(event.user) {
            return Err(at("user differs"));
        }
        if text(&["path"]) != Some(event.path) {
            return Err(at("path differs"));
        }
        if field(&["status"]).and_then(Value::as_u64) != Some(event.status) {
            return Err(at("status differs"));
        }
        if field(&["elapsed_ms"]).and_then(Value::as_f64) != Some(event.elapsed_ms) {
            return Err(at("elapsed_ms differs"));
        }

        let stamp = text(&["timestamp", "ts"]).ok_or_else(|| at("no timestamp"))?;
        let parsed =
            DateTime::parse_from_rfc3339(stamp).map_err(|_| at("timestamp is not RFC 3339"))?;
        if parsed.offset().local_minus_utc() != 0 {
            return Err(at("timestamp is not UTC"));
        }
        let fraction = stamp.split_once('.').map_or(0, |(_, rest)| {
            rest.chars().take_while(char::is_ascii_digit).count()
        });
        finest_fraction = finest_fraction.max(fraction);
    }

    if lines != records {
        return Err(format!("{lines} lines for {records} records"));
    }
    // Judged over the run: some encoders trim trailing zeros from a timestamp.
    if finest_fraction < 6 {
        return Err("timestamps are coarser than a microsecond".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(pool: &Pool, seq: u64) -> Value {
        let event = pool.event(seq);
        json!({
            "timestamp": "2026-01-02T03:04:05.000006Z",
            "level": "INFO",
            "message": event.message,
            "seq": seq,
            "user": event.user,
            "path": event.path,
            "status": event.status,
            "elapsed_ms": event.elapsed_ms,
        })
    }

    fn check_lines(name: &str, lines: &[String]) -> Result<(), String> {
        let path = env::temp_dir().join(format!("logmark-check-{}-{name}", std::process::id()));
        fs::write(
            &path,
            lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();
        let result = check(&path, &Pool::new(), 3);
        fs::remove_file(&path).unwrap();
        result
    }

    fn good() -> Vec<Value> {
        let pool = Pool::new();
        (0..3).map(|seq| line(&pool, seq)).collect()
    }

    fn rejects(name: &str, expected: &str, spoil: impl FnOnce(&mut Vec<Value>)) {
        let mut lines = good();
        spoil(&mut lines);
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        let error = check_lines(name, &lines).unwrap_err();
        assert!(error.contains(expected), "{name}: got {error:?}");
    }

    #[test]
    fn accepts_every_record_in_any_order() {
        let mut lines: Vec<String> = good().iter().map(Value::to_string).collect();
        lines.reverse();
        assert_eq!(check_lines("good", &lines), Ok(()));
    }

    #[test]
    fn rejects_a_missing_record() {
        rejects("missing", "2 lines for 3 records", |lines| {
            lines.pop();
        });
    }

    #[test]
    fn rejects_a_duplicate_that_keeps_the_line_count() {
        rejects("duplicate", "seq written twice", |lines| {
            lines[2] = lines[1].clone();
        });
    }

    #[test]
    fn rejects_an_altered_field() {
        rejects("altered", "message differs", |lines| {
            lines[0]["message"] = json!("request completed");
        });
    }

    #[test]
    fn rejects_a_coarse_timestamp() {
        rejects("coarse", "coarser than a microsecond", |lines| {
            for line in lines {
                line["timestamp"] = json!("2026-01-02T03:04:05.000Z");
            }
        });
    }

    #[test]
    fn rejects_a_line_that_is_not_json() {
        assert_eq!(
            check_lines("garbage", &["{\"seq\":".into()]),
            Err("line 1: not JSON".into())
        );
    }
}
