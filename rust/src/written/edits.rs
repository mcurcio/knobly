//! One file's handle tree and the edits (spec 6.1, 6.4 to 6.7): a port of the C++ binding's written/edits.hpp. Every
//! edit computes the new text, checks it (spec 2.8), and only then re-parses the whole document and reconciles the
//! handles, so a refused edit changes nothing. Each runs on a core the caller cloned, so even a panic part way leaves
//! the graph's own core whole: the caller commits the clone as its last step. Package-internal.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::api::{DiagnosticCode, NodeKind, StatementKind, TokenKind, ValueKind, VariableKind};
use crate::diagnostic::{describe, Diagnostic};
use crate::error::{misuse, BadTextError, Error};
use crate::position::{SourcePosition, SourceSpan};
use crate::syntax::parse::Entry;
use crate::syntax::Node;

use super::core::{
    anatomy_of, block_shapes, is_trivia, items_of, owned_range, parameter_tokens, parse_document,
    parse_entry, statement_nodes, value_kind_of, values_of, Anatomy, BlockId, BlockNode, Core,
    DocId, DocNode, Parsed, Shape, ShapeFault, StmtId, StmtNode, ValId, ValNode, ValueRef,
    ValueRole, VarId, VarNode,
};

// ---- text helpers with JavaScript's semantics, so offsets agree with the reference binding

/// String.prototype.lastIndexOf for one byte: the last index at or before `from` (clamped to the text), or -1.
fn last_index_of(text: &str, c: u8, from: i64) -> i64 {
    if text.is_empty() {
        return -1;
    }
    let bytes = text.as_bytes();
    let mut at = from.max(0).min(bytes.len() as i64 - 1);
    while at >= 0 {
        if bytes[at as usize] == c {
            return at;
        }
        at -= 1;
    }
    -1
}

/// String.prototype.indexOf for one byte, from `from`; -1 when absent.
fn index_of(text: &str, c: u8, from: i64) -> i64 {
    let from = from.max(0) as usize;
    if from >= text.len() {
        return -1;
    }
    text.as_bytes()[from..]
        .iter()
        .position(|&b| b == c)
        .map_or(-1, |i| (from + i) as i64)
}

/// String.prototype.slice for non-negative bounds: empty when start is at or after end.
fn slice(text: &str, start: i64, end: i64) -> &str {
    let size = text.len() as i64;
    let start = start.clamp(0, size);
    let end = end.clamp(0, size);
    if start >= end {
        ""
    } else {
        &text[start as usize..end as usize]
    }
}

const BOM: &str = "\u{FEFF}";

/// Whether text holds only spaces and tabs (and byte-order marks, when `marks`).
fn only_blanks(text: &str, marks: bool) -> bool {
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with([' ', '\t']) {
            rest = &rest[1..];
        } else if marks && rest.starts_with(BOM) {
            rest = &rest[BOM.len()..];
        } else {
            return false;
        }
    }
    true
}

/// The grammar's spaces and line breaks only (space, tab, CR, LF): what an edit given it removes or inserts nothing
/// for. Not a Unicode trim, which would also take U+FEFF and other spaces the grammar refuses.
fn is_blank(text: &str) -> bool {
    text.bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

/// JavaScript's \s: the code points String.prototype.trim removes.
fn is_js_space(c: char) -> bool {
    let cp = c as u32;
    (0x09..=0x0D).contains(&cp)
        || cp == 0x20
        || cp == 0xA0
        || cp == 0x1680
        || (0x2000..=0x200A).contains(&cp)
        || cp == 0x2028
        || cp == 0x2029
        || cp == 0x202F
        || cp == 0x205F
        || cp == 0x3000
        || cp == 0xFEFF
}

/// Whether trim() of the text is empty.
fn trims_empty(text: &str) -> bool {
    text.chars().all(is_js_space)
}

/// The leading run of spaces and tabs.
fn leading_blanks(text: &str) -> &str {
    let at = text
        .bytes()
        .position(|b| b != b' ' && b != b'\t')
        .unwrap_or(text.len());
    &text[..at]
}

/// The position of `offset` in `text`: line and column from 0, in bytes.
fn position_in(text: &str, offset: i64) -> SourcePosition {
    let at = offset.clamp(0, text.len() as i64) as usize;
    let mut line = 0;
    let mut line_start = 0;
    for (i, b) in text.as_bytes()[..at].iter().enumerate() {
        if *b == b'\n' {
            line += 1;
            line_start = i + 1;
        }
    }
    SourcePosition::new(at, line, at - line_start)
}

/// A zero-width diagnostic of `code` at `offset` of the text an edit was given.
fn diagnostic_at(given: &str, offset: i64, code: DiagnosticCode) -> Diagnostic {
    let position = position_in(given, offset);
    Diagnostic::new(
        code,
        describe(code, None),
        SourceSpan::new(position, position),
    )
}

fn bad_text(diagnostics: Vec<Diagnostic>) -> Error {
    BadTextError { diagnostics }.into()
}

// ---- what an edit splices in

/// A piece of an insert: text the edit adds, or the range [from, to) of the caller's text it copies.
enum Piece {
    Added(String),
    Given(i64, i64),
}

impl From<&str> for Piece {
    fn from(text: &str) -> Self {
        Piece::Added(text.to_string())
    }
}

impl From<String> for Piece {
    fn from(text: String) -> Self {
        Piece::Added(text)
    }
}

/// What an edit splices in: its text, the caller's text, and for each byte its offset there (-1: added), so a problem
/// in what the caller gave is located in the caller's text (spec 2.8).
struct Insert {
    text: String,
    given: String,
    origin: Vec<i64>,
}

impl Insert {
    fn of(given: &str, pieces: Vec<Piece>) -> Self {
        let mut out = Insert {
            text: String::new(),
            given: given.to_string(),
            origin: Vec::new(),
        };
        for piece in pieces {
            match piece {
                Piece::Added(added) => {
                    out.text.push_str(&added);
                    out.origin.extend(std::iter::repeat_n(-1, added.len()));
                }
                Piece::Given(from, to) => {
                    out.text.push_str(slice(given, from, to));
                    out.origin.extend(from..to.max(from));
                }
            }
        }
        out
    }

    /// The caller's text whole.
    fn whole(given: &str) -> Self {
        Insert::of(given, vec![Piece::Given(0, given.len() as i64)])
    }

    /// Where a document offset the splice starts at `from` lies in the caller's text, or -1 when it lies outside it.
    fn given_offset(&self, from: i64, offset: i64) -> i64 {
        let to = from + self.text.len() as i64;
        if offset >= from && offset < to {
            self.origin[(offset - from) as usize]
        } else {
            -1
        }
    }
}

// ---- token ranges of the current parse

type TokenSpan = (usize, usize);

/// A node's range without trailing spaces and line breaks.
fn trimmed(p: &Parsed, n: &Node) -> TokenSpan {
    let mut end = n.end();
    while end > n.start() + 1 && p.has(end - 1) && is_trivia(p.at(end - 1).kind) {
        end -= 1;
    }
    (n.start(), end)
}

fn offsets_of(p: &Parsed, range: TokenSpan) -> (i64, i64) {
    let (from, to) = p.offsets(range.0, range.1);
    (from as i64, to as i64)
}

/// The values inside a value, in text order: a list's items, a slice's or index's name and bounds.
fn inner_handles(v: &ValNode) -> Vec<ValId> {
    match v.kind {
        ValueKind::List => v.items.clone(),
        ValueKind::Slice => [v.name, v.start, v.end].into_iter().flatten().collect(),
        ValueKind::Index => [v.name, v.index].into_iter().flatten().collect(),
        _ => Vec::new(),
    }
}

// ---- the reconcile (spec 6.1)

/// A handle of a document's tree, by its arena and slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Handle {
    Statement(StmtId),
    Value(ValId),
    Parameter(VarId),
}

/// A handle's old token range, in offsets of the text before an edit.
#[derive(Clone, Copy)]
struct OldEntry {
    handle: Handle,
    start: i64,
    end: i64,
}

/// The replaced range in old offsets, and the length of what replaced it.
#[derive(Clone, Copy)]
struct EditRange {
    start: i64,
    end: i64,
    inserted: i64,
}

/// Matches the handles of a new parse to the old ones (document.ts Reconcile).
pub(crate) struct Reconcile {
    old: BTreeMap<String, OldEntry>,
    range: Option<EditRange>,
    keep: Option<Handle>,
    created: Vec<Handle>,
}

fn family_of(key: &str) -> char {
    key.chars().next().unwrap_or('\0')
}

impl Reconcile {
    fn new(
        old: BTreeMap<String, OldEntry>,
        range: Option<EditRange>,
        keep: Option<Handle>,
    ) -> Self {
        Reconcile {
            old,
            range,
            keep,
            created: Vec::new(),
        }
    }

    /// The old handle of `key` that the new parse's handle starting at `new_start` continues, or none.
    fn take(&mut self, key: &str, new_start: i64) -> Option<Handle> {
        let range = self.range?;
        let delta = range.inserted - (range.end - range.start);
        let old_start = if new_start < range.start {
            new_start
        } else if new_start >= range.start + range.inserted {
            new_start - delta
        } else if new_start == range.start {
            return self.at_start(key);
        } else {
            return self.kept_inside(key);
        };
        let found = format!("{key}@{old_start}");
        let entry = *self.old.get(&found)?;
        let outside = entry.end <= range.start || entry.start >= range.end;
        let contains = entry.start <= range.start
            && entry.end >= range.end
            && (entry.start < range.start || entry.end > range.end);
        if !outside && !contains {
            return None;
        }
        self.old.remove(&found);
        Some(entry.handle)
    }

    /// Handles left over: their tokens were replaced.
    fn leftovers(&self) -> Vec<Handle> {
        self.old.values().map(|e| e.handle).collect()
    }

    /// A handle starting where the replaced range starts: an old one of the same key whose tokens hold the range and
    /// more, else the one the edit keeps, of its family whatever its kind, else none.
    fn at_start(&mut self, key: &str) -> Option<Handle> {
        let range = self.range?;
        let found = format!("{key}@{}", range.start);
        if let Some(entry) = self.old.get(&found).copied() {
            if Some(entry.handle) != self.keep && range.end > range.start && entry.end > range.end {
                self.old.remove(&found);
                return Some(entry.handle);
            }
        }
        let keep = self.keep?;
        let (k, entry) = self.old.iter().find(|(_, e)| e.handle == keep)?;
        if family_of(k) != family_of(key) || entry.start != range.start {
            return None;
        }
        let k = k.clone();
        self.old.remove(&k);
        Some(keep)
    }

    /// A value built inside what replaced the range but not at its start: the value the edit keeps.
    fn kept_inside(&mut self, key: &str) -> Option<Handle> {
        let keep = self.keep?;
        if family_of(key) != 'v' {
            return None;
        }
        let (k, _) = self.old.iter().find(|(_, e)| e.handle == keep)?;
        if family_of(k) != 'v' {
            return None;
        }
        let k = k.clone();
        self.old.remove(&k);
        Some(keep)
    }
}

// ---- building the handle tree

fn statement_key(kind: StatementKind) -> String {
    format!("s:{}", kind.as_str())
}

fn value_key(kind: ValueKind) -> String {
    format!("v:{}", kind.as_str())
}

/// The handles currently in a document's tree, by reconcile key (document.ts entries).
fn entries_of(core: &Core, doc: DocId) -> BTreeMap<String, OldEntry> {
    let mut out = BTreeMap::new();
    let p = core.documents[doc].parsed.clone();
    let mut add = |key: String, handle: Handle, range: TokenSpan| {
        let (start, end) = offsets_of(&p, range);
        out.insert(format!("{key}@{start}"), OldEntry { handle, start, end });
    };
    let mut values: Vec<ValId> = Vec::new();
    let mut statements: Vec<StmtId> = core.blocks[core.documents[doc].block]
        .handles
        .iter()
        .rev()
        .copied()
        .collect();
    while let Some(s) = statements.pop() {
        let st = &core.statements[s];
        add(
            statement_key(st.kind),
            Handle::Statement(s),
            trimmed(&p, &st.tree),
        );
        values.extend(st.values.iter().rev());
        while let Some(v) = values.pop() {
            let node = &core.values[v];
            add(
                value_key(node.kind),
                Handle::Value(v),
                (node.vref.start, node.vref.end),
            );
            values.extend(inner_handles(node).into_iter().rev());
        }
        if st.kind == StatementKind::Snippet {
            for &param in &st.parameters {
                let token = core.variables[param].token;
                add(
                    "p".to_string(),
                    Handle::Parameter(param),
                    (token, token + 1),
                );
            }
        }
        if let Some(b) = st.block {
            statements.extend(core.blocks[b].handles.iter().rev());
        }
    }
    out
}

/// Builds a document's handle tree over its current parse (document.ts build).
struct Builder<'a> {
    core: &'a mut Core,
    doc: DocId,
    p: Arc<Parsed>,
    reconcile: &'a mut Reconcile,
}

impl Builder<'_> {
    fn build(&mut self) {
        let d = &mut self.core.documents[self.doc];
        d.statements_by_token.clear();
        d.values_by_token.clear();
        let block = d.block;
        let root = self.p.syntax.root().clone();
        let handles = self.block(&root, None, &[]);
        self.core.blocks[block].handles = handles;
    }

    fn block(
        &mut self,
        container: &Node,
        owner: Option<StmtId>,
        claimed: &[String],
    ) -> Vec<StmtId> {
        let nodes = statement_nodes(container);
        let shapes = block_shapes(&self.p, &nodes, &self.core.extension_names, claimed);
        nodes
            .iter()
            .zip(shapes)
            .map(|(n, s)| self.statement(n, &s, owner))
            .collect()
    }

    fn make_statement(&mut self, kind: StatementKind, tree: &Node) -> StmtId {
        let id = self.core.statements.len();
        self.core.statements.push(StmtNode {
            kind,
            doc: self.doc,
            tree: tree.clone(),
            parent: None,
            values: Vec::new(),
            block: None,
            parameters: Vec::new(),
            variable: None,
            detached: false,
        });
        if kind == StatementKind::Set {
            self.core.variables.push(VarNode {
                kind: VariableKind::Set,
                line: Some(id),
                token: 0,
                name: String::new(),
                detached: false,
            });
            self.core.statements[id].variable = Some(self.core.variables.len() - 1);
        }
        id
    }

    fn statement(&mut self, n: &Node, s: &Shape, owner: Option<StmtId>) -> StmtId {
        let kept = self
            .reconcile
            .take(&statement_key(s.kind), self.p.start_of(n.start()) as i64);
        let id = match kept {
            Some(Handle::Statement(id)) => id,
            _ => self.make_statement(s.kind, n),
        };
        if kept.is_none() {
            self.reconcile.created.push(Handle::Statement(id));
        }
        {
            let st = &mut self.core.statements[id];
            st.tree = n.clone();
            st.parent = owner;
            st.detached = false;
        }
        self.core.documents[self.doc]
            .statements_by_token
            .insert(n.start(), id);
        let a = (n.kind() == NodeKind::Directive).then(|| anatomy_of(&self.p, n));
        let kind = self.core.statements[id].kind;
        match kind {
            StatementKind::Directive | StatementKind::Extension => {
                let values = self.values(a.as_ref(), id, 0);
                self.core.statements[id].values = values;
                self.inner_block(id, a.as_ref(), &[]);
            }
            StatementKind::Set | StatementKind::Use => {
                let values = self.values(a.as_ref(), id, 1);
                let st = &mut self.core.statements[id];
                st.values = values;
                st.block = None;
            }
            StatementKind::Snippet => {
                self.core.statements[id].values.clear();
                self.core.statements[id].parameters.clear();
                let mut names = Vec::new();
                for token in parameter_tokens(&self.p, n) {
                    let kept = self.reconcile.take("p", self.p.start_of(token) as i64);
                    let parameter = match kept {
                        Some(Handle::Parameter(v)) => v,
                        _ => {
                            self.core.variables.push(VarNode {
                                kind: VariableKind::Parameter,
                                line: Some(id),
                                token,
                                name: String::new(),
                                detached: false,
                            });
                            self.core.variables.len() - 1
                        }
                    };
                    if kept.is_none() {
                        self.reconcile.created.push(Handle::Parameter(parameter));
                    }
                    let var = &mut self.core.variables[parameter];
                    var.token = token;
                    var.line = Some(id);
                    var.detached = false;
                    self.core.statements[id].parameters.push(parameter);
                    names.push(self.p.text_at(token)[1..].to_string());
                }
                self.inner_block(id, a.as_ref(), &names);
            }
            StatementKind::Unreadable => {
                let st = &mut self.core.statements[id];
                st.values.clear();
                st.block = None;
            }
        }
        id
    }

    fn values(&mut self, a: Option<&Anatomy>, statement: StmtId, skip: usize) -> Vec<ValId> {
        let Some(a) = a else {
            return Vec::new();
        };
        a.values
            .iter()
            .skip(skip)
            .map(|r| self.value(r, statement, None, ValueRole::Value))
            .collect()
    }

    fn inner_block(&mut self, id: StmtId, a: Option<&Anatomy>, claimed: &[String]) {
        let Some(block) = a.and_then(|a| a.block.clone()) else {
            self.core.statements[id].block = None;
            return;
        };
        let b = match self.core.statements[id].block {
            Some(b) => b,
            None => {
                self.core.blocks.push(BlockNode {
                    owner: Some(id),
                    doc: self.doc,
                    handles: Vec::new(),
                });
                let b = self.core.blocks.len() - 1;
                self.core.statements[id].block = Some(b);
                b
            }
        };
        let handles = self.block(&block, Some(id), claimed);
        self.core.blocks[b].handles = handles;
    }

    fn value(
        &mut self,
        r: &ValueRef,
        statement: StmtId,
        list: Option<ValId>,
        role: ValueRole,
    ) -> ValId {
        let kind = value_kind_of(&self.p, r);
        let kept = self
            .reconcile
            .take(&value_key(kind), self.p.start_of(r.start) as i64);
        let id = match kept {
            Some(Handle::Value(id)) => id,
            _ => {
                self.core.values.push(ValNode {
                    kind,
                    doc: self.doc,
                    vref: r.clone(),
                    statement,
                    list,
                    role,
                    items: Vec::new(),
                    name: None,
                    start: None,
                    end: None,
                    index: None,
                    detached: false,
                });
                self.core.values.len() - 1
            }
        };
        if kept.is_none() {
            self.reconcile.created.push(Handle::Value(id));
        }
        {
            let v = &mut self.core.values[id];
            if v.kind != kind {
                // A kept handle takes the new value's kind (spec 6.1), with no inner handles until they are built.
                v.kind = kind;
                v.items.clear();
                v.name = None;
                v.start = None;
                v.end = None;
                v.index = None;
            }
            v.vref = r.clone();
            v.statement = statement;
            v.list = list;
            v.role = role;
            v.detached = false;
        }
        // A slice and its name start at the same token: the index keeps the slice (its name is slice.name).
        if role != ValueRole::Name {
            self.core.documents[self.doc]
                .values_by_token
                .insert(r.start, id);
        }
        if kind == ValueKind::List && !r.is_token() {
            let items: Vec<ValId> = items_of(&self.p, r.tree.as_ref().unwrap())
                .iter()
                .map(|item| self.value(item, statement, Some(id), ValueRole::Value))
                .collect();
            self.core.values[id].items = items;
        } else if matches!(kind, ValueKind::Slice | ValueKind::Index) && !r.is_token() {
            let name = self.value(&ValueRef::token(r.start), statement, None, ValueRole::Name);
            self.core.values[id].name = Some(name);
            let inner: Vec<usize> = (r.start + 2..r.end - 1).collect();
            let tilde = inner
                .iter()
                .position(|&i| self.p.is(i, TokenKind::Tilde))
                .map_or(-1, |t| t as i64);
            let bound_at = |builder: &mut Self, at: i64| -> Option<ValId> {
                if at < 0 || at >= inner.len() as i64 {
                    return None;
                }
                let token = inner[at as usize];
                if builder.p.is(token, TokenKind::Integer)
                    || builder.p.is(token, TokenKind::Variable)
                {
                    Some(builder.value(&ValueRef::token(token), statement, None, ValueRole::Bound))
                } else {
                    None
                }
            };
            if kind == ValueKind::Index {
                let index = bound_at(self, 0);
                self.core.values[id].index = index;
            } else {
                let start = if tilde == 0 { None } else { bound_at(self, 0) };
                let end = if tilde + 1 < inner.len() as i64 {
                    bound_at(self, tilde + 1)
                } else {
                    None
                };
                self.core.values[id].start = start;
                self.core.values[id].end = end;
            }
        }
        id
    }
}

/// A new document over its text, its handles built (document.ts constructor).
pub(crate) fn make_document(core: &mut Core, path: String, text: Arc<str>) -> DocId {
    let parsed = Arc::new(parse_document(text.to_string()));
    let block = core.blocks.len();
    let doc = core.documents.len();
    core.blocks.push(BlockNode {
        owner: None,
        doc,
        handles: Vec::new(),
    });
    core.documents.push(DocNode {
        path: Arc::from(path),
        parsed: parsed.clone(),
        saved: text,
        block,
        statements_by_token: Default::default(),
        values_by_token: Default::default(),
    });
    let mut none = Reconcile::new(BTreeMap::new(), None, None);
    Builder {
        core,
        doc,
        p: parsed,
        reconcile: &mut none,
    }
    .build();
    doc
}

/// Re-parses a document's new text and reconciles its handles; leftovers are detached. Returns the handles made.
fn adopt(core: &mut Core, doc: DocId, parsed: Parsed, mut reconcile: Reconcile) -> Vec<Handle> {
    let parsed = Arc::new(parsed);
    core.documents[doc].parsed = parsed.clone();
    Builder {
        core,
        doc,
        p: parsed,
        reconcile: &mut reconcile,
    }
    .build();
    for left in reconcile.leftovers() {
        match left {
            Handle::Statement(s) => core.statements[s].detached = true,
            Handle::Value(v) => core.values[v].detached = true,
            Handle::Parameter(p) => core.variables[p].detached = true,
        }
    }
    reconcile.created
}

/// replace_with_text of a document: the text whole, unchecked; every handle is new.
pub(crate) fn replace_document(core: &mut Core, doc: DocId, text: &str) {
    let none = Reconcile::new(entries_of(core, doc), None, None);
    adopt(core, doc, parse_document(text.to_string()), none);
}

// ---- the nesting limit an edit refuses (E2010)

/// E2010 when the spliced text nests past MAX_NESTING (spec 2.5, 2.8): the edit is refused, so no edit wipes a
/// document's tree. Placed at the bracket of the caller's text that opens the level past the limit, or at 0:0 when
/// that bracket is not in what it gave.
fn nesting_problem(p: &Parsed, from: i64, ins: &Insert) -> Option<Diagnostic> {
    let deep = p
        .syntax
        .diagnostics()
        .iter()
        .find(|d| d.code() == DiagnosticCode::NestingTooDeep)?;
    let origin = ins.given_offset(from, deep.span().start().offset() as i64);
    if origin < 0 {
        return Some(diagnostic_at(&ins.given, 0, deep.code()));
    }
    Some(Diagnostic::new(
        deep.code(),
        deep.message(),
        SourceSpan::new(
            position_in(&ins.given, origin),
            position_in(&ins.given, origin + 1),
        ),
    ))
}

// ---- the text-alone rules an edit refuses (E5002, E5005, E5009 to E5011)

/// Whether a fault is one of the text-alone rules an edit refuses (E5002, E5005, E5009 to E5011; spec 2.8).
fn is_text_alone(fault: &ShapeFault) -> bool {
    fault.code != DiagnosticCode::UnknownExtension
}

/// The text-alone rules a spliced text would break, on the statements the splice touches: located in the caller's
/// text when the problem lies in what it gave (spec 2.8), else at 0:0.
fn rule_problems(
    p: &Parsed,
    extensions: &BTreeSet<String>,
    from: i64,
    ins: &Insert,
) -> Vec<Diagnostic> {
    let mut rules = Rules {
        p,
        extensions,
        from,
        to: from + ins.text.len() as i64,
        ins,
        out: Vec::new(),
    };
    rules.visit(p.syntax.root(), &[], &BTreeSet::new());
    rules.out
}

/// One run of the text-alone rules: what the splice covers, and what it found.
struct Rules<'a> {
    p: &'a Parsed,
    extensions: &'a BTreeSet<String>,
    from: i64,
    to: i64,
    ins: &'a Insert,
    out: Vec<Diagnostic>,
}

impl Rules<'_> {
    fn overlaps(&self, s: i64, e: i64) -> bool {
        if self.from == self.to {
            s < self.from && e > self.from
        } else {
            s < self.to && e > self.from
        }
    }

    fn touches(&self, n: &Node) -> bool {
        let span = self.p.span_of(n.start(), n.end());
        self.overlaps(span.start().offset() as i64, span.end().offset() as i64)
    }

    /// One block's statements in order, each one's own block right after it (the expansion's nesting is bounded by
    /// MAX_NESTING, which the parse enforces, so the recursion is too).
    fn visit(&mut self, container: &Node, claimed: &[String], touched_claims: &BTreeSet<String>) {
        let p = self.p;
        let nodes = statement_nodes(container);
        let shapes = block_shapes(p, &nodes, self.extensions, claimed);
        for (i, (n, s)) in nodes.iter().zip(&shapes).enumerate() {
            if let Some(fault) = s.fault.as_ref().filter(|f| is_text_alone(f)) {
                let code = fault.code;
                let mut involved = self.touches(n);
                if !involved
                    && (code == DiagnosticCode::VariableSetTwice
                        || code == DiagnosticCode::SnippetDefinedTwice)
                {
                    let name = fault.detail.strip_prefix('$').unwrap_or(&fault.detail);
                    involved =
                        code == DiagnosticCode::VariableSetTwice && touched_claims.contains(name);
                    let mut j = 0;
                    while j < i && !involved {
                        involved =
                            self.touches(&nodes[j]) && shapes[j].claims.as_deref() == Some(name);
                        j += 1;
                    }
                }
                if involved {
                    let origin = self
                        .ins
                        .given_offset(self.from, fault.span.start().offset() as i64);
                    self.out
                        .push(diagnostic_at(&self.ins.given, origin.max(0), fault.code));
                }
            }
            if n.kind() != NodeKind::Directive {
                continue;
            }
            let a = anatomy_of(p, n);
            let Some(block) = a.block else { continue };
            if s.kind == StatementKind::Unreadable {
                continue;
            }
            let params = if s.kind == StatementKind::Snippet {
                parameter_tokens(p, n)
            } else {
                Vec::new()
            };
            let mut names = Vec::new();
            let mut touched = BTreeSet::new();
            for t in params {
                let name = p.text_at(t)[1..].to_string();
                let token = p.at(t);
                if self.overlaps(token.start as i64, token.end as i64) {
                    touched.insert(name.clone());
                }
                names.push(name);
            }
            self.visit(&block, &names, &touched);
        }
    }
}

// ---- edits (spec 6.4 to 6.7)

/// Replaces the offsets [start, end) with `ins`, after `given` (the entry rule's diagnostics, in the caller's text)
/// and the text-alone rules found nothing wrong; then re-parses and reconciles. Returns the handles made for the
/// inserted text. A bad text error changes nothing.
fn splice(
    core: &mut Core,
    doc: DocId,
    start: i64,
    end: i64,
    ins: &Insert,
    given: Vec<Diagnostic>,
    keep: Option<Handle>,
) -> Result<Vec<Handle>, Error> {
    if !given.is_empty() {
        return Err(bad_text(given));
    }
    let current = &core.documents[doc].parsed.text;
    let mut text = slice(current, 0, start).to_string();
    text.push_str(&ins.text);
    text.push_str(slice(current, end, current.len() as i64));
    let parsed = parse_document(text);
    if let Some(deep) = nesting_problem(&parsed, start, ins) {
        return Err(bad_text(vec![deep]));
    }
    let rules = rule_problems(&parsed, &core.extension_names, start, ins);
    if !rules.is_empty() {
        return Err(bad_text(rules));
    }
    let reconcile = Reconcile::new(
        entries_of(core, doc),
        Some(EditRange {
            start,
            end,
            inserted: ins.text.len() as i64,
        }),
        keep,
    );
    Ok(adopt(core, doc, parsed, reconcile))
}

fn diagnostics_of(p: &Parsed) -> Vec<Diagnostic> {
    p.syntax.diagnostics().to_vec()
}

/// The line break a document uses: its first, else \n.
fn line_break(core: &Core, doc: DocId) -> &'static str {
    let text = &core.documents[doc].parsed.text;
    match text.find('\n') {
        Some(at) if at > 0 && text.as_bytes()[at - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// The leading whitespace of the line holding `offset`.
fn indentation_at(core: &Core, doc: DocId, offset: i64) -> String {
    let text = &core.documents[doc].parsed.text;
    let line_start = last_index_of(text, b'\n', offset - 1) + 1;
    leading_blanks(slice(text, line_start, text.len() as i64)).to_string()
}

/// The document's indentation unit: the leading whitespace of its first indented line, else four spaces (D14).
fn indentation_unit(core: &Core, doc: DocId) -> String {
    let text = core.documents[doc].parsed.text.as_str();
    let mut line = 0;
    while line <= text.len() {
        let run = leading_blanks(&text[line..]);
        let next = line + run.len();
        if !run.is_empty() && next < text.len() {
            let c = text[next..].chars().next().unwrap();
            if !is_js_space(c) {
                return run.to_string();
            }
        }
        match text[line..].find(['\n', '\r']) {
            Some(at) => line = line + at + 1,
            None => break,
        }
    }
    "    ".to_string()
}

/// The range a removal of [start, end) deletes: whole lines when nothing else is on them, else one space more.
fn removal_range(core: &Core, doc: DocId, start: i64, end: i64) -> (i64, i64) {
    let text = core.documents[doc].parsed.text.as_str();
    let size = text.len() as i64;
    let line_start = last_index_of(text, b'\n', start - 1) + 1;
    let newline = index_of(text, b'\n', end);
    let line_end = if newline < 0 { size } else { newline };
    let before = slice(text, line_start, start);
    let mut after = slice(text, end, line_end);
    if let Some(stripped) = after.strip_suffix('\r') {
        after = stripped;
    }
    if only_blanks(before, true) && only_blanks(after, false) {
        let bomless = if line_start == 0 && text.starts_with(BOM) {
            BOM.len() as i64
        } else {
            0
        };
        return (
            line_start + bomless,
            if newline < 0 { size } else { newline + 1 },
        );
    }
    let blank_at =
        |i: i64| i >= 0 && i < size && matches!(text.as_bytes()[i as usize], b' ' | b'\t');
    if blank_at(end) {
        return (start, end + 1);
    }
    if start > 0 && blank_at(start - 1) {
        return (start - 1, end);
    }
    (start, end)
}

/// remove() of a statement (spec 6.4): its owned span, and its lines when nothing else is on them.
pub(crate) fn remove_statement(core: &mut Core, s: StmtId) -> Result<(), Error> {
    let doc = core.statements[s].doc;
    let (start, end) = {
        let p = &core.documents[doc].parsed;
        offsets_of(p, owned_range(p, &core.statements[s].tree))
    };
    let (from, to) = removal_range(core, doc, start, end);
    splice(core, doc, from, to, &Insert::whole(""), Vec::new(), None)?;
    Ok(())
}

/// The given statements text with its common indentation removed and later lines prefixed with `indentation`, as
/// pieces of an insert (each line keeps its place in the given text, for spec 2.8's locations).
fn reindent(core: &Core, doc: DocId, text: &str, indentation: &str) -> Vec<Piece> {
    let bytes = text.as_bytes();
    // Leading blank lines.
    let mut lead = 0;
    loop {
        let mut k = lead;
        while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
            k += 1;
        }
        if k + 1 < bytes.len() && bytes[k] == b'\r' && bytes[k + 1] == b'\n' {
            lead = k + 2;
        } else if k < bytes.len() && bytes[k] == b'\n' {
            lead = k + 1;
        } else {
            break;
        }
    }
    let rest = &text[lead..];
    let rb = rest.as_bytes();
    // Trailing line breaks and the blanks after them.
    let mut body_end = rest.len();
    let mut at = rest.len();
    loop {
        let mut k = at;
        while k > 0 && (rb[k - 1] == b' ' || rb[k - 1] == b'\t') {
            k -= 1;
        }
        if k > 0 && rb[k - 1] == b'\n' {
            k -= 1;
            if k > 0 && rb[k - 1] == b'\r' {
                k -= 1;
            }
            at = k;
            body_end = k;
        } else {
            break;
        }
    }
    let body = &rest[..body_end];
    let bb = body.as_bytes();
    let mut lines: Vec<(&str, i64)> = Vec::new();
    let mut from = 0;
    for i in 0..bb.len() {
        if bb[i] != b'\n' {
            continue;
        }
        let matched = if i > 0 && bb[i - 1] == b'\r' {
            i - 1
        } else {
            i
        };
        if matched < from {
            continue;
        }
        lines.push((&body[from..matched], (lead + from) as i64));
        from = i + 1;
    }
    lines.push((&body[from..], (lead + from) as i64));
    let common = lines
        .iter()
        .filter(|(l, _)| !trims_empty(l))
        .map(|(l, _)| leading_blanks(l).len() as i64)
        .min()
        .unwrap_or(i64::MAX);
    let eol = line_break(core, doc);
    let mut pieces = Vec::new();
    for (i, (l, at)) in lines.iter().enumerate() {
        if i > 0 {
            pieces.push(Piece::from(eol));
        }
        if i > 0 && trims_empty(l) {
            continue;
        }
        if i > 0 {
            pieces.push(Piece::from(indentation));
        }
        let length = l.len() as i64;
        pieces.push(Piece::Given(at + common.min(length), at + length));
    }
    pieces
}

/// The statements among the created handles whose parent is `owner`.
fn created_statements(core: &Core, created: &[Handle], owner: Option<StmtId>) -> Vec<StmtId> {
    created
        .iter()
        .filter_map(|h| match *h {
            Handle::Statement(s) if core.statements[s].parent == owner => Some(s),
            _ => None,
        })
        .collect()
}

/// replace_with_text of a statement: zero or more statements, indented as it is.
pub(crate) fn replace_statement(
    core: &mut Core,
    s: StmtId,
    text: &str,
) -> Result<Vec<StmtId>, Error> {
    let doc = core.statements[s].doc;
    let given = diagnostics_of(&parse_entry(text, Entry::StatementsText));
    if is_blank(text) {
        if !given.is_empty() {
            return Err(bad_text(given));
        }
        remove_statement(core, s)?;
        return Ok(Vec::new());
    }
    let (start, end) = {
        let p = &core.documents[doc].parsed;
        offsets_of(p, owned_range(p, &core.statements[s].tree))
    };
    let indentation = indentation_at(core, doc, start);
    let ins = Insert::of(text, reindent(core, doc, text, &indentation));
    let owner = core.statements[s].parent;
    let created = splice(core, doc, start, end, &ins, given, None)?;
    Ok(created_statements(core, &created, owner))
}

/// insert_statements (spec 6.5): the text's lines, common indentation removed, each prefixed with the siblings'
/// indentation (in an empty block: the parent's line indentation plus the document's unit), on lines of their own
/// before handles[index] (its owned comments stay with it), or after the last statement.
pub(crate) fn insert_statements(
    core: &mut Core,
    block: BlockId,
    index: usize,
    text: &str,
) -> Result<Vec<StmtId>, Error> {
    let doc = core.blocks[block].doc;
    let owner = core.blocks[block].owner;
    let given = diagnostics_of(&parse_entry(text, Entry::StatementsText));
    if is_blank(text) {
        if !given.is_empty() {
            return Err(bad_text(given));
        }
        return Ok(Vec::new());
    }
    let eol = line_break(core, doc);
    let p = core.documents[doc].parsed.clone();
    let current = p.text.as_str();
    let items = core.blocks[block].handles.clone();
    let lines = |indentation: &str| -> Vec<Piece> {
        let mut out = vec![Piece::from(indentation)];
        out.extend(reindent(core, doc, text, indentation));
        out
    };
    let at;
    let mut pieces: Vec<Piece>;
    if !items.is_empty() {
        let first = offsets_of(&p, owned_range(&p, &core.statements[items[0]].tree)).0;
        let indentation = indentation_at(core, doc, first);
        if index < items.len() {
            let start = offsets_of(&p, owned_range(&p, &core.statements[items[index]].tree)).0;
            let line_start = last_index_of(current, b'\n', start - 1) + 1;
            if only_blanks(slice(current, line_start, start), true) {
                // On lines of their own before the target's line (a BOM stays first).
                at = line_start
                    + if line_start == 0 && current.starts_with(BOM) {
                        BOM.len() as i64
                    } else {
                        0
                    };
                pieces = lines(&indentation);
                pieces.push(Piece::from(eol));
            } else {
                // The target shares its line with an earlier statement: the new lines go between them.
                at = start;
                pieces = reindent(core, doc, text, &indentation);
                pieces.push(Piece::from(eol));
                pieces.push(Piece::from(indentation_at(core, doc, start)));
            }
        } else {
            at = offsets_of(
                &p,
                owned_range(&p, &core.statements[*items.last().unwrap()].tree),
            )
            .1;
            pieces = vec![Piece::from(eol)];
            pieces.extend(lines(&indentation));
        }
    } else if let Some(owner) = owner {
        let tree = core.statements[owner].tree.clone();
        let node = anatomy_of(&p, &tree)
            .block
            .expect("a block's owner has a block");
        let open = p.at(node.start()).end as i64;
        let close = p.at(node.end() - 1).start as i64;
        let parent_indentation =
            indentation_at(core, doc, offsets_of(&p, (tree.start(), tree.end())).0);
        let indentation = format!("{parent_indentation}{}", indentation_unit(core, doc));
        if is_blank(slice(current, open, close)) {
            // {} (or only whitespace between): {, the lines, the parent's indentation, }.
            let mut pieces = vec![Piece::from(eol)];
            pieces.extend(lines(&indentation));
            pieces.push(Piece::from(eol));
            pieces.push(Piece::from(parent_indentation));
            let ins = Insert::of(text, pieces);
            let created = splice(core, doc, open, close, &ins, given, None)?;
            return Ok(created_statements(core, &created, Some(owner)));
        }
        // Only comments inside: the lines go before the } line.
        let line_start = last_index_of(current, b'\n', close - 1) + 1;
        if only_blanks(slice(current, line_start, close), false) {
            at = line_start;
            pieces = lines(&indentation);
            pieces.push(Piece::from(eol));
        } else {
            at = close;
            pieces = vec![Piece::from(eol)];
            pieces.extend(lines(&indentation));
            pieces.push(Piece::from(eol));
            pieces.push(Piece::from(parent_indentation));
        }
    } else {
        // An empty document: at its end, on lines of their own.
        at = current.len() as i64;
        let open = if current.is_empty() || current.ends_with('\n') {
            ""
        } else {
            eol
        };
        pieces = vec![Piece::from(open)];
        pieces.extend(lines(""));
        pieces.push(Piece::from(eol));
    }
    let ins = Insert::of(text, pieces);
    let created = splice(core, doc, at, at, &ins, given, None)?;
    Ok(created_statements(core, &created, owner))
}

/// rename of a directive: its name token. A bad name is a misuse error (checked by the caller); the statement keeps
/// its handle.
pub(crate) fn rename_statement(core: &mut Core, s: StmtId, name: &str) -> Result<(), Error> {
    let doc = core.statements[s].doc;
    let token = core.documents[doc]
        .parsed
        .at(core.statements[s].tree.start())
        .clone();
    splice(
        core,
        doc,
        token.start as i64,
        token.end as i64,
        &Insert::whole(name),
        Vec::new(),
        Some(Handle::Statement(s)),
    )?;
    Ok(())
}

/// rename of a set variable or a parameter: its $name token only. A second set of the name in its block is E5002, by
/// the text-alone rules. The variable keeps its handle.
pub(crate) fn rename_variable(core: &mut Core, v: VarId, name: &str) -> Result<(), Error> {
    let var = &core.variables[v];
    let line = var.line.expect("a set variable or a parameter has a line");
    let keep = if var.kind == VariableKind::Set {
        Handle::Statement(line)
    } else {
        Handle::Parameter(v)
    };
    let doc = core.statements[line].doc;
    let token = core.variable_token(v);
    let at = core.documents[doc].parsed.at(token).clone();
    let ins = Insert::of(
        name,
        vec![Piece::from("$"), Piece::Given(0, name.len() as i64)],
    );
    splice(
        core,
        doc,
        at.start as i64,
        at.end as i64,
        &ins,
        Vec::new(),
        Some(keep),
    )?;
    Ok(())
}

/// The offsets [start, end) of a value's tokens.
fn value_offsets(core: &Core, v: ValId) -> (i64, i64) {
    let node = &core.values[v];
    offsets_of(
        &core.documents[node.doc].parsed,
        (node.vref.start, node.vref.end),
    )
}

/// set of a statement's values (spec 6.5): first value to last; with none, after token `after`. A text that holds no
/// value must be empty: set("") clears the values, set("# c\n") is E2001 at 0:0.
pub(crate) fn replace_values(
    core: &mut Core,
    s: StmtId,
    after: usize,
    text: &str,
) -> Result<(), Error> {
    let doc = core.statements[s].doc;
    let syntax = parse_entry(text, Entry::ValuesText);
    let given = diagnostics_of(&syntax);
    if given.is_empty() && !text.is_empty() && values_of(&syntax).is_empty() {
        return Err(bad_text(vec![diagnostic_at(
            text,
            0,
            DiagnosticCode::UnexpectedToken,
        )]));
    }
    let p = core.documents[doc].parsed.clone();
    let values = core.statements[s].values.clone();
    let (Some(&first), Some(&last)) = (values.first(), values.last()) else {
        if text.is_empty() {
            return Ok(());
        }
        let offset = if p.has(after) {
            p.at(after).end as i64
        } else {
            0
        };
        let ins = Insert::of(
            text,
            vec![Piece::from(" "), Piece::Given(0, text.len() as i64)],
        );
        splice(core, doc, offset, offset, &ins, given, None)?;
        return Ok(());
    };
    let start = value_offsets(core, first).0;
    let end = value_offsets(core, last).1;
    if text.is_empty() {
        let mut from = core.values[first].vref.start as i64;
        while p.is_at((from - 1) as isize, TokenKind::Space) {
            from -= 1;
        }
        let from = if p.has(from as usize) {
            p.at(from as usize).start as i64
        } else {
            start
        };
        splice(core, doc, from, end, &Insert::whole(""), given, None)?;
        return Ok(());
    }
    splice(core, doc, start, end, &Insert::whole(text), given, None)?;
    Ok(())
}

/// A value's set (spec 6.1, 6.6): exactly one value (valueText; a bound boundText, a slice's name sliceNameText), in
/// place of this one, keeping its handle, which takes the new value's kind.
pub(crate) fn set_value(core: &mut Core, v: ValId, text: &str) -> Result<(), Error> {
    let rule = match core.values[v].role {
        ValueRole::Bound => Entry::BoundText,
        ValueRole::Name => Entry::SliceNameText,
        ValueRole::Value => Entry::ValueText,
    };
    let given = diagnostics_of(&parse_entry(text, rule));
    let (start, end) = value_offsets(core, v);
    let doc = core.values[v].doc;
    splice(
        core,
        doc,
        start,
        end,
        &Insert::whole(text),
        given,
        Some(Handle::Value(v)),
    )?;
    Ok(())
}

/// Whether a bound is its slice's or index's only one (b[1], x[0~]): removing it leaves no bound (spec 6.6).
fn is_only_bound(core: &Core, bound: ValId) -> bool {
    let node = &core.values[bound];
    let p = &core.documents[node.doc].parsed;
    let mut open = node.vref.start;
    while open > 0 && !p.is(open, TokenKind::Lbrack) {
        open -= 1;
    }
    let mut bounds = 0;
    let mut i = open + 1;
    while i < p.tokens.len() && !p.is(i, TokenKind::Rbrack) {
        if p.is(i, TokenKind::Integer) || p.is(i, TokenKind::Variable) {
            bounds += 1;
        }
        i += 1;
    }
    bounds <= 1
}

/// remove() of a value (spec 6.6): with the space before it. In a list, the item and its comma only (the one after
/// it, else the one before it); comments and line breaks between them stay, and a line left empty goes.
///
/// # Panics
/// For a slice's or index's name, or its only bound (a misuse error).
pub(crate) fn remove_value(core: &mut Core, v: ValId) -> Result<(), Error> {
    let node = core.values[v].clone();
    if node.role == ValueRole::Name || (node.role == ValueRole::Bound && is_only_bound(core, v)) {
        misuse(
            "remove(): a slice's or index's name, and its only bound, cannot be removed: set it, or remove the slice"
                .to_string(),
        );
    }
    let doc = node.doc;
    let p = core.documents[doc].parsed.clone();
    let current = p.text.as_str();
    let (start, end) = value_offsets(core, v);
    if node.list.is_some() {
        let skipped = |i: i64| {
            p.is_at(i as isize, TokenKind::Space)
                || p.is_at(i as isize, TokenKind::Newline)
                || p.is_at(i as isize, TokenKind::Comment)
        };
        let first = node.vref.start as i64;
        let last = node.vref.end as i64 - 1;
        let mut after = last + 1;
        while skipped(after) {
            after += 1;
        }
        if p.is_at(after as isize, TokenKind::Comma) {
            let comma = p.at(after as usize);
            let comma_end = comma.end as i64;
            let between = slice(current, end, comma.start as i64);
            if only_blanks(between, false) {
                let (from, to) = removal_range(core, doc, start, comma_end);
                splice(core, doc, from, to, &Insert::whole(""), Vec::new(), None)?;
            } else {
                let kept = &between[leading_blanks(between).len()..];
                splice(
                    core,
                    doc,
                    start,
                    comma_end,
                    &Insert::whole(kept),
                    Vec::new(),
                    None,
                )?;
            }
            return Ok(());
        }
        let mut before = first - 1;
        while skipped(before) {
            before -= 1;
        }
        if p.is_at(before as isize, TokenKind::Comma) {
            let comma = p.at(before as usize);
            let comma_start = comma.start as i64;
            let mut between = slice(current, comma.end as i64, start);
            if only_blanks(between, false) {
                between = "";
            } else {
                between = between.trim_end_matches([' ', '\t']);
            }
            splice(
                core,
                doc,
                comma_start,
                end,
                &Insert::whole(between),
                Vec::new(),
                None,
            )?;
            return Ok(());
        }
        splice(core, doc, start, end, &Insert::whole(""), Vec::new(), None)?;
        return Ok(());
    }
    let mut from = node.vref.start as i64;
    while p.is_at((from - 1) as isize, TokenKind::Space) {
        from -= 1;
    }
    let from = if p.has(from as usize) {
        p.at(from as usize).start as i64
    } else {
        start
    };
    splice(core, doc, from, end, &Insert::whole(""), Vec::new(), None)?;
    Ok(())
}

/// replace_with_text of a value, checked with the entry rule for where it stands (spec 2.8): boundText for a slice
/// bound, itemsText for a list item, else valuesText.
pub(crate) fn replace_value(core: &mut Core, v: ValId, text: &str) -> Result<Vec<ValId>, Error> {
    let node = core.values[v].clone();
    let rule = match node.role {
        ValueRole::Bound => Entry::BoundText,
        ValueRole::Name => Entry::SliceNameText,
        ValueRole::Value if node.list.is_some() => Entry::ItemsText,
        ValueRole::Value => Entry::ValuesText,
    };
    let given = diagnostics_of(&parse_entry(text, rule));
    if node.role != ValueRole::Value && !given.is_empty() {
        return Err(bad_text(given));
    }
    if is_blank(text) {
        if !given.is_empty() {
            return Err(bad_text(given));
        }
        remove_value(core, v)?;
        return Ok(Vec::new());
    }
    let (start, end) = value_offsets(core, v);
    let created = splice(
        core,
        node.doc,
        start,
        end,
        &Insert::whole(text),
        given,
        None,
    )?;
    Ok(created
        .into_iter()
        .filter_map(|h| match h {
            Handle::Value(made) => {
                let m = &core.values[made];
                (m.list == node.list && m.statement == node.statement && m.role == node.role)
                    .then_some(made)
            }
            _ => None,
        })
        .collect())
}

// ---- where statements stand

/// The block holding a statement: its parent's, or its document's top level.
pub(crate) fn containing_block(core: &Core, s: StmtId) -> BlockId {
    let node = &core.statements[s];
    match node.parent.and_then(|p| core.statements[p].block) {
        Some(b) => b,
        None => core.documents[node.doc].block,
    }
}

/// A statement's index in its containing block.
pub(crate) fn position_of(core: &Core, block: BlockId, s: StmtId) -> usize {
    core.blocks[block]
        .handles
        .iter()
        .position(|&x| x == s)
        .expect("a live statement is in its block")
}
