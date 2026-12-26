use crate::LogInfo;
use std::collections::HashSet;

use super::Format;

/// The metadata-gathering transform, created by [`metadata`](crate::metadata()).
pub struct MetadataFormat {
    key: String,
    fill_except: HashSet<String>,
    fill_with: HashSet<String>,
}

impl Default for MetadataFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataFormat {
    /// Same as [`metadata`](crate::metadata()).
    pub fn new() -> Self {
        MetadataFormat {
            key: "metadata".to_string(),
            fill_except: HashSet::new(),
            fill_with: HashSet::new(),
        }
    }

    /// Renames the target key from `metadata`.
    pub fn with_key(mut self, key: &str) -> Self {
        self.key = key.to_string();
        self
    }

    /// Leaves these entries at the top level. It wins over
    /// [`with_fill_with`](Self::with_fill_with) for a key named in both, and each call
    /// replaces the list.
    pub fn with_fill_except(mut self, keys: Vec<&str>) -> Self {
        self.fill_except = keys.into_iter().map(String::from).collect();
        self
    }

    /// Moves only these entries. An empty list means all, and each call replaces the
    /// list.
    pub fn with_fill_with(mut self, keys: Vec<&str>) -> Self {
        self.fill_with = keys.into_iter().map(String::from).collect();
        self
    }
}

impl Format<LogInfo> for MetadataFormat {
    type Out = LogInfo;

    fn transform(&self, mut info: LogInfo) -> Option<LogInfo> {
        // Walking the entries in order, not the filter sets, makes the result
        // deterministic. `serde_json::Map` then keeps the keys sorted unless
        // another crate turns on `preserve_order`.
        let mut metadata = serde_json::Map::new();
        let mut kept = crate::Meta::new();
        for (key, value) in std::mem::take(&mut info.meta) {
            // The object is stored under `self.key`, so an entry left there
            // would be overwritten.
            let moves = key.as_ref() == self.key
                || (!self.fill_except.contains(key.as_ref())
                    && (self.fill_with.is_empty() || self.fill_with.contains(key.as_ref())));
            if moves {
                metadata.insert(key.into_owned(), value);
            } else {
                kept.insert(key, value);
            }
        }
        info.meta = kept;
        info.meta
            .insert(self.key.clone(), serde_json::Value::Object(metadata));
        Some(info)
    }
}

/// Moves metadata entries into one JSON object stored under a single key,
/// `metadata` by default. The entry's level and message stay where they are.
///
/// The methods of [`MetadataFormat`] rename the key and select the entries. Listed
/// keys that are absent are ignored. The object is added even when it is empty.
///
/// An entry already under the target key moves into the object under its own
/// name, even if it is excluded or not listed, because the object takes its
/// place. Applying the format twice with one key therefore nests the first
/// object inside the second.
///
/// A `timestamp` added by an earlier step is moved too, and
/// [`logstash`](crate::logstash()) then does not find it. Run
/// [`timestamp`](crate::timestamp()) after this format, or exclude `timestamp`.
pub fn metadata() -> MetadataFormat {
    MetadataFormat::new()
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_metadata_with_fill_with_and_fill_except() {
        let metadata_format = MetadataFormat::new()
            .with_key("metadata")
            .with_fill_with(vec!["key1", "key2", "key3"])
            .with_fill_except(vec!["key2"]);
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("key1".to_string(), "value1".into());
        info.meta.insert("key2".to_string(), "value2".into());
        info.meta.insert("key3".to_string(), "value3".into());

        let result = metadata_format.transform(info).unwrap();
        let metadata = result.meta.get("metadata").unwrap();

        // Only key1 and key3 should be present, key2 excluded
        assert_eq!(
            metadata.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
        assert_eq!(
            metadata.get("key3"),
            Some(&Value::String("value3".to_string()))
        );
        assert!(metadata.get("key2").is_none());
    }

    #[test]
    fn test_metadata_with_empty_meta() {
        let metadata_format = MetadataFormat::new().with_key("metadata");
        let info = LogInfo::new("info", "Test message");
        let result = metadata_format.transform(info).unwrap();
        let metadata = result.meta.get("metadata").unwrap();
        assert!(metadata.as_object().unwrap().is_empty());
    }

    #[test]
    fn test_metadata_with_fill_with_nonexistent_keys() {
        let metadata_format = MetadataFormat::new()
            .with_key("metadata")
            .with_fill_with(vec!["not_present", "also_missing"]);
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("key1".to_string(), "value1".into());
        let result = metadata_format.transform(info).unwrap();
        let metadata = result.meta.get("metadata").unwrap();
        // Should be empty since none of the fill_with keys exist
        assert!(metadata.as_object().unwrap().is_empty());
        // Original meta should remain unchanged
        assert_eq!(
            result.meta.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
    }

    #[test]
    fn test_metadata_format_default_constructor() {
        let metadata_format = MetadataFormat::new();
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("key1".to_string(), "value1".into());
        let result = metadata_format.transform(info).unwrap();
        // By default, all keys should be moved into the default key
        let key = &metadata_format.key;
        let metadata = result.meta.get(key).unwrap();
        assert_eq!(
            metadata.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
        // Should be removed from original meta
        assert!(!result.meta.contains_key("key1"));
    }
    use super::*;
    use serde_json::Value;

    #[test]
    fn test_metadata_with_fill_with() {
        let metadata_format = MetadataFormat::new()
            .with_key("metadata")
            .with_fill_with(vec!["key1"]);
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("key1".to_string(), "value1".into());
        info.meta.insert("key2".to_string(), "value2".into());

        let result = metadata_format.transform(info).unwrap();
        let metadata = result.meta.get("metadata").unwrap();

        assert_eq!(
            metadata.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
        assert!(metadata.get("key2").is_none());
        assert!(!result.meta.contains_key("key1"));
        assert_eq!(
            result.meta.get("key2"),
            Some(&Value::String("value2".to_string()))
        );
    }

    #[test]
    fn test_metadata_with_fill_except() {
        let metadata_format = MetadataFormat::new()
            .with_key("metadata")
            .with_fill_except(vec!["key1", "key3"]);
        let mut info = LogInfo::new("info", "Test message");
        info.meta.insert("key1".to_string(), "value1".into());
        info.meta.insert("key2".to_string(), "value2".into());
        info.meta.insert("key3".to_string(), "value3".into());

        let result = metadata_format.transform(info).unwrap();
        let metadata = result.meta.get("metadata").unwrap();

        assert_eq!(
            metadata.get("key2"),
            Some(&Value::String("value2".to_string()))
        );
        assert!(metadata.get("key1").is_none());
        assert!(metadata.get("key3").is_none());
        assert_eq!(
            result.meta.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
        assert_eq!(
            result.meta.get("key3"),
            Some(&Value::String("value3".to_string()))
        );
    }

    #[test]
    fn an_entry_already_under_the_target_key_is_not_lost() {
        for (key, format) in [
            ("metadata", metadata().with_fill_with(vec!["a"])),
            ("metadata", metadata().with_fill_except(vec!["metadata"])),
            ("metadata", metadata()),
            ("ctx", metadata().with_key("ctx").with_fill_with(vec!["a"])),
        ] {
            let info = LogInfo::new("info", "m")
                .with_meta("a", 1)
                .with_meta(key, "keep");
            let out = format.transform(info).unwrap();
            assert_eq!(out.meta[key], serde_json::json!({"a": 1, key: "keep"}));
            assert_eq!(out.meta.len(), 1);
        }
    }
}
