mod common;

use common::MockTransport;
use logform::FinalizeExt;
use serial_test::serial;
use winston::{log, meta, Logger};

#[test]
fn test_log_macro_with_logger_simple_message() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    log!(logger, info, "Simple message");
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
    let logs = transport.get_logs();
    assert_eq!(logs[0].level, "info");
    assert!(logs[0].message.contains("Simple message"));
}

#[test]
fn test_log_macro_with_logger_and_metadata() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .format(logform::passthrough().into_pipeline())
        .transport(transport.clone())
        .build();

    log!(logger, warn, "Warning message", key1 = "value1", key2 = 42);
    logger.flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].level, "warn");
    assert!(logs[0].meta.contains_key("key1"));
    assert!(logs[0].meta.contains_key("key2"));
}

#[test]
fn test_log_macro_with_logger_and_meta_macro() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .format(logform::passthrough().into_pipeline())
        .transport(transport.clone())
        .build();

    log!(
        logger,
        error,
        "Error with meta",
        meta!(user_id = 123, action = "delete")
    );
    logger.flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].level, "error");
    assert!(logs[0].meta.contains_key("user_id"));
    assert!(logs[0].meta.contains_key("action"));
}

#[test]
fn test_log_macro_with_format_string() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    let user = "Alice";
    let count = 5;
    log!(logger, info, format!("User {} has {} items", user, count));
    logger.flush().unwrap();

    assert!(transport.has_message("User Alice has 5 items"));
}

#[test]
fn test_meta_macro_creates_vec() {
    let metadata = meta!(id = 5, name = "test", active = true);

    assert_eq!(metadata.len(), 3);
    assert_eq!(metadata[0].0, "id");
    assert_eq!(metadata[1].0, "name");
    assert_eq!(metadata[2].0, "active");
}

#[test]
fn test_meta_macro_with_different_types() {
    #[allow(clippy::approx_constant)]
    let metadata = meta!(
        string_val = "text",
        int_val = 42,
        float_val = 3.14,
        bool_val = true
    );

    assert_eq!(metadata.len(), 4);
}

#[test]
fn test_log_macro_different_levels() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .level("trace")
        .transport(transport.clone())
        .build();

    log!(logger, trace, "Trace message");
    log!(logger, debug, "Debug message");
    log!(logger, info, "Info message");
    log!(logger, warn, "Warn message");
    log!(logger, error, "Error message");
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 5);
    let logs = transport.get_logs();
    assert_eq!(logs[0].level, "trace");
    assert_eq!(logs[1].level, "debug");
    assert_eq!(logs[2].level, "info");
    assert_eq!(logs[3].level, "warn");
    assert_eq!(logs[4].level, "error");
}

#[test]
fn test_log_macro_with_trailing_comma() {
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    log!(logger, info, "Message", key = "value",);
    logger.flush().unwrap();

    assert_eq!(transport.log_count(), 1);
}

#[test]
fn test_log_macro_with_complex_metadata_values() {
    let transport = MockTransport::new();
    let logger = Logger::builder()
        .format(logform::passthrough().into_pipeline())
        .transport(transport.clone())
        .build();

    let nested_value = serde_json::json!({
        "nested": {
            "field": "value"
        }
    });

    log!(logger, info, "Complex metadata", data = nested_value);
    logger.flush().unwrap();

    let logs = transport.get_logs();
    assert!(logs[0].meta.contains_key("data"));
}

// Tests for global logger with macros
#[test]
#[serial]
fn test_log_macro_with_global_logger() {
    let transport = MockTransport::new();

    if !winston::is_initialized() {
        winston::init(Logger::builder().build());
    }
    winston::add_transport(transport.clone()).unwrap();

    log!(info, "Global message");
    winston::flush().unwrap();

    assert_eq!(transport.log_count(), 1);

    //winston::close();
}

#[test]
#[serial]
fn test_log_macro_with_global_and_metadata() {
    let transport = MockTransport::new();

    if !winston::is_initialized() {
        winston::init(
            Logger::builder()
                .format(logform::passthrough().into_pipeline())
                .build(),
        );
    } else {
        // Reconfigure to ensure passthrough format is present
        winston::configure(
            winston::LoggerOptions::new().format(logform::passthrough().into_pipeline()),
        );
    }
    winston::add_transport(transport.clone()).unwrap();

    log!(warn, "Global warning", code = 404, reason = "not found");
    winston::flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(logs.len(), 1);
    assert!(logs[0].meta.contains_key("code"));
    assert!(logs[0].meta.contains_key("reason"));

    //winston::close();
}

#[test]
#[serial]
fn test_log_macro_with_global_and_meta_macro() {
    let transport = MockTransport::new();

    if !winston::is_initialized() {
        winston::init(
            Logger::builder()
                .format(logform::passthrough().into_pipeline())
                .build(),
        );
    } else {
        // Reconfigure to ensure passthrough format is present
        winston::configure(
            winston::LoggerOptions::new().format(logform::passthrough().into_pipeline()),
        );
    }
    winston::add_transport(transport.clone()).unwrap();

    log!(
        error,
        "Global error",
        meta!(severity = "high", retry = false)
    );
    winston::flush().unwrap();

    let logs = transport.get_logs();
    assert_eq!(logs.len(), 1);
    assert!(logs[0].meta.contains_key("severity"));

    ////winston::close();
}

/// The global logger with a format that keeps metadata, and a transport of this
/// test's own on it.
fn global_transport() -> MockTransport {
    if !winston::is_initialized() {
        winston::init(Logger::builder().build());
    }
    winston::configure(
        winston::LoggerOptions::new().format(logform::passthrough().into_pipeline()),
    );
    let transport = MockTransport::new();
    winston::add_transport(transport.clone()).unwrap();
    transport
}

fn assert_one_entry_with_id(transport: &MockTransport, message: &str) {
    let logs = transport.get_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].level, "info");
    assert_eq!(logs[0].message, message);
    assert!(logs[0].meta.contains_key("id"));
}

#[test]
#[serial]
fn log_macro_takes_a_variable_message_and_metadata_for_the_global_logger() {
    let transport = global_transport();

    let message = String::from("from a variable");
    let fields = meta!(id = 1);
    log!(@global, info, message, fields);
    winston::flush().unwrap();

    assert_one_entry_with_id(&transport, "from a variable");
}

#[cfg(feature = "async-log")]
#[test]
#[serial]
fn log_async_macro_takes_a_variable_message_and_metadata_for_the_global_logger() {
    let transport = global_transport();

    let message = String::from("from a variable, async");
    let fields = meta!(id = 1);
    futures::executor::block_on(async {
        winston::log_async!(@global, info, message, fields).await;
    });
    winston::flush().unwrap();

    assert_one_entry_with_id(&transport, "from a variable, async");
}

#[cfg(feature = "async-log")]
winston::create_async_level_macros!(info);

#[cfg(feature = "async-log")]
#[test]
#[serial]
fn async_level_macro_takes_a_literal_message_and_metadata_for_the_global_logger() {
    let transport = global_transport();

    futures::executor::block_on(async { info_async!("literal", meta!(id = 1)).await });
    winston::flush().unwrap();

    assert_one_entry_with_id(&transport, "literal");
}

winston::create_level_macros!(info);

#[test]
#[serial]
fn level_macros_without_metadata_are_expressions() {
    let global = global_transport();
    let transport = MockTransport::new();
    let logger = Logger::builder().transport(transport.clone()).build();

    // The arms stay bare: braces or semicolons would make them statements.
    for explicit in [true, false] {
        match explicit {
            true => info!(logger, "to the logger"),
            false => info!("to the global logger"),
        }
    }
    logger.flush().unwrap();
    winston::flush().unwrap();

    assert_eq!(transport.log_count(), 1);
    assert!(transport.has_message("to the logger"));
    assert_eq!(global.log_count(), 1);
    assert!(global.has_message("to the global logger"));
}

mod caller_without_serde_json {
    use super::common::MockTransport;
    use winston::Logger;

    // Shadows the dependency this package has and a caller may lack.
    mod serde_json {}

    winston::create_log_methods!(info);
    #[cfg(feature = "async-log")]
    winston::create_async_log_methods!(info);

    #[test]
    fn macros_do_not_need_the_callers_serde_json() {
        let transport = MockTransport::new();
        let logger = Logger::builder()
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build();
        use logform::FinalizeExt;

        logger.info("sync", Some(winston::meta!(id = 1)));
        #[cfg(feature = "async-log")]
        futures::executor::block_on(async {
            logger
                .info_async("async", Some(winston::meta!(id = 2)))
                .await;
        });
        logger.flush().unwrap();

        let logs = transport.get_logs();
        assert_eq!(logs.len(), if cfg!(feature = "async-log") { 2 } else { 1 });
        assert!(logs.iter().all(|log| log.meta.contains_key("id")));
    }
}

mod level_lists_with_a_trailing_comma {
    use super::common::MockTransport;
    use winston::Logger;

    winston::create_log_methods!(info, warn,);
    winston::create_level_macros!(warn,);

    #[test]
    fn generate_the_same_methods_and_macros() {
        let transport = MockTransport::new();
        let logger = Logger::builder().transport(transport.clone()).build();

        logger.info("method", None);
        logger.warn("last method", None);
        warn!(logger, "macro");
        logger.flush().unwrap();

        let levels: Vec<_> = transport
            .get_logs()
            .into_iter()
            .map(|log| log.level)
            .collect();
        assert_eq!(levels, ["info", "warn", "warn"]);
    }
}

mod raw_identifiers {
    use super::common::MockTransport;
    use logform::FinalizeExt;
    use serial_test::serial;
    use winston::{log, meta, Logger};

    winston::create_log_methods!(r#match);
    winston::create_level_macros!(r#match);
    #[cfg(feature = "async-log")]
    winston::create_async_log_methods!(r#match);
    #[cfg(feature = "async-log")]
    winston::create_async_level_macros!(r#match);

    fn logger(transport: &MockTransport) -> Logger {
        Logger::builder()
            .levels(std::collections::HashMap::from([("match".to_string(), 0)]))
            .level("match")
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build()
    }

    fn assert_entries(transport: &MockTransport, count: usize, keys: &[&str]) {
        let logs = transport.get_logs();
        assert_eq!(logs.len(), count);
        for log in logs {
            assert_eq!(log.level, "match", "{}", log.message);
            let found: Vec<_> = log.meta.keys().collect();
            assert!(
                found.is_empty() || found == keys,
                "{}: {found:?}",
                log.message
            );
        }
    }

    #[test]
    fn meta_drops_the_prefix() {
        assert_eq!(meta!(r#type = 1)[0].0, "type");
    }

    #[test]
    fn macros_and_methods_drop_the_prefix() {
        let transport = MockTransport::new();
        let logger = logger(&transport);

        log!(logger, r#match, "pairs", r#type = 1);
        log!(logger, r#match, "expression", meta!(r#type = 1));
        r#match!(logger, "level macro");
        r#match!(logger, "level macro, metadata", meta!(r#type = 1));
        logger.r#match("method", Some(meta!(r#type = 1)));
        logger.flush().unwrap();

        assert_entries(&transport, 5, &["type"]);
    }

    #[test]
    #[serial]
    fn global_forms_drop_the_prefix() {
        let global = super::global_transport();
        winston::configure(
            winston::LoggerOptions::new()
                .levels(std::collections::HashMap::from([("match".to_string(), 0)]))
                .level("match"),
        );
        let message = "variable";

        log!(r#match, "pairs", r#type = 1);
        log!(r#match, "expression", meta!(r#type = 1));
        log!(@global, r#match, message, meta!(r#type = 1));
        r#match!("level macro");
        r#match!("literal", meta!(r#type = 1));
        r#match!(@global, message, meta!(r#type = 1));
        winston::flush().unwrap();

        // Restored for the other tests of this binary, which share the logger.
        winston::configure(
            winston::LoggerOptions::new()
                .levels(logform::config::rust::levels())
                .level("info"),
        );
        assert_entries(&global, 6, &["type"]);
    }

    #[cfg(feature = "async-log")]
    #[test]
    #[serial]
    fn async_forms_drop_the_prefix() {
        let transport = MockTransport::new();
        let logger = logger(&transport);

        futures::executor::block_on(async {
            winston::log_async!(logger, r#match, "pairs", r#type = 1).await;
            winston::log_async!(logger, r#match, "expression", meta!(r#type = 1)).await;
            match_async!(logger, "level macro").await;
            match_async!(logger, "level macro, metadata", meta!(r#type = 1)).await;
            logger.match_async("method", Some(meta!(r#type = 1))).await;
        });
        logger.flush().unwrap();

        assert_entries(&transport, 5, &["type"]);

        let global = super::global_transport();
        winston::configure(
            winston::LoggerOptions::new()
                .levels(std::collections::HashMap::from([("match".to_string(), 0)]))
                .level("match"),
        );
        let message = "variable";
        futures::executor::block_on(async {
            winston::log_async!(r#match, "pairs", r#type = 1).await;
            winston::log_async!(r#match, "expression", meta!(r#type = 1)).await;
            winston::log_async!(@global, r#match, message, meta!(r#type = 1)).await;
        });
        winston::flush().unwrap();
        winston::configure(
            winston::LoggerOptions::new()
                .levels(logform::config::rust::levels())
                .level("info"),
        );
        assert_entries(&global, 3, &["type"]);
    }
}

mod calls_with_a_trailing_comma {
    use super::common::MockTransport;
    use logform::FinalizeExt;
    use serial_test::serial;
    use winston::{meta, Logger};

    #[cfg(feature = "async-log")]
    winston::create_async_level_macros!(warn);

    #[test]
    #[serial]
    fn level_macros_accept_it() {
        let global = super::global_transport();
        let transport = MockTransport::new();
        let logger = Logger::builder()
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build();
        let message = "variable";

        info!(logger, "m",);
        info!(logger, "m", meta!(id = 1),);
        info!("global",);
        info!("literal", meta!(id = 1),);
        info!(@global, message, meta!(id = 1),);
        logger.flush().unwrap();
        winston::flush().unwrap();

        assert_eq!(transport.log_count(), 2);
        assert_eq!(global.log_count(), 3);
    }

    #[cfg(feature = "async-log")]
    #[test]
    #[serial]
    fn async_level_macros_accept_it() {
        let global = super::global_transport();
        let transport = MockTransport::new();
        let logger = Logger::builder()
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build();
        let message = "variable";

        futures::executor::block_on(async {
            warn_async!(logger, "m",).await;
            warn_async!(logger, "m", meta!(id = 1),).await;
            warn_async!("global",).await;
            warn_async!("literal", meta!(id = 1),).await;
            warn_async!(@global, message, meta!(id = 1),).await;
        });
        logger.flush().unwrap();
        winston::flush().unwrap();

        assert_eq!(transport.log_count(), 2);
        assert_eq!(global.log_count(), 3);
    }

    #[test]
    #[serial]
    fn log_accepts_it_after_a_metadata_expression() {
        let global = super::global_transport();
        let transport = MockTransport::new();
        let logger = Logger::builder()
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build();
        let message = "variable";

        winston::log!(logger, info, "m", meta!(id = 1),);
        winston::log!(info, "m", meta!(id = 1),);
        winston::log!(@global, info, message, meta!(id = 1),);
        logger.flush().unwrap();
        winston::flush().unwrap();

        assert_eq!(transport.log_count(), 1);
        assert_eq!(global.log_count(), 2);
        let entries = transport.get_logs().into_iter().chain(global.get_logs());
        for entry in entries {
            assert!(entry.meta.contains_key("id"), "{entry:?}");
        }
    }

    #[cfg(feature = "async-log")]
    #[test]
    #[serial]
    fn log_async_accepts_it_after_a_metadata_expression() {
        let global = super::global_transport();
        let transport = MockTransport::new();
        let logger = Logger::builder()
            .format(logform::passthrough().into_pipeline())
            .transport(transport.clone())
            .build();
        let message = "variable";

        futures::executor::block_on(async {
            winston::log_async!(logger, info, "m", meta!(id = 1),).await;
            winston::log_async!(info, "m", meta!(id = 1),).await;
            winston::log_async!(@global, info, message, meta!(id = 1),).await;
        });
        logger.flush().unwrap();
        winston::flush().unwrap();

        assert_eq!(transport.log_count(), 1);
        assert_eq!(global.log_count(), 2);
        let entries = transport.get_logs().into_iter().chain(global.get_logs());
        for entry in entries {
            assert!(entry.meta.contains_key("id"), "{entry:?}");
        }
    }
}
