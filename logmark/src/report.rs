//! The terminal report.

use std::fmt::Write as _;

use crate::schema::{Cell, Measurement, Run, Scenario, AA_LABEL};
use crate::stats::{median, round_speeds, tiers, Comparison, MIN_DIFFERENCE, MIN_ROUNDS};

/// A round this far from the typical speed means something else was running.
const DISTURBED: f64 = 0.2;

const OURS: [&str; 2] = ["winston", "winston-direct"];

/// A cell whose every round succeeded.
struct Row<'a> {
    cell: &'a Cell,
    measurements: Vec<&'a Measurement>,
    rates: Vec<f64>,
}

impl<'a> Row<'a> {
    fn new(cell: &'a Cell) -> Result<Self, String> {
        let measurements = cell
            .rounds
            .iter()
            .map(|round| {
                round
                    .outcome
                    .as_ref()
                    .map_err(|reason| format!("round {}: {reason}", round.round))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let rates = measurements.iter().map(|m| m.delivered_per_sec()).collect();
        Ok(Self {
            cell,
            measurements,
            rates,
        })
    }

    fn median_of(&self, value: impl Fn(&Measurement) -> f64) -> f64 {
        median(
            &self
                .measurements
                .iter()
                .map(|m| value(m))
                .collect::<Vec<_>>(),
        )
    }
}

/// How far apart winston and its copy came, over the scenarios that ran both.
fn control_gap(run: &Run) -> Option<f64> {
    Scenario::ALL
        .iter()
        .filter_map(|&scenario| {
            let row = |logger: &str| {
                run.cells
                    .iter()
                    .find(|cell| cell.scenario == scenario && cell.logger == logger)
                    .and_then(|cell| Row::new(cell).ok())
            };
            let gap = Comparison::new(&row(AA_LABEL)?.rates, &row("winston")?.rates).ratio;
            Some((gap - 1.0).abs())
        })
        .max_by(f64::total_cmp)
}

fn rate(per_sec: f64) -> String {
    if per_sec >= 1e6 {
        format!("{:.2}M", per_sec / 1e6)
    } else {
        format!("{:.0}K", per_sec / 1e3)
    }
}

/// Names the rounds that ran unusually fast or slow for every logger.
fn disturbance(run: &Run) -> Option<String> {
    let series: Vec<Vec<f64>> = run
        .cells
        .iter()
        .filter_map(|cell| Row::new(cell).ok())
        .map(|row| row.rates)
        .collect();
    let off: Vec<String> = round_speeds(&series)
        .iter()
        .enumerate()
        .filter(|(_, speed)| (*speed - 1.0).abs() > DISTURBED)
        .map(|(round, speed)| format!("{} ({speed:.2}x)", round + 1))
        .collect();
    (!off.is_empty()).then(|| {
        format!(
            "DISTURBED: rounds {} ran far from the typical speed. Close other programs and run again.",
            off.join(", ")
        )
    })
}

pub fn render(run: &Run) -> String {
    let mut out = String::new();
    let env = &run.environment;
    let dirty = match env.dirty {
        Some(true) => " (uncommitted changes)",
        _ => "",
    };
    let mode = if run.quick { "quick" } else { "full" };
    let _ = writeln!(
        out,
        "logmark  {mode}  seed {}  {} rounds of {} records",
        run.seed, run.rounds, run.records
    );
    let _ = writeln!(
        out,
        "{}, {}, {} | {} | power {} | load {} | git {}{dirty}",
        env.cpu,
        env.cores,
        env.os,
        env.rustc,
        env.power.as_deref().unwrap_or("unknown"),
        env.load
            .map_or_else(|| "unknown".into(), |load| format!("{load:.1}")),
        env.git_sha.as_deref().unwrap_or("unknown"),
    );
    let _ = writeln!(out, "Written by winston's author.");
    if env.debug_build {
        let _ = writeln!(out, "DEBUG BUILD: these numbers mean nothing.");
    }
    for (logger, reason) in &run.unverified {
        let _ = writeln!(out, "NOT TIMED  {logger} failed verify: {reason}");
    }

    if let Some(warning) = disturbance(run) {
        let _ = writeln!(out, "{warning}");
    }
    if run.rounds >= MIN_ROUNDS {
        let _ = writeln!(
            out,
            "A tier holds the loggers not told apart from its fastest, in name order."
        );
    }

    let gap = control_gap(run);
    let threshold = gap.unwrap_or(0.0).max(MIN_DIFFERENCE);
    for scenario in Scenario::ALL {
        section(&mut out, run, scenario, threshold);
    }

    let _ = writeln!(out);
    match gap {
        Some(gap) => {
            let _ = writeln!(
                out,
                "A/A control: winston against itself, {:.1}% apart at worst.",
                gap * 100.0
            );
        }
        None => {
            let _ = writeln!(out, "No A/A control: winston was not measured.");
        }
    }
    if run.rounds >= MIN_ROUNDS {
        let _ = writeln!(
            out,
            "Differences under {:.1}% are not called.",
            threshold * 100.0
        );
    } else {
        let _ = writeln!(out, "Under {MIN_ROUNDS} rounds, no loggers are compared.");
    }
    out
}

fn section(out: &mut String, run: &Run, scenario: Scenario, threshold: f64) {
    let mut rows = Vec::new();
    let mut failed = Vec::new();
    for cell in run.cells.iter().filter(|cell| cell.scenario == scenario) {
        match Row::new(cell) {
            Ok(row) if cell.logger != AA_LABEL => rows.push(row),
            Ok(_) => {}
            Err(reason) => failed.push((&cell.logger, reason)),
        }
    }
    if rows.is_empty() && failed.is_empty() {
        return;
    }

    let _ = writeln!(
        out,
        "\n{}  {}",
        scenario.name().to_uppercase(),
        scenario.description()
    );
    let _ = writeln!(
        out,
        "tier  {:<17} {:>11}  {:<15} {:>13} {:>10} {:>6}  json",
        "logger", "delivered/s", "range", "caller ns/rec", "writes/rec", "B/rec"
    );

    // Too few rounds to tell loggers apart: list them by median, without tiers.
    let ranked = run.rounds >= MIN_ROUNDS;
    let order: Vec<(String, &str)> = if ranked {
        let rates: Vec<(&str, Vec<f64>)> = rows
            .iter()
            .map(|row| (row.cell.logger.as_str(), row.rates.clone()))
            .collect();
        tiers(&rates, threshold)
            .into_iter()
            .enumerate()
            .flat_map(|(tier, names)| {
                names.into_iter().enumerate().map(move |(i, name)| {
                    let label = if i == 0 {
                        (tier + 1).to_string()
                    } else {
                        String::new()
                    };
                    (label, name)
                })
            })
            .collect()
    } else {
        let mut by_median: Vec<&Row> = rows.iter().collect();
        by_median.sort_by(|a, b| median(&b.rates).total_cmp(&median(&a.rates)));
        by_median
            .iter()
            .map(|row| ("-".to_string(), row.cell.logger.as_str()))
            .collect()
    };

    for (tier, name) in order {
        let row = rows
            .iter()
            .find(|row| row.cell.logger == name)
            .expect("ranked from rows");
        let low = row.rates.iter().copied().fold(f64::MAX, f64::min);
        let high = row.rates.iter().copied().fold(0.0, f64::max);
        let _ = writeln!(
            out,
            "{tier:<4}  {name:<17} {:>11}  {:<15} {:>13.0} {:>10.2} {:>6.0}  {}",
            rate(median(&row.rates)),
            format!("{}-{}", rate(low), rate(high)),
            row.median_of(|m| m.caller_ns_per_record(scenario.producers())),
            row.median_of(|m| m.os_writes as f64 / m.records as f64),
            row.median_of(|m| m.bytes as f64 / m.records as f64),
            row.cell.encoder,
        );
    }
    for (logger, reason) in failed {
        let _ = writeln!(out, "FAILED  {logger}: {reason}");
    }
    if ranked {
        for ours in OURS {
            summary(out, &rows, ours, threshold);
        }
    }
}

/// Where `ours` stands against each other library, losses first.
fn summary(out: &mut String, rows: &[Row], ours: &str, threshold: f64) {
    let Some(mine) = rows.iter().find(|row| row.cell.logger == ours) else {
        return;
    };
    let mut slower = Vec::new();
    let mut level = Vec::new();
    let mut faster = Vec::new();
    for row in rows {
        let name = row.cell.logger.as_str();
        if OURS.contains(&name) {
            continue;
        }
        let comparison = Comparison::new(&mine.rates, &row.rates);
        if !comparison.differs(threshold) {
            level.push(name.to_string());
            continue;
        }
        let (low, high) = comparison.interval.expect("a difference has one");
        let text = format!("{name} {:.2}x ({low:.2}-{high:.2})", comparison.ratio);
        if comparison.ratio < 1.0 {
            slower.push(text);
        } else {
            faster.push(text);
        }
    }
    let list = |names: &[String]| {
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    let _ = writeln!(
        out,
        "  {ours}: its delivered rate as a multiple of each other logger's"
    );
    let _ = writeln!(out, "    slower than  {}", list(&slower));
    let _ = writeln!(out, "    level with   {}", list(&level));
    let _ = writeln!(out, "    faster than  {}", list(&faster));
}
