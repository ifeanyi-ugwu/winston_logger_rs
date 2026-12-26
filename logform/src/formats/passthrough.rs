use crate::{Format, LogInfo};

/// The transform that changes nothing, created by
/// [`passthrough`](crate::passthrough()).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PassthroughFormat;

impl PassthroughFormat {
    /// Same as [`passthrough`](crate::passthrough()).
    pub fn new() -> Self {
        Self
    }
}

impl Format<LogInfo> for PassthroughFormat {
    type Out = LogInfo;

    fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        Some(info)
    }
}

/// Returns every entry unchanged, for a place that requires a format when
/// nothing should change. For example, `passthrough().into_pipeline()` (from
/// [`FinalizeExt`](crate::FinalizeExt)) is a complete format that renders nothing.
pub fn passthrough() -> PassthroughFormat {
    PassthroughFormat
}
