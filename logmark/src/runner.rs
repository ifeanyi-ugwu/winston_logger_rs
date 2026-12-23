//! Schedules the cells of a run, one process each, in a fresh random order
//! every round.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use chrono::{SecondsFormat, Utc};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;

use crate::adapters::{with_adapter, Encoder, NAMES};
use crate::cell::QUEUE_CAPACITY;
use crate::schema::{Cell, Measurement, Round, Run, Scenario, AA_LABEL, SCHEMA};
use crate::{env_info, report, verify};

pub const CELL_COMMAND: &str = "run-cell";

const USAGE: &str = "usage: logmark run [--quick] [--only name,name] [--scenario file,file-mt,null]
                   [--rounds N] [--records N] [--seed N] [--save FILE]";

struct Options {
    quick: bool,
    loggers: Vec<&'static str>,
    scenarios: Vec<Scenario>,
    rounds: u32,
    records: u64,
    seed: u64,
    save: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let quick = args.iter().any(|arg| arg == "--quick");
    let mut options = Options {
        quick,
        loggers: NAMES.to_vec(),
        scenarios: if quick {
            vec![Scenario::File, Scenario::Null]
        } else {
            Scenario::ALL.to_vec()
        },
        rounds: if quick { 3 } else { 10 },
        records: if quick { 100_000 } else { 500_000 },
        seed: Utc::now().timestamp_micros() as u64 % 1_000_000,
        save: None,
    };

    let mut args = args.iter().filter(|arg| *arg != "--quick");
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let number = || {
            value
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0 || flag == "--seed")
                .ok_or_else(|| format!("{flag} needs a positive number"))
        };
        match flag.as_str() {
            "--only" => {
                options.loggers = value
                    .split(',')
                    .map(|name| {
                        NAMES
                            .iter()
                            .copied()
                            .find(|known| *known == name)
                            .ok_or_else(|| {
                                format!("unknown logger {name}; known: {}", NAMES.join(", "))
                            })
                    })
                    .collect::<Result<_, _>>()?;
            }
            "--scenario" => {
                options.scenarios = value
                    .split(',')
                    .map(|name| {
                        Scenario::ALL
                            .into_iter()
                            .find(|scenario| scenario.name() == name)
                            .ok_or_else(|| format!("unknown scenario {name}"))
                    })
                    .collect::<Result<_, _>>()?;
            }
            "--rounds" => options.rounds = number()? as u32,
            "--records" => options.records = number()?,
            "--seed" => options.seed = number()?,
            "--save" => options.save = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(options)
}

fn encoder(logger: &str) -> String {
    let encoder = with_adapter!(logger, A => A::SPEC.encoder).expect("a registered logger");
    match encoder {
        Encoder::Native => "native",
        Encoder::Shared => "shared",
    }
    .into()
}

pub fn run(args: &[String]) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return 2;
        }
    };
    let started = Utc::now();
    let environment = env_info::capture();
    if environment.debug_build {
        eprintln!("debug build: the numbers will mean nothing; use `cargo run --release`");
    }

    let mut unverified = Vec::new();
    let mut loggers = Vec::new();
    for &name in &options.loggers {
        eprintln!("verify  {name}");
        match verify::verify_logger(name)
            .into_iter()
            .find_map(|(_, result)| result.err())
        {
            Some(reason) => unverified.push((name.to_string(), reason)),
            None => loggers.push(name),
        }
    }

    // `(scenario, label, logger)`.
    let mut cells = Vec::new();
    for &scenario in &options.scenarios {
        for &name in &loggers {
            cells.push((scenario, name, name));
            if name == "winston" {
                cells.push((scenario, AA_LABEL, name));
            }
        }
    }
    let mut results: Vec<Cell> = cells
        .iter()
        .map(|&(scenario, label, logger)| Cell {
            scenario,
            logger: label.into(),
            encoder: encoder(logger),
            rounds: Vec::new(),
        })
        .collect();

    let mut rng = StdRng::seed_from_u64(options.seed);
    let mut schedule: Vec<usize> = (0..cells.len()).collect();
    for round in 1..=options.rounds {
        schedule.shuffle(&mut rng);
        for (order, &index) in schedule.iter().enumerate() {
            let (scenario, label, logger) = cells[index];
            eprintln!(
                "round {round}/{}  {:>3}/{}  {:<8} {label}",
                options.rounds,
                order + 1,
                cells.len(),
                scenario.name()
            );
            results[index].rounds.push(Round {
                round,
                order: order as u32 + 1,
                outcome: spawn(logger, scenario, options.records),
            });
        }
    }

    let run = Run {
        schema: SCHEMA,
        quick: options.quick,
        seed: options.seed,
        started: started.to_rfc3339_opts(SecondsFormat::Secs, true),
        records: options.records,
        rounds: options.rounds,
        queue_capacity: QUEUE_CAPACITY,
        environment,
        unverified,
        cells: results,
    };
    println!("{}", report::render(&run));

    let failed = !run.unverified.is_empty()
        || run
            .cells
            .iter()
            .flat_map(|cell| &cell.rounds)
            .any(|round| round.outcome.is_err());
    let path = options.save.unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("results")
            .join(format!("{}.json", started.format("%Y%m%dT%H%M%SZ")))
    });
    match save(&run, &path) {
        Ok(()) => println!("saved {}", path.display()),
        Err(error) => {
            eprintln!("could not save {}: {error}", path.display());
            return 1;
        }
    }
    i32::from(failed)
}

fn save(run: &Run, path: &PathBuf) -> std::io::Result<()> {
    if let Some(directory) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(directory)?;
    }
    fs::write(path, serde_json::to_string_pretty(run)?)
}

fn spawn(logger: &str, scenario: Scenario, records: u64) -> Result<Measurement, String> {
    let result = env::temp_dir().join(format!("logmark-result-{}.json", std::process::id()));
    let output = Command::new(env::current_exe().map_err(|e| e.to_string())?)
        .args([CELL_COMMAND, logger, scenario.name(), &records.to_string()])
        .arg(&result)
        .output()
        .map_err(|e| e.to_string())?;
    let written = fs::read_to_string(&result);
    // Best effort: the next cell overwrites it.
    let _ = fs::remove_file(&result);
    match written {
        Ok(json) if output.status.success() => {
            serde_json::from_str(&json).map_err(|e| e.to_string())?
        }
        _ => Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// Runs the cell named by a parent `run`.
pub fn cell_command(args: &[String]) -> i32 {
    let parsed = match args {
        [logger, scenario, records, result] => Scenario::ALL
            .into_iter()
            .find(|s| s.name() == scenario)
            .zip(records.parse().ok())
            .map(|(scenario, records)| (logger, scenario, records, result)),
        _ => None,
    };
    match parsed {
        Some((logger, scenario, records, result)) => {
            crate::cell::run(logger, scenario, records, result.as_ref())
        }
        None => {
            eprintln!("usage: logmark {CELL_COMMAND} <logger> <scenario> <records> <result>");
            2
        }
    }
}
