//! Loggers behind the `log` crate's macros. Neither has a JSON encoder, so
//! both use [`encode`].

use std::io::Write;

use chrono::{SecondsFormat, Utc};
use log::kv::{Error, Key, Value, VisitSource};
use serde_json::{Map, Value as Json};

use super::{Adapter, Delivery, Encoder, Setup, Spec};
use crate::workload::Event;

struct Fields(Map<String, Json>);

impl<'kvs> VisitSource<'kvs> for Fields {
    fn visit_pair(&mut self, key: Key<'kvs>, value: Value<'kvs>) -> Result<(), Error> {
        let value = if let Some(n) = value.to_u64() {
            Json::from(n)
        } else if let Some(n) = value.to_f64() {
            Json::from(n)
        } else if let Some(s) = value.to_borrowed_str() {
            Json::from(s)
        } else {
            Json::from(value.to_string())
        };
        self.0.insert(key.to_string(), value);
        Ok(())
    }
}

fn encode(record: &log::Record<'_>) -> String {
    let mut fields = Fields(Map::new());
    let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
    fields.0.insert("timestamp".into(), timestamp.into());
    fields
        .0
        .insert("level".into(), record.level().as_str().into());
    fields
        .0
        .insert("message".into(), record.args().to_string().into());
    // `Fields::visit_pair` never fails.
    let _ = record.key_values().visit(&mut fields);
    Json::Object(fields.0).to_string()
}

macro_rules! emit {
    ($level:ident, $event:expr) => {
        log::$level!(
            seq = $event.seq,
            user = $event.user,
            path = $event.path,
            status = $event.status,
            elapsed_ms = $event.elapsed_ms;
            "{}",
            $event.message
        )
    };
}

pub struct EnvLogger;

impl Adapter for EnvLogger {
    const SPEC: Spec = Spec {
        name: "env_logger",
        delivery: Delivery::Caller,
        encoder: Encoder::Shared,
    };

    fn install(setup: Setup) -> Self {
        env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .format(|buf, record| writeln!(buf, "{}", encode(record)))
            .target(env_logger::Target::Pipe(Box::new(setup.output)))
            .init();
        Self
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, event);
    }

    fn finish(self) {
        log::logger().flush();
    }
}

pub struct Fern;

impl Adapter for Fern {
    const SPEC: Spec = Spec {
        name: "fern",
        delivery: Delivery::Caller,
        encoder: Encoder::Shared,
    };

    fn install(setup: Setup) -> Self {
        fern::Dispatch::new()
            .format(|out, _, record| out.finish(format_args!("{}", encode(record))))
            .level(log::LevelFilter::Info)
            .chain(Box::new(setup.output) as Box<dyn Write + Send>)
            .apply()
            .expect("no other logger is installed in this process");
        Self
    }

    fn event(&self, event: &Event<'_>) {
        emit!(info, event);
    }

    fn disabled(&self, event: &Event<'_>) {
        emit!(debug, event);
    }

    fn finish(self) {
        log::logger().flush();
    }
}
