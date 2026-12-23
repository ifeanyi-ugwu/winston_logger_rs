//! What a run records, in memory and on disk.

use serde::{Deserialize, Serialize};

/// Bumped when a reader of an older file would misread a newer one.
pub const SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    File,
    FileMt,
    Null,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    File,
    Null,
}

impl Scenario {
    pub const ALL: [Scenario; 3] = [Scenario::File, Scenario::FileMt, Scenario::Null];

    pub fn name(self) -> &'static str {
        match self {
            Scenario::File => "file",
            Scenario::FileMt => "file-mt",
            Scenario::Null => "null",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Scenario::File => "1 thread, one write per record",
            Scenario::FileMt => "4 threads, one write per record",
            Scenario::Null => "1 thread, output discarded",
        }
    }

    pub fn target(self) -> Target {
        match self {
            Scenario::File | Scenario::FileMt => Target::File,
            Scenario::Null => Target::Null,
        }
    }

    pub fn producers(self) -> u64 {
        match self {
            Scenario::FileMt => 4,
            Scenario::File | Scenario::Null => 1,
        }
    }
}

/// The timings and counts of the records logged after warm-up.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Measurement {
    pub records: u64,
    /// Start until the last record was written to the output.
    pub delivered_ns: u64,
    /// Start until the last producer returned from its last call.
    pub callers_ns: u64,
    pub os_writes: u64,
    pub bytes: u64,
}

impl Measurement {
    pub fn delivered_per_sec(&self) -> f64 {
        self.records as f64 * 1e9 / self.delivered_ns as f64
    }

    pub fn caller_ns_per_record(&self, producers: u64) -> f64 {
        self.callers_ns as f64 * producers as f64 / self.records as f64
    }
}

#[derive(Serialize, Deserialize)]
pub struct Round {
    pub round: u32,
    /// Position in that round's random order.
    pub order: u32,
    pub outcome: Result<Measurement, String>,
}

#[derive(Serialize, Deserialize)]
pub struct Cell {
    pub scenario: Scenario,
    /// The logger's name, or [`AA_LABEL`] for the control.
    pub logger: String,
    pub encoder: String,
    pub rounds: Vec<Round>,
}

/// winston measured a second time, to show how far apart the same code lands.
pub const AA_LABEL: &str = "winston (A/A)";

#[derive(Serialize, Deserialize)]
pub struct Environment {
    pub cpu: String,
    pub cores: String,
    pub mem_bytes: Option<u64>,
    pub os: String,
    pub power: Option<String>,
    /// One-minute load average before the run.
    pub load: Option<f64>,
    pub rustc: String,
    pub debug_build: bool,
    pub git_sha: Option<String>,
    pub dirty: Option<bool>,
    pub timer_step_ns: u64,
    pub crates: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub schema: u32,
    pub quick: bool,
    pub seed: u64,
    pub started: String,
    pub records: u64,
    pub rounds: u32,
    pub queue_capacity: usize,
    pub environment: Environment,
    /// Loggers that failed `verify`, with the reason. They are not timed.
    pub unverified: Vec<(String, String)>,
    pub cells: Vec<Cell>,
}
