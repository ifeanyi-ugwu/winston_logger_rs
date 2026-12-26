use crate::{Format, LogInfo};

/// A format that passes through LogInfo unchanged.
/// Useful for testing or when you want raw log objects.
#[derive(Debug, Clone, Default)]
pub struct PassthroughFormat;

impl PassthroughFormat {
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
