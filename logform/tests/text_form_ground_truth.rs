//! Lines are generated from a known level, message and metadata, rendered in
//! the documented text form and as a JSON block with a renderer that shares
//! nothing with the parser, and read back with `LogInfo::from_str`. Every
//! class asserted here is one the `from_str` docs promise.

use logform::LogInfo;
use serde_json::{json, Value};
use std::collections::BTreeMap;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const LEVELS: &[&str] = &["I", "INFO", "warn", "my-level", "E"];
const WORDS: &[&str] = &[
    "user",
    "logged",
    "in",
    "request",
    "failed",
    "retrying",
    "cache",
    "miss",
    "started",
    "don't",
    "O'Brien",
    "'tis",
    "\"quoted",
    "caf\u{e9}",
    "\u{65e5}\u{672c}",
    "done:",
    "ok,",
    "wait.",
    "a-b",
];
const CODE_GROUPS: &[&str] = &[
    "{x}",
    "{id}",
    "{}",
    "fn() { return 1; }",
    "Foo { code: 5 }",
    "{a: 1}",
    "${HOME}",
    "map{k{v}}",
];
const KEYS: &[&str] = &[
    "id", "user", "count", "path", "status", "tag", "host", "n", "k_1", "a-b",
];
const TEXTS: &[&str] = &[
    "plain",
    "x, y",
    "a: b",
    "one, two: three",
    "{",
    "}",
    "a {b",
    "p } q",
    "{name: x",
    "it's",
    "say \"hi\"",
    "back\\slash",
    "caf\u{e9} \u{1f600}",
    "[1, 2",
    "",
];
// No entry starts with a quote: a bare value that opens with an unmatched
// quote can pair with a quote in a later value, which the docs list as a limit.
const BARE: &[&str] = &[
    "abc",
    "/var/log/app.log",
    "/users/{id}",
    "${HOME}",
    "a{2}b",
    "Foo { code: 5 }",
    "{name}",
    "x{y{z}}",
    "{a}{b}",
    "12:30",
    "O'Brien",
    "x]",
    "x[",
    "v1.2.3",
];

fn dq(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn sq(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A value and its text-form rendering.
fn value(r: &mut Rng, depth: usize, braces_in_bare: bool) -> (Value, String) {
    match r.below(if depth > 0 { 8 } else { 10 }) {
        0 => {
            let n = r.below(2000) as i64 - 500;
            (json!(n), n.to_string())
        }
        1 => (json!(3.5), "3.5".into()),
        2 => {
            let b = r.chance(50);
            (json!(b), b.to_string())
        }
        3 => (Value::Null, "null".into()),
        4 | 5 => {
            let t = r.pick(TEXTS);
            (json!(t), if r.chance(50) { dq(t) } else { sq(t) })
        }
        6 => {
            let pool: Vec<&str> = BARE
                .iter()
                .copied()
                .filter(|b| braces_in_bare || !b.contains(['{', '}']))
                .collect();
            let t = r.pick(&pool);
            (json!(t), t.to_string())
        }
        7 => {
            let t = r.pick(&["abc", "/users/{id}", "x"]);
            (json!(t), if r.chance(50) { dq(t) } else { t.to_string() })
        }
        8 => {
            let n = 1 + r.below(2);
            let mut map = serde_json::Map::new();
            let mut parts = Vec::new();
            for i in 0..n {
                let (v, text) = value(r, depth + 1, braces_in_bare);
                parts.push(format!("n{i}: {text}"));
                map.insert(format!("n{i}"), v);
            }
            (Value::Object(map), format!("{{{}}}", parts.join(", ")))
        }
        _ => {
            if r.chance(50) {
                (json!([1, 2]), "[1, 2]".into())
            } else {
                (json!(["a", "b"]), "[\"a\", \"b\"]".into())
            }
        }
    }
}

fn pairs(r: &mut Rng, braces_in_bare: bool) -> Vec<(String, Value, String)> {
    let n = 1 + r.below(4);
    let mut out: Vec<(String, Value, String)> = Vec::new();
    for _ in 0..n {
        let mut key = r.pick(KEYS).to_string();
        while out.iter().any(|(k, _, _)| *k == key) {
            key.push('x');
        }
        let (v, text) = value(r, 0, braces_in_bare);
        out.push((key, v, text));
    }
    out
}

fn spacing(r: &mut Rng) -> (&'static str, &'static str) {
    match r.below(3) {
        0 => (", ", ": "),
        1 => (",", ":"),
        _ => (" , ", " : "),
    }
}

fn text_block(r: &mut Rng, pairs: &[(String, Value, String)]) -> String {
    let (comma, colon) = spacing(r);
    let body: Vec<String> = pairs
        .iter()
        .map(|(k, _, t)| format!("{k}{colon}{t}"))
        .collect();
    let pad = if r.chance(20) { " " } else { "" };
    format!("{{{pad}{}{pad}}}", body.join(comma))
}

fn json_block(pairs: &[(String, Value, String)]) -> String {
    let body: Vec<String> = pairs
        .iter()
        .map(|(k, v, _)| format!("{}: {}", serde_json::to_string(k).unwrap(), v))
        .collect();
    format!("{{{}}}", body.join(", "))
}

fn prose(r: &mut Rng, code_braces: bool) -> String {
    let mut parts: Vec<String> = (0..1 + r.below(5))
        .map(|_| r.pick(WORDS).to_string())
        .collect();
    if code_braces {
        for _ in 0..1 + r.below(2) {
            let at = r.below(parts.len() + 1);
            parts.insert(at, r.pick(CODE_GROUPS).to_string());
        }
    }
    parts.join(" ")
}

#[derive(Clone, Copy)]
enum MessageKind {
    Prose,
    CodeBraces,
    Empty,
}

#[derive(Clone, Copy)]
enum Form {
    Text,
    Json,
}

fn run_class(
    name: &str,
    seed: u64,
    cases: usize,
    kind: MessageKind,
    form: Form,
    braces_in_bare: bool,
) {
    let mut r = Rng(seed);
    let mut failures = Vec::new();
    for _ in 0..cases {
        let message = match kind {
            MessageKind::Prose => prose(&mut r, false),
            MessageKind::CodeBraces => prose(&mut r, true),
            MessageKind::Empty => String::new(),
        };
        let level = r.pick(LEVELS);
        let pairs = pairs(&mut r, braces_in_bare && matches!(form, Form::Text));
        let block = match form {
            Form::Text => text_block(&mut r, &pairs),
            Form::Json => json_block(&pairs),
        };
        let tail = if r.chance(15) {
            r.pick(&[".", ";", ","])
        } else {
            ""
        };
        let sep = if message.is_empty() { "" } else { " " };
        let line = format!("[{level}] {message}{sep}{block}{tail}");
        let expected: BTreeMap<String, Value> = pairs
            .iter()
            .map(|(k, v, _)| (k.clone(), v.clone()))
            .collect();
        match line.parse::<LogInfo>() {
            Ok(log) => {
                let got: BTreeMap<String, Value> = log
                    .meta
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect();
                if log.level != level || log.message != message || got != expected {
                    failures.push(line);
                }
            }
            Err(_) => failures.push(line),
        }
    }
    eprintln!("{name}: recovered {}/{cases}", cases - failures.len());
    assert!(
        failures.is_empty(),
        "{name}: {} of {cases} lines misread, for example:\n{}",
        failures.len(),
        failures
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn prose_messages_with_text_blocks() {
    run_class("prose/text", 1, 800, MessageKind::Prose, Form::Text, false);
}

#[test]
fn prose_messages_with_json_blocks() {
    run_class("prose/json", 2, 800, MessageKind::Prose, Form::Json, false);
}

#[test]
fn messages_with_code_braces_and_text_blocks() {
    run_class(
        "code-braces/text",
        3,
        800,
        MessageKind::CodeBraces,
        Form::Text,
        false,
    );
}

#[test]
fn messages_with_code_braces_and_json_blocks() {
    run_class(
        "code-braces/json",
        4,
        800,
        MessageKind::CodeBraces,
        Form::Json,
        false,
    );
}

#[test]
fn empty_messages_with_both_forms() {
    run_class("empty/text", 5, 500, MessageKind::Empty, Form::Text, true);
    run_class("empty/json", 6, 500, MessageKind::Empty, Form::Json, true);
}

#[test]
fn bare_values_that_contain_balanced_braces() {
    run_class(
        "bare-braces/prose",
        7,
        1500,
        MessageKind::Prose,
        Form::Text,
        true,
    );
    run_class(
        "bare-braces/code",
        8,
        1500,
        MessageKind::CodeBraces,
        Form::Text,
        true,
    );
}
