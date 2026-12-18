//! The written layer's nodes: what each handle points at, by index into the graph's arenas. A port of the C++
//! binding's written/core.hpp, entry.hpp and shape.hpp; the document builder and the edits are in `edits.rs`.
//! Package-internal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::api::{DiagnosticCode, NodeKind, StatementKind, TokenKind, ValueKind, VariableKind};
use crate::diagnostic::{describe, Diagnostic};
use crate::error::detached;
use crate::io::DocumentSource;
use crate::position::{SourcePosition, SourceSpan};
use crate::syntax::parse::{self as sp, Entry};
use crate::syntax::{self, Node, Syntax, TokenRange};
use crate::written::Extension;

pub(crate) type DocId = usize;
pub(crate) type StmtId = usize;
pub(crate) type ValId = usize;
pub(crate) type VarId = usize;
pub(crate) type BlockId = usize;

// ---- one text and its parse

/// One token of a parse: its kind, its byte range, its span.
#[derive(Clone, Debug)]
pub(crate) struct TokenInfo {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub span: SourceSpan,
}

/// A text and its parse, with the tokens read once.
#[derive(Clone, Debug)]
pub(crate) struct Parsed {
    pub text: String,
    pub syntax: Syntax,
    pub tokens: Vec<TokenInfo>,
}

impl Parsed {
    pub fn new(text: String, syntax: Syntax) -> Self {
        let tokens = syntax
            .tokens()
            .iter()
            .map(|t| TokenInfo {
                kind: t.kind(),
                start: t.span().start().offset(),
                end: t.span().end().offset(),
                span: t.span(),
            })
            .collect();
        Parsed {
            text,
            syntax,
            tokens,
        }
    }
    pub fn has(&self, i: usize) -> bool {
        i < self.tokens.len()
    }
    pub fn is(&self, i: usize, kind: TokenKind) -> bool {
        self.tokens.get(i).is_some_and(|t| t.kind == kind)
    }
    /// `is` for an index that may be below 0.
    pub fn is_at(&self, i: isize, kind: TokenKind) -> bool {
        i >= 0 && self.is(i as usize, kind)
    }
    pub fn at(&self, i: usize) -> &TokenInfo {
        &self.tokens[i]
    }
    /// Token i's text; empty past the end.
    pub fn text_at(&self, i: usize) -> &str {
        match self.tokens.get(i) {
            Some(t) => &self.text[t.start..t.end],
            None => "",
        }
    }
    pub fn start_of(&self, i: usize) -> usize {
        self.tokens.get(i).map_or(0, |t| t.start)
    }
    pub fn text_end(&self) -> SourcePosition {
        self.tokens
            .last()
            .map_or(SourcePosition::default(), |t| t.span.end())
    }
    /// The span of the token range [start, end).
    pub fn span_of(&self, start: usize, end: usize) -> SourceSpan {
        let first = if self.has(start) {
            self.at(start).span.start()
        } else {
            self.text_end()
        };
        if start >= end {
            return SourceSpan::new(first, first);
        }
        SourceSpan::new(first, self.at(end - 1).span.end())
    }
    pub fn offsets(&self, start: usize, end: usize) -> (usize, usize) {
        let span = self.span_of(start, end);
        (span.start().offset(), span.end().offset())
    }
    pub fn text_of(&self, start: usize, end: usize) -> String {
        let (from, to) = self.offsets(start, end);
        self.text[from..to].to_string()
    }
}

/// A document's text, parsed whole.
pub(crate) fn parse_document(text: String) -> Parsed {
    let syntax = syntax::parse(&text);
    Parsed::new(text, syntax)
}

/// The text parsed with one entry rule: its tokens, a document node holding the lists and slices the rule built, and
/// at most one diagnostic, the first (spec 2.8).
pub(crate) fn parse_entry(text: &str, rule: Entry) -> Parsed {
    let raw_tokens = sp::lex(text.as_bytes());
    let count = raw_tokens.len();
    let (tokens, root, diagnostics) = syntax::parse_entry_raw(text.as_bytes(), &raw_tokens, rule);
    let mut root =
        root.unwrap_or_else(|| syntax::make_node(NodeKind::Document, 0, count, Vec::new()));
    syntax::set_range(&mut root, TokenRange::new(0, count));
    let mut located = Vec::new();
    if let Some(first) = diagnostics.into_iter().next() {
        let (mut code, at, mut message) = first;
        if rule != Entry::StatementsText && code != DiagnosticCode::NestingTooDeep {
            code = sp::classify_pub(&raw_tokens, at, 0, false);
            let what = if at < count {
                sp::quoted(&text.as_bytes()[raw_tokens[at].start..raw_tokens[at].end])
            } else {
                "end of input".to_string()
            };
            message = describe(code, Some(&what));
        }
        let positions = syntax::positions_of(text.as_bytes(), &raw_tokens);
        let end = if at < count { at + 1 } else { count };
        located.push(Diagnostic::new(
            code,
            message,
            SourceSpan::new(positions[at], positions[end]),
        ));
    }
    let syntax = syntax::make_syntax(tokens, root, located);
    Parsed::new(text.to_string(), syntax)
}

/// A written value's tokens: one token, or a list or slice node.
#[derive(Clone, Debug)]
pub(crate) struct ValueRef {
    pub start: usize,
    pub end: usize,
    pub tree: Option<Node>,
}

impl ValueRef {
    pub fn token(at: usize) -> Self {
        ValueRef {
            start: at,
            end: at + 1,
            tree: None,
        }
    }
    pub fn of(n: &Node) -> Self {
        ValueRef {
            start: n.start(),
            end: n.end(),
            tree: Some(n.clone()),
        }
    }
    pub fn is_token(&self) -> bool {
        self.tree.is_none()
    }
}

/// Which parts of a directive node are its name, its values and its block.
#[derive(Clone, Debug, Default)]
pub(crate) struct Anatomy {
    pub name: usize,
    pub values: Vec<ValueRef>,
    pub block: Option<Node>,
}

pub(crate) fn is_word_kind(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Word | TokenKind::AtWord | TokenKind::Integer | TokenKind::DigitWord
    )
}

/// The value references and the block child of a node, from token `from`.
fn split(text: &Parsed, n: &Node, from: usize) -> Anatomy {
    let mut out = Anatomy::default();
    let children = n.children();
    let mut next = 0;
    let mut i = from;
    while i < n.end() {
        if next < children.len() {
            let child = &children[next];
            if child.start() == i {
                match child.kind() {
                    NodeKind::Slice | NodeKind::List => out.values.push(ValueRef::of(child)),
                    NodeKind::Block => out.block = Some(child.clone()),
                    _ => {}
                }
                next += 1;
                i = child.end().max(i + 1);
                continue;
            }
        }
        if text.has(i) {
            let kind = text.at(i).kind;
            if is_word_kind(kind) || kind == TokenKind::String || kind == TokenKind::Variable {
                out.values.push(ValueRef::token(i));
            }
        }
        i += 1;
    }
    out
}

/// A directive node's name token, values and block.
pub(crate) fn anatomy_of(text: &Parsed, n: &Node) -> Anatomy {
    let mut out = split(text, n, n.start() + 1);
    out.name = n.start();
    out
}

/// A list node's items.
pub(crate) fn items_of(text: &Parsed, list: &Node) -> Vec<ValueRef> {
    split(text, list, list.start() + 1).values
}

/// The values of a text parsed with an entry rule, from its first token.
pub(crate) fn values_of(text: &Parsed) -> Vec<ValueRef> {
    let root = text.syntax.root();
    split(text, root, root.start()).values
}

/// The statement nodes of a document or block node: its directive and error children.
pub(crate) fn statement_nodes(container: &Node) -> Vec<Node> {
    container
        .children()
        .iter()
        .filter(|c| matches!(c.kind(), NodeKind::Directive | NodeKind::Error))
        .cloned()
        .collect()
}

/// One problem of a line's text alone.
#[derive(Clone, Debug)]
pub(crate) struct ShapeFault {
    pub code: DiagnosticCode,
    pub span: SourceSpan,
    /// The message detail: the $name of a second set, the name of a second snippet, an unknown extension's @name.
    pub detail: String,
}

/// What a directive or error node is, by its text alone.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    pub kind: StatementKind,
    pub fault: Option<ShapeFault>,
    pub claims: Option<String>,
}

impl Default for Shape {
    fn default() -> Self {
        Shape {
            kind: StatementKind::Unreadable,
            fault: None,
            claims: None,
        }
    }
}

/// The shape of a directive by its anatomy, ignoring the one-per-block rules.
pub(crate) fn shape_of_anatomy(text: &Parsed, a: &Anatomy, extensions: &BTreeSet<String>) -> Shape {
    let name = text.at(a.name);
    if name.kind != TokenKind::AtWord {
        return Shape {
            kind: StatementKind::Directive,
            fault: None,
            claims: None,
        };
    }
    let keyword = &text.text_at(a.name)[1..];
    let first = a.values.first();
    let first_token = first.filter(|f| f.is_token()).map(|f| text.at(f.start));
    let rest = a.values.len().saturating_sub(1);
    let fault = |code| Shape {
        kind: StatementKind::Unreadable,
        fault: Some(ShapeFault {
            code,
            span: name.span,
            detail: if code == DiagnosticCode::UnknownExtension {
                text.text_at(a.name).to_string()
            } else {
                String::new()
            },
        }),
        claims: None,
    };
    match crate::api::statement_of_keyword(keyword) {
        Some(StatementKind::Set) => {
            if first_token.is_none_or(|t| t.kind != TokenKind::Variable)
                || rest == 0
                || a.block.is_some()
            {
                return fault(DiagnosticCode::BadSet);
            }
            Shape {
                kind: StatementKind::Set,
                fault: None,
                claims: Some(text.text_at(first.unwrap().start)[1..].to_string()),
            }
        }
        Some(StatementKind::Snippet) => {
            let mut params: Vec<&str> = Vec::new();
            for r in a.values.iter().skip(1) {
                if !r.is_token() || text.at(r.start).kind != TokenKind::Variable {
                    return fault(DiagnosticCode::BadSnippet);
                }
                let param = &text.text_at(r.start)[1..];
                if params.contains(&param) {
                    return fault(DiagnosticCode::BadSnippet);
                }
                params.push(param);
            }
            if first_token.is_none_or(|t| !is_word_kind(t.kind)) || a.block.is_none() {
                return fault(DiagnosticCode::BadSnippet);
            }
            Shape {
                kind: StatementKind::Snippet,
                fault: None,
                claims: Some(text.text_at(first.unwrap().start).to_string()),
            }
        }
        Some(StatementKind::Use) => {
            if first_token.is_none_or(|t| !is_word_kind(t.kind)) || a.block.is_some() {
                return fault(DiagnosticCode::BadUse);
            }
            Shape {
                kind: StatementKind::Use,
                fault: None,
                claims: None,
            }
        }
        _ if extensions.contains(keyword) => Shape {
            kind: StatementKind::Extension,
            fault: None,
            claims: None,
        },
        _ => fault(DiagnosticCode::UnknownExtension),
    }
}

pub(crate) fn shape_of(text: &Parsed, n: &Node, extensions: &BTreeSet<String>) -> Shape {
    if n.kind() != NodeKind::Directive {
        return Shape::default();
    }
    shape_of_anatomy(text, &anatomy_of(text, n), extensions)
}

/// A snippet line's parameter tokens, in order.
pub(crate) fn parameter_tokens(text: &Parsed, n: &Node) -> Vec<usize> {
    anatomy_of(text, n)
        .values
        .iter()
        .skip(1)
        .filter(|r| r.is_token())
        .map(|r| r.start)
        .collect()
}

/// The shapes of a block's nodes in order, with the one-per-block rules applied.
pub(crate) fn block_shapes(
    text: &Parsed,
    nodes: &[Node],
    extensions: &BTreeSet<String>,
    claimed: &[String],
) -> Vec<Shape> {
    let mut sets: BTreeSet<String> = claimed.iter().cloned().collect();
    let mut snippets: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(nodes.len());
    for n in nodes {
        let s = shape_of(text, n, extensions);
        if s.kind == StatementKind::Set {
            if let Some(c) = &s.claims {
                if !sets.insert(c.clone()) {
                    let at = anatomy_of(text, n).values[0].start;
                    out.push(Shape {
                        kind: StatementKind::Unreadable,
                        fault: Some(ShapeFault {
                            code: DiagnosticCode::VariableSetTwice,
                            span: text.at(at).span,
                            detail: text.text_at(at).to_string(),
                        }),
                        claims: None,
                    });
                    continue;
                }
            }
        }
        if s.kind == StatementKind::Snippet {
            if let Some(c) = &s.claims {
                if !snippets.insert(c.clone()) {
                    let at = anatomy_of(text, n).values[0].start;
                    out.push(Shape {
                        kind: StatementKind::Unreadable,
                        fault: Some(ShapeFault {
                            code: DiagnosticCode::SnippetDefinedTwice,
                            span: text.at(at).span,
                            detail: c.clone(),
                        }),
                        claims: None,
                    });
                    continue;
                }
            }
        }
        out.push(s);
    }
    out
}

// ---- the graph's nodes. Each arena's index is a handle's slot: never reused, so a detached node stays (flagged) for
// the graph's life and an old slot never names a new thing (spec 6.1).

/// The statements of a document's top level or of a statement's block.
#[derive(Clone, Debug)]
pub(crate) struct BlockNode {
    pub owner: Option<StmtId>,
    pub doc: DocId,
    pub handles: Vec<StmtId>,
}

#[derive(Clone, Debug)]
pub(crate) struct StmtNode {
    pub kind: StatementKind,
    pub doc: DocId,
    pub tree: Node,
    pub parent: Option<StmtId>,
    pub values: Vec<ValId>,
    pub block: Option<BlockId>,
    pub parameters: Vec<VarId>,
    pub variable: Option<VarId>,
    pub detached: bool,
}

/// Where a value stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueRole {
    Value,
    Bound,
    Name,
}

#[derive(Clone, Debug)]
pub(crate) struct ValNode {
    pub kind: ValueKind,
    pub doc: DocId,
    pub vref: ValueRef,
    pub statement: StmtId,
    pub list: Option<ValId>,
    pub role: ValueRole,
    pub items: Vec<ValId>,
    pub name: Option<ValId>,
    pub start: Option<ValId>,
    pub end: Option<ValId>,
    pub index: Option<ValId>,
    pub detached: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct VarNode {
    pub kind: VariableKind,
    pub line: Option<StmtId>,
    pub token: usize,
    pub name: String,
    /// A parameter's own flag; a set variable lives while its line does, an override always.
    pub detached: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct DocNode {
    /// Its resolved path, which never changes: handles keep a share of it, read without the graph's lock.
    pub path: Arc<str>,
    pub parsed: Arc<Parsed>,
    /// Its text when read or last saved: the one its load's answer holds too, until a save.
    pub saved: Arc<str>,
    pub block: BlockId,
    pub statements_by_token: HashMap<usize, StmtId>,
    pub values_by_token: HashMap<usize, ValId>,
}

/// An override's values (expanded records in the graph's own arena), or the E4001 detail that makes it unreadable.
#[derive(Clone, Debug, Default)]
pub(crate) struct OverrideValues {
    pub values: Vec<usize>,
    pub problem: Option<String>,
}

/// What the source said about one spec: its paths or its failure.
#[derive(Clone, Debug, Default)]
pub(crate) struct Ledger {
    pub paths: Vec<String>,
    pub failure: Option<String>,
}

/// The graph's own state: its documents and their handles, its overrides and its read ledger. Cloned to build a
/// change aside (an edit, a read, an override): the change commits by replacing the whole.
#[derive(Clone)]
pub(crate) struct Core {
    pub source: Arc<dyn DocumentSource>,
    pub extensions: Vec<(String, Arc<dyn Extension>)>,
    pub extension_names: BTreeSet<String>,
    pub documents: Vec<DocNode>,
    pub statements: Vec<StmtNode>,
    pub values: Vec<ValNode>,
    pub variables: Vec<VarNode>,
    pub blocks: Vec<BlockNode>,
    pub override_texts: Vec<(String, String)>,
    pub overrides: BTreeMap<String, OverrideValues>,
    pub override_variables: BTreeMap<String, VarId>,
    /// The expanded records of the overrides' values (each binding starts with a copy).
    pub override_records: Vec<super::bind::ExpNode>,
    pub resolved: BTreeMap<(String, String), Ledger>,
    pub failed_reads: BTreeMap<String, String>,
}

impl Core {
    pub fn document(&self, path: &str) -> Option<DocId> {
        self.documents.iter().position(|d| &*d.path == path)
    }

    /// A statement's first value token after its keyword (a set's $name, a snippet's or use's name).
    pub fn first_arg_token(&self, s: StmtId) -> usize {
        let st = &self.statements[s];
        let a = anatomy_of(&self.documents[st.doc].parsed, &st.tree);
        match a.values.first() {
            Some(v) if v.is_token() => v.start,
            _ => st.tree.start(),
        }
    }

    pub fn variable_name(&self, v: VarId) -> String {
        let var = &self.variables[v];
        match var.kind {
            VariableKind::Set => {
                let line = var.line.unwrap();
                let doc = &self.documents[self.statements[line].doc];
                doc.parsed.text_at(self.first_arg_token(line))[1..].to_string()
            }
            VariableKind::Parameter => {
                let line = var.line.unwrap();
                let doc = &self.documents[self.statements[line].doc];
                doc.parsed.text_at(var.token)[1..].to_string()
            }
            VariableKind::Override => var.name.clone(),
        }
    }

    pub fn variable_token(&self, v: VarId) -> usize {
        let var = &self.variables[v];
        if var.kind == VariableKind::Set {
            self.first_arg_token(var.line.unwrap())
        } else {
            var.token
        }
    }

    /// A new document over its text, its handles built.
    pub fn make_document(&mut self, path: String, text: Arc<str>) -> DocId {
        super::edits::make_document(self, path, text)
    }

    // ---- liveness (contract 4.3): every member but kind of a detached handle panics with a detached error first

    /// The statement, when it is live.
    ///
    /// # Panics
    /// When an edit detached it (a detached error).
    pub fn live_statement(&self, s: StmtId) -> &StmtNode {
        let node = &self.statements[s];
        if node.detached {
            detached("statement");
        }
        node
    }

    /// The value, when it is live.
    ///
    /// # Panics
    /// When an edit detached it (a detached error).
    pub fn live_value(&self, v: ValId) -> &ValNode {
        let node = &self.values[v];
        if node.detached {
            detached("value");
        }
        node
    }

    /// The variable, when it is live: a parameter detached itself or with its snippet line, a set variable with its
    /// set line; an override never.
    ///
    /// # Panics
    /// When an edit detached it (a detached error).
    pub fn live_variable(&self, v: VarId) -> &VarNode {
        let node = &self.variables[v];
        if node.kind == VariableKind::Parameter && node.detached {
            detached("parameter");
        }
        if let Some(line) = node.line {
            self.live_statement(line);
        }
        node
    }

    /// The block, when its owner is live (a document's top level always is).
    ///
    /// # Panics
    /// When an edit detached its owner (a detached error).
    pub fn live_block(&self, b: BlockId) -> &BlockNode {
        let node = &self.blocks[b];
        if let Some(owner) = node.owner {
            self.live_statement(owner);
        }
        node
    }

    /// Whether a statement is detached.
    pub fn statement_detached(&self, s: StmtId) -> bool {
        self.statements[s].detached
    }

    /// Whether a value is detached.
    pub fn value_detached(&self, v: ValId) -> bool {
        self.values[v].detached
    }

    /// Whether a variable is detached (a parameter itself, or a set variable's or parameter's line).
    pub fn variable_detached(&self, v: VarId) -> bool {
        let node = &self.variables[v];
        (node.kind == VariableKind::Parameter && node.detached)
            || node.line.is_some_and(|line| self.statements[line].detached)
    }

    /// Whether a block's owner is detached.
    pub fn block_detached(&self, b: BlockId) -> bool {
        self.blocks[b]
            .owner
            .is_some_and(|owner| self.statements[owner].detached)
    }
}

/// A written value's kind by its tokens.
pub(crate) fn value_kind_of(p: &Parsed, r: &ValueRef) -> ValueKind {
    if let Some(tree) = &r.tree {
        if tree.kind() == NodeKind::List {
            return ValueKind::List;
        }
        if (r.start + 2..r.end.saturating_sub(1)).any(|i| p.is(i, TokenKind::Tilde)) {
            return ValueKind::Slice;
        }
        return if r.end - r.start > 3 {
            ValueKind::Index
        } else {
            ValueKind::Slice
        };
    }
    if p.is(r.start, TokenKind::String) {
        return ValueKind::String;
    }
    if p.is(r.start, TokenKind::Variable) {
        return ValueKind::Reference;
    }
    ValueKind::Word
}

pub(crate) fn is_trivia(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Space | TokenKind::Newline)
}

/// A statement's owned token range (spec 6.4): from a comment line directly above it to its trailing comment.
pub(crate) fn owned_range(p: &Parsed, n: &Node) -> (usize, usize) {
    let mut first = n.start() as isize;
    let mut last = n.end() as isize - 1;
    while last > first && p.has(last as usize) && is_trivia(p.at(last as usize).kind) {
        last -= 1;
    }
    let mut j = last + 1;
    while p.is_at(j, TokenKind::Space) {
        j += 1;
    }
    if p.is_at(j, TokenKind::Comment) {
        last = j;
    }
    let mut k = first - 1;
    while p.is_at(k, TokenKind::Space) {
        k -= 1;
    }
    if k < 0 || p.is_at(k, TokenKind::Newline) || p.is_at(k, TokenKind::Bom) {
        loop {
            if !p.is_at(k, TokenKind::Newline) {
                break;
            }
            let mut m = k - 1;
            while p.is_at(m, TokenKind::Space) {
                m -= 1;
            }
            if !p.is_at(m, TokenKind::Comment) {
                break;
            }
            let comment = m;
            m -= 1;
            while p.is_at(m, TokenKind::Space) {
                m -= 1;
            }
            if !(m < 0 || p.is_at(m, TokenKind::Newline) || p.is_at(m, TokenKind::Bom)) {
                break;
            }
            first = comment;
            k = m;
        }
    }
    (first as usize, (last + 1) as usize)
}
