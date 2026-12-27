use super::Format;
use crate::LogInfo;
use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Local, SecondsFormat, TimeZone as _, Utc};
use serde_json::Value;
use std::fmt;

/// The clock a [`Timestamp`] formats in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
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
    /// The rejected pattern, as given to
    /// [`with_format`](crate::Timestamp::with_format).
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
    format: Option<Vec<Item<'static>>>,
    alias: Option<String>,
    zone: TimeZone,
}

impl Timestamp {
    /// The default form in UTC with no alias, the same as
    /// [`timestamp()`](crate::timestamp).
    pub fn new() -> Self {
        Self::default()
    }

    /// Render with a chrono `strftime` pattern. A pattern chrono rejects is an
    /// error here, so it cannot panic on a log call. The pattern is checked by
    /// rendering a fixed date, which also rejects specifiers chrono parses but
    /// cannot write.
    pub fn with_format(mut self, format: &str) -> Result<Self, InvalidTimestampFormat> {
        self.format = Some(parse(format).ok_or_else(|| InvalidTimestampFormat {
            format: format.to_string(),
        })?);
        Ok(self)
    }

    /// Also write the value under `alias`, keeping `timestamp`.
    ///
    /// The alias copies whatever `timestamp` holds, including a value the entry
    /// already carried, and overwrites an existing entry under that key. A second
    /// call replaces the alias.
    pub fn with_alias(mut self, alias: &str) -> Self {
        self.alias = Some(alias.to_string());
        self
    }

    /// Select the clock for both the default and custom forms; UTC unless set.
    ///
    /// In local time the default form ends in the offset, such as `+03:00`, or `Z`
    /// when the offset is zero. A `timestamp` the entry keeps is not converted.
    pub fn with_timezone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    fn render(&self, now: DateTime<Utc>) -> String {
        match (&self.format, self.zone) {
            (Some(items), TimeZone::Utc) => strftime(now, items),
            (Some(items), TimeZone::Local) => strftime(now.with_timezone(&Local), items),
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

/// The items of `pattern`, if chrono can both parse it and write every
/// specifier in it, for a UTC and a fixed-offset date.
fn parse(pattern: &str) -> Option<Vec<Item<'static>>> {
    let items = StrftimeItems::new(pattern).parse_to_owned().ok()?;
    let utc = Utc.with_ymd_and_hms(2024, 5, 1, 12, 0, 0).unwrap();
    let local = utc.with_timezone(&Local);
    try_strftime(utc, &items)?;
    try_strftime(local, &items)?;
    Some(items)
}

fn try_strftime<Tz: chrono::TimeZone>(at: DateTime<Tz>, items: &[Item<'static>]) -> Option<String>
where
    Tz::Offset: fmt::Display,
{
    // `Display` would render into a second `String` and copy it here.
    let mut out = String::with_capacity(32);
    at.format_with_items(items.iter()).write_to(&mut out).ok()?;
    Some(out)
}

/// `format()` panics on a bad specifier through its `Display` impl, so the
/// items are written by hand. `with_format` has already rendered them; the
/// fallback covers a specifier that fails only for a particular instant.
fn strftime<Tz: chrono::TimeZone>(at: DateTime<Tz>, items: &[Item<'static>]) -> String
where
    Tz::Offset: fmt::Display,
{
    try_strftime(at.clone(), items)
        .unwrap_or_else(|| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl Format<LogInfo> for Timestamp {
    type Out = LogInfo;

    fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        Some(self.apply(info, Utc::now()))
    }
}

/// Adds a `timestamp` entry, by default RFC 3339 in UTC with milliseconds.
/// [`Timestamp`] describes the options and when an existing value is kept.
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
