//! A small JSON reader for the tests that read the shared fixtures (the crate has no JSON dependency). Included by
//! path from the crate's unit tests and the integration tests. A `\uD800` escape that is no surrogate pair reads as
//! U+FFFD, as `TextEncoder` writes a lone surrogate (spec 6.11).
#![allow(dead_code)]

/// A JSON value; objects keep their order.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

static NULL: Json = Json::Null;

impl Json {
    /// A member of an object; null when absent.
    pub fn get(&self, key: &str) -> &Json {
        match self {
            Json::Object(members) => members
                .iter()
                .find(|(k, _)| k == key)
                .map_or(&NULL, |(_, v)| v),
            _ => panic!("not an object: {self:?}"),
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }
    pub fn as_str(&self) -> &str {
        match self {
            Json::String(s) => s,
            _ => panic!("not a string: {self:?}"),
        }
    }
    pub fn as_array(&self) -> &[Json] {
        match self {
            Json::Array(items) => items,
            _ => panic!("not an array: {self:?}"),
        }
    }
    pub fn as_object(&self) -> &[(String, Json)] {
        match self {
            Json::Object(members) => members,
            _ => panic!("not an object: {self:?}"),
        }
    }
}

/// Reads a fixture by its path from the repository root.
pub fn read_fixture(path: &str) -> Json {
    let full = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(path);
    parse(&std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{}: {e}", full.display())))
}

/// Parses one JSON text; panics on a malformed one.
pub fn parse(text: &str) -> Json {
    let mut p = Parser {
        chars: text.chars().collect(),
        at: 0,
    };
    let value = p.value();
    p.space();
    assert_eq!(p.at, p.chars.len(), "trailing text in JSON");
    value
}

struct Parser {
    chars: Vec<char>,
    at: usize,
}

impl Parser {
    fn space(&mut self) {
        while self.at < self.chars.len() && self.chars[self.at].is_whitespace() {
            self.at += 1;
        }
    }
    fn next(&mut self) -> char {
        let c = self.chars[self.at];
        self.at += 1;
        c
    }
    fn expect(&mut self, word: &str) {
        for c in word.chars() {
            assert_eq!(self.next(), c, "bad JSON literal");
        }
    }
    fn value(&mut self) -> Json {
        self.space();
        match self.chars[self.at] {
            '{' => {
                self.at += 1;
                let mut members = Vec::new();
                self.space();
                if self.chars[self.at] == '}' {
                    self.at += 1;
                    return Json::Object(members);
                }
                loop {
                    self.space();
                    let key = self.string();
                    self.space();
                    assert_eq!(self.next(), ':');
                    members.push((key, self.value()));
                    self.space();
                    match self.next() {
                        ',' => continue,
                        '}' => return Json::Object(members),
                        c => panic!("bad JSON at {c}"),
                    }
                }
            }
            '[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.space();
                if self.chars[self.at] == ']' {
                    self.at += 1;
                    return Json::Array(items);
                }
                loop {
                    items.push(self.value());
                    self.space();
                    match self.next() {
                        ',' => continue,
                        ']' => return Json::Array(items),
                        c => panic!("bad JSON at {c}"),
                    }
                }
            }
            '"' => Json::String(self.string()),
            't' => {
                self.expect("true");
                Json::Bool(true)
            }
            'f' => {
                self.expect("false");
                Json::Bool(false)
            }
            'n' => {
                self.expect("null");
                Json::Null
            }
            _ => {
                let start = self.at;
                while self.at < self.chars.len() && "+-0123456789.eE".contains(self.chars[self.at])
                {
                    self.at += 1;
                }
                let number: String = self.chars[start..self.at].iter().collect();
                Json::Number(number.parse().expect("a JSON number"))
            }
        }
    }
    fn hex4(&mut self) -> u32 {
        let digits: String = (0..4).map(|_| self.next()).collect();
        u32::from_str_radix(&digits, 16).expect("a \\u escape")
    }
    fn string(&mut self) -> String {
        assert_eq!(self.next(), '"', "a JSON string");
        let mut out = String::new();
        loop {
            match self.next() {
                '"' => return out,
                '\\' => match self.next() {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let unit = self.hex4();
                        let pair = (0xD800..0xDC00).contains(&unit)
                            && self.chars.get(self.at) == Some(&'\\')
                            && self.chars.get(self.at + 1) == Some(&'u');
                        if pair {
                            let save = self.at;
                            self.at += 2;
                            let low = self.hex4();
                            if (0xDC00..0xE000).contains(&low) {
                                let c = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                                out.push(char::from_u32(c).unwrap());
                                continue;
                            }
                            self.at = save;
                        }
                        out.push(char::from_u32(unit).unwrap_or('\u{FFFD}'));
                    }
                    c => out.push(c),
                },
                c => out.push(c),
            }
        }
    }
}
