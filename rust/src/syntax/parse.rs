//! The hand-written half of the syntax layer: the token loop, the error codes (spec 2.4), per-statement recovery
//! (spec 3.2), the tree hooks and the nesting guard. Everything grammar-shaped is in the generated parser
//! (tools/parser/gen.py rust), whose rules call the hooks implemented here. A port of the C++ binding's parse.hpp.

use crate::api::{DiagnosticCode, NodeKind, MAX_NESTING};
use crate::diagnostic::describe;
use crate::syntax::generated::{lex_longest, Generated, Hooks, Tk};

const NPOS: usize = usize::MAX;

/// One token as the lexer finds it: its kind and its byte range in the text.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RawToken {
    pub kind: Tk,
    pub start: usize,
    pub end: usize,
}

/// One node as the parser builds it: a token range, half-open.
#[derive(Clone, Debug)]
pub(crate) struct RawNode {
    pub kind: NodeKind,
    pub start: usize,
    pub end: usize,
    pub children: Vec<RawNode>,
}

/// One problem at token index `at` (the token count for the end of the text).
pub(crate) struct RawDiagnostic {
    pub code: DiagnosticCode,
    pub at: usize,
    pub message: String,
}

/// One code point at byte `at` and its length in bytes (spec 2.1, for bytes that are not UTF-8): UTF-8, plus a
/// surrogate's three-byte WTF-8 form (`ED A0 80` is U+D800, as a UTF-16 binding sees a lone surrogate). Any other
/// byte that does not start a well-formed sequence reads as one byte, as the lone surrogate U+DC00 + the byte: like
/// a lone surrogate, it starts no token but BAD_CHAR and breaks a string or a comment.
pub(crate) fn decode(text: &[u8], at: usize) -> (u32, usize) {
    let b0 = text[at];
    if b0 < 0x80 {
        return (u32::from(b0), 1);
    }
    let invalid = (0xDC00 + u32::from(b0), 1);
    let cont = |i: usize| {
        text.get(at + i)
            .copied()
            .filter(|b| b & 0xC0 == 0x80)
            .map(|b| u32::from(b & 0x3F))
    };
    let (len, init, min) = match b0 {
        0xC2..=0xDF => (2, u32::from(b0 & 0x1F), 0x80),
        0xE0..=0xEF => (3, u32::from(b0 & 0x0F), 0x800),
        0xF0..=0xF4 => (4, u32::from(b0 & 0x07), 0x1_0000),
        _ => return invalid,
    };
    let mut cp = init;
    for i in 1..len {
        match cont(i) {
            Some(bits) => cp = (cp << 6) | bits,
            None => return invalid,
        }
    }
    if cp < min || cp > 0x10_FFFF {
        return invalid;
    }
    (cp, len)
}

/// The token loop: the generated longest match at each byte; where no token starts, one BAD_CHAR of the whole code
/// point (one byte, for a byte that is not UTF-8).
pub(crate) fn lex(text: &[u8]) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let (kind, mut end) = lex_longest(text, at, decode);
        let kind = if kind < 0 {
            end = at + decode(text, at).1;
            Tk::BadChar
        } else {
            Tk::from_index(kind as usize)
        };
        tokens.push(RawToken {
            kind,
            start: at,
            end,
        });
        at = end;
    }
    tokens
}

fn is_value(kind: Tk) -> bool {
    matches!(
        kind,
        Tk::Word | Tk::AtWord | Tk::Integer | Tk::DigitWord | Tk::String | Tk::Variable
    )
}

fn is_slice_name(kind: Tk) -> bool {
    matches!(kind, Tk::Word | Tk::AtWord | Tk::Variable)
}

/// Spec 2.4: the code of a syntax error at token `at` in the statement starting at token `start`; the first rule
/// that applies wins.
pub(crate) fn classify_pub(
    tokens: &[RawToken],
    at: usize,
    start: usize,
    in_block: bool,
) -> DiagnosticCode {
    classify(tokens, at, start, in_block)
}

fn classify(tokens: &[RawToken], at: usize, start: usize, in_block: bool) -> DiagnosticCode {
    let mut brackets: Vec<bool> = Vec::new(); // per open '[': whether it opens a slice
    let mut braces = 0i32;
    let mut closes_value = false;
    for i in start..at {
        let kind = tokens[i].kind;
        closes_value = false;
        match kind {
            Tk::Lbrack => brackets.push(i > 0 && is_slice_name(tokens[i - 1].kind)),
            Tk::Rbrack => {
                closes_value = !brackets.is_empty();
                brackets.pop();
            }
            Tk::Lbrace => braces += 1,
            Tk::Rbrace if braces > 0 => braces -= 1,
            _ => {}
        }
    }
    let end_of_text = at >= tokens.len();
    let kind = if end_of_text {
        Tk::EndOfText
    } else {
        tokens[at].kind
    };
    let in_bracket = !brackets.is_empty();
    let in_slice = in_bracket && *brackets.last().unwrap();
    let before = if at > 0 {
        tokens[at - 1].kind
    } else {
        Tk::EndOfText
    };
    if kind == Tk::BadChar || (kind == Tk::Bom && at > 0) {
        return DiagnosticCode::UnexpectedCharacter;
    }
    if kind == Tk::LoneDollar {
        return DiagnosticCode::LoneDollar;
    }
    if kind == Tk::UnterminatedString {
        return DiagnosticCode::UnterminatedString;
    }
    if kind == Tk::BadEscape {
        return DiagnosticCode::BadEscape;
    }
    if in_slice {
        return DiagnosticCode::BadSlice;
    }
    if kind == Tk::Rbrack || (in_bracket && (kind == Tk::Rbrace || end_of_text)) {
        return DiagnosticCode::ExpectedClosingBracket;
    }
    if end_of_text && (in_block || braces > 0) {
        return DiagnosticCode::ExpectedClosingBrace;
    }
    if !end_of_text
        && (is_value(kind) || kind == Tk::Lbrack)
        && at > 0
        && (is_value(before) || (before == Tk::Rbrack && closes_value))
    {
        return DiagnosticCode::ValuesTouch;
    }
    DiagnosticCode::UnexpectedToken
}

/// What a malformed slice's message adds when its bounds are written with ':' (a[1:3], whose 1:3 is one word).
fn tilde_hint(text: &str) -> String {
    fn whole_number(part: &str) -> bool {
        let part = part.strip_prefix('-').unwrap_or(part);
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    }
    let Some(colon) = text.find(':') else {
        return String::new();
    };
    let (start, end) = (&text[..colon], &text[colon + 1..]);
    if !whole_number(start) || !(end.is_empty() || whole_number(end)) {
        return String::new();
    }
    format!(" (separate a slice's bounds with ~: [{start}~{end}])")
}

/// A token's text as a diagnostic's detail shows it: in double quotes, with JSON's escapes (a lone surrogate, or a
/// byte that is not UTF-8, as the `\u` escape of its code point under `decode`).
pub(crate) fn quoted(text: &[u8]) -> String {
    let mut out = String::from("\"");
    let mut at = 0;
    while at < text.len() {
        let (cp, len) = decode(text, at);
        at += len;
        match char::from_u32(cp) {
            Some(c @ ('"' | '\\')) => {
                out.push('\\');
                out.push(c);
            }
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some(c) if cp >= 0x20 => out.push(c),
            _ => out.push_str(&format!("\\u{cp:04x}")),
        }
    }
    out.push('"');
    out
}

/// The state of one statements list (the document's, or a block's).
#[derive(Clone, Copy)]
struct Level {
    open_directive: usize,
    failed: usize,
    discarded: bool,
}

impl Default for Level {
    fn default() -> Self {
        Level {
            open_directive: NPOS,
            failed: NPOS,
            discarded: false,
        }
    }
}

/// The generated parser with spec 3.2's policy: the hooks build the tree, report each statement's first error and
/// recover per statement.
pub(crate) struct Parser<'a> {
    text: &'a [u8],
    tokens: &'a [RawToken],
    pos: usize,
    err: usize,
    in_error: bool,
    depth: usize,
    too_deep: usize,
    open: Vec<RawNode>,
    levels: Vec<Level>,
    diagnostics: Vec<RawDiagnostic>,
    root: Option<RawNode>,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(text: &'a [u8], tokens: &'a [RawToken]) -> Self {
        Parser {
            text,
            tokens,
            pos: 0,
            err: 0,
            in_error: false,
            depth: 0,
            too_deep: NPOS,
            open: Vec::new(),
            levels: vec![Level::default()],
            diagnostics: Vec::new(),
            root: None,
        }
    }

    /// Runs one entry rule.
    pub(crate) fn run(&mut self, rule: Entry) -> bool {
        match rule {
            Entry::Document => self.r_document(),
            Entry::StatementsText => self.r_statements_text(),
            Entry::ValuesText => self.r_values_text(),
            Entry::ValueText => self.r_value_text(),
            Entry::ItemsText => self.r_items_text(),
            Entry::BoundText => self.r_bound_text(),
            Entry::SliceNameText => self.r_slice_name_text(),
            Entry::NameText => self.r_name_text(),
        }
    }

    /// Runs an entry rule other than the document's inside a document node; true when it matched. The node closes
    /// only when the rule matched with no diagnostic.
    pub(crate) fn run_entry(&mut self, rule: Entry) -> bool {
        self.open_node(NodeKind::Document);
        let done = self.run(rule);
        if done && self.diagnostics.is_empty() && self.too_deep == NPOS {
            self.close_node();
        }
        done
    }

    /// The tree and the diagnostics, after the rule ran. When the nesting guard ended the parse, no tree and E2010
    /// alone, on the '{' or '[' that opened nesting level MAX_NESTING + 1 (spec 2.5).
    pub(crate) fn finish(self) -> (Option<RawNode>, Vec<RawDiagnostic>) {
        if self.too_deep != NPOS {
            let code = DiagnosticCode::NestingTooDeep;
            return (
                None,
                vec![RawDiagnostic {
                    code,
                    at: self.too_deep,
                    message: describe(code, None),
                }],
            );
        }
        (self.root, self.diagnostics)
    }

    fn nests(kind: NodeKind) -> bool {
        matches!(kind, NodeKind::Block | NodeKind::List)
    }

    fn attach(&mut self, done: RawNode) {
        match self.open.last_mut() {
            Some(parent) => parent.children.push(done),
            None => self.root = Some(done),
        }
    }

    /// A statement's first error only: later ones are silent until a token is matched or recovery ends it.
    fn report(&mut self, at: usize) {
        if self.in_error || self.too_deep != NPOS {
            return;
        }
        self.in_error = true;
        let here = *self.levels.last().unwrap();
        let start = if here.open_directive != NPOS {
            here.open_directive
        } else {
            self.pos
        };
        let code = classify(self.tokens, at, start, self.levels.len() > 1);
        let mut what = String::from("end of input");
        if at < self.tokens.len() {
            let offending = &self.text[self.tokens[at].start..self.tokens[at].end];
            what = quoted(offending);
            if code == DiagnosticCode::BadSlice {
                what += &tilde_hint(&String::from_utf8_lossy(offending));
            }
        }
        self.diagnostics.push(RawDiagnostic {
            code,
            at,
            message: describe(code, Some(&what)),
        });
    }

    /// Spec 3.2: skip to the end of the bad statement, its ';' outside brackets and braces or a whole block it
    /// opened; stop before the '}' closing the enclosing block; at the top level a stray '}' is consumed and ends it.
    /// The skipped tokens (and a dropped directive's) become one error node.
    fn skip(&mut self) {
        let here = self.levels.last_mut().unwrap();
        let start = if here.failed != NPOS {
            here.failed
        } else {
            self.pos
        };
        let error_start = if here.failed != NPOS && here.discarded {
            here.failed
        } else {
            self.pos
        };
        here.failed = NPOS;
        let in_block = self.levels.len() > 1;
        let mut brackets = 0i32;
        let mut braces = 0i32;
        for i in start..self.pos {
            match self.tokens[i].kind {
                Tk::Lbrack => brackets += 1,
                Tk::Rbrack => brackets = (brackets - 1).max(0),
                Tk::Lbrace => braces += 1,
                Tk::Rbrace if braces > 0 => braces -= 1,
                _ => {}
            }
        }
        loop {
            let kind = self.la(0);
            if kind == Tk::EndOfText {
                break;
            }
            if kind == Tk::Rbrace && braces == 0 {
                if !in_block {
                    self.pos += 1;
                    self.in_error = false;
                }
                break;
            }
            self.pos += 1;
            match kind {
                Tk::Lbrack => brackets += 1,
                Tk::Rbrack => brackets = (brackets - 1).max(0),
                Tk::Lbrace => braces += 1,
                Tk::Rbrace => braces -= 1,
                _ => {}
            }
            if (kind == Tk::Rbrace && braces == 0 && brackets == 0)
                || (kind == Tk::Semi && brackets == 0 && braces == 0)
            {
                self.in_error = false;
                break;
            }
        }
        if self.pos > error_start {
            self.attach(RawNode {
                kind: NodeKind::Error,
                start: error_start,
                end: self.pos,
                children: Vec::new(),
            });
        }
    }
}

/// The grammar's entry rules (spec 2.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Entry {
    Document,
    StatementsText,
    ValuesText,
    ValueText,
    ItemsText,
    BoundText,
    SliceNameText,
    NameText,
}

impl Hooks for Parser<'_> {
    fn la(&self, i: usize) -> Tk {
        if self.too_deep == NPOS && self.pos + i < self.tokens.len() {
            self.tokens[self.pos + i].kind
        } else {
            Tk::EndOfText
        }
    }

    fn pos(&self) -> usize {
        self.pos
    }

    fn match_token(&mut self, kind: Tk) -> bool {
        if self.la(0) != kind {
            let at = self.pos;
            return self.fail(at);
        }
        if kind != Tk::EndOfText {
            self.pos += 1;
        }
        self.in_error = false;
        true
    }

    fn fail(&mut self, at: usize) -> bool {
        self.report(at);
        false
    }

    fn open_node(&mut self, kind: NodeKind) {
        self.open.push(RawNode {
            kind,
            start: self.pos,
            end: self.pos,
            children: Vec::new(),
        });
        if kind == NodeKind::Directive {
            self.levels.last_mut().unwrap().open_directive = self.pos;
        } else if kind == NodeKind::Block {
            self.levels.push(Level::default());
        }
        if Self::nests(kind) {
            self.depth += 1;
            if self.depth > MAX_NESTING as usize && self.too_deep == NPOS {
                self.too_deep = self.pos;
            }
        }
    }

    fn close_node(&mut self) {
        let mut done = self.open.pop().unwrap();
        done.end = self.pos;
        if done.kind == NodeKind::Directive {
            self.levels.last_mut().unwrap().open_directive = NPOS;
        } else if done.kind == NodeKind::Block {
            self.levels.pop();
        }
        if Self::nests(done.kind) {
            self.depth -= 1;
        }
        self.attach(done);
    }

    fn fail_node(&mut self) {
        let failed = self.open.last().unwrap();
        if failed.kind == NodeKind::Directive {
            let start = failed.start;
            let has_block = failed.children.iter().any(|c| c.kind == NodeKind::Block);
            let here = self.levels.last_mut().unwrap();
            here.open_directive = NPOS;
            here.failed = start;
            here.discarded = !has_block;
            if !has_block {
                self.open.pop();
                return;
            }
        }
        self.close_node();
    }

    fn recover_document(&mut self) -> bool {
        while self.la(0) != Tk::EndOfText {
            let at = self.pos;
            self.report(at);
            self.skip();
            if self.la(0) != Tk::EndOfText {
                self.r_statements();
            }
        }
        true
    }

    fn recover_statements(&mut self) -> bool {
        loop {
            self.skip();
            if self.la(0) == Tk::EndOfText || self.la(0) == Tk::Rbrace {
                return true;
            }
            if self.b_statements() {
                return true;
            }
        }
    }

    fn recover_block(&mut self) -> bool {
        if self.la(0) == Tk::EndOfText {
            return false;
        }
        while self.la(0) != Tk::EndOfText && self.la(0) != Tk::Rbrace {
            let at = self.pos;
            self.report(at);
            self.skip();
            if self.la(0) != Tk::EndOfText && self.la(0) != Tk::Rbrace {
                self.r_statements();
            }
        }
        self.match_token(Tk::Rbrace)
    }

    fn err(&self) -> usize {
        self.err
    }

    fn set_err(&mut self, at: usize) {
        self.err = at;
    }
}
