//! The syntax layer (spec 3): one text's tokens, its lossless tree and its syntax diagnostics. `parse` is pure and
//! total: it never fails and reads no file.

mod generated;
pub(crate) mod parse;

use std::fmt;

pub use crate::api::{NodeKind, TokenKind};
use crate::diagnostic::Diagnostic;
use crate::position::{SourcePosition, SourceSpan};
use parse::{Entry, Parser, RawNode, RawToken};

/// A half-open range of token indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TokenRange {
    start: usize,
    end: usize,
}

impl TokenRange {
    /// A range from its two ends.
    pub const fn new(start: usize, end: usize) -> Self {
        TokenRange { start, end }
    }
    /// Its first token's index.
    pub const fn start(&self) -> usize {
        self.start
    }
    /// The index just past its last token.
    pub const fn end(&self) -> usize {
        self.end
    }
}

/// One token: its kind, its exact text and its span.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Token {
    kind: TokenKind,
    text: String,
    /// Its bytes, when they are not UTF-8 (only from [`parse_bytes`]); `text` then holds U+FFFD for each code point
    /// that is not a character.
    raw: Option<Box<[u8]>>,
    span: SourceSpan,
}

impl Token {
    /// Its kind.
    pub fn kind(&self) -> TokenKind {
        self.kind
    }
    /// Its exact text. For a token of [`parse_bytes`] whose bytes are not UTF-8 (a BAD_CHAR of a lone surrogate or a
    /// stray byte, or a token holding one), U+FFFD stands for each such code point: [`Token::bytes`] has them exact.
    pub fn text(&self) -> &str {
        &self.text
    }
    /// Its exact bytes.
    pub fn bytes(&self) -> &[u8] {
        self.raw.as_deref().unwrap_or(self.text.as_bytes())
    }
    /// Where it is.
    pub fn span(&self) -> SourceSpan {
        self.span
    }
}

/// One node of the tree: its kind, its token range and its children.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Node {
    kind: NodeKind,
    range: TokenRange,
    children: Vec<Node>,
}

impl Node {
    /// Its kind.
    pub fn kind(&self) -> NodeKind {
        self.kind
    }
    /// Its token range.
    pub fn range(&self) -> TokenRange {
        self.range
    }
    /// Its first token's index.
    pub fn start(&self) -> usize {
        self.range.start
    }
    /// The index just past its last token.
    pub fn end(&self) -> usize {
        self.range.end
    }
    /// Its children, in order.
    pub fn children(&self) -> &[Node] {
        &self.children
    }
}

/// One text's parse: every token, the tree over them and the syntax diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Syntax {
    tokens: Vec<Token>,
    root: Node,
    diagnostics: Vec<Diagnostic>,
}

impl Syntax {
    /// Every token, in order; together they are the whole text.
    pub fn tokens(&self) -> &[Token] {
        &self.tokens
    }
    /// The tree's root, a document node over every token.
    pub fn root(&self) -> &Node {
        &self.root
    }
    /// The syntax diagnostics, in the order found.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
    /// The span of a token range. An empty range at index i is a zero-width span at the start of token i, or at the
    /// end of the text when i is the token count.
    ///
    /// # Panics
    /// When the range is outside 0 to the token count, or its start is after its end (index out of range).
    pub fn span_of(&self, range: TokenRange) -> SourceSpan {
        self.check(range);
        let at = |i: usize| match self.tokens.get(i) {
            Some(t) => t.span.start(),
            None => self
                .tokens
                .last()
                .map_or(SourcePosition::default(), |t| t.span.end()),
        };
        let start = at(range.start);
        if range.start == range.end {
            return SourceSpan::new(start, start);
        }
        SourceSpan::new(start, self.tokens[range.end - 1].span.end())
    }
    /// The exact text of a token range; for the root node, the whole input.
    ///
    /// # Panics
    /// As for `span_of`.
    pub fn text_of(&self, range: TokenRange) -> String {
        self.check(range);
        self.tokens[range.start..range.end]
            .iter()
            .map(|t| t.text.as_str())
            .collect()
    }

    fn check(&self, range: TokenRange) {
        let count = self.tokens.len();
        if range.end > count || range.start > range.end {
            crate::error::index_out_of_range(format!(
                "token range [{}, {}) is outside [0, {}]",
                range.start, range.end, count
            ));
        }
    }
}

/// Free-function forms of `Syntax::span_of` and `Syntax::text_of` (the spec's `span of` and `text of`).
pub fn span_of(syntax: &Syntax, range: TokenRange) -> SourceSpan {
    syntax.span_of(range)
}

/// The exact source text of a token range (the spec's `text of`).
pub fn text_of(syntax: &Syntax, range: TokenRange) -> String {
    syntax.text_of(range)
}

/// The start of each token, then the end of the text. Offsets and columns in bytes; a line ends after each line feed.
fn token_positions(bytes: &[u8], tokens: &[RawToken]) -> Vec<SourcePosition> {
    let mut positions = Vec::with_capacity(tokens.len() + 1);
    let mut line = 0;
    let mut line_start = 0;
    for token in tokens {
        positions.push(SourcePosition::new(
            token.start,
            line,
            token.start - line_start,
        ));
        for (i, &b) in bytes[token.start..token.end].iter().enumerate() {
            if b == b'\n' {
                line += 1;
                line_start = token.start + i + 1;
            }
        }
    }
    positions.push(SourcePosition::new(
        bytes.len(),
        line,
        bytes.len() - line_start,
    ));
    positions
}

fn to_node(raw: RawNode) -> Node {
    Node {
        kind: raw.kind,
        range: TokenRange::new(raw.start, raw.end),
        children: raw.children.into_iter().map(to_node).collect(),
    }
}

/// The start of each token, then the end of the text.
pub(crate) fn positions_of(text: &[u8], tokens: &[RawToken]) -> Vec<SourcePosition> {
    token_positions(text, tokens)
}

fn tokens_of(text: &[u8], raw_tokens: &[RawToken], positions: &[SourcePosition]) -> Vec<Token> {
    raw_tokens
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let bytes = &text[raw.start..raw.end];
            let (text, raw_bytes) = match std::str::from_utf8(bytes) {
                Ok(t) => (t.to_string(), None),
                Err(_) => (lossy(bytes), Some(bytes.into())),
            };
            Token {
                kind: raw.kind.kind().expect("a lexed token has a kind"),
                text,
                raw: raw_bytes,
                span: SourceSpan::new(positions[i], positions[i + 1]),
            }
        })
        .collect()
}

/// Bytes as text, U+FFFD for each code point of `parse::decode` that is not a character.
fn lossy(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut at = 0;
    while at < bytes.len() {
        let (cp, len) = parse::decode(bytes, at);
        out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
        at += len;
    }
    out
}

pub(crate) fn make_node(kind: NodeKind, start: usize, end: usize, children: Vec<Node>) -> Node {
    Node {
        kind,
        range: TokenRange::new(start, end),
        children,
    }
}

pub(crate) fn set_range(node: &mut Node, range: TokenRange) {
    node.range = range;
}

pub(crate) fn make_syntax(tokens: Vec<Token>, root: Node, diagnostics: Vec<Diagnostic>) -> Syntax {
    Syntax {
        tokens,
        root,
        diagnostics,
    }
}

/// Parses one text with an entry rule other than the document's: its tokens, the document node holding what the
/// rule built (absent when the rule failed or the nesting guard ended it), and its raw diagnostics (code, token
/// index, message).
#[allow(clippy::type_complexity)]
pub(crate) fn parse_entry_raw(
    text: &[u8],
    raw_tokens: &[RawToken],
    entry: Entry,
) -> (
    Vec<Token>,
    Option<Node>,
    Vec<(crate::api::DiagnosticCode, usize, String)>,
) {
    let positions = token_positions(text, raw_tokens);
    let tokens = tokens_of(text, raw_tokens, &positions);
    let mut parser = Parser::new(text, raw_tokens);
    let done = parser.run_entry(entry);
    let (root, diagnostics) = parser.finish();
    let root = if done && diagnostics.is_empty() {
        root
    } else {
        None
    };
    (
        tokens,
        root.map(to_node),
        diagnostics
            .into_iter()
            .map(|d| (d.code, d.at, d.message))
            .collect(),
    )
}

/// Parses one text. Pure and total: it never fails for any input and reads no file; problems are reported in the
/// syntax's diagnostics, and the tree still covers every token.
pub fn parse(text: &str) -> Syntax {
    parse_bytes(text.as_bytes())
}

/// Parses bytes that may not be UTF-8 (spec 2.1), as `parse` does a text. A lone surrogate in its three-byte WTF-8 form
/// (`ED A0 80` is U+D800) is one code point, as a UTF-16 binding sees it; any other byte that does not start a
/// well-formed UTF-8 sequence is a code point of its own. Neither starts a token: each is one BAD_CHAR token with
/// E1003, and inside a string or a comment it ends the token, as a control character does. Offsets count bytes.
pub fn parse_bytes(text: &[u8]) -> Syntax {
    let raw_tokens = parse::lex(text);
    let positions = token_positions(text, &raw_tokens);
    let tokens = tokens_of(text, &raw_tokens, &positions);
    let count = tokens.len();
    let mut parser = Parser::new(text, &raw_tokens);
    parser.run(Entry::Document);
    let (root, raw_diagnostics) = parser.finish();
    let diagnostics = raw_diagnostics
        .into_iter()
        .map(|raw| {
            let end = if raw.at < count { raw.at + 1 } else { count };
            Diagnostic::new(
                raw.code,
                raw.message,
                SourceSpan::new(positions[raw.at], positions[end]),
            )
        })
        .collect();
    let root = root.map(to_node);
    // Nesting past the limit leaves no tree: the whole text is one error node, and its one diagnostic E2010.
    let mut root = root.unwrap_or_else(|| Node {
        kind: NodeKind::Document,
        range: TokenRange::new(0, count),
        children: vec![Node {
            kind: NodeKind::Error,
            range: TokenRange::new(0, count),
            children: Vec::new(),
        }],
    });
    root.range = TokenRange::new(0, count);
    Syntax {
        tokens,
        root,
        diagnostics,
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}
