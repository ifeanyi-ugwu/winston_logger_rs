//! SGR escape sequences written directly, so colour never depends on process-wide
//! state such as `colored`'s override or on whether stdout is a terminal.

use std::borrow::Cow;

/// SGR parameters for one colour or style name, or `None` if the name is not
/// known. Names are lowercase with underscores (`bright_red`, `on_blue`).
fn code(name: &str) -> Option<(Group, u8)> {
    const BASE: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    let named = |prefix: &str, base: u8| {
        BASE.iter()
            .position(|c| name.strip_prefix(prefix) == Some(c))
            .map(|i| base + i as u8)
    };
    if let Some(c) = named("", 30) {
        return Some((Group::Foreground, c));
    }
    if let Some(c) = named("bright_", 90) {
        return Some((Group::Foreground, c));
    }
    if let Some(c) = named("on_", 40) {
        return Some((Group::Background, c));
    }
    if let Some(c) = named("on_bright_", 100) {
        return Some((Group::Background, c));
    }
    let style = match name {
        "grey" | "gray" => return Some((Group::Foreground, 90)),
        "bold" => 1,
        "dim" | "dimmed" => 2,
        "italic" => 3,
        "underline" => 4,
        "blink" => 5,
        "inverse" | "reversed" => 7,
        "strikethrough" => 9,
        _ => return None,
    };
    Some((Group::Style, style))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Group {
    Style,
    Foreground,
    Background,
}

/// A parsed colour specification: the SGR parameters in the order styles,
/// foreground, background.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style(Vec<(Group, u8)>);

impl Style {
    /// Parse whitespace-separated names (`"bold red"`). Names that are not
    /// known are returned in the second element.
    pub fn parse(spec: &str) -> (Style, Vec<String>) {
        let mut style = Style::default();
        let mut unknown = Vec::new();
        for name in spec.split_whitespace() {
            match code(&name.to_ascii_lowercase()) {
                Some(c) => style.0.push(c),
                None => unknown.push(name.to_string()),
            }
        }
        (style, unknown)
    }

    pub fn paint(&self, text: &str) -> String {
        if self.0.is_empty() {
            return text.to_string();
        }
        let mut codes = self.0.clone();
        codes.sort_by_key(|&(group, _)| group);
        let params: Vec<String> = codes.iter().map(|(_, c)| c.to_string()).collect();
        let open = format!("\x1b[{}m", params.join(";"));
        // A reset inside the text would end this style early; restart it after.
        let body = text.replace("\x1b[0m", &format!("\x1b[0m{open}"));
        format!("{open}{body}\x1b[0m")
    }
}

pub fn paint(name: &str, text: &str) -> String {
    Style::parse(name).0.paint(text)
}

/// Length of the SGR sequence (`ESC [ digits/semicolons m`) at the start of
/// `s`, if there is one.
pub fn sgr_len(s: &str) -> Option<usize> {
    let tail = s.strip_prefix("\x1b[")?;
    let params = tail
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b';')
        .count();
    (tail.as_bytes().get(params) == Some(&b'm')).then_some(2 + params + 1)
}

/// Length of the SGR sequence at the start of `s` when every parameter is one
/// that `colorize` writes: reset, the styles bold, dim, italic, underline,
/// blink, inverse and strikethrough, and the 16 foreground and background
/// colours. Anything else, such as conceal or an extended colour, is `None`.
pub fn colour_sgr_len(s: &str) -> Option<usize> {
    let len = sgr_len(s)?;
    let params = &s[2..len - 1];
    let allowed = !params.is_empty()
        && params.split(';').all(|p| {
            // The decimal form `colorize` writes: `031` or `+31` is not it.
            matches!(
                p.parse::<u8>(),
                Ok(n @ (0..=5 | 7 | 9 | 30..=37 | 40..=47 | 90..=97 | 100..=107))
                    if p == n.to_string()
            )
        });
    allowed.then_some(len)
}

/// Remove SGR sequences (`ESC [ digits/semicolons m`).
pub fn strip(input: &str) -> Cow<'_, str> {
    if !input.contains('\x1b') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("\x1b[") {
        out.push_str(&rest[..start]);
        match sgr_len(&rest[start..]) {
            Some(len) => rest = &rest[start + len..],
            None => {
                out.push_str("\x1b[");
                rest = &rest[start + 2..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_orders_styles_before_colours() {
        assert_eq!(paint("red bold", "x"), "\x1b[1;31mx\x1b[0m");
        assert_eq!(paint("on_blue green", "x"), "\x1b[32;44mx\x1b[0m");
    }

    #[test]
    fn an_inner_reset_does_not_end_the_outer_style() {
        let inner = paint("blue", "b");
        assert_eq!(
            paint("red", &format!("a{inner}c")),
            "\x1b[31ma\x1b[34mb\x1b[0m\x1b[31mc\x1b[0m"
        );
    }

    #[test]
    fn colour_sgr_len_accepts_only_what_paint_writes() {
        for name in [
            "bold",
            "dim",
            "italic",
            "underline",
            "blink",
            "inverse",
            "strikethrough",
            "red",
            "bright_red",
            "on_blue",
            "on_bright_white",
            "grey",
        ] {
            let painted = paint(name, "x");
            assert_eq!(
                colour_sgr_len(&painted),
                Some(painted.find('x').unwrap()),
                "{name}"
            );
        }
        assert_eq!(colour_sgr_len("\x1b[0m"), Some(4));
        for other in [
            "\x1b[8m",
            "\x1b[38;5;1m",
            "\x1b[m",
            "\x1b[1;8m",
            "\x1b[K",
            "\x1b[031m",
            "\x1b[00m",
            "\x1b[1;01m",
        ] {
            assert_eq!(colour_sgr_len(other), None, "{other:?}");
        }
    }

    #[test]
    fn hidden_is_not_a_colour_name() {
        let (style, unknown) = Style::parse("hidden");
        assert!(style.0.is_empty());
        assert_eq!(unknown, vec!["hidden"]);
    }

    #[test]
    fn grey_and_gray_are_bright_black() {
        assert_eq!(paint("grey", "x"), paint("gray", "x"));
        assert_eq!(paint("grey", "x"), "\x1b[90mx\x1b[0m");
    }

    #[test]
    fn unknown_names_are_reported() {
        let (style, unknown) = Style::parse("bold mauve");
        assert_eq!(unknown, vec!["mauve"]);
        assert_eq!(style.paint("x"), "\x1b[1mx\x1b[0m");
    }

    #[test]
    fn strip_removes_sgr_and_keeps_other_text() {
        assert_eq!(strip("\x1b[1;31mred\x1b[0m!"), "red!");
        assert_eq!(strip("plain"), "plain");
        assert_eq!(strip("a\x1b[Kb\x1b["), "a\x1b[Kb\x1b[");
    }
}
