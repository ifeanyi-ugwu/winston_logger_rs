use serde_json::{Map, Value};
use smallvec::SmallVec;
use std::borrow::Cow;

/// Metadata key. `&'static str` keys — every macro-generated key, every
/// log-backend literal, every tracing field name — stay borrowed and cost no
/// allocation; dynamically built keys become owned.
pub type MetaKey = Cow<'static, str>;

/// Ordered, insertion-keyed log metadata.
///
/// Backed by an inline `SmallVec`, so up to four entries with static keys are
/// stored with no heap allocation beyond what their values need. A fifth entry
/// moves the storage to the heap, where a `HashMap` always keeps it.
///
/// Keys are [`Cow<'static, str>`](MetaKey): static keys stay borrowed.
/// Iteration is insertion-ordered, which makes formatter output deterministic.
/// `insert` overwrites on duplicate key, as a `HashMap` does. Unlike a
/// `HashMap`, two `Meta` values are equal only if their entries are in the same
/// order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta(SmallVec<[(MetaKey, Value); 4]>);

impl Meta {
    /// Empty metadata. The storage does not allocate until a fifth entry.
    pub fn new() -> Self {
        Self(SmallVec::new())
    }

    /// Empty metadata with room for `capacity` entries. It allocates only when
    /// `capacity` exceeds the four stored inline, so use it when more are expected.
    pub fn with_capacity(capacity: usize) -> Self {
        Self(SmallVec::with_capacity(capacity))
    }

    /// The number of entries, which is also the number of distinct keys.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are no entries.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value under `key`, matched whole and case-sensitively: `"user.id"` is
    /// not a path into a nested object. The lookup is a linear scan.
    ///
    /// A stored null is `Some(Value::Null)`; `None` means the key is absent.
    /// Indexing with `meta[key]` panics on an absent key.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, v)| v)
    }

    /// Mutable access to the value under `key`, for editing it in place without
    /// moving the entry. Returns `None` for an absent key and does not insert one.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.0
            .iter_mut()
            .find(|(k, _)| k.as_ref() == key)
            .map(|(_, v)| v)
    }

    /// Whether `key` is present, including with a null value.
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.iter().any(|(k, _)| k.as_ref() == key)
    }

    /// Insert `value` under `key`, overwriting and returning any prior value.
    pub fn insert(&mut self, key: impl Into<MetaKey>, value: Value) -> Option<Value> {
        let key = key.into();
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(std::mem::replace(&mut slot.1, value))
        } else {
            self.0.push((key, value));
            None
        }
    }

    /// Removes `key` and returns its value, or `None` if it is absent. Later entries
    /// shift up to keep their order, so the cost is linear.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.0
            .iter()
            .position(|(k, _)| k.as_ref() == key)
            .map(|pos| self.0.remove(pos).1)
    }

    /// Keeps the entries for which `keep` returns `true` and drops the rest. The
    /// kept entries stay in order.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &Value) -> bool) {
        self.0.retain(|(k, v)| keep(k.as_ref(), v));
    }

    /// The entries in insertion order; `for (key, value) in &meta` does the same.
    /// This includes entries named `level` and `message`, so output code should use
    /// [`LogInfo::extra_meta`](crate::LogInfo::extra_meta).
    pub fn iter(&self) -> MetaIter<'_> {
        self.0.iter().map(ref_entry)
    }

    /// The keys, in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_ref())
    }

    /// The values, in the same order as [`keys`](Meta::keys).
    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().map(|(_, v)| v)
    }

    /// Clone the entries into a fresh JSON object. Used by `LogInfo`'s value
    /// conversions, which need a `serde_json::Map` regardless of the `serde`
    /// feature.
    pub fn to_json_object(&self) -> Map<String, Value> {
        self.0
            .iter()
            .map(|(k, v)| (k.as_ref().to_owned(), v.clone()))
            .collect()
    }
}

fn ref_entry((k, v): &(MetaKey, Value)) -> (&str, &Value) {
    (k.as_ref(), v)
}

pub type MetaIter<'a> = std::iter::Map<
    std::slice::Iter<'a, (MetaKey, Value)>,
    fn(&'a (MetaKey, Value)) -> (&'a str, &'a Value),
>;

impl<'a> IntoIterator for &'a Meta {
    type Item = (&'a str, &'a Value);
    type IntoIter = MetaIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IntoIterator for Meta {
    type Item = (MetaKey, Value);
    type IntoIter = smallvec::IntoIter<[(MetaKey, Value); 4]>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<K: Into<MetaKey>> FromIterator<(K, Value)> for Meta {
    fn from_iter<I: IntoIterator<Item = (K, Value)>>(iter: I) -> Self {
        let mut meta = Meta::new();
        for (key, value) in iter {
            meta.insert(key, value);
        }
        meta
    }
}

impl From<std::collections::HashMap<String, Value>> for Meta {
    fn from(map: std::collections::HashMap<String, Value>) -> Self {
        map.into_iter().collect()
    }
}

impl std::ops::Index<&str> for Meta {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        self.get(key)
            .unwrap_or_else(|| panic!("no metadata entry for key `{key}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn collecting_duplicate_keys_keeps_the_last_value_once() {
        let meta: Meta = [("a", json!(1)), ("b", json!(2)), ("a", json!(3))]
            .into_iter()
            .collect();
        assert_eq!(meta.len(), 2);
        assert_eq!(meta["a"], json!(3));
    }
}

#[cfg(feature = "serde")]
mod serde_impl {
    use super::{Meta, MetaKey};
    use serde::de::{MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;
    use std::fmt;

    impl Serialize for Meta {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (k, v) in &self.0 {
                map.serialize_entry(k.as_ref(), v)?;
            }
            map.end()
        }
    }

    impl<'de> Deserialize<'de> for Meta {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct MetaVisitor;

            impl<'de> Visitor<'de> for MetaVisitor {
                type Value = Meta;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a map of log metadata")
                }

                fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Meta, A::Error> {
                    let mut meta = Meta::with_capacity(access.size_hint().unwrap_or(0));
                    while let Some((key, value)) = access.next_entry::<String, Value>()? {
                        meta.insert(MetaKey::Owned(key), value);
                    }
                    Ok(meta)
                }
            }

            deserializer.deserialize_map(MetaVisitor)
        }
    }
}
