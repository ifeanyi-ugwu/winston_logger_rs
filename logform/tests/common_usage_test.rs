use logform::{colorize, json, printf, simple, timestamp, FinalizeExt, Finalizer, Format, LogInfo};

#[test]
pub fn initialize_and_test_formats() {
    let log_info = LogInfo::new("info", "This is a test message");

    let colors = std::collections::HashMap::from([
        ("info".to_string(), serde_json::json!(["blue"])),
        ("error".to_string(), serde_json::json!(["red", "bold"])),
    ]);

    let format = timestamp()
        .chain(colorize().with_colors(colors).with_all(true))
        .finalize(printf(|info| {
            let timestamp = info
                .meta
                .get("timestamp")
                .and_then(|v| v.as_str())
                .unwrap_or("");

            format!("{} - {}: {}", timestamp, info.level, info.message)
        }));

    let entry = format.apply(log_info).expect("Format pipeline failed");
    println!("{}", entry);
}

#[test]
fn test_json() {
    let log_info = LogInfo::new("info", "This is a test message");

    let rendered = simple()
        .finalize(&log_info)
        .expect("Simple format finalize failed");
    println!("Simple format: {}", rendered);

    let log_info = LogInfo::new("info", "This is a test message");

    let rendered = json()
        .finalize(&log_info)
        .expect("JSON format finalize failed");
    println!("JSON format: {}", rendered);
}

#[test]
fn a_chain_ending_in_a_finalizer_is_a_complete_format() {
    use logform::{json, timestamp, FormatPipeline, IntoFormatPipeline, LogInfo};

    let pipeline: FormatPipeline = timestamp().chain(json()).into_format_pipeline();
    let entry = pipeline.apply(LogInfo::new("info", "hi")).unwrap();

    assert!(entry.info.meta.contains_key("timestamp"));
    assert!(entry.rendered.unwrap().contains("\"message\":\"hi\""));
}
