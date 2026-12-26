use std::fmt::Write;
use std::fs::read_dir;
use std::io::{self, ErrorKind};
use std::path::{is_separator, Path, PathBuf};

use chrono::format::{parse, Parsed, StrftimeItems};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday};

use crate::daily_rotate_file::DailyRotateFileOptions;

/// The names one transport generates, and the directory they are in.
///
/// `<base>.<date>` for the first file of a date, `<base>_<n>.<date>` for the
/// ones after it, and either with `.gz` once compressed. Retention and shipping
/// delete files, so a name counts as generated only if it could have come out of
/// this grammar character for character. Two forms that only earlier releases
/// generated are recognised as well, see [`GeneratedName::legacy_index`].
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
    pub index: u64,
    /// The number earlier releases put after the date of an archive whose name
    /// was taken, or before the last part of a date with dots in it.
    pub legacy_index: u64,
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
        let recognised = names
            .try_date(&Utc::now())
            .filter(|date| !date.contains(is_separator))
            .and_then(|date| names.parse(&names.name(&date, 0)));
        if recognised.is_none() {
            return Err(invalid(format!(
                "date pattern {:?} cannot be used: files are ordered by the date in their \
                 name, so what the pattern renders must be readable back as a date. It has to \
                 include the year, use %p with a 12-hour %I and %Z only with UTC dates, and \
                 contain no path separator",
                options.date_pattern
            )));
        }
        Ok(names)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `now` rendered with the date pattern, which `new` has checked.
    pub fn date(&self, now: &DateTime<Utc>) -> String {
        self.try_date(now).unwrap_or_default()
    }

    fn try_date(&self, now: &DateTime<Utc>) -> Option<String> {
        if self.utc {
            format(now, &self.date_pattern)
        } else {
            format(&now.with_timezone(&Local), &self.date_pattern)
        }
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
        let (index, date) = match rest.strip_prefix('.') {
            Some(date) => (0, date),
            None => {
                let (index, date) = rest.strip_prefix('_')?.split_once('.')?;
                (parse_index(index)?, date)
            }
        };
        // The whole text first: a pattern can itself end in `_<number>`.
        let (date, legacy_index) = match self.parse_date(date) {
            Some(date) => (date, 0),
            None => self.parse_legacy_date(date, compressed)?,
        };
        Some(GeneratedName {
            date,
            index,
            legacy_index,
            compressed,
        })
    }

    fn parse_legacy_date(&self, text: &str, compressed: bool) -> Option<(NaiveDateTime, u64)> {
        let (date, index) = text.rsplit_once('_')?;
        if let Some((index, last_part)) = index.split_once('.') {
            let date = self.parse_date(&format!("{date}.{last_part}"))?;
            return Some((date, parse_index(index)?));
        }
        if !compressed {
            return None;
        }
        Some((self.parse_date(date)?, parse_index(index)?))
    }

    /// The start of the period `text` names, if the date pattern renders it as
    /// exactly `text`. chrono's parser alone also accepts missing zero padding.
    fn parse_date(&self, text: &str) -> Option<NaiveDateTime> {
        let mut parsed = Parsed::new();
        parse(&mut parsed, text, StrftimeItems::new(&self.date_pattern)).ok()?;
        let offset = FixedOffset::east_opt(parsed.offset().unwrap_or(0))?;
        candidates(&parsed, &offset).into_iter().find(|candidate| {
            let rendered = if self.utc {
                format(&candidate.and_utc(), &self.date_pattern)
            } else {
                offset
                    .from_local_datetime(candidate)
                    .single()
                    .and_then(|date| format(&date, &self.date_pattern))
            };
            rendered.as_deref() == Some(text)
        })
    }

    /// Every generated file in the directory, in no particular order.
    pub fn scan(&self) -> io::Result<Vec<(PathBuf, GeneratedName)>> {
        let mut found = Vec::new();
        for entry in read_dir(&self.dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().and_then(|n| self.parse(n)) else {
                continue;
            };
            let path = entry.path();
            if path.is_file() {
                found.push((path, name));
            }
        }
        Ok(found)
    }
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
