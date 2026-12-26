use crate::{Finalizer, LogInfo};
use std::sync::Arc;

/// The closure-based terminal format, created by [`printf`](crate::printf()).
#[derive(Clone)]
pub struct Printf {
    template: Arc<dyn Fn(&LogInfo) -> String + Send + Sync>,
}

impl Printf {
    /// Same as [`printf`](crate::printf()).
    pub fn new<T>(template_fn: T) -> Self
    where
        T: Fn(&LogInfo) -> String + Send + Sync + 'static,
    {
        Printf {
            template: Arc::new(template_fn),
        }
    }
}

impl Finalizer for Printf {
    fn finalize(&self, info: &LogInfo) -> Option<String> {
        Some((self.template)(info))
    }
}

/// Renders each entry with `template_fn`, for a layout the other terminal formats
/// do not offer.
///
/// The closure sees the entry as the earlier transforms left it, so a colourized
/// level includes its escape sequences. Its result is used as is, with nothing
/// added or escaped. An empty string is still a rendered entry; to drop entries,
/// use a [`Format`](crate::Format) that returns `None`.
///
/// Indexing with `info.meta["key"]` panics when the key is absent, so use `get`
/// for optional metadata:
///
/// ```
/// use logform::{printf, Finalizer, LogInfo};
///
/// let format = printf(|info| match info.meta.get("user") {
///     Some(user) => format!("{} {} user={user}", info.level, info.message),
///     None => format!("{} {}", info.level, info.message),
/// });
///
/// let entry = LogInfo::new("info", "login");
/// assert_eq!(format.finalize(&entry).unwrap(), "info login");
/// let entry = entry.with_meta("user", 7);
/// assert_eq!(format.finalize(&entry).unwrap(), "info login user=7");
/// ```
pub fn printf<T>(template_fn: T) -> Printf
where
    T: Fn(&LogInfo) -> String + Send + Sync + 'static,
{
    Printf::new(template_fn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printf_formatter() {
        let formatter = printf(|info: &LogInfo| {
            format!(
                "{} - {}: {}",
                info.level,
                info.message,
                serde_json::Value::Object(info.meta.to_json_object())
            )
        });

        let info = LogInfo::new("info", "This is a message").with_meta("key", "value");

        let result = formatter.finalize(&info).unwrap();

        let expected = "info - This is a message: {\"key\":\"value\"}".to_string();
        assert_eq!(result, expected);
    }
}
