use crate::pipeline::report;
use std::collections::hash_map::Iter;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Debug)]
pub struct LoggerLevels {
    levels: HashMap<String, u8>,
    /// Shared by clones, so the names reported last as long as the table does.
    unknown: Arc<UnknownLevels>,
}

impl LoggerLevels {
    pub fn new<K: Into<String>>(levels: impl IntoIterator<Item = (K, u8)>) -> Self {
        LoggerLevels {
            levels: levels.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            unknown: Arc::default(),
        }
    }

    pub fn get_severity(&self, key: &str) -> Option<u8> {
        self.levels.get(key).copied()
    }

    /// The least severe level admitted when the level in force is `level`, and
    /// its name. A level the table lacks counts as unset: `info` then, or the
    /// table's least severe level. `None` for an empty table.
    pub(crate) fn threshold<'a>(&'a self, level: Option<&'a str>) -> Option<(&'a str, u8)> {
        let named = |name: &'a str| self.get_severity(name).map(|severity| (name, severity));
        level.and_then(named).or_else(|| named("info")).or_else(|| {
            self.levels
                .iter()
                // The name breaks a tie so that reports do not vary by run.
                .max_by_key(|(name, severity)| (**severity, name.as_str()))
                .map(|(name, severity)| (name.as_str(), *severity))
        })
    }

    /// The severity of a level something is logged at, reporting a name the
    /// table lacks.
    pub(crate) fn severity_of_entry(&self, level: &str) -> Option<u8> {
        let severity = self.get_severity(level);
        // An empty table is reported when it is set.
        if severity.is_none() && !self.levels.is_empty() {
            self.unknown.report(level);
        }
        severity
    }

    /*/// Returns an iterator over (level_name, severity) pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &u8)> {
        self.levels.iter()
    }*/
}

impl IntoIterator for LoggerLevels {
    type Item = (String, u8);
    type IntoIter = std::collections::hash_map::IntoIter<String, u8>;

    fn into_iter(self) -> Self::IntoIter {
        self.levels.into_iter()
    }
}

impl<'a> IntoIterator for &'a LoggerLevels {
    type Item = (&'a String, &'a u8);
    type IntoIter = Iter<'a, String, u8>;

    fn into_iter(self) -> Self::IntoIter {
        self.levels.iter()
    }
}

impl Default for LoggerLevels {
    fn default() -> Self {
        LoggerLevels::new([
            ("error", 0),
            ("warn", 1),
            ("info", 2),
            ("debug", 3),
            ("trace", 4),
        ])
    }
}

impl From<LoggerLevels> for HashMap<String, u8> {
    fn from(logger_levels: LoggerLevels) -> Self {
        logger_levels.levels
    }
}

/// Entry levels reported as missing from a table. Names come from callers and
/// can be built at run time, so both their number and their length are bounded.
#[derive(Debug, Default)]
struct UnknownLevels {
    /// Filled in order; a slot never changes once set, so reading takes no lock.
    names: [OnceLock<Box<str>>; UnknownLevels::MAX],
    overflowed: AtomicBool,
}

impl UnknownLevels {
    const MAX: usize = 16;
    const MAX_LEN: usize = 64;

    #[cold]
    fn report(&self, level: &str) {
        let mut end = level.len().min(Self::MAX_LEN);
        while !level.is_char_boundary(end) {
            end -= 1;
        }
        let name = &level[..end];
        for slot in &self.names {
            let mut added = false;
            let known = slot.get_or_init(|| {
                added = true;
                name.into()
            });
            if added {
                report(format_args!(
                    "[winston] level {name:?} is not in the level table; entries at it are dropped"
                ));
                return;
            }
            if **known == *name {
                return;
            }
        }
        if !self.overflowed.load(Ordering::Relaxed)
            && !self.overflowed.swap(true, Ordering::Relaxed)
        {
            report(format_args!(
                "[winston] more levels are not in the level table; no others are reported"
            ));
        }
    }
}
