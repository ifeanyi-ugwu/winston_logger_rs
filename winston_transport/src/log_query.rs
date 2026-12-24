use chrono::{DateTime, Duration, Utc};
use parse_datetime::parse_datetime;
use record_filter::{field, Filter, Pattern};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct LogQuery {
    pub from: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: Option<usize>,
    pub start: Option<usize>,
    pub order: Order,
    pub levels: Vec<String>,
    pub fields: Vec<String>,
    /// Matched against `message`.
    pub search_term: Option<Pattern>,
    pub filter: Option<Filter>,
}

#[derive(Debug, Clone)]
pub enum Order {
    Ascending,
    Descending,
}

impl FromStr for Order {
    type Err = String;

    fn from_str(input: &str) -> Result<Order, Self::Err> {
        match input.to_lowercase().as_str() {
            "asc" | "ascending" => Ok(Order::Ascending),
            "desc" | "descending" => Ok(Order::Descending),
            _ => Err(format!("Invalid order: {}", input)),
        }
    }
}

impl From<&str> for Order {
    fn from(s: &str) -> Self {
        Order::from_str(s).unwrap_or(Order::Descending)
    }
}

impl From<String> for Order {
    fn from(s: String) -> Self {
        Order::from_str(&s).unwrap_or(Order::Descending)
    }
}

impl From<i8> for Order {
    fn from(n: i8) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}
impl From<i16> for Order {
    fn from(n: i16) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}

impl From<i32> for Order {
    fn from(n: i32) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}

impl From<i64> for Order {
    fn from(n: i64) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}

impl From<i128> for Order {
    fn from(n: i128) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}

impl From<isize> for Order {
    fn from(n: isize) -> Self {
        if n == 1 {
            Order::Ascending
        } else {
            Order::Descending
        }
    }
}

/// A `from`, `until` or `search_term` that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    Time(String),
    SearchTerm(String),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryError::Time(input) => write!(f, "`{input}` is not a time"),
            QueryError::SearchTerm(reason) => write!(f, "invalid search term: {reason}"),
        }
    }
}

impl std::error::Error for QueryError {}

/// What [`LogQuery::from`] and [`LogQuery::until`] accept: a `DateTime<Utc>`,
/// or text such as an RFC 3339 time or `yesterday`.
pub trait IntoQueryTime {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError>;
}

impl IntoQueryTime for DateTime<Utc> {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError> {
        Ok(self)
    }
}

impl IntoQueryTime for &str {
    fn into_query_time(self) -> Result<DateTime<Utc>, QueryError> {
        parse_datetime(self)
            .map(|time| time.with_timezone(&Utc))
            .map_err(|_| QueryError::Time(self.to_owned()))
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

    pub fn from<T: IntoQueryTime>(mut self, from: T) -> Result<Self, QueryError> {
        self.from = Some(from.into_query_time()?);
        Ok(self)
    }

    pub fn until<T: IntoQueryTime>(mut self, until: T) -> Result<Self, QueryError> {
        self.until = Some(until.into_query_time()?);
        Ok(self)
    }

    /// At most `limit` entries; 0 selects none.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn start(mut self, start: usize) -> Self {
        self.start = Some(start);
        self
    }

    pub fn order<S: Into<Order>>(mut self, order: S) -> Self {
        self.order = order.into();
        self
    }

    pub fn levels<S: Into<String>>(mut self, levels: Vec<S>) -> Self {
        self.levels = levels.into_iter().map(Into::into).collect();
        self
    }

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

    pub fn filter(mut self, filter: Filter) -> Self {
        self.filter = Some(filter);
        self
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
