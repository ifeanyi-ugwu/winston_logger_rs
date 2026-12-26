use super::Format;
use crate::LogInfo;
use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Local, SecondsFormat, TimeZone as _, Utc};
use serde_json::Value;
use std::fmt::{self, Write};

/// The clock a [`Timestamp`] formats in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeZone {
    /// UTC, for the default RFC 3339 form and for custom formats alike.
    #[default]
    Utc,
    /// The host's local time zone.
    Local,
}

/// A `strftime` pattern chrono cannot render, such as `%Q` or a trailing `%`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTimestampFormat {
    format: String,
}

impl InvalidTimestampFormat {
    pub fn format(&self) -> &str {
        &self.format
    }
}

impl fmt::Display for InvalidTimestampFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid timestamp format `{}`", self.format)
    }
}

impl std::error::Error for InvalidTimestampFormat {}

/// Adds a `timestamp` entry to the metadata.
///
/// Without a [format](Self::with_format) the value is RFC 3339 with
/// millisecond precision and a `Z` suffix in UTC (`2024-05-01T12:00:00.123Z`),
/// and an entry that already carries a `timestamp` keeps it. With a format the
/// value is regenerated on every entry.
///
/// Both forms use UTC unless [`with_timezone`](Self::with_timezone) selects
/// local time.
#[derive(Clone, Default)]
pub struct Timestamp {
    format: Option<String>,
    alias: Option<String>,
    zone: TimeZone,
}

impl Timestamp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Render with a chrono `strftime` pattern. A pattern chrono rejects is an
    /// error here, so it cannot panic on a log call. The pattern is checked by
    /// rendering a fixed date, which also rejects specifiers chrono parses but
    /// cannot write.
    pub fn with_format(mut self, format: &str) -> Result<Self, InvalidTimestampFormat> {
        if !renders(format) {
            return Err(InvalidTimestampFormat {
                format: format.to_string(),
            });
        }
        self.format = Some(format.to_string());
        Ok(self)
    }

    pub fn with_alias(mut self, alias: &str) -> Self {
        self.alias = Some(alias.to_string());
        self
    }

    pub fn with_timezone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    fn render(&self, now: DateTime<Utc>) -> String {
        match (&self.format, self.zone) {
            (Some(pattern), TimeZone::Utc) => strftime(now, pattern),
            (Some(pattern), TimeZone::Local) => strftime(now.with_timezone(&Local), pattern),
            (None, TimeZone::Utc) => now.to_rfc3339_opts(SecondsFormat::Millis, true),
            (None, TimeZone::Local) => now
                .with_timezone(&Local)
                .to_rfc3339_opts(SecondsFormat::Millis, true),
        }
    }

    fn apply(&self, mut info: LogInfo, now: DateTime<Utc>) -> LogInfo {
        if self.format.is_some() || !info.meta.contains_key("timestamp") {
            info.meta
                .insert("timestamp", Value::String(self.render(now)));
        }
        if let Some(alias) = &self.alias {
            if let Some(value) = info.meta.get("timestamp").cloned() {
                info.meta.insert(alias.clone(), value);
            }
        }
        info
    }
}

/// Whether chrono can both parse `pattern` and write every specifier in it, for
/// a UTC and a fixed-offset date.
fn renders(pattern: &str) -> bool {
    let utc = Utc.with_ymd_and_hms(2024, 5, 1, 12, 0, 0).unwrap();
    let local = utc.with_timezone(&Local);
    !StrftimeItems::new(pattern).any(|item| matches!(item, Item::Error))
        && try_strftime(utc, pattern).is_some()
        && try_strftime(local, pattern).is_some()
}

fn try_strftime<Tz: chrono::TimeZone>(at: DateTime<Tz>, pattern: &str) -> Option<String>
where
    Tz::Offset: fmt::Display,
{
    let mut out = String::new();
    write!(out, "{}", at.format_with_items(StrftimeItems::new(pattern))).ok()?;
    Some(out)
}

/// `format()` panics on a bad specifier through its `Display` impl, so the
/// items are written by hand. `with_format` has already rendered the pattern
/// with `renders`; the fallback covers a specifier that fails only for a
/// particular instant.
fn strftime<Tz: chrono::TimeZone>(at: DateTime<Tz>, pattern: &str) -> String
where
    Tz::Offset: fmt::Display,
{
    try_strftime(at.clone(), pattern)
        .unwrap_or_else(|| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl Format<LogInfo> for Timestamp {
    type Out = LogInfo;

    fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        Some(self.apply(info, Utc::now()))
    }
}

pub fn timestamp() -> Timestamp {
    Timestamp::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 5, 1, 12, 0, 0).unwrap() + chrono::Duration::milliseconds(7)
    }

    fn stamp(t: &Timestamp, info: LogInfo) -> LogInfo {
        t.apply(info, at())
    }

    #[test]
    fn default_form_is_fixed_millis_with_z() {
        let out = stamp(&timestamp(), LogInfo::new("info", "m"));
        assert_eq!(out.meta["timestamp"], json!("2024-05-01T12:00:00.007Z"));
    }

    #[test]
    fn a_bad_format_is_an_error_at_construction() {
        for bad in ["%Q", "abc%", "%"] {
            let err = timestamp().with_format(bad).err().expect(bad);
            assert_eq!(err.format(), bad);
        }
    }

    #[test]
    fn a_specifier_that_parses_but_cannot_render_is_rejected() {
        // chrono parses `%#z` without error and fails when writing it.
        assert!(StrftimeItems::new("%#z").all(|item| !matches!(item, Item::Error)));
        assert!(timestamp().with_format("%#z").is_err());
        assert!(timestamp().with_format("%z %Y").is_ok());
    }

    #[test]
    fn custom_format_uses_utc_by_default() {
        let t = timestamp().with_format("%d/%m/%Y %H:%M:%S").unwrap();
        let out = stamp(&t, LogInfo::new("info", "m"));
        assert_eq!(out.meta["timestamp"], json!("01/05/2024 12:00:00"));
    }

    #[test]
    fn local_zone_renders_in_local_time() {
        let t = timestamp()
            .with_format("%H:%M")
            .unwrap()
            .with_timezone(TimeZone::Local);
        let out = stamp(&t, LogInfo::new("info", "m"));
        let expected = at().with_timezone(&Local).format("%H:%M").to_string();
        assert_eq!(out.meta["timestamp"], json!(expected));
    }

    #[test]
    fn an_existing_timestamp_is_kept_without_a_format() {
        let info = LogInfo::new("info", "m").with_meta("timestamp", "earlier");
        let out = stamp(&timestamp().with_alias("t"), info);
        assert_eq!(out.meta["timestamp"], json!("earlier"));
        assert_eq!(out.meta["t"], json!("earlier"));
    }

    #[test]
    fn a_format_overwrites_an_existing_timestamp() {
        let info = LogInfo::new("info", "m").with_meta("timestamp", "earlier");
        let t = timestamp().with_format("%Y").unwrap();
        assert_eq!(stamp(&t, info).meta["timestamp"], json!("2024"));
    }

    #[test]
    fn alias_copies_the_value() {
        let t = timestamp()
            .with_format("%Y")
            .unwrap()
            .with_alias("log_time");
        let out = stamp(&t, LogInfo::new("info", "m"));
        assert_eq!(out.meta["log_time"], out.meta["timestamp"]);
    }

    #[test]
    fn transform_stamps_with_the_real_clock() {
        let out = timestamp().transform(LogInfo::new("info", "m")).unwrap();
        let ts = out.meta["timestamp"].as_str().unwrap();
        assert!(DateTime::parse_from_rfc3339(ts).is_ok(), "{ts}");
        assert!(ts.ends_with('Z'));
    }
}
