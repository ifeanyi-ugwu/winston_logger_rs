//! Maps `tracing` fields and metadata onto a [`LogInfo`].

use std::{error::Error, fmt, time::Instant};

use logform::{LogInfo, Meta, MetaKey};
use serde_json::{Number, Value};
use tracing::{
    field::{Field, Visit},
    span, Event, Level, Metadata, Subscriber,
};
use tracing_log::NormalizeEvent;
use tracing_subscriber::{
    layer::Context,
    registry::{LookupSpan, Scope, SpanRef},
};

use crate::reentry;

pub(crate) fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// What the layers of this crate keep on a span. Extensions are keyed by type
/// and shared by the whole registry, so the first layer to see a span stores
/// this and the others read it.
pub(crate) struct SpanData {
    created: Instant,
    /// Opened by an output path. The thread that closes the span can be one
    /// that is not running it, so the close cannot be recognised by itself.
    from_output: bool,
    /// A `Vec` rather than a [`Meta`] so that copying one field at a time into
    /// an entry keeps its key borrowed.
    fields: Vec<(MetaKey, Value)>,
}

impl SpanData {
    fn set(&mut self, key: MetaKey, value: Value) {
        match self.fields.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => self.fields.push((key, value)),
        }
    }

    fn copy_into(&self, meta: &mut Meta, except: &[&str]) {
        for (key, value) in &self.fields {
            if !except.contains(&key.as_ref()) && !meta.contains_key(key) {
                meta.insert(key.clone(), value.clone());
            }
        }
    }
}

pub(crate) fn store_span<S>(attrs: &span::Attributes<'_>, id: &span::Id, ctx: &Context<'_, S>)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let span = ctx.span(id).expect("span not found, this is a bug");
    if span.extensions().get::<SpanData>().is_some() {
        return;
    }
    let mut data = SpanData {
        created: Instant::now(),
        from_output: reentry::in_output(),
        fields: Vec::new(),
    };
    attrs.record(&mut FieldVisitor(|key, value| {
        data.set(unreserved(key), value)
    }));
    span.extensions_mut().insert(data);
}

pub(crate) fn record_span<S>(id: &span::Id, values: &span::Record<'_>, ctx: &Context<'_, S>)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let span = ctx.span(id).expect("span not found, this is a bug");
    // Collected before taking the lock: a value's `Debug` can emit an event,
    // and that event reads this span.
    let mut recorded = Vec::new();
    values.record(&mut FieldVisitor(|key, value| {
        recorded.push((unreserved(key), value));
    }));
    let mut extensions = span.extensions_mut();
    if let Some(data) = extensions.get_mut::<SpanData>() {
        for (key, value) in recorded {
            data.set(key, value);
        }
    }
}

/// Build the entry for an event: its own fields, then its location, then the
/// fields of the spans it is in, innermost first. A key already present is
/// kept. Span fields named after a part of the location are left out.
pub(crate) fn event_entry<S>(event: &Event<'_>, ctx: &Context<'_, S>) -> LogInfo
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    // Events bridged from the `log` crate share one static callsite and carry
    // the record's location as `log.*` fields.
    let from_log = event.normalized_metadata();
    let mut message = String::new();
    let mut meta = Meta::new();
    event.record(&mut FieldVisitor(|key: &'static str, value| {
        if key == "message" {
            message = match value {
                Value::String(s) => s,
                other => other.to_string(),
            };
        } else if from_log.is_none() || !key.starts_with("log.") {
            meta.insert(unreserved(key), value);
        }
    }));
    let metadata = from_log.as_ref().unwrap_or(event.metadata());
    add_location(&mut meta, metadata);
    if let Some(scope) = ctx.event_scope(event) {
        inherit(&mut meta, scope);
    }
    LogInfo::from_parts(level_name(metadata.level()), message, meta)
}

/// Build the entry for a span opening or closing: the span's own fields, then
/// its location, then the fields of the spans around it. `span` names the
/// enclosing span, because the message is this span's name. `None` for a span
/// that an output path opened.
pub(crate) fn span_entry<'a, S>(span: &SpanRef<'a, S>, closing: bool) -> Option<LogInfo>
where
    S: LookupSpan<'a>,
{
    let mut meta = Meta::new();
    if let Some(data) = span.extensions().get::<SpanData>() {
        if data.from_output {
            return None;
        }
        data.copy_into(&mut meta, &[]);
        // Added before the enclosing spans' fields: a `duration_ms` recorded
        // on one of them is not this span's.
        if closing && !meta.contains_key("duration_ms") {
            let elapsed = data.created.elapsed().as_nanos() as f64 / 1e6;
            meta.insert("duration_ms", elapsed.into());
        }
    }
    let metadata = span.metadata();
    add_location(&mut meta, metadata);
    if let Some(parent) = span.parent() {
        inherit(&mut meta, parent.scope());
    }
    Some(LogInfo::from_parts(
        level_name(metadata.level()),
        metadata.name(),
        meta,
    ))
}

/// Copy the fields and name of each span in `scope`, innermost first.
fn inherit<'a, S>(meta: &mut Meta, scope: Scope<'a, S>)
where
    S: LookupSpan<'a>,
{
    for span in scope {
        if let Some(data) = span.extensions().get::<SpanData>() {
            data.copy_into(meta, &LOCATION_KEYS);
        }
        if !meta.contains_key("span") {
            meta.insert("span", span.name().into());
        }
    }
}

/// An entry can lack any of these but `target`, and a span's field in its place
/// would read as the entry's own location.
const LOCATION_KEYS: [&str; 4] = ["target", "module_path", "file", "line"];

fn add_location(meta: &mut Meta, metadata: &Metadata<'_>) {
    let module_path = metadata
        .module_path()
        .filter(|path| *path != metadata.target());
    let location = [
        ("target", Some(Value::from(metadata.target()))),
        ("module_path", module_path.map(Value::from)),
        ("file", metadata.file().map(Value::from)),
        ("line", metadata.line().map(Value::from)),
    ];
    for (key, value) in location {
        if let Some(value) = value {
            if !meta.contains_key(key) {
                meta.insert(key, value);
            }
        }
    }
}

/// An entry's severity and text live outside its metadata, and formats that
/// write one flat object let a metadata key of the same name replace them.
fn unreserved(name: &'static str) -> MetaKey {
    MetaKey::Borrowed(match name {
        "level" => "meta_level",
        "message" => "meta_message",
        other => other,
    })
}

struct FieldVisitor<F>(F);

impl<F: FnMut(&'static str, Value)> FieldVisitor<F> {
    fn put(&mut self, field: &Field, value: impl Into<Value>) {
        (self.0)(field.name(), value.into());
    }
}

impl<F: FnMut(&'static str, Value)> Visit for FieldVisitor<F> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        // JSON has no NaN or infinity.
        match Number::from_f64(value) {
            Some(number) => self.put(field, number),
            None => self.put(field, value.to_string()),
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, value);
    }

    // `serde_json::Number` holds at most 64 bits.
    fn record_i128(&mut self, field: &Field, value: i128) {
        self.put(field, value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.put(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, value);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, value);
    }

    /// One string for the error and its sources, so that a store with typed
    /// columns sees the same type for every error.
    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        let mut text = value.to_string();
        let mut source = value.source();
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }
        self.put(field, text);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, format!("{value:?}"));
    }
}
