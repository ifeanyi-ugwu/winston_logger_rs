//! Compares Rust loggers writing the same records to the same output.

mod adapters;
mod cell;
mod env_info;
mod probe;
mod report;
mod runner;
mod schema;
mod stats;
mod verify;
mod workload;

use std::env;
use std::process::exit;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = verify::command(&args).unwrap_or_else(|| match args.split_first() {
        Some((command, rest)) if command == "run" => runner::run(rest),
        Some((command, rest)) if command == runner::CELL_COMMAND => runner::cell_command(rest),
        _ => {
            eprintln!("usage: logmark run | verify");
            2
        }
    });
    exit(code);
}
