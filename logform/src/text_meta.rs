//! Reads the trailing `{key: value, ...}` block of a `[LEVEL] message {...}`
//! line. See [`LogInfo::from_str`](crate::LogInfo) for the rule in prose.

use crate::Meta;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

/// Candidate `{` positions tried from each end of the line. A line with more
/// than twice this many braces is searched at both ends only, which keeps the
/// cost of one line at a fixed multiple of its length.
const CANDIDATES_PER_SIDE: usize = 16;
/// Nesting depth at which a `{` or `[` value is read as plain text instead.
const MAX_DEPTH: usize = 16;
/// Work one candidate may spend, per byte of the text after its `{`.
const WORK_PER_BYTE: usize = 16;
const NONE: usize = usize::MAX;

/// Upper bound on [`split_counted`] work for a line of `len` bytes.
#[cfg(test)]
pub(crate) const fn work_bound(len: usize) -> usize {
    2 * CANDIDATES_PER_SIDE * ((WORK_PER_BYTE + 3) * len + 1024)
}

pub(crate) fn split_trailing_meta(rest: &str) -> Option<(&str, Meta)> {
    split_counted(rest).0
}

/// Splits `rest` into the message and its metadata block, and reports the
/// work spent, in bytes visited.
pub(crate) fn split_counted(rest: &str) -> (Option<(&str, Meta)>, usize) {
    let opens: Vec<usize> = rest
        .bytes()
        .enumerate()
        .filter(|&(_, b)| b == b'{')
        .map(|(i, _)| i)
        .collect();
    let candidates: Vec<usize> = if opens.len() <= 2 * CANDIDATES_PER_SIDE {
        opens
    } else {
        let tail = opens.len() - CANDIDATES_PER_SIDE;
        opens[..CANDIDATES_PER_SIDE]
            .iter()
            .chain(&opens[tail..])
            .copied()
            .collect()
    };
    let mut work = 0;
    for start in candidates {
        let (meta, spent) = attempt(&rest[start..]);
        work += spent;
        if let Some(meta) = meta {
            return (Some((rest[..start].trim(), meta)), work);
        }
    }
    (None, work)
}

/// Tries to read `block` (text from a `{` to the end of the line) as the
/// metadata block.
fn attempt(block: &str) -> (Option<Meta>, usize) {
    let trimmed = block.trim_end_matches(|c: char| c.is_whitespace() || ".;,".contains(c));
    if let Some(pairs) = json_pairs(trimmed) {
        return (Some(into_meta(pairs)), trimmed.len());
    }
    let mut parser = Parser::new(block);
    let (entries, end, closed) = parser.object(0, 0);
    let accepted = !parser.exhausted
        && block[end..]
            .chars()
            .all(|c| c.is_whitespace() || ".;,}".contains(c))
        && (!entries.is_empty() || (closed && is_blank(&block[1..end - 1])));
    let meta = accepted.then(|| into_meta(entries));
    (meta, parser.work)
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

fn into_meta(pairs: Vec<(String, Value)>) -> Meta {
    let mut meta = Meta::new();
    for (key, value) in pairs {
        meta.insert(key, value);
    }
    meta
}

/// A JSON object read with its keys in source order.
struct Pairs(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Pairs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PairsVisitor;

        impl<'de> Visitor<'de> for PairsVisitor {
            type Value = Pairs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Pairs, A::Error> {
                let mut pairs = Vec::new();
                while let Some(entry) = map.next_entry::<String, Value>()? {
                    pairs.push(entry);
                }
                Ok(Pairs(pairs))
            }
        }

        deserializer.deserialize_map(PairsVisitor)
    }
}

fn json_pairs(text: &str) -> Option<Vec<(String, Value)>> {
    serde_json::from_str::<Pairs>(text).ok().map(|p| p.0)
}

/// Tolerant reader for one candidate block. Every position it reads is a
/// byte offset into `text`; the delimiters are ASCII, so offsets are always
/// character boundaries.
struct Parser<'a> {
    text: &'a str,
    s: &'a [u8],
    /// Offset of the closer of each `{` and `[`, or `NONE` when it has none.
    matches: Vec<usize>,
    /// Smallest offset from which a search for each quote character found no
    /// closing partner; a later search can only fail too.
    no_close: [usize; 2],
    work: usize,
    limit: usize,
    exhausted: bool,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        let mut parser = Parser {
            text,
            s: text.as_bytes(),
            matches: vec![NONE; text.len()],
            no_close: [NONE; 2],
            work: 0,
            limit: WORK_PER_BYTE * text.len() + 1024,
            exhausted: false,
        };
        parser.match_brackets();
        parser
    }

    fn tick(&mut self, n: usize) {
        self.work += n;
        if self.work > self.limit {
            self.exhausted = true;
        }
    }

    /// Pairs each `{` with the `}` that closes it and each `[` with its `]`,
    /// outside quoted strings. A closer first discards openers of the other
    /// kind that are still open, so a stray `[` or `{` costs only itself.
    fn match_brackets(&mut self) {
        let s = self.s;
        let mut open: Vec<usize> = Vec::new();
        let mut counts = [0usize; 2];
        let mut previous = None::<u8>;
        let mut i = 0;
        while i < s.len() {
            self.work += 1;
            let b = s[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            let at_value_start = matches!(previous, None | Some(b',' | b':' | b'{' | b'['));
            if at_value_start && matches!(b, b'"' | b'\'') {
                if let Some(end) = self.closing(i) {
                    previous = Some(b);
                    i = end + 1;
                    continue;
                }
            }
            previous = Some(b);
            match b {
                b'{' | b'[' => {
                    open.push(i);
                    counts[usize::from(b == b'[')] += 1;
                }
                b'}' | b']' => {
                    let kind = usize::from(b == b']');
                    let opener = if kind == 0 { b'{' } else { b'[' };
                    if counts[kind] > 0 {
                        while let Some(at) = open.pop() {
                            self.work += 1;
                            counts[usize::from(s[at] == b'[')] -= 1;
                            if s[at] == opener {
                                self.matches[at] = i;
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    /// Offset of the quote closing the string opened at `open`, if the line
    /// has one. A backslash escapes the next byte.
    fn closing(&mut self, open: usize) -> Option<usize> {
        let quote = self.s[open];
        let slot = usize::from(quote == b'\'');
        if open >= self.no_close[slot] {
            return None;
        }
        let mut i = open + 1;
        while i < self.s.len() {
            match self.s[i] {
                b'\\' => i += 1,
                b if b == quote => {
                    self.work += i - open;
                    return Some(i);
                }
                _ => {}
            }
            i += 1;
        }
        self.work += i - open;
        self.no_close[slot] = open;
        None
    }

    fn skip_ws(&self, mut i: usize) -> usize {
        while i < self.s.len() && self.s[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    }

    /// End of bare text starting at `i`: the next `,` or `close`.
    fn bare_end(&mut self, i: usize, close: u8) -> usize {
        let mut j = i;
        while j < self.s.len() && self.s[j] != b',' && self.s[j] != close {
            j += 1;
        }
        self.tick(j - i + 1);
        j
    }

    /// Reads `{ pairs }` starting at the `{` at `open`. Returns the pairs,
    /// the offset after the closing `}` (or the end of the text when it is
    /// missing) and whether the brace was closed.
    ///
    /// A pair without a colon is dropped, an empty value is the empty
    /// string, and a bad pair never ends the block.
    fn object(&mut self, open: usize, depth: usize) -> (Vec<(String, Value)>, usize, bool) {
        let mut entries = Vec::new();
        let mut i = open + 1;
        loop {
            if self.exhausted {
                return (entries, self.s.len(), false);
            }
            i = self.skip_ws(i);
            if i >= self.s.len() {
                return (entries, self.s.len(), false);
            }
            match self.s[i] {
                b'}' => return (entries, i + 1, true),
                b',' => {
                    i += 1;
                    continue;
                }
                _ => {}
            }
            match self.key(i) {
                Some((key, value_at)) => {
                    let (value, next) = self.value(value_at, b'}', depth);
                    entries.push((key, value));
                    i = next;
                }
                None => i = self.bare_end(i, b'}'),
            }
        }
    }

    /// Reads `[ values ]` starting at the `[` at `open`.
    fn array(&mut self, open: usize, depth: usize) -> (Vec<Value>, usize, bool) {
        let mut items = Vec::new();
        let mut i = open + 1;
        loop {
            if self.exhausted {
                return (items, self.s.len(), false);
            }
            i = self.skip_ws(i);
            if i >= self.s.len() {
                return (items, self.s.len(), false);
            }
            match self.s[i] {
                b']' => return (items, i + 1, true),
                b',' => {
                    i += 1;
                    continue;
                }
                _ => {}
            }
            let (value, next) = self.value(i, b']', depth);
            items.push(value);
            i = next.max(i + 1);
        }
    }

    /// A key and the offset after its colon, or `None` when the pair has no
    /// usable `key:` head.
    fn key(&mut self, i: usize) -> Option<(String, usize)> {
        if matches!(self.s[i], b'"' | b'\'') {
            if let Some(j) = self.closing(i) {
                let k = self.skip_ws(j + 1);
                if k < self.s.len() && self.s[k] == b':' {
                    return Some((unquote(&self.text[i..=j]), k + 1));
                }
            }
        }
        let mut j = i;
        while j < self.s.len() && !matches!(self.s[j], b':' | b',' | b'}') {
            j += 1;
        }
        self.tick(j - i + 1);
        if j < self.s.len() && self.s[j] == b':' {
            let key = self.text[i..j].trim();
            if !key.is_empty() {
                return Some((key.to_string(), j + 1));
            }
        }
        None
    }

    /// A value starting at `i` and the offset where the next pair or the
    /// closer begins. A value that is not followed by `,`, `close` or the
    /// end of the text is read again as bare text.
    fn value(&mut self, i: usize, close: u8, depth: usize) -> (Value, usize) {
        let start = self.skip_ws(i);
        let n = self.s.len();
        if start >= n || self.s[start] == b',' || self.s[start] == close {
            return (Value::String(String::new()), start);
        }
        let ends_here = |p: &Self, k: usize| k >= n || p.s[k] == b',' || p.s[k] == close;
        match self.s[start] {
            b'"' | b'\'' => {
                if let Some(j) = self.closing(start) {
                    let k = self.skip_ws(j + 1);
                    if ends_here(self, k) {
                        return (Value::String(unquote(&self.text[start..=j])), k);
                    }
                }
            }
            b'{' if depth < MAX_DEPTH && self.matches[start] != NONE => {
                let (entries, end, _) = self.object(start, depth + 1);
                let k = self.skip_ws(end);
                if ends_here(self, k) {
                    let map: Map<String, Value> = entries.into_iter().collect();
                    return (Value::Object(map), k);
                }
            }
            b'[' if depth < MAX_DEPTH && self.matches[start] != NONE => {
                let (items, end, closed) = self.array(start, depth + 1);
                let k = self.skip_ws(end);
                if closed && ends_here(self, k) {
                    return (Value::Array(items), k);
                }
            }
            _ => {}
        }
        let end = self.bare_end(start, close);
        let raw = self.text[start..end].trim();
        let value = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
        (value, end)
    }
}

/// The content of a quoted string. `quoted` includes both quotes.
fn unquote(quoted: &str) -> String {
    if quoted.starts_with('"') {
        if let Ok(text) = serde_json::from_str::<String>(quoted) {
            return text;
        }
    }
    let inner = &quoted[1..quoted.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(e @ ('\\' | '\'' | '"')) => out.push(e),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The work spent is within the fixed multiple of the input length that
    /// the candidate and per-candidate caps allow, and well under what
    /// rescanning from every brace would need.
    fn assert_bounded(unit: &str, copies: usize) {
        let line = format!("m {}", unit.repeat(copies));
        let (_, work) = split_counted(&line);
        assert!(
            work <= work_bound(line.len()),
            "{unit:?} x {copies}: {work} > {}",
            work_bound(line.len())
        );
        let measured = work as f64 / line.len() as f64;
        eprintln!("{unit:?} x {copies}: {measured:.1} work per byte");
    }

    #[test]
    fn adversarial_lines_stay_within_the_work_bound() {
        assert_bounded("{'", 500_000);
        assert_bounded("{\"a\":", 200_000);
        assert_bounded("'{\"}", 250_000);
        assert_bounded("}", 1_000_000);
        assert_bounded("{", 1_000_000);
        assert_bounded("{a: [", 200_000);
        assert_bounded("{a: {b: ", 125_000);
        assert_bounded("x{a: 1} ", 125_000);
    }

    #[test]
    fn a_lone_open_brace_after_the_block_is_not_an_empty_block() {
        let (found, _) = split_counted("m {a: 1}{");
        assert!(found.is_none());
        assert!(split_counted("m {}").0.is_some());
    }

    #[test]
    fn deep_nesting_is_read_as_text_beyond_the_depth_cap() {
        let line = format!("[I] m {{a: {}1{}}}", "{b: ".repeat(40), "}".repeat(40));
        let (found, _) = split_counted(&line);
        assert!(found.is_some());
    }
}
