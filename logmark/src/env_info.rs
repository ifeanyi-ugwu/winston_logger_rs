//! The machine and build behind a set of numbers.

use std::fs;
use std::process::Command;
use std::time::Instant;

use crate::schema::Environment;

/// Crates whose version changes what a row measures.
const MEASURED: [&str; 9] = [
    "env_logger",
    "fern",
    "slog",
    "slog-async",
    "slog-json",
    "tracing",
    "tracing-appender",
    "tracing-subscriber",
    "winston",
];

/// Compiled in, so it names the versions this binary was built with.
const LOCKFILE: &str = include_str!("../../Cargo.lock");

pub fn capture() -> Environment {
    let cargo_dir = env!("CARGO_MANIFEST_DIR");
    let git = |args: &[&str]| output("git", &[&["-C", cargo_dir], args].concat());
    Environment {
        cpu: cpu(),
        cores: cores(),
        mem_bytes: mem_bytes(),
        os: output("uname", &["-sr"]).unwrap_or_else(|| std::env::consts::OS.into()),
        power: power(),
        load: load(),
        rustc: output("rustc", &["--version"]).unwrap_or_else(|| "unknown".into()),
        debug_build: cfg!(debug_assertions),
        git_sha: git(&["rev-parse", "--short", "HEAD"]),
        dirty: git(&["status", "--porcelain", "--untracked-files=no"]).map(|s| !s.is_empty()),
        timer_step_ns: timer_step_ns(),
        crates: MEASURED
            .iter()
            .filter_map(|name| Some((name.to_string(), locked_version(name)?)))
            .collect(),
    }
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn sysctl(key: &str) -> Option<String> {
    output("sysctl", &["-n", key])
}

fn proc_field(file: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    let line = text.lines().find(|line| line.starts_with(key))?;
    Some(line.split_once(':')?.1.trim().to_string())
}

fn cpu() -> String {
    sysctl("machdep.cpu.brand_string")
        .or_else(|| proc_field("/proc/cpuinfo", "model name"))
        .unwrap_or_else(|| std::env::consts::ARCH.into())
}

fn cores() -> String {
    match (
        sysctl("hw.perflevel0.physicalcpu"),
        sysctl("hw.perflevel1.physicalcpu"),
    ) {
        (Some(performance), Some(efficiency)) => format!("{performance}P+{efficiency}E"),
        _ => std::thread::available_parallelism()
            .map_or_else(|_| "unknown".into(), |n| format!("{n} threads")),
    }
}

fn mem_bytes() -> Option<u64> {
    if let Some(bytes) = sysctl("hw.memsize") {
        return bytes.parse().ok();
    }
    let kib = proc_field("/proc/meminfo", "MemTotal")?;
    Some(kib.split_whitespace().next()?.parse::<u64>().ok()? * 1024)
}

/// Only macOS is asked. `None` means unknown.
fn power() -> Option<String> {
    let battery = output("pmset", &["-g", "batt"])?;
    let source = if battery.contains("AC Power") {
        "ac"
    } else {
        "battery"
    };
    Some(source.into())
}

fn load() -> Option<f64> {
    // macOS prints `{ 1.23 4.56 7.89 }`, Linux `1.23 4.56 7.89 1/234 5678`.
    let averages = sysctl("vm.loadavg").or_else(|| fs::read_to_string("/proc/loadavg").ok())?;
    averages
        .split_whitespace()
        .find_map(|field| field.parse().ok())
}

/// The smallest step the monotonic clock was seen to take.
fn timer_step_ns() -> u64 {
    (0..1_000)
        .map(|_| {
            let start = Instant::now();
            loop {
                let step = start.elapsed().as_nanos() as u64;
                if step > 0 {
                    break step;
                }
            }
        })
        .min()
        .expect("samples")
}

fn locked_version(name: &str) -> Option<String> {
    let entry = format!("name = \"{name}\"\nversion = \"");
    let versions: Vec<&str> = LOCKFILE
        .match_indices(&entry)
        .filter_map(|(at, _)| LOCKFILE[at + entry.len()..].split('"').next())
        .collect();
    (!versions.is_empty()).then(|| versions.join(", "))
}
