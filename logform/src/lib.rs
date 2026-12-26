#![doc = include_str!("../README.md")]

/// Named level sets with their severities and default colours: `cli`, `rust` and
/// `syslog`, each with `levels()` and `colors()`. A lower number is more severe.
/// `colorize`, `pad_levels` and `cli` default to the `cli` and `rust` sets
/// combined, so for `syslog` levels pass its names and colours to those formats.
pub mod config;
mod finalizer;
mod formats;
mod log_info;
mod meta;
mod text_meta;
mod utils;

pub use finalizer::{FinalizeExt, Finalizer, FormatPipeline, FormattedEntry, IntoFormatPipeline};
pub use formats::timestamp::{InvalidTimestampFormat, TimeZone, Timestamp};
pub use formats::{
    align::align, cli::cli, colorize::colorize, json::json, label::label, logstash::logstash,
    metadata::metadata, ms::ms, pad_levels::pad_levels, passthrough::passthrough,
    pretty_print::pretty_print, printf::printf, simple::simple, timestamp::timestamp,
    uncolorize::uncolorize, Format,
};
pub use log_info::LogInfo;
pub use meta::{Meta, MetaKey};
