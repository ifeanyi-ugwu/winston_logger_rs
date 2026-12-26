use std::{fmt, str::FromStr};

/// The keys leading to a value, written `user.age`.
///
/// `\.` is a literal dot inside a key and `\\` a literal backslash. A path
/// cannot start with `$`, which marks an operator in the JSON form, and `[`,
/// `]` and `*` are rejected: arrays are traversed without index syntax.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath(Vec<String>);

impl FieldPath {
    /// A path from keys taken as they are, so a dot inside one needs no escape.
    /// The keys rejected by parsing are rejected here too.
    pub fn from_segments<S: Into<String>>(
        segments: impl IntoIterator<Item = S>,
    ) -> Result<Self, PathError> {
        let segments: Vec<String> = segments.into_iter().map(Into::into).collect();
        if segments.is_empty() || segments.iter().any(String::is_empty) {
            return Err(PathError::EmptySegment);
        }
        if segments[0].starts_with('$') {
            return Err(PathError::LeadingDollar);
        }
        match segments
            .iter()
            .flat_map(|s| s.chars())
            .find(|c| reserved(*c))
        {
            Some(c) => Err(PathError::Reserved(c)),
            None => Ok(FieldPath(segments)),
        }
    }

    /// The keys, outermost first. There is always at least one.
    pub fn segments(&self) -> &[String] {
        &self.0
    }
}

fn reserved(c: char) -> bool {
    matches!(c, '[' | ']' | '*')
}

/// Why a [`FieldPath`] was rejected, whether it was parsed from a string or
/// built by [`FieldPath::from_segments`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathError {
    /// A key is empty, as in `""`, `a..b` or `a.`, or
    /// [`FieldPath::from_segments`] was given no keys.
    EmptySegment,
    /// The path starts with `$`. Only the first key is restricted, and no escape
    /// allows it there.
    LeadingDollar,
    /// A key holds this character: `[`, `]` or `*`. It cannot be escaped.
    Reserved(char),
    /// A backslash is not followed by `.` or `\`. Only parsing returns this, since
    /// [`FieldPath::from_segments`] takes backslashes literally.
    Escape,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::EmptySegment => write!(f, "field path has an empty segment"),
            PathError::LeadingDollar => write!(f, "field path cannot start with `$`"),
            PathError::Reserved(c) => write!(f, "`{c}` is not allowed in a field path"),
            PathError::Escape => write!(f, "only `\\.` and `\\\\` are valid escapes"),
        }
    }
}

impl std::error::Error for PathError {}

impl FromStr for FieldPath {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, PathError> {
        if s.starts_with('$') {
            return Err(PathError::LeadingDollar);
        }
        let mut segments = Vec::new();
        let mut current = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some(escaped @ ('.' | '\\')) => current.push(escaped),
                    _ => return Err(PathError::Escape),
                },
                '.' => segments.push(std::mem::take(&mut current)),
                c if reserved(c) => return Err(PathError::Reserved(c)),
                _ => current.push(c),
            }
        }
        segments.push(current);
        if segments.iter().any(String::is_empty) {
            return Err(PathError::EmptySegment);
        }
        Ok(FieldPath(segments))
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            for c in segment.chars() {
                if c == '.' || c == '\\' {
                    f.write_str("\\")?;
                }
                write!(f, "{c}")?;
            }
        }
        Ok(())
    }
}
