/// A transform from `In` to [`Out`](Format::Out). A step that keeps the type
/// (`timestamp`, `label`) has `Out = In`; a step that renders changes it
/// (`json` takes a `LogInfo` and yields a `FormattedEntry`). `None` drops the
/// entry.
pub trait Format<In> {
    /// What [`transform`](Format::transform) yields. A transform of log entries
    /// uses [`LogInfo`](crate::LogInfo) and a terminal format uses
    /// [`FormattedEntry`](crate::FormattedEntry). In a chain it is the input type
    /// of the next step.
    type Out;

    /// Apply the format to one value. `None` drops it, and later steps of a chain
    /// do not run.
    ///
    /// A stateful format needs interior mutability. A format held by a
    /// [`FormatPipeline`](crate::FormatPipeline) must be `Send + Sync` and can be
    /// called from several threads at once.
    fn transform(&self, input: In) -> Option<Self::Out>;

    /// Run `self`, then `next` on its output. The output type of `self` must be
    /// the input type of `next`, so `timestamp().chain(json())` type-checks and
    /// `json().chain(timestamp())` does not.
    fn chain<F>(self, next: F) -> ChainedFormat<Self, F>
    where
        Self: Sized,
        F: Format<Self::Out>,
    {
        ChainedFormat { first: self, next }
    }
}

/// A conditional transform: `None` leaves the entry unchanged.
impl<I, F: Format<I, Out = I>> Format<I> for Option<F> {
    type Out = I;

    fn transform(&self, input: I) -> Option<I> {
        match self {
            Some(format) => format.transform(input),
            None => Some(input),
        }
    }
}

impl<I, F: Format<I> + ?Sized> Format<I> for std::sync::Arc<F> {
    type Out = F::Out;

    fn transform(&self, input: I) -> Option<F::Out> {
        (**self).transform(input)
    }
}

/// Two formats run in sequence, created by [`Format::chain`].
pub struct ChainedFormat<F1, F2> {
    first: F1,
    next: F2,
}

impl<In, F1, F2> Format<In> for ChainedFormat<F1, F2>
where
    F1: Format<In>,
    F2: Format<F1::Out>,
{
    type Out = F2::Out;

    fn transform(&self, input: In) -> Option<F2::Out> {
        self.first
            .transform(input)
            .and_then(|res| self.next.transform(res))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Example format implementations
    struct UpperCase;
    impl Format<String> for UpperCase {
        type Out = String;

        fn transform(&self, input: String) -> Option<String> {
            Some(input.to_uppercase())
        }
    }

    struct ReverseFormat;
    impl Format<String> for ReverseFormat {
        type Out = String;

        fn transform(&self, input: String) -> Option<String> {
            Some(input.chars().rev().collect())
        }
    }

    #[derive(Clone)]
    struct AddSuffix(String);
    impl Format<String> for AddSuffix {
        type Out = String;

        fn transform(&self, input: String) -> Option<String> {
            Some(format!("{}{}", input, self.0))
        }
    }

    #[test]
    fn test_format() {
        let upper = UpperCase;
        let reverse = ReverseFormat;
        let suffix = AddSuffix("-end".to_string());

        let format = upper.chain(reverse).chain(suffix);

        let result = format.transform("hello".to_string());

        assert_eq!(result, Some("OLLEH-end".to_string()));
    }

    struct Len;
    impl Format<String> for Len {
        type Out = usize;

        fn transform(&self, input: String) -> Option<usize> {
            Some(input.len())
        }
    }

    struct Double;
    impl Format<usize> for Double {
        type Out = usize;

        fn transform(&self, input: usize) -> Option<usize> {
            Some(input * 2)
        }
    }

    #[test]
    fn an_absent_optional_format_passes_the_input_through() {
        let on: Option<UpperCase> = Some(UpperCase);
        let off: Option<UpperCase> = None;
        assert_eq!(on.transform("a".to_string()), Some("A".to_string()));
        assert_eq!(off.transform("a".to_string()), Some("a".to_string()));
    }

    #[test]
    fn a_shared_boxed_format_is_a_format() {
        let shared: std::sync::Arc<dyn Format<String, Out = String>> =
            std::sync::Arc::new(UpperCase);
        assert_eq!(
            shared.chain(ReverseFormat).transform("ab".to_string()),
            Some("BA".to_string())
        );
    }

    #[test]
    fn chain_composes_across_a_type_change() {
        let format = UpperCase.chain(Len).chain(Double);
        assert_eq!(format.transform("abc".to_string()), Some(6));
    }

    #[test]
    fn a_dropped_value_stops_the_chain() {
        struct DropAll;
        impl Format<String> for DropAll {
            type Out = String;

            fn transform(&self, _: String) -> Option<String> {
                None
            }
        }
        assert_eq!(DropAll.chain(Len).transform("x".to_string()), None);
    }
}
