use crate::{Format, LogInfo};
use std::fmt;
use std::sync::Arc;

/// What a `Transport<FormattedEntry>` receives in `log`. Carries the finalized
/// [`LogInfo`] and, for string sinks, the rendered terminal string. A structured
/// sink reads `info` and ignores `rendered`; a string sink uses [`Display`](fmt::Display),
/// which yields `rendered` when present and otherwise the structured rendering
/// of `info`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FormattedEntry {
    /// The entry after the transforms ran. A [`Finalizer`] only borrows it, so
    /// rendering leaves it unchanged. Structured transports read this.
    pub info: LogInfo,
    /// The terminal format's string. It should not end in a newline, because file
    /// and writer transports add one. `None` when the pipeline has no terminal
    /// format or that format produced no string.
    pub rendered: Option<String>,
}

impl FormattedEntry {
    /// Pairs the parts as given and renders nothing. Use it in a terminal format
    /// that implements [`Format`] directly, or to build input for a transport test.
    /// Pass `None` for an entry with no string form.
    pub fn new(info: LogInfo, rendered: Option<String>) -> Self {
        Self { info, rendered }
    }
}

impl fmt::Display for FormattedEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.rendered {
            Some(rendered) => f.write_str(rendered),
            None => write!(f, "{}", self.info),
        }
    }
}

/// Convenience for the common terminal step: render a [`LogInfo`] to the string
/// a string sink writes. Every `Finalizer` is a
/// `Format<LogInfo, Out = FormattedEntry>` that attaches the rendered string,
/// so it chains after transforms and passes wherever a terminal format is
/// accepted. Implement `Format` directly for a terminal step that needs the
/// entry by value or drops entries.
///
/// `finalize` returns `None` when the entry has no string form. The entry is
/// still delivered, and string sinks fall back to the structured rendering of
/// [`LogInfo`]. To drop an entry, implement [`Format`] directly and return
/// `None` from `transform`. A structured transport does not run the terminal
/// step, so a filter that must apply to it belongs in a transform.
///
/// A structured sink has no finalizer and never pays to render. The built-in
/// finalizers are [`json`](crate::json), [`simple`](crate::simple),
/// [`printf`](crate::printf), [`logstash`](crate::logstash),
/// [`pretty_print`](crate::pretty_print), and [`cli`](crate::cli).
pub trait Finalizer: Send + Sync {
    /// Renders one entry. Leave off the trailing newline, because file and writer
    /// transports add one. `None` means the entry has no string form; it is still
    /// delivered. Changes to the entry itself belong in a transform.
    fn finalize(&self, info: &LogInfo) -> Option<String>;
}

impl<F: Finalizer> Format<LogInfo> for F {
    type Out = FormattedEntry;

    fn transform(&self, info: LogInfo) -> Option<FormattedEntry> {
        let rendered = self.finalize(&info);
        Some(FormattedEntry { info, rendered })
    }
}

/// A terminal format held by a [`FormatPipeline`].
type Terminal = Arc<dyn Format<LogInfo, Out = FormattedEntry> + Send + Sync>;
type Transforms = Arc<dyn Format<LogInfo, Out = LogInfo> + Send + Sync>;

/// A complete format: an optional transform chain followed by an optional
/// finalizer. Construct one with [`FinalizeExt::finalize`] (chain + finalizer),
/// [`FinalizeExt::into_pipeline`] (transform-only), or by passing a bare
/// finalizer through [`IntoFormatPipeline`].
pub struct FormatPipeline {
    transforms: Option<Transforms>,
    terminal: Option<Terminal>,
}

impl FormatPipeline {
    fn from_terminal(terminal: Terminal) -> Self {
        Self {
            transforms: None,
            terminal: Some(terminal),
        }
    }

    /// Run the transform chain (if any), then the finalizer (if any), yielding
    /// the [`FormattedEntry`] a slot delivers to its transport. Returns `None`
    /// when a transform or the terminal format drops the entry. With no
    /// finalizer, `rendered` is `None` and no string is produced — a structured
    /// sink pays nothing.
    pub fn apply(&self, info: LogInfo) -> Option<FormattedEntry> {
        self.finalize(self.transform(info)?)
    }

    /// Run only the transform stage, leaving rendering for a later
    /// [`finalize`](Self::finalize). Returns `None` when a transform drops the
    /// entry; with no transform chain, returns the entry unchanged.
    ///
    /// Pairs with [`finalize`](Self::finalize) to split a pipeline across
    /// stages — e.g. running a shared global format's transforms **once**
    /// before fanning an entry out to several transports, then finalizing per
    /// transport, so a time- or state-dependent transform (`timestamp`, a
    /// sampling filter) is evaluated a single time and every transport observes
    /// the same result.
    pub fn transform(&self, info: LogInfo) -> Option<LogInfo> {
        match &self.transforms {
            Some(transforms) => transforms.transform(info),
            None => Some(info),
        }
    }

    /// Run only the finalize stage against an already-transformed entry,
    /// producing the [`FormattedEntry`] a sink writes, or `None` if the terminal
    /// format drops the entry. Pairs with
    /// [`transform`](Self::transform); the transform chain is **not** re-run
    /// here. With no finalizer the `rendered` string is `None`.
    pub fn finalize(&self, info: LogInfo) -> Option<FormattedEntry> {
        match &self.terminal {
            Some(terminal) => terminal.transform(info),
            None => Some(FormattedEntry {
                info,
                rendered: None,
            }),
        }
    }
}

/// Lift a value into a [`FormatPipeline`]. Implemented for any
/// `Format<LogInfo, Out = FormattedEntry>`, so a bare finalizer (`json()`), a
/// chain ending in one (`timestamp().chain(json())`) or a user terminal format
/// is a complete format. A transform-only format terminates explicitly via
/// [`FinalizeExt::into_pipeline`]; Rust coherence forbids blanketing this over
/// both output types.
pub trait IntoFormatPipeline {
    /// A [`FormatPipeline`] is returned unchanged. Any other value becomes the
    /// terminal format of a pipeline with no transform stage, even a chain such as
    /// `timestamp().chain(json())`; see [`FinalizeExt`] for what that costs.
    fn into_format_pipeline(self) -> FormatPipeline;
}

impl IntoFormatPipeline for FormatPipeline {
    fn into_format_pipeline(self) -> FormatPipeline {
        self
    }
}

impl<F> IntoFormatPipeline for F
where
    F: Format<LogInfo, Out = FormattedEntry> + Send + Sync + 'static,
{
    fn into_format_pipeline(self) -> FormatPipeline {
        FormatPipeline::from_terminal(Arc::new(self))
    }
}

/// Terminates a transform chain. Blanket-implemented for every
/// `Format<LogInfo, Out = LogInfo>`, so any transform, built-in or user,
/// composes with any terminal format.
///
/// Prefer `finalize` to `chain` for a format that ends in a terminal such as
/// `json()`. `finalize` keeps the stages separate, so a logger runs a global
/// format's transforms once per entry (one `timestamp`, one `ms` reading) and
/// every transport sees the same enriched entry. A `chain` that ends in a
/// terminal is opaque to the logger and becomes the terminal alone, with two
/// consequences:
///
/// - As a global format it runs again for every rendering transport that has no
///   format of its own, so each stamps its own timestamp and `ms` is measured
///   from the previous transport's call.
/// - A structured transport, or one with its own format, receives none of the
///   chain's enrichment, including the timestamp.
///
/// ```
/// use logform::{json, timestamp, FinalizeExt, IntoFormatPipeline, Format, LogInfo};
///
/// let split = timestamp().finalize(json());
/// let entry = split.transform(LogInfo::new("info", "hi")).unwrap();
/// assert!(entry.meta.contains_key("timestamp"));
///
/// // The chained form has no transform stage to run on its own.
/// let fused = timestamp().chain(json()).into_format_pipeline();
/// let entry = fused.transform(LogInfo::new("info", "hi")).unwrap();
/// assert!(!entry.meta.contains_key("timestamp"));
/// ```
pub trait FinalizeExt: Format<LogInfo, Out = LogInfo> + Sized + Send + Sync + 'static {
    /// End the chain with `terminal`: `timestamp().finalize(json())`.
    fn finalize<F>(self, terminal: F) -> FormatPipeline
    where
        F: Format<LogInfo, Out = FormattedEntry> + Send + Sync + 'static,
    {
        FormatPipeline {
            transforms: Some(Arc::new(self)),
            terminal: Some(Arc::new(terminal)),
        }
    }

    /// Use the chain as a complete format with no finalizer (the rendered
    /// string is `None`; string sinks fall back to their default rendering).
    fn into_pipeline(self) -> FormatPipeline {
        FormatPipeline {
            transforms: Some(Arc::new(self)),
            terminal: None,
        }
    }
}

impl<T: Format<LogInfo, Out = LogInfo> + Send + Sync + 'static> FinalizeExt for T {}
