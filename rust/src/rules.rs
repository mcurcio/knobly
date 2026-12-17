//! The value rules of the grammar (NumberText, IntegerText, BooleanText) and the canonical text of a value (spec
//! 2.9): the one home of each rule in this binding. A port of the C++ binding's shared/rules.hpp.

use crate::api::MAX_SAFE_INTEGER;

/// Digits: `0`, or a non-zero digit then digits; the index after them, or None when none start at `at`.
fn digits(s: &[u8], at: usize) -> Option<usize> {
    if at >= s.len() || !s[at].is_ascii_digit() {
        return None;
    }
    if s[at] == b'0' {
        return Some(at + 1);
    }
    let mut at = at;
    while at < s.len() && s[at].is_ascii_digit() {
        at += 1;
    }
    Some(at)
}

/// The integer a word spells (IntegerText), or None when it is not one or lies outside plus or minus 2^53-1.
pub(crate) fn integer_of(word: &str) -> Option<i64> {
    let s = word.as_bytes();
    let from = usize::from(s.first() == Some(&b'-'));
    if digits(s, from)? != s.len() {
        return None;
    }
    let value: i64 = word[from..].parse().ok()?;
    if value > MAX_SAFE_INTEGER {
        return None;
    }
    Some(if from == 1 { -value } else { value })
}

/// The number a word spells (NumberText, a JSON number), rounded to the nearest double; None when it is not one or
/// lies beyond the double range. Never negative zero.
pub(crate) fn number_of(word: &str) -> Option<f64> {
    let s = word.as_bytes();
    let mut at = digits(s, usize::from(s.first() == Some(&b'-')))?;
    let run = |at: &mut usize| {
        let from = *at;
        while *at < s.len() && s[*at].is_ascii_digit() {
            *at += 1;
        }
        *at > from
    };
    if at < s.len() && s[at] == b'.' {
        at += 1;
        if !run(&mut at) {
            return None;
        }
    }
    if at < s.len() && (s[at] == b'e' || s[at] == b'E') {
        at += 1;
        if at < s.len() && (s[at] == b'+' || s[at] == b'-') {
            at += 1;
        }
        if !run(&mut at) {
            return None;
        }
    }
    if at != s.len() {
        return None;
    }
    let value: f64 = word.parse().ok()?;
    if value.is_infinite() {
        return None;
    }
    Some(if value == 0.0 { 0.0 } else { value })
}

/// BooleanText: the word true or false.
pub(crate) fn boolean_of(word: &str) -> Option<bool> {
    match word {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// The text between a STRING token's quotes: a single-quoted string raw, a double-quoted one with its escapes
/// decoded.
pub(crate) fn decode_string(token: &str) -> String {
    if token.len() < 2 {
        return String::new();
    }
    let inner = &token[1..token.len() - 1];
    if token.starts_with('\'') {
        return inner.to_string();
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' || chars.peek().is_none() {
            out.push(c);
            continue;
        }
        match chars.next().unwrap() {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            other => out.push(other),
        }
    }
    out
}

/// A decoded string's canonical text: double-quoted, with \, ", newline, tab and carriage return escaped.
pub(crate) fn canonical_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A slice's canonical text: name[start~end], either side empty when absent.
pub(crate) fn canonical_slice(name: &str, start: Option<i64>, end: Option<i64>) -> String {
    let mut out = format!("{name}[");
    if let Some(s) = start {
        out += &s.to_string();
    }
    out.push('~');
    if let Some(e) = end {
        out += &e.to_string();
    }
    out.push(']');
    out
}

/// An index's canonical text: name[i].
pub(crate) fn canonical_index(name: &str, index: i64) -> String {
    format!("{name}[{index}]")
}

/// A text as JSON writes a string, for messages that quote what a program passed.
pub(crate) fn quoted_for_message(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// A text as JSON.stringify writes a string (the address text is the same bytes in every binding, spec 7.4).
pub(crate) fn json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
