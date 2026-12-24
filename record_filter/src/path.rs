use std::{fmt, str::FromStr};

/// The keys leading to a value, written `user.age`.
///
/// `\.` is a literal dot inside a key and `\\` a literal backslash. A path
/// cannot start with `$`, which marks an operator in the JSON form, and `[`,
/// `]` and `*` are rejected: arrays are traversed without index syntax.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath(Vec<String>);

impl FieldPath {
    /// The keys, outermost first. There is always at least one.
    pub fn segments(&self) -> &[String] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathError {
    EmptySegment,
    LeadingDollar,
    Reserved(char),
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
                '[' | ']' | '*' => return Err(PathError::Reserved(c)),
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
