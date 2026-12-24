use std::borrow::Cow;

use logform::LogInfo;
use record_filter::{Record, ValueRef};

/// A log entry as a filter sees it: `level`, `message` and every meta key side
/// by side. A meta key named `level` or `message` takes precedence, as in
/// [`LogInfo::to_flat_value`].
pub struct EntryView<'a>(pub &'a LogInfo);

impl Record for EntryView<'_> {
    fn get(&self, key: &str) -> Option<ValueRef<'_>> {
        if let Some(value) = self.0.meta.get(key) {
            return Some(ValueRef::from(value));
        }
        let field = match key {
            "level" => &self.0.level,
            "message" => &self.0.message,
            _ => return None,
        };
        Some(ValueRef::Str(Cow::Borrowed(field)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use record_filter::{field, Filter};
    use serde_json::json;

    #[test]
    fn a_view_matches_what_the_flattened_entry_matches() {
        let mut entry = LogInfo::new("error", "boom");
        entry.meta.insert("user", json!({ "age": 30 }));
        entry.meta.insert("message", json!("from meta"));
        let filters: [Filter; 5] = [
            field("level").eq("error"),
            field("message").eq("from meta"),
            field("message").eq("boom"),
            field("user.age").gt(18),
            field("missing").exists(),
        ];
        for filter in filters {
            assert_eq!(
                filter.matches(&EntryView(&entry)),
                filter.matches(&entry.to_flat_value()),
                "{filter:?}"
            );
        }
    }
}
