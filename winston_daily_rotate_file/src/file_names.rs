use std::fmt::Write;
use std::fs::read_dir;
use std::io::{self, ErrorKind};
use std::path::{is_separator, Path, PathBuf};

use chrono::format::{parse, Parsed, StrftimeItems};
use chrono::{
    DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday,
};

use crate::daily_rotate_file::DailyRotateFileOptions;

mod legacy;

/// The names one transport generates, and the directory they are in.
///
/// `<base>.<date>` for the first file of a date, `<base>_<n>.<date>` for the
/// ones after it, and either with `.gz` once compressed. Retention and shipping
/// delete files, so a name counts as generated only if it could have come out of
/// this grammar character for character, or is one of the [`legacy`] forms.
pub(crate) struct FileNames {
    dir: PathBuf,
    base: String,
    date_pattern: String,
    utc: bool,
}

/// A generated file name taken apart. The derived order is oldest first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct GeneratedName {
    pub date: NaiveDateTime,
    /// Orders the files of one date. It is the number in the name, or 0 without
    /// one. [`legacy`] works it out from the numbers of an old archive name.
    pub index: u64,
    pub compressed: bool,
}

impl FileNames {
    pub fn new(options: &DailyRotateFileOptions) -> io::Result<Self> {
        let base = options
            .filename
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("the filename must end in a UTF-8 file name"))?
            .to_owned();
        let dirname = options.dirname.as_deref().unwrap_or(Path::new(""));
        let mut dir = std::path::absolute(dirname.join(&options.filename))?;
        dir.pop();

        let names = Self {
            dir,
            base,
            date_pattern: options.date_pattern.clone(),
            utc: options.utc,
        };
        if !names.pattern_orders_files() {
            return Err(invalid(format!(
                "date pattern {:?} cannot be used: files are ordered by the date in their \
                 name, so what the pattern renders must be readable back as a date. It has to \
                 include the year and every unit from there down to its smallest one, use %p \
                 with a 12-hour %I and %Z only with UTC dates, and contain no path separator",
                options.date_pattern
            )));
        }
        Ok(names)
    }

    /// Whether every date the pattern renders reads back, in the order of time.
    ///
    /// The dates tried are fixed, so that a pattern which works only in the
    /// morning or on the first of a month is refused at any time.
    fn pattern_orders_files(&self) -> bool {
        // Local dates are tried away from UTC, whose name is the only one that
        // reads back. The machine may be in UTC now and in another zone later.
        let Some(offset) = FixedOffset::east_opt(3600) else {
            return false;
        };
        let mut latest = NaiveDateTime::MIN;
        samples().all(|sample| {
            let date = self
                .render(&sample, &offset)
                .filter(|text| !text.contains(is_separator))
                .and_then(|text| self.parse(&self.name(&text, 0)))
                .filter(|name| !name.compressed)
                .map(|name| name.date);
            let in_order = date.is_some_and(|date| date >= latest);
            latest = date.unwrap_or(latest);
            in_order
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `now` rendered with the date pattern, which `new` has checked.
    pub fn date(&self, now: &DateTime<Utc>) -> String {
        let date = if self.utc {
            format(now, &self.date_pattern)
        } else {
            format(&now.with_timezone(&Local), &self.date_pattern)
        };
        date.unwrap_or_default()
    }

    /// The date that stands for the period `now` is in, as
    /// [`parse`](Self::parse) gives it.
    pub fn period(&self, now: &DateTime<Utc>) -> Option<NaiveDateTime> {
        self.parse_date(&self.date(now))
    }

    pub fn name(&self, date: &str, index: u64) -> String {
        match index {
            0 => format!("{}.{date}", self.base),
            _ => format!("{}_{index}.{date}", self.base),
        }
    }

    pub fn parse(&self, name: &str) -> Option<GeneratedName> {
        let (name, compressed) = match name.strip_suffix(".gz") {
            Some(name) => (name, true),
            None => (name, false),
        };
        let rest = name.strip_prefix(&self.base)?;
        let (number, text) = match rest.strip_prefix('.') {
            Some(text) => (None, text),
            None => {
                let (number, text) = rest.strip_prefix('_')?.split_once('.')?;
                (Some(parse_index(number)?), text)
            }
        };
        let (date, index) = self
            .parse_date(text)
            .map(|date| (date, number.unwrap_or(0)))
            .or_else(|| legacy::parse(self, number, text, compressed))?;
        Some(GeneratedName {
            date,
            index,
            compressed,
        })
    }

    /// A date in the period `text` names, the same one on every call, if the date
    /// pattern renders it as exactly `text`. chrono's parser alone also accepts
    /// missing zero padding.
    fn parse_date(&self, text: &str) -> Option<NaiveDateTime> {
        let mut parsed = Parsed::new();
        parse(&mut parsed, text, StrftimeItems::new(&self.date_pattern)).ok()?;
        let offset = FixedOffset::east_opt(parsed.offset().unwrap_or(0))?;
        candidates(&parsed, &offset).into_iter().find(|candidate| {
            let rendered = self.render(candidate, &offset);
            rendered.as_deref() == Some(text)
        })
    }

    /// `offset` is that of a local date, and unused for UTC ones.
    fn render(&self, date: &NaiveDateTime, offset: &FixedOffset) -> Option<String> {
        if self.utc {
            format(&date.and_utc(), &self.date_pattern)
        } else {
            let date = offset.from_local_datetime(date).single()?;
            format(&date, &self.date_pattern)
        }
    }

    /// Every generated file in the directory, in no particular order.
    pub fn scan(&self) -> io::Result<Vec<(PathBuf, GeneratedName)>> {
        let mut found = Vec::new();
        for entry in read_dir(&self.dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().and_then(|n| self.parse(n)) else {
                continue;
            };
            // The type of the entry itself: a symlink can lead to a file outside
            // the directory, which must not be shipped.
            if entry.file_type()?.is_file() {
                found.push((entry.path(), name));
            }
        }
        Ok(found)
    }
}

/// Dates that cover every month, half of the day and digit count, in order.
fn samples() -> impl Iterator<Item = NaiveDateTime> {
    const DAYS: [u32; 5] = [1, 2, 11, 13, 28];
    const TIMES: [(u32, u32, u32); 4] = [(0, 0, 0), (3, 4, 5), (12, 34, 56), (23, 59, 58)];
    let months = [2023, 2024]
        .into_iter()
        .flat_map(|year| (1..=12).map(move |month| (year, month)));
    let days = months.flat_map(|(year, month)| {
        DAYS.into_iter()
            .filter_map(move |day| NaiveDate::from_ymd_opt(year, month, day))
    });
    days.flat_map(|day| {
        TIMES
            .into_iter()
            .filter_map(move |(h, m, s)| day.and_hms_milli_opt(h, m, s, 123))
    })
}

fn parse_index(text: &str) -> Option<u64> {
    let generated = !text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit());
    generated.then(|| text.parse().ok())?
}

/// The dates `parsed` can stand for. A pattern coarser than a day leaves fields
/// open, and they are filled with the first values that fit.
fn candidates(parsed: &Parsed, offset: &FixedOffset) -> Vec<NaiveDateTime> {
    if let Ok(exact) = parsed.to_naive_datetime_with_offset(offset.local_minus_utc()) {
        return vec![exact];
    }

    let time = if parsed.hour_mod_12().is_none() {
        NaiveTime::MIN
    } else {
        let mut parsed = parsed.clone();
        if parsed.minute().is_none() {
            let _ = parsed.set_minute(0);
        }
        match parsed.to_naive_time() {
            Ok(time) => time,
            Err(_) => return Vec::new(),
        }
    };

    let filled = |fill: &dyn Fn(&mut Parsed) -> chrono::ParseResult<()>| {
        let mut parsed = parsed.clone();
        fill(&mut parsed).ok()?;
        parsed.to_naive_date().ok()
    };
    let mut dates = vec![filled(&|_| Ok(())), filled(&|p| p.set_day(1))];
    dates.extend((1..=12).map(|month| {
        filled(&|p| {
            p.set_month(month)?;
            p.set_day(1)
        })
    }));
    let mut weekday = Weekday::Mon;
    for _ in 0..7 {
        dates.push(filled(&|p| p.set_weekday(weekday)));
        weekday = weekday.succ();
    }
    dates
        .into_iter()
        .flatten()
        .map(|date| date.and_time(time))
        .collect()
}

/// `None` where `to_string` would panic, which is what an unknown specifier does.
fn format<Tz: TimeZone>(date: &DateTime<Tz>, pattern: &str) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let mut text = String::new();
    write!(text, "{}", date.format(pattern)).ok()?;
    Some(text)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn try_names(base: &str, pattern: &str, utc: bool) -> io::Result<FileNames> {
        FileNames::new(&DailyRotateFileOptions {
            filename: Path::new("/logs").join(base),
            date_pattern: pattern.to_owned(),
            max_files: None,
            max_size: None,
            dirname: None,
            zipped_archive: false,
            utc,
        })
    }

    pub(super) fn names(base: &str, pattern: &str) -> FileNames {
        try_names(base, pattern, true).unwrap_or_else(|e| panic!("{pattern}: {e}"))
    }

    pub(super) const PATTERNS: [&str; 7] = [
        "%Y-%m-%d",
        "%Y%m%d",
        "%Y.%m.%d",
        "%Y.%m.%d_%H",
        "%Y-%m-%d_%H",
        "%Y.%m",
        "%Y_%m_%d",
    ];

    #[test]
    fn a_date_pattern_is_judged_the_same_at_any_time() {
        for utc in [true, false] {
            for pattern in [
                "%Y-%m-%d_%p",
                "%Y-%m-%d_%I",
                "%Y-%m-%d_%M",
                "%Y-%m-%d_%S",
                "%Y-%d",
                "%-d%m%Y",
                "%Y%-m%-d",
                "%m-%d",
                "%H",
                "%A",
                "%Q",
                "%Y/%m/%d",
                "%Y-%m-%d.gz",
                "",
            ] {
                assert!(try_names("app.log", pattern, utc).is_err(), "{pattern:?}");
            }
            for pattern in PATTERNS.into_iter().chain([
                "%Y",
                "%y%m%d",
                "%Y-W%U",
                "%G-W%V",
                "%Y-%j",
                "%d-%m-%Y",
                "%-d-%-m-%Y",
                "%d%b%Y",
                "%a %Y-%m-%d",
                "%Y-%m-%d_%I%p",
                "%Y-%m-%d_%H-%M-%S",
                "%Y-%m-%dT%H:%M:%S%.3f",
                "%Y-%m-%d%z",
                "%s",
            ]) {
                assert!(try_names("app.log", pattern, utc).is_ok(), "{pattern:?}");
            }
            // The name of the zone cannot be read back, and only UTC is known.
            assert_eq!(try_names("app.log", "%Y-%m-%d %Z", utc).is_ok(), utc);
        }
    }

    /// An hourly logger's name has the form of a daily one's 10th archive from 10
    /// o'clock on. Before that the zero tells them apart.
    #[test]
    fn a_daily_logger_recognises_no_hour_with_a_leading_zero() {
        let names = names("app", "%Y-%m-%d");
        for hour in 0..10 {
            assert!(names.parse(&format!("app.2000-01-01_0{hour}.gz")).is_none());
        }
        assert!(names.parse("app.2000-01-01_10").is_none());
    }
}
