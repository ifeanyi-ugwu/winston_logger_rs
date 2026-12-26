#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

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
pub use formats::{
    align::AlignFormat, cli::CliFormat, colorize::Colorizer, json::JsonFormat, label::LabelFormat,
    logstash::LogstashFormat, metadata::MetadataFormat, ms::MsFormat, pad_levels::Padder,
    passthrough::PassthroughFormat, pretty_print::PrettyPrinter, printf::Printf,
    simple::SimpleFormat, uncolorize::Uncolorize, ChainedFormat,
};
pub use log_info::LogInfo;
pub use meta::{Meta, MetaKey};
