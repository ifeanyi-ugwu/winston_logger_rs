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
const WORK_PER_BYTE: usize = 24;
const NONE: usize = usize::MAX;

/// Runs `f` on a thread and fails the calling test, by name, if it has not
/// finished after `seconds`. A parser that regressed to rescanning from every
/// brace would otherwise hang the whole suite with no failure to read.
#[cfg(test)]
pub(crate) fn within<T: Send + 'static>(
    seconds: u64,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(f());
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(seconds))
        .unwrap_or_else(|_| panic!("{what}: not finished after {seconds}s"))
}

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
    let mut work = rest.len();
    let mut candidates: Vec<usize> = if opens.len() <= 2 * CANDIDATES_PER_SIDE {
        opens
    } else {
        let tail = opens.len() - CANDIDATES_PER_SIDE;
        opens[..CANDIDATES_PER_SIDE]
            .iter()
            .chain(&opens[tail..])
            .copied()
            .collect()
    };
    // The brace that closes at the last `}` is the likeliest block however
    // many braces precede it, so it is tried even past the caps.
    if let Some(outer) = brace_closed_by_last(rest) {
        if let Err(at) = candidates.binary_search(&outer) {
            candidates.insert(at, outer);
        }
    }
    for start in candidates {
        let (meta, spent) = attempt(&rest[start..]);
        work += spent;
        if let Some(meta) = meta {
            return (Some((rest[..start].trim(), meta)), work);
        }
    }
    (None, work)
}

/// Offset of the `{` that pairs with the last `}` when braces are counted
/// without regard to quotes.
fn brace_closed_by_last(rest: &str) -> Option<usize> {
    let last = rest.rfind('}')?;
    let mut open = Vec::new();
    for (i, b) in rest.bytes().enumerate().take(last + 1) {
        match b {
            b'{' => open.push(i),
            b'}' if i == last => return open.pop(),
            b'}' => {
                open.pop();
            }
            _ => {}
        }
    }
    None
}

fn work_limit(len: usize) -> usize {
    WORK_PER_BYTE * len + 1024
}

/// Tries to read `block` (text from a `{` to the end of the line) as the
/// metadata block.
fn attempt(block: &str) -> (Option<Meta>, usize) {
    attempt_with_limit(block, work_limit(block.len()))
}

/// [`attempt`] that gives up once it has spent `limit` work.
fn attempt_with_limit(block: &str, limit: usize) -> (Option<Meta>, usize) {
    let trimmed = block.trim_end_matches(|c: char| c.is_whitespace() || ".;,".contains(c));
    if let Some(pairs) = json_pairs(trimmed) {
        return (Some(into_meta(pairs)), trimmed.len());
    }
    let mut parser = Parser::new(block, limit);
    let (entries, end, closed) = parser.object(0, 0);
    let accepted = !parser.abandoned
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
    abandoned: bool,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, limit: usize) -> Self {
        let mut parser = Parser {
            text,
            s: text.as_bytes(),
            matches: vec![NONE; text.len()],
            no_close: [NONE; 2],
            work: 0,
            limit,
            abandoned: false,
        };
        parser.match_brackets();
        parser
    }

    fn tick(&mut self, n: usize) {
        self.work += n;
        if self.work > self.limit {
            self.abandoned = true;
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
            let ws = self.ws_len(i);
            if ws > 0 {
                i += ws;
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

    /// Byte length of the whitespace character at `i`, or 0.
    fn ws_len(&self, i: usize) -> usize {
        let b = self.s[i];
        if b < 0x80 {
            return usize::from(b.is_ascii_whitespace());
        }
        if !self.text.is_char_boundary(i) {
            return 0;
        }
        self.text[i..]
            .chars()
            .next()
            .filter(|c| c.is_whitespace())
            .map_or(0, char::len_utf8)
    }

    fn skip_ws(&self, mut i: usize) -> usize {
        while i < self.s.len() {
            let len = self.ws_len(i);
            if len == 0 {
                break;
            }
            i += len;
        }
        i
    }

    /// End of bare text starting at `i`: the next `,` or `close`. A matched
    /// `{...}` inside the text is skipped whole, so `/users/{id}` and
    /// `${HOME}` stay in the value. Without a closed outer block there is no
    /// way to tell which braces are the text's own, so none are skipped.
    ///
    /// A matched `[...]` is skipped in an array item only, so `a[1]` is one
    /// item. Under a key it is not, so that `x[, y: z]` keeps the key `y`.
    fn bare_end(&mut self, i: usize, close: u8) -> usize {
        let mut j = i;
        while j < self.s.len() && self.s[j] != b',' && self.s[j] != close {
            let skips = match self.s[j] {
                b'{' => self.matches[0] != NONE,
                b'[' => close == b']',
                _ => false,
            };
            if skips && self.matches[j] != NONE {
                j = self.matches[j];
            }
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
            if self.abandoned {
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
            if self.abandoned {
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
            if key.contains('{') {
                // A brace before the colon means this `{` opened text, not a
                // block (`unexpected token '{' {line: 3}`).
                self.abandoned = true;
                return None;
            }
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
                let readable = !entries.is_empty() || is_blank(&self.text[start + 1..end - 1]);
                if ends_here(self, k) && readable {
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
    use serde_json::json;

    /// The work spent is within the fixed multiple of the input length that
    /// the candidate and per-candidate caps allow, and well under what
    /// rescanning from every brace would need.
    fn assert_bounded(unit: &str, copies: usize) {
        let line = format!("m {}", unit.repeat(copies));
        let input = line.clone();
        let work = within(30, "adversarial line", move || split_counted(&input).1);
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

    fn nested_objects(count: usize) -> String {
        (0..count)
            .map(|i| format!("a{i}: {{x: 1}}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn expected_nested(count: usize) -> Vec<(String, Value)> {
        let mut pairs = vec![("q".to_string(), json!("}"))];
        pairs.extend((0..count).map(|i| (format!("a{i}"), json!({"x": 1}))));
        pairs
    }

    fn read(line: &str) -> (String, Vec<(String, Value)>) {
        let (found, _) = split_counted(line);
        let (message, meta) = found.unwrap_or_else(|| panic!("no block in {line:?}"));
        (
            message.to_string(),
            meta.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// The block opens with a quoted `}` so that counting braces alone cannot
    /// find its end, which leaves the candidate caps as the only way in.
    fn crowded_line(braces_before: usize, nested: usize) -> (String, String) {
        let message = format!("m {}", "{x} ".repeat(braces_before))
            .trim()
            .to_string();
        let line = format!("{message} {{q: \"}}\", {}}}", nested_objects(nested));
        (message, line)
    }

    #[test]
    fn a_block_at_the_sixteenth_brace_from_the_left_is_found() {
        let (message, line) = crowded_line(15, 20);
        assert_eq!(read(&line), (message, expected_nested(20)));
    }

    #[test]
    fn a_block_at_the_sixteenth_brace_from_the_right_is_found() {
        let (message, line) = crowded_line(40, 15);
        assert_eq!(read(&line), (message, expected_nested(15)));
    }

    #[test]
    fn the_brace_closed_by_the_last_brace_is_tried_past_the_caps() {
        let message = format!("m {}", "{x} ".repeat(40)).trim().to_string();
        let line = format!("{message} {{{}}}", nested_objects(40));
        let expected: Vec<(String, Value)> = (0..40)
            .map(|i| (format!("a{i}"), json!({"x": 1})))
            .collect();
        assert_eq!(read(&line), (message, expected));
    }

    #[test]
    fn a_block_beyond_both_caps_with_no_matching_last_brace_is_a_known_limit() {
        // 17 braces before the block and 17 inside it, and a quoted `}` hides
        // the block's end from brace counting: the last nested object is read
        // as the block instead.
        let (message, line) = crowded_line(17, 17);
        let (found, _) = split_counted(&line);
        let (got_message, meta) = found.unwrap();
        assert_ne!(got_message, message);
        assert_eq!(meta.len(), 1);
        assert_eq!(meta["x"], json!(1));
    }

    #[test]
    fn nesting_is_read_to_the_depth_cap_and_as_text_below_it() {
        // The documented cap, written out so that changing the constant fails.
        const CAP: usize = 16;
        let levels = 20;
        let mut text = String::from("[I] m ");
        for i in 0..levels {
            text.push_str(&format!("{{k{i}: "));
        }
        text.push('1');
        text.push_str(&"}".repeat(levels));
        let rest = text.strip_prefix("[I] ").unwrap();
        // Objects exist down to depth MAX_DEPTH; the value under the last
        // key is the remaining text.
        let inner: String = {
            let mut t = String::new();
            for i in CAP + 1..levels {
                t.push_str(&format!("{{k{i}: "));
            }
            t.push('1');
            t.push_str(&"}".repeat(levels - CAP - 1));
            t
        };
        let mut expected = json!(inner);
        for i in (1..=CAP).rev() {
            expected = json!({ format!("k{i}"): expected });
        }
        let (found, _) = split_counted(rest);
        let (message, meta) = found.unwrap();
        assert_eq!(message, "m");
        assert_eq!(meta.len(), 1);
        assert_eq!(meta["k0"], expected);
    }

    #[test]
    fn items_after_an_array_past_the_depth_cap_are_kept() {
        let line = format!(
            "m {{x: {}a, b{}, 3], y: 4}}",
            "[".repeat(20),
            "]".repeat(19)
        );
        let (_, pairs) = read(&line);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1], ("y".to_string(), json!(4)));
        let items = pairs[0].1.as_array().expect("x is an array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1], json!(3));
        let innermost = (1..MAX_DEPTH).fold(&items[0], |v, _| &v[0]);
        assert_eq!(innermost, &json!("[[[[a, b]]]]"));
    }

    #[test]
    fn an_attempt_stops_when_its_work_limit_is_spent() {
        let block = "{a: 1, b: [1, 2], c: {d: 'x'}}";
        let (meta, work) = attempt_with_limit(block, usize::MAX);
        assert!(meta.is_some());
        assert!(work > 10);
        assert!(attempt_with_limit(block, 10).0.is_none());
    }

    #[test]
    fn the_work_limit_clears_the_heaviest_shapes_found() {
        // Rereading values as bare text at every level down to the depth cap
        // costs about 17 per byte; the limit sits above that. Dozens of open
        // brackets that each hold a pair (`a: [1, a: [1, ...`) are not bounded
        // by the cap and can still exceed it.
        for (prefix, middle, suffix) in [
            ("{a: [", "1", "] j}"),
            ("{a: {b: ", "x", "} y, z: 1}"),
            ("{a: [{a: [", "1", "], b} j], c}"),
        ] {
            let block = format!("{}{}{}", prefix.repeat(40), middle, suffix.repeat(40));
            let unlimited = attempt_with_limit(&block, usize::MAX);
            let limited = attempt(&block);
            assert_eq!(limited.0.is_some(), unlimited.0.is_some(), "{prefix}");
            assert!(unlimited.1 < work_limit(block.len()), "{prefix}");
        }

        // Arrays nested past the depth cap reread the rest of the block at
        // each level above it.
        let block = format!(
            "{{x: [{}1, 2{}], y: 2}}",
            "[".repeat(400),
            "] j".repeat(400)
        );
        let unlimited = attempt_with_limit(&block, usize::MAX);
        let limited = attempt(&block);
        assert_eq!(limited.0.is_some(), unlimited.0.is_some());
        assert!(unlimited.1 < work_limit(block.len()), "{}", unlimited.1);
    }

    #[test]
    fn the_candidate_cap_keeps_a_brace_run_from_costing_a_rescan_per_brace() {
        // Without the cap this input takes minutes.
        let line = format!("m {}", "{".repeat(30_000));
        let input = line.clone();
        let work = within(20, "candidate cap regression", move || {
            split_counted(&input).1
        });
        assert!(work <= work_bound(line.len()), "{work}");
    }
}
