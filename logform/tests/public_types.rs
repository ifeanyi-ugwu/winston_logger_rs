use logform::{Format, LogInfo};

struct All {
    align: logform::AlignFormat,
    cli: logform::CliFormat,
    colorize: logform::Colorizer,
    json: logform::JsonFormat,
    label: logform::LabelFormat,
    logstash: logform::LogstashFormat,
    metadata: logform::MetadataFormat,
    ms: logform::MsFormat,
    pad: logform::Padder,
    passthrough: logform::PassthroughFormat,
    pretty: logform::PrettyPrinter,
    printf: logform::Printf,
    simple: logform::SimpleFormat,
    uncolorize: logform::Uncolorize,
    chained: logform::ChainedFormat<logform::Timestamp, logform::LabelFormat>,
}

#[test]
fn every_format_type_can_be_named() {
    let all = All {
        align: logform::align(),
        cli: logform::cli(),
        colorize: logform::colorize(),
        json: logform::json(),
        label: logform::label(),
        logstash: logform::logstash(),
        metadata: logform::metadata(),
        ms: logform::ms(),
        pad: logform::pad_levels(),
        passthrough: logform::passthrough(),
        pretty: logform::pretty_print(),
        printf: logform::printf(|info| info.message.clone()),
        simple: logform::simple(),
        uncolorize: logform::uncolorize(),
        chained: logform::timestamp().chain(logform::label()),
    };

    let info = all.chained.transform(LogInfo::new("info", "m")).unwrap();
    assert!(info.meta.contains_key("timestamp"));
    let _ = (
        all.align,
        all.cli,
        all.colorize,
        all.json,
        all.label,
        all.logstash,
        all.metadata,
        all.ms,
        all.pad,
        all.passthrough,
        all.pretty,
        all.printf,
        all.simple,
        all.uncolorize,
    );
}
