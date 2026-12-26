/// Chains formats from left to right: `chain!(a, b, c)` is
/// `a.chain(b).chain(c)`.
///
/// Takes at least two formats and allows a trailing comma. It expands to method
/// calls, so [`Format`](crate::Format) must be in scope. Use it for transforms
/// and end the pipeline with [`finalize`](crate::FinalizeExt::finalize);
/// [`FinalizeExt`](crate::FinalizeExt) describes what a chained terminal loses.
///
/// ```
/// use logform::{chain, json, label, timestamp, FinalizeExt, Format, LogInfo};
///
/// let format = chain!(timestamp(), label().with_label("db")).finalize(json());
///
/// let entry = format.apply(LogInfo::new("info", "connected")).unwrap();
/// assert!(entry.to_string().contains(r#""label":"db""#));
/// ```
#[macro_export]
macro_rules! chain {
    ($first:expr $(, $rest:expr)+ $(,)?) => {{
        $first $(.chain($rest))*
    }};
}
