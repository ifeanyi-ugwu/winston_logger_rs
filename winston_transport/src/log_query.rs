use crate::query_time;
use chrono::{DateTime, Duration, Local, Utc};
use logform::{LogInfo, Meta};
use record_filter::{field, Filter, Pattern};
use std::fmt;
use std::str::FromStr;

/// Which stored entries a query returns, and in what order.
///
/// Start from [`new`](LogQuery::new) or [`all`](LogQuery::all) and chain the
/// setters. [`default`](LogQuery::default) is `new`, so it selects the 50 newest
/// entries of the last 24 hours, not everything.
///
/// An entry is selected when it meets every condition: the time window, `levels`,
/// `search_term` and `filter`. The selected entries are put in `order`, `start` of
/// them are passed over, at most `limit` are returned, and `fields` trims each one.
/// A condition can therefore use a field that `fields` leaves out.
///
/// This type only describes a query. The transport's query handle applies it, and
/// the Logger does no filtering of its own.
///
/// ```
/// use winston_transport::LogQuery;
///
/// let query = LogQuery::new()
///     .levels(vec!["error"])
///     .from("-2 hours")?
///     .search_term("(?i)timeout")?
///     .limit(20);
/// # Ok::<(), winston_transport::QueryError>(())
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LogQuery {
    /// Earliest timestamp, inclusive. `None` sets no lower bound. When either bound
    /// is set, an entry without a readable `timestamp` in its meta is left out.
    pub from: Option<DateTime<Utc>>,
    /// Latest timestamp, inclusive. `None` sets no upper bound.
    /// [`new`](LogQuery::new) sets it to the time the query is built.
    pub until: Option<DateTime<Utc>>,
    /// Most entries to return, counted after `start`. `None` is no limit, and
    /// `Some(0)` selects none.
    pub limit: Option<usize>,
    /// Number of matching entries to pass over, in `order`, before the first one
    /// returned. `None` is the same as 0.
    pub start: Option<usize>,
    /// Order of the results, which also decides the entries that `start` and `limit`
    /// pick.
    pub order: Order,
    /// Select entries at any of these levels; empty selects every level. Names are
    /// compared exactly, case included. This is not a threshold: `warn` does not
    /// include `error`.
    pub levels: Vec<String>,
    /// Fields to keep in each returned entry; empty keeps all. A name is matched
    /// whole against `level`, `message` and the top-level meta keys, so a dotted path
    /// into nested meta selects nothing. An unlisted `level` or `message` comes back
    /// as an empty string. Unlisted meta is removed, `timestamp` included.
    pub fields: Vec<String>,
    /// Matched against `message`.
    pub search_term: Option<Pattern>,
    /// A further condition on `level`, `message` and meta, with nested meta named by
    /// a dotted path such as `user.age` (see [`EntryView`](crate::EntryView)). `None`
    /// adds no condition.
    pub filter: Option<Filter>,
}

/// Direction of a query's results by time, as the store keeps it. A store may take
/// the order in which entries were written as their time order.
#[derive(Debug, Clone)]
pub enum Order {
    /// Oldest first. A limit keeps the oldest matches.
    Ascending,
    /// Newest first. A limit keeps the newest matches.
    Descending,
}

/// Accepts `asc`, `ascending`, `desc` or `descending`, in any case.
impl FromStr for Order {
    type Err = QueryError;

    fn from_str(input: &str) -> Result<Order, Self::Err> {
        match input.to_lowercase().as_str() {
            "asc" | "ascending" => Ok(Order::Ascending),
            "desc" | "descending" => Ok(Order::Descending),
            _ => Err(QueryError::Order(input.to_owned())),
        }
    }
}

/// Text given for part of a query that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    /// Text that is not a time. Holds the input as given.
    Time(String),
    /// An invalid regular expression. Holds the regex parser's explanation, which can
    /// span several lines and, for a syntax error, quotes the pattern.
    SearchTerm(String),
    /// Text that is not an order name. Holds the input as given.
    Order(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryError::Time(input) => write!(f, "`{input}` is not a time"),
            QueryError::SearchTerm(reason) => write!(f, "invalid search term: {reason}"),
            QueryError::Order(input) => write!(f, "`{input}` is not an order"),
        }
    }
}

impl std::error::Error for QueryError {}

/// What [`LogQuery::from`] and [`LogQuery::until`] accept: a `DateTime<Utc>`,
/// or text such as an RFC 3339 time or `yesterday`.
pub trait IntoQueryTime {
    /// Resolve to an instant. A `DateTime<Utc>` is returned as it is.
    ///
    /// Text is resolved once, against the clock at the call:
    ///
    /// - A relative time such as `1 hour ago`, `-1 hour` or `last week`. Without a
    ///   minus sign, `last` or `ago` it points to the future: `1 hour` is an hour
    ///   ahead. Units are fixed lengths: a day is 24 hours, a month 30 days and a
    ///   year 365.
    /// - `today`, `yesterday` and `tomorrow` are the midnight that starts that day.
    ///   `now` is the current instant, and `1 day ago` is 24 hours before it.
    /// - A weekday name is the midnight that starts the most recent such day, today
    ///   included: `monday` on a Monday is this morning's midnight.
    /// - A named day used as `until` leaves that day out, apart from an entry stamped
    ///   exactly at midnight. `from("yesterday").until("today")` is the whole of
    ///   yesterday.
    /// - A time alone, such as `12:30`, is that time today.
    /// - A date alone means midnight. It depends on the machine's local time zone, as
    ///   a date and time without an offset does; neither is read as UTC. The offset is
    ///   the one in force on that date. A local time that the clocks repeat is the
    ///   earlier instant, and one that they skip is read with the offset in force the
    ///   day before. Give an offset, as in `2024-01-01T00:00:00Z`, to name a fixed
    ///   instant.
    /// - `@` followed by seconds is a Unix time.
    ///
    /// Words are accepted in any case.
    ///
    /// # Errors
    ///
    /// [`QueryError::Time`] for text that does not parse, such as empty text,
    /// `last tuesday` or `1000`.
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError>;
}

impl IntoQueryTime for DateTime<Utc> {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError> {
        Ok(self)
    }
}

impl IntoQueryTime for &str {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError> {
        query_time::resolve(self, &Local::now()).ok_or_else(|| QueryError::Time(self.to_owned()))
    }
}

impl IntoQueryTime for String {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError> {
        self.as_str().into_query_time()
    }
}

impl LogQuery {
    /// The 50 newest entries of the last 24 hours. Entries without a
    /// timestamp fall outside the window. Use [`LogQuery::all`] to read a
    /// whole store.
    ///
    /// Both ends of the window are set when the query is built, so a query that
    /// is kept and reused leaves out entries timestamped after that.
    pub fn new() -> Self {
        LogQuery {
            from: Some(Utc::now() - Duration::days(1)),
            until: Some(Utc::now()),
            limit: Some(50),
            start: Some(0),
            order: Order::Descending,
            fields: Vec::new(),
            levels: Vec::new(),
            search_term: None,
            filter: None,
        }
    }

    /// Every entry, oldest first: no time window and no limit. Required when
    /// the source is deleted once read, since anything the query leaves out is
    /// deleted unread.
    pub fn all() -> Self {
        LogQuery {
            from: None,
            until: None,
            limit: None,
            start: None,
            order: Order::Ascending,
            ..Self::new()
        }
    }

    /// Set the earliest timestamp, inclusive, replacing any earlier one. The rest of
    /// the query is kept, including the upper bound and limit of
    /// [`new`](LogQuery::new). A `from` later than `until` is accepted and matches
    /// nothing. [`IntoQueryTime::into_query_time`] lists the accepted text.
    ///
    /// # Errors
    ///
    /// [`QueryError::Time`] for text that does not parse.
    pub fn from<T: IntoQueryTime>(mut self, from: T) -> Result<Self, QueryError> {
        self.from = Some(from.into_query_time()?);
        Ok(self)
    }

    /// Set the latest timestamp, inclusive, replacing any earlier one.
    /// [`IntoQueryTime::into_query_time`] lists the accepted text.
    ///
    /// # Errors
    ///
    /// [`QueryError::Time`] for text that does not parse.
    pub fn until<T: IntoQueryTime>(mut self, until: T) -> Result<Self, QueryError> {
        self.until = Some(until.into_query_time()?);
        Ok(self)
    }

    /// At most `limit` entries; 0 selects none.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Pass over the first `start` matches; with [`limit`](method@LogQuery::limit) this
    /// pages through results. Entries written between two reads shift the pages of a
    /// descending query unless `until` is fixed. [`new`](LogQuery::new) fixes it, so
    /// build the query once and reuse it for every page.
    pub fn start(mut self, start: usize) -> Self {
        self.start = Some(start);
        self
    }

    /// Set the order of the results, which also decides the entries a limit keeps.
    pub fn order(mut self, order: Order) -> Self {
        self.order = order;
        self
    }

    /// Replace the list of levels to select. Names are exact, not a threshold, and an
    /// empty list selects every level.
    pub fn levels<S: Into<String>>(mut self, levels: Vec<S>) -> Self {
        self.levels = levels.into_iter().map(Into::into).collect();
        self
    }

    /// Replace the list of fields to keep; see [`fields`](field@LogQuery::fields) for
    /// how names match. Leave it empty when the source is deleted after the read,
    /// since only the listed part of each entry is returned.
    pub fn fields<S: Into<String>>(mut self, fields: Vec<S>) -> Self {
        self.fields = fields.into_iter().map(Into::into).collect();
        self
    }

    /// A regular expression matched against `message`.
    pub fn search_term<S: AsRef<str>>(mut self, search_term: S) -> Result<Self, QueryError> {
        let pattern = Pattern::new(search_term.as_ref())
            .map_err(|error| QueryError::SearchTerm(error.to_string()))?;
        self.search_term = Some(pattern);
        Ok(self)
    }

    /// Set the filter, replacing an earlier one. To require or allow several
    /// conditions, join them with `&` or `|` first. The filter applies together with
    /// `levels` and `search_term`. Build one with
    /// [`record_filter::field`](crate::record_filter::field).
    pub fn filter(mut self, filter: Filter) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Trim `entry` to [`fields`](field@LogQuery::fields), for a source that answers
    /// queries. Apply it after [`predicate`](Self::predicate), which can use a
    /// field that is trimmed here.
    pub fn project(&self, entry: LogInfo) -> LogInfo {
        if self.fields.is_empty() {
            return entry;
        }
        let wanted = |name: &str| self.fields.iter().any(|field| field == name);
        let keep = |name: &str, value: String| if wanted(name) { value } else { String::new() };
        LogInfo::from_parts(
            keep("level", entry.level),
            keep("message", entry.message),
            entry
                .meta
                .into_iter()
                .filter(|(key, _)| wanted(key))
                .collect::<Meta>(),
        )
    }

    /// `levels`, `search_term` and `filter` as one filter, to be matched
    /// against an [`EntryView`](crate::EntryView). The time window is left to
    /// the store, which knows where its timestamps are.
    pub fn predicate(&self) -> Filter {
        let mut parts = Vec::new();
        if !self.levels.is_empty() {
            parts.push(field("level").is_in(self.levels.iter().map(String::as_str)));
        }
        if let Some(pattern) = &self.search_term {
            parts.push(field("message").regex(pattern.clone()));
        }
        parts.extend(self.filter.clone());
        if parts.len() == 1 {
            parts.remove(0)
        } else {
            Filter::And(parts)
        }
    }
}

impl Default for LogQuery {
    fn default() -> Self {
        LogQuery::new()
    }
}

#[cfg(test)]
mod test {
    use chrono::{NaiveDate, TimeZone};

    use super::*;

    #[test]
    fn the_predicate_requires_levels_search_term_and_filter_together() {
        let query = LogQuery::all()
            .levels(vec!["error"])
            .search_term("time")
            .unwrap()
            .filter(field("user").eq("ada"));
        let entry = |level: &str, message: &str, user: &str| {
            let mut info = logform::LogInfo::new(level, message);
            info.meta.insert("user", user.into());
            query.predicate().matches(&crate::EntryView(&info))
        };
        assert!(entry("error", "timeout", "ada"));
        assert!(!entry("info", "timeout", "ada"));
        assert!(!entry("error", "refused", "ada"));
        assert!(!entry("error", "timeout", "bob"));
        assert!(LogQuery::all()
            .predicate()
            .matches(&crate::EntryView(&logform::LogInfo::new("x", "y"))));
    }

    #[test]
    fn an_order_parses_from_its_names_only() {
        for name in ["asc", "Ascending"] {
            assert!(matches!(name.parse(), Ok(Order::Ascending)), "{name}");
        }
        for name in ["desc", "DESCENDING"] {
            assert!(matches!(name.parse(), Ok(Order::Descending)), "{name}");
        }
        assert_eq!(
            "ascc".parse::<Order>().unwrap_err(),
            QueryError::Order("ascc".into())
        );
    }

    #[test]
    fn input_that_does_not_parse_is_an_error() {
        let time = QueryError::Time("last tuseday".into());
        assert_eq!(LogQuery::all().from("last tuseday").unwrap_err(), time);
        assert_eq!(LogQuery::all().until("last tuseday").unwrap_err(), time);
        assert!(matches!(
            LogQuery::all().search_term("(").unwrap_err(),
            QueryError::SearchTerm(_)
        ));
    }

    #[test]
    fn a_weekday_name_does_not_point_to_the_future() {
        for name in [
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday",
        ] {
            let from = LogQuery::all().from(name).unwrap().from.unwrap();
            assert!(from <= Utc::now(), "{name}: {from}");
        }
    }

    #[test]
    fn test_log_query_from_and_until_with_string() {
        let query = LogQuery::new()
            .from("2024-01-01T00:00:00Z")
            .unwrap()
            .until("2024-01-02T00:00:00Z")
            .unwrap();

        assert!(query.from.is_some());
        assert!(query.until.is_some());
        assert_eq!(
            query.from.unwrap(),
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            query.until.unwrap(),
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn test_log_query_from_and_until_with_datetime() {
        let from_dt = Utc.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let until_dt = Utc.with_ymd_and_hms(2023, 1, 2, 0, 0, 0).unwrap();

        let query = LogQuery::new()
            .from(from_dt)
            .unwrap()
            .until(until_dt)
            .unwrap();

        assert!(query.from.is_some());
        assert!(query.until.is_some());
        assert_eq!(query.from.unwrap(), from_dt);
        assert_eq!(query.until.unwrap(), until_dt);
    }

    // NEW TEST: Validate that `from` and `until` can handle types that are `Into<DateTime<Utc>>`
    // by explicitly calling `.into()` on them first. This invalidates the need for `from_datetime`.
    #[test]
    fn test_from_and_until_handle_into_datetime_via_explicit_into() {
        // A simple custom struct that implements `Into<DateTime<Utc>>`
        struct MyCustomTimeInput {
            year: i32,
            month: u32,
            day: u32,
            hour: u32,
            minute: u32,
            second: u32,
        }

        impl From<MyCustomTimeInput> for DateTime<Utc> {
            fn from(val: MyCustomTimeInput) -> Self {
                let naive = NaiveDate::from_ymd_opt(val.year, val.month, val.day)
                    .unwrap()
                    .and_hms_opt(val.hour, val.minute, val.second)
                    .unwrap();
                Utc.from_utc_datetime(&naive)
            }
        }

        // Create an instance of our custom type
        let custom_from = MyCustomTimeInput {
            year: 2021,
            month: 1,
            day: 15,
            hour: 8,
            minute: 30,
            second: 0,
        };

        let custom_until = MyCustomTimeInput {
            year: 2021,
            month: 1,
            day: 16,
            hour: 9,
            minute: 0,
            second: 0,
        };

        // Convert custom type to DateTime<Utc> using .into() BEFORE passing to `from`/`until`
        let from_utc: DateTime<Utc> = custom_from.into();
        let until_utc: DateTime<Utc> = custom_until.into();

        let query = LogQuery::new()
            .from(from_utc)
            .unwrap()
            .until(until_utc)
            .unwrap();

        assert!(query.from.is_some());
        assert!(query.until.is_some());
        assert_eq!(
            query.from.unwrap(),
            Utc.with_ymd_and_hms(2021, 1, 15, 8, 30, 0).unwrap()
        );
        assert_eq!(
            query.until.unwrap(),
            Utc.with_ymd_and_hms(2021, 1, 16, 9, 0, 0).unwrap()
        );

        // You could also do it inline:
        let query2 = LogQuery::new()
            .from(Into::<DateTime<Utc>>::into(MyCustomTimeInput {
                year: 2020,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            }))
            .unwrap()
            .until(Into::<DateTime<Utc>>::into(MyCustomTimeInput {
                year: 2020,
                month: 1,
                day: 2,
                hour: 0,
                minute: 0,
                second: 0,
            }))
            .unwrap();

        assert!(query2.from.is_some());
        assert!(query2.until.is_some());
        assert_eq!(
            query2.from.unwrap(),
            Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            query2.until.unwrap(),
            Utc.with_ymd_and_hms(2020, 1, 2, 0, 0, 0).unwrap()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry() -> LogInfo {
        LogInfo::new("warn", "disk low")
            .with_meta("user", json!({"age": 3}))
            .with_meta("host", "a")
    }

    #[test]
    fn project_without_fields_keeps_the_entry() {
        let kept = LogQuery::all().project(entry());
        assert_eq!(kept.level, "warn");
        assert_eq!(kept.message, "disk low");
        assert_eq!(kept.meta.len(), 2);
    }

    #[test]
    fn project_keeps_only_the_listed_names() {
        let kept = LogQuery::all()
            .fields(vec!["message", "host", "user.age"])
            .project(entry());
        assert_eq!(kept.level, "");
        assert_eq!(kept.message, "disk low");
        assert_eq!(kept.meta.keys().collect::<Vec<_>>(), ["host"]);
    }
}
