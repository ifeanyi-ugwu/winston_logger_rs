use chrono::{
    DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Utc,
    Weekday,
};

const WITH_OFFSET: [&str; 2] = ["%Y-%m-%d %H:%M %z", "%Y%m%d%H%M %z"];
const DATE_TIME: [&str; 7] = [
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%dT%H:%M",
    "%Y-%m-%d %H:%M",
    "%Y%m%d%H%M",
    "%Y%m%d%H%M.%S",
    "%a %b %e %H:%M:%S %Y",
];
const DATE: [&str; 2] = ["%Y-%m-%d", "%Y%m%d"];
const TIME: [&str; 3] = ["%H:%M:%S", "%H:%M", "%I:%M:%S %p"];

/// The instant `text` names, read at `now` in the time zone of `now`.
pub(crate) fn resolve<Tz: TimeZone>(text: &str, now: &DateTime<Tz>) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(time) = text.parse::<DateTime<Utc>>() {
        return Some(time);
    }
    if let Some(time) = WITH_OFFSET
        .iter()
        .find_map(|format| DateTime::parse_from_str(text, format).ok())
    {
        return Some(time.with_timezone(&Utc));
    }
    if let Some(seconds) = text.strip_prefix('@') {
        return DateTime::from_timestamp(seconds.parse().ok()?, 0);
    }

    let zone = now.timezone();
    let today = now.date_naive();
    let local = DATE_TIME
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
        .or_else(|| {
            DATE.iter()
                .find_map(|format| NaiveDate::parse_from_str(text, format).ok())
                .map(midnight)
        })
        .or_else(|| {
            TIME.iter()
                .find_map(|format| NaiveTime::parse_from_str(text, format).ok())
                .map(|time| today.and_time(time))
        });
    if let Some(local) = local {
        return from_local(local, &zone);
    }

    let word = text.to_lowercase();
    if let Some(day) = named_day(&word, today) {
        return from_local(midnight(day), &zone);
    }
    let utc = now.with_timezone(&Utc);
    if word == "now" {
        return Some(utc);
    }
    utc.checked_add_signed(relative(&word)?)
}

fn midnight(day: NaiveDate) -> NaiveDateTime {
    day.and_time(NaiveTime::MIN)
}

/// A weekday name is the latest such day up to `today`: stored entries lie in
/// the past.
fn named_day(word: &str, today: NaiveDate) -> Option<NaiveDate> {
    let weekday = match word {
        "today" => return Some(today),
        "yesterday" => return today.pred_opt(),
        "tomorrow" => return today.succ_opt(),
        "monday" | "mon" => Weekday::Mon,
        "tuesday" | "tues" | "tue" => Weekday::Tue,
        "wednesday" | "wednes" | "wed" => Weekday::Wed,
        "thursday" | "thurs" | "thur" | "thu" => Weekday::Thu,
        "friday" | "fri" => Weekday::Fri,
        "saturday" | "sat" => Weekday::Sat,
        "sunday" | "sun" => Weekday::Sun,
        _ => return None,
    };
    today.checked_sub_days(Days::new(today.weekday().days_since(weekday).into()))
}

/// A repeated local time is its earlier instant. A local time that the clocks
/// skip is read with the offset of the day before, which makes a skipped
/// midnight the first instant of its day.
fn from_local<Tz: TimeZone>(local: NaiveDateTime, zone: &Tz) -> Option<DateTime<Utc>> {
    if let Some(time) = first_instant(local, zone) {
        return Some(time);
    }
    let day = TimeDelta::days(1);
    first_instant(local.checked_sub_signed(day)?, zone)?.checked_add_signed(day)
}

/// `chrono::Local` can list the instants of a repeated time with the later one
/// first, and at the end of a repeat it offers one that reads as another local
/// time, so each is converted back before the earliest is taken.
fn first_instant<Tz: TimeZone>(local: NaiveDateTime, zone: &Tz) -> Option<DateTime<Utc>> {
    let found = zone.from_local_datetime(&local);
    [found.clone().earliest(), found.latest()]
        .into_iter()
        .flatten()
        .map(|time| time.with_timezone(&Utc))
        .filter(|time| time.with_timezone(zone).naive_local() == local)
        .min()
}

/// A sum of terms such as `1 day and 2 hours ago`. `last` reverses its own term
/// and every later one, and a trailing `ago` reverses them all.
fn relative(text: &str) -> Option<TimeDelta> {
    let (terms, mut past) = match text.strip_suffix("ago") {
        Some(terms) => (terms, true),
        None => (text, false),
    };
    let mut rest = terms.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total = TimeDelta::zero();
    loop {
        if let Some(tail) = rest.strip_prefix("last") {
            past = true;
            rest = tail.trim_start();
        } else if let Some(tail) = rest.strip_prefix("next") {
            rest = tail.trim_start();
        }
        let digits = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '+' || c == '-'))
            .unwrap_or(rest.len());
        let (count, tail) = rest.split_at(digits);
        let count: i64 = if count.is_empty() {
            1
        } else {
            count.parse().ok()?
        };
        let tail = tail.trim_start();
        let letters = tail
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(letters);
        let count = if past { count.checked_neg()? } else { count };
        let seconds = count.checked_mul(seconds_in(unit)?)?;
        total = total.checked_add(&TimeDelta::try_seconds(seconds)?)?;

        rest = tail.trim_start();
        if rest.is_empty() {
            return Some(total);
        }
        rest = rest
            .strip_prefix(',')
            .or_else(|| rest.strip_prefix("and"))
            .unwrap_or(rest)
            .trim_start();
        if rest.is_empty() {
            return None;
        }
    }
}

fn seconds_in(unit: &str) -> Option<i64> {
    const DAY: i64 = 86_400;
    Some(match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hour" | "hours" => 3_600,
        "day" | "days" => DAY,
        "week" | "weeks" => 7 * DAY,
        "fortnight" | "fortnights" => 14 * DAY,
        "month" | "months" => 30 * DAY,
        "year" | "years" => 365 * DAY,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, LocalResult, SecondsFormat};
    use chrono_tz::{America::New_York, Asia::Beirut, Pacific::Kiritimati, Tz};

    // Saturday 26 December, 20:30 in New York
    const NOW: &str = "2026-12-27T01:30:00Z";

    fn at(zone: Tz, now: &str, text: &str) -> Option<String> {
        let now = now.parse::<DateTime<Utc>>().unwrap().with_timezone(&zone);
        resolve(text, &now).map(|time| time.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }

    fn assert_resolves(zone: Tz, now: &str, cases: &[(&str, &str)]) {
        for (text, want) in cases {
            assert_eq!(at(zone, now, text).as_deref(), Some(*want), "{text}");
        }
    }

    #[test]
    fn a_local_date_uses_the_offset_of_that_date() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("2024-07-01", "2024-07-01T04:00:00Z"),
                ("2024-01-01", "2024-01-01T05:00:00Z"),
                ("20240701", "2024-07-01T04:00:00Z"),
                ("2024-07-01 12:00:00", "2024-07-01T16:00:00Z"),
                ("2024-07-01T12:00:00.5", "2024-07-01T16:00:00.500Z"),
                ("202407011200", "2024-07-01T16:00:00Z"),
                ("Mon Jul  1 12:00:00 2024", "2024-07-01T16:00:00Z"),
            ],
        );
    }

    #[test]
    fn a_named_day_is_the_midnight_that_starts_it() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("today", "2026-12-26T05:00:00Z"),
                ("Yesterday", "2026-12-25T05:00:00Z"),
                ("tomorrow", "2026-12-27T05:00:00Z"),
                ("now", NOW),
            ],
        );
        // The offset is the one at midnight, before the clocks went forward.
        assert_resolves(
            New_York,
            "2024-03-10T16:00:00Z",
            &[("today", "2024-03-10T05:00:00Z")],
        );
    }

    #[test]
    fn a_weekday_is_the_most_recent_one() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("saturday", "2026-12-26T05:00:00Z"),
                ("monday", "2026-12-21T05:00:00Z"),
                ("sun", "2026-12-20T05:00:00Z"),
                ("tues", "2026-12-22T05:00:00Z"),
                ("wednes", "2026-12-23T05:00:00Z"),
                ("thurs", "2026-12-24T05:00:00Z"),
            ],
        );
    }

    #[test]
    fn a_relative_time_is_measured_from_now() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("now", NOW),
                ("-2 hours", "2026-12-26T23:30:00Z"),
                ("2 hours ago", "2026-12-26T23:30:00Z"),
                ("last week", "2026-12-20T01:30:00Z"),
                ("last week and 2 days", "2026-12-18T01:30:00Z"),
                ("last week ago", "2026-12-20T01:30:00Z"),
                ("1 hour", "2026-12-27T02:30:00Z"),
                ("1 day and 2 hours ago", "2026-12-25T23:30:00Z"),
                ("1h30m", "2026-12-27T03:00:00Z"),
                ("-1h", "2026-12-27T00:30:00Z"),
                ("month ago", "2026-11-27T01:30:00Z"),
            ],
        );
        assert_resolves(
            Kiritimati,
            "2026-12-26T14:52:00Z",
            &[("-2 hours", "2026-12-26T12:52:00Z")],
        );
    }

    #[test]
    fn a_time_the_clocks_skip_or_repeat_still_resolves() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("2024-03-10 02:30:00", "2024-03-10T07:30:00Z"),
                ("2024-11-03 01:30:00", "2024-11-03T05:30:00Z"),
            ],
        );
        // Midnight does not exist on this day.
        assert_resolves(Beirut, NOW, &[("2024-03-31", "2024-03-30T22:00:00Z")]);
    }

    /// New York's clocks going back in 2024, answering local times the way
    /// `chrono::Local` does: the later instant first, and both at 02:00.
    #[derive(Clone, Debug)]
    struct LikeLocal;

    fn offset(hours_west: i32) -> FixedOffset {
        FixedOffset::west_opt(hours_west * 3600).unwrap()
    }

    fn on_3_november(hour: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2024, 11, 3)
            .unwrap()
            .and_hms_opt(hour, 0, 0)
            .unwrap()
    }

    impl TimeZone for LikeLocal {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            LikeLocal
        }

        fn offset_from_local_date(&self, _: &NaiveDate) -> LocalResult<FixedOffset> {
            unimplemented!()
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
            if *local < on_3_november(1) {
                LocalResult::Single(offset(4))
            } else if *local <= on_3_november(2) {
                LocalResult::Ambiguous(offset(5), offset(4))
            } else {
                LocalResult::Single(offset(5))
            }
        }

        fn offset_from_utc_date(&self, _: &NaiveDate) -> FixedOffset {
            unimplemented!()
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            offset(if *utc < on_3_november(6) { 4 } else { 5 })
        }
    }

    #[test]
    fn a_repeated_time_does_not_depend_on_how_the_zone_lists_it() {
        let at = |hour| from_local(on_3_november(hour), &LikeLocal);
        assert_eq!(at(1), Some(on_3_november(5).and_utc()));
        assert_eq!(at(2), Some(on_3_november(7).and_utc()));
    }

    #[test]
    fn a_time_alone_uses_todays_offset_at_that_time() {
        assert_resolves(
            New_York,
            "2024-03-10T16:00:00Z",
            &[("12:30", "2024-03-10T16:30:00Z")],
        );
    }

    #[test]
    fn text_that_is_not_a_time_is_rejected() {
        for text in [
            "",
            " ",
            "ago",
            "1000",
            "202104",
            "last tuesday",
            "last tuseday",
            "1 hour and",
            "é",
            "@",
            "+",
            "2024-13-01",
            "99999999999999999 days",
            "9223372036854775807 years",
            "-9223372036854775808 years",
        ] {
            assert_eq!(at(New_York, NOW, text), None, "{text}");
        }
    }

    #[test]
    fn an_explicit_offset_is_kept() {
        assert_resolves(
            New_York,
            NOW,
            &[
                ("2024-07-01T00:00:00-05:00", "2024-07-01T05:00:00Z"),
                ("2024-07-01 12:00 +0200", "2024-07-01T10:00:00Z"),
                ("2024-07-01 12:00:01Z", "2024-07-01T12:00:01Z"),
                ("@1700000000", "2023-11-14T22:13:20Z"),
            ],
        );
    }
}
