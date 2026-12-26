use crate::LogInfo;
use std::sync::Mutex;
use std::time::Instant;

use super::Format;

/// Adds the time since the previous entry through this instance as `ms`, in
/// whole milliseconds with a `+` and `ms` suffix (`+250ms`). The first entry
/// reads `+0ms`. JS logform humanizes the value (`+2s`); this crate keeps one
/// unit so the value can be parsed back.
pub struct MsFormat {
    prev_time: Mutex<Option<Instant>>,
}

impl Default for MsFormat {
    fn default() -> Self {
        Self::new()
    }
}

impl MsFormat {
    pub fn new() -> Self {
        MsFormat {
            prev_time: Mutex::new(None),
        }
    }
}

impl Format<LogInfo> for MsFormat {
    type Out = LogInfo;

    fn transform(&self, mut input: LogInfo) -> Option<LogInfo> {
        let curr = Instant::now();
        let mut prev_time = self.prev_time.lock().ok()?;
        let diff = match *prev_time {
            Some(prev) => curr.duration_since(prev),
            None => std::time::Duration::from_millis(0), // first call → +0ms
        };

        // update stored time
        *prev_time = Some(curr);

        // Add the time difference in milliseconds to the `info` meta
        input
            .meta
            .insert("ms".to_string(), format!("+{}ms", diff.as_millis()).into());

        Some(input)
    }
}

/// Adds `ms`, the time since the previous entry through this instance, as a
/// string such as `+250ms`. The first entry reads `+0ms`.
///
/// The value is in whole milliseconds, truncated, and is never converted to a
/// larger unit. An existing `ms` entry is overwritten. The time is measured on a
/// monotonic clock when the entry is formatted, not from its `timestamp`.
///
/// Each call to `ms()` has its own state, so an instance shared between loggers
/// or threads measures across all of them. End the pipeline with
/// [`finalize`](crate::FinalizeExt::finalize): a global format chained into its
/// terminal runs once per rendering transport and measures from the previous
/// transport's call.
pub fn ms() -> MsFormat {
    MsFormat::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    #[test]
    fn test_ms_format() {
        let formatter = ms();
        let info = LogInfo::new("info", "Test message");

        // First transformation → expect +0ms
        formatter.transform(info.clone()).unwrap();
        let result1 = formatter.transform(info.clone()).unwrap();
        let ms1 = result1.meta.get("ms").unwrap().as_str().unwrap();
        assert_eq!(ms1, "+0ms");

        // Simulate a delay
        sleep(Duration::from_millis(300));

        // Second transformation → ~300ms
        let result2 = formatter.transform(info.clone()).unwrap();
        let ms2 = result2.meta.get("ms").unwrap().as_str().unwrap();
        let ms2_value: u64 = ms2
            .trim_start_matches('+')
            .trim_end_matches("ms")
            .parse()
            .unwrap();

        assert!(
            (250..350).contains(&ms2_value),
            "Expected ~300ms, but got {}ms",
            ms2_value
        );
    }
}
