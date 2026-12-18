//! The binding: one derivation of the graph's current texts, overrides and read ledger. It walks the copies (the root,
//! then each include and use spliced in place), decides per copy what each $name and use reads, and expands written
//! values for the extension lines and for the expansion: the one home of the name-lookup rule (spec/expansion.md).
//! A port of the C++ binding's written/bind.hpp. Package-internal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::api::{
    statement_of_keyword, DiagnosticCode, NodeKind, Severity, StatementKind, StepKind, TokenKind,
    UnreadableReason, ValueKind, MAX_DEPTH, MAX_DIRECTIVES, MAX_EXPANDED_NESTING,
};
use crate::diagnostic::describe;
use crate::error::Error;
use crate::io::has_glob;
use crate::position::SourceSpan;
use crate::rules;
use crate::shared::{
    Code, DirectiveOrigin, LocatedDiagnostic, Origin, Override, Place, PlaceOrOverride, Step,
};
use crate::syntax::parse::Entry;
use crate::syntax::Node;
use crate::written::core::*;
use crate::written::{ExpandedValue, ExtensionFailure, ExtensionUse};

pub(crate) type ExpId = usize;
pub(crate) type CopyId = usize;
pub(crate) type EdgeId = usize;
pub(crate) type ResId = usize;

/// One value after expansion: kind, canonical text, origin and links.
#[derive(Clone, Debug)]
pub(crate) struct ExpNode {
    pub kind: ValueKind,
    pub text: String,
    pub value: String,
    pub items: Vec<ExpId>,
    pub name: String,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub index: i64,
    pub origin: Origin,
    pub definition: Option<ValId>,
    pub chain: Vec<ResId>,
}

/// What an expanded value holds, by kind.
#[derive(Clone, Debug, Default)]
struct ExpData {
    kind: Option<ValueKind>,
    value: String,
    items: Vec<ExpId>,
    name: String,
    start: Option<i64>,
    end: Option<i64>,
    index: i64,
}

/// One copy of a statement: the statement, and the steps that brought it there.
#[derive(Clone, Debug)]
pub(crate) struct CopyNode {
    pub statement: StmtId,
    pub via: Vec<Step>,
}

#[derive(Clone, Debug)]
pub(crate) struct EdgeNode {
    pub copy: CopyId,
    pub specs: Vec<String>,
    pub targets: Vec<String>,
}

/// What a resolution picked: a variable (a reference's) or a snippet line (a use line's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Winner {
    Variable(VarId),
    Snippet(StmtId),
}

#[derive(Clone, Debug)]
pub(crate) struct ResNode {
    pub copy: CopyId,
    pub winner: Option<Winner>,
    pub shadowed: Vec<Winner>,
    pub reference: Option<ValId>,
    pub values: Vec<ValId>,
}

/// What one container holds at one copy, in walk order.
#[derive(Clone, Debug)]
pub(crate) struct BoundItem {
    pub directive: bool,
    pub copy: CopyId,
    pub has_children: bool,
    pub children: Vec<BoundItem>,
    pub reason: UnreadableReason,
}

/// What an unread edge still needs from the source: specs to resolve, or paths to read.
#[derive(Clone, Debug)]
pub(crate) struct ReadNeed {
    pub resolve: bool,
    pub parent_path: String,
    pub specs: Vec<String>,
    pub paths: Vec<String>,
}

/// One derivation of the graph's texts, overrides and read ledger.
#[derive(Default)]
pub(crate) struct Binding {
    pub items: Vec<BoundItem>,
    pub copies: Vec<CopyNode>,
    pub edges: Vec<EdgeNode>,
    pub unread: Vec<EdgeId>,
    pub diagnostics: Vec<LocatedDiagnostic>,
    pub needs: HashMap<EdgeId, ReadNeed>,
    pub copies_of: HashMap<StmtId, Vec<CopyId>>,
    pub by_reference: HashMap<ValId, Vec<ResId>>,
    pub resolutions: Vec<ResNode>,
    /// The reference resolutions, in the order made (use lines' resolutions are not among them).
    pub reference_resolutions: Vec<ResId>,
    pub by_use: HashMap<StmtId, Vec<ResId>>,
    pub expanded: HashMap<CopyId, HashMap<ValId, Vec<ExpId>>>,
    pub exp: Vec<ExpNode>,
}

/// The canonical text of a value (spec 2.9).
fn canonical_text_of(data: &ExpData, exp: &[ExpNode]) -> String {
    match data.kind.unwrap_or(ValueKind::Word) {
        ValueKind::String => rules::canonical_string(&data.value),
        ValueKind::List => {
            let texts: Vec<&str> = data.items.iter().map(|&i| exp[i].text.as_str()).collect();
            format!("[{}]", texts.join(", "))
        }
        ValueKind::Slice => rules::canonical_slice(&data.name, data.start, data.end),
        ValueKind::Index => rules::canonical_index(&data.name, data.index),
        _ => data.value.clone(),
    }
}

fn make_expanded(
    exp: &mut Vec<ExpNode>,
    data: ExpData,
    origin: Origin,
    definition: Option<ValId>,
    chain: Vec<ResId>,
) -> ExpId {
    let text = canonical_text_of(&data, exp);
    exp.push(ExpNode {
        kind: data.kind.unwrap_or(ValueKind::Word),
        text,
        value: data.value,
        items: data.items,
        name: data.name,
        start: data.start,
        end: data.end,
        index: data.index,
        origin,
        definition,
        chain,
    });
    exp.len() - 1
}

/// The same value having travelled further: the last `drop` steps of its origin (and each list item's) replaced by
/// `append`, and `resolution` (when given) leading its chain. A loop, not a recursion.
fn rebase(
    exp: &mut Vec<ExpNode>,
    value: ExpId,
    drop: usize,
    append: &[Step],
    resolution: Option<ResId>,
) -> ExpId {
    let mut made: Vec<ExpId> = Vec::new();
    let mut stack: Vec<(ExpId, bool)> = vec![(value, false)];
    while let Some((at, items_made)) = stack.pop() {
        if !exp[at].items.is_empty() && !items_made {
            stack.push((at, true));
            for &item in exp[at].items.iter().rev() {
                stack.push((item, false));
            }
            continue;
        }
        let node = &exp[at];
        let old = node.origin.via();
        let mut via: Vec<Step> = old[..old.len() - drop].to_vec();
        via.extend_from_slice(append);
        let first = made.len() - node.items.len();
        let items: Vec<ExpId> = made.drain(first..).collect();
        let data = ExpData {
            kind: Some(node.kind),
            value: node.value.clone(),
            items,
            name: node.name.clone(),
            start: node.start,
            end: node.end,
            index: node.index,
        };
        let mut chain: Vec<ResId> = resolution.into_iter().collect();
        chain.extend_from_slice(&node.chain);
        let origin = Origin::new(node.origin.place().clone(), via);
        let definition = node.definition;
        made.push(make_expanded(exp, data, origin, definition, chain));
    }
    made[0]
}

// ---- problems

/// Why a statement cannot be read at a copy; `diagnostic` is absent when the problem is already one of a document's
/// syntax diagnostics. `value`: a problem with one of a directive's values.
#[derive(Clone, Debug)]
pub(crate) struct Problem {
    reason: UnreadableReason,
    diagnostic: Option<LocatedDiagnostic>,
    value: bool,
}

type Failure = Option<Problem>;

fn located_diagnostic(
    code: DiagnosticCode,
    place: Place,
    via: &[Step],
    detail: Option<&str>,
) -> LocatedDiagnostic {
    LocatedDiagnostic::new(
        Code::Knobly(code),
        describe(code, detail),
        place,
        via.to_vec(),
    )
}

/// A statement's problem with knobly's code: its message and its unreadable reason, from the code.
fn located(code: DiagnosticCode, place: Place, via: &[Step], detail: Option<&str>) -> Problem {
    let reason = code
        .reason()
        .unwrap_or_else(|| panic!("{} makes no statement unreadable", code));
    Problem {
        reason,
        diagnostic: Some(located_diagnostic(code, place, via, detail)),
        value: false,
    }
}

// ---- scopes (spec/expansion.md)

/// One text being walked: a document, or an override's text.
#[derive(Clone)]
struct TextRef<'p> {
    doc: Option<DocId>,
    parsed: &'p Parsed,
    resolved_path: String,
    override_name: String,
}

impl TextRef<'_> {
    fn written(&self, span: SourceSpan) -> PlaceOrOverride {
        match self.doc {
            None => PlaceOrOverride::Override(Override::new(self.override_name.clone())),
            Some(_) => PlaceOrOverride::Place(self.place(span)),
        }
    }
    fn place(&self, span: SourceSpan) -> Place {
        Place::new(self.resolved_path.clone(), span)
    }
}

type DefId = usize;
type ScopeId = usize;
type SnippetId = usize;

/// One definition of a name: its variable, the values a reader gets, as written; `problem` for an override whose
/// values cannot be read.
#[derive(Clone, Debug)]
struct Definition {
    variable: VarId,
    values: Vec<ExpId>,
    written: Vec<ValId>,
    problem: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryTag {
    Parameter,
    Set,
    Forced,
}

#[derive(Clone, Copy)]
struct ScopeEntry {
    tag: EntryTag,
    def: DefId,
}

/// A snippet definition: its parameters, its body, and the scope of the block it was written in (lexical).
struct SnippetDef<'p> {
    #[allow(dead_code)] // kept for the edits (diagnostics name the snippet)
    name: String,
    params: Vec<String>,
    block: Node,
    text: TextRef<'p>,
    scope: ScopeId,
    line: StmtId,
}

/// A block's own scope, or the including block's scope as a spliced file sees it.
enum Scope {
    Block {
        outer: Option<ScopeId>,
        vars: BTreeMap<String, DefId>,
        params: BTreeMap<String, DefId>,
        claimed: BTreeSet<String>,
        defined: BTreeMap<String, SnippetId>,
    },
    Splice {
        target: ScopeId,
        forced: BTreeMap<String, DefId>,
    },
}

/// The winner among `entries` (innermost first) and an override: the precedence table of spec/expansion.md.
fn pick(entries: &[ScopeEntry], given: Option<DefId>) -> Option<DefId> {
    let mut found: Option<&ScopeEntry> = None;
    for e in entries {
        if e.tag == EntryTag::Parameter && found.is_none() {
            return Some(e.def);
        }
        if e.tag == EntryTag::Set && found.is_none() {
            found = Some(e);
        }
        if e.tag == EntryTag::Forced {
            found = Some(e);
            break;
        }
    }
    if given.is_some() {
        return given;
    }
    found.map(|e| e.def)
}

/// Every visible definition in the order the rule picks them, each as if those before it were removed.
fn ordered(mut left: Vec<ScopeEntry>, mut given: Option<DefId>) -> Vec<DefId> {
    let mut out = Vec::new();
    while let Some(next) = pick(&left, given) {
        out.push(next);
        if Some(next) == given {
            given = None;
        } else {
            left.retain(|e| e.def != next);
        }
    }
    out
}

/// A snippet or a file being walked around a place.
#[derive(Clone, PartialEq, Eq)]
enum OpenItem {
    Snippet(SnippetId),
    File(String),
}

/// One place statements are walked into. `into` is a path of child indexes from the binding's top items.
#[derive(Clone)]
struct PlaceContext<'p> {
    text: TextRef<'p>,
    scope: ScopeId,
    via: Vec<Step>,
    open: Vec<OpenItem>,
    into: Vec<usize>,
    nesting: i64,
}

struct Opened<'p> {
    block: Node,
    context: PlaceContext<'p>,
}

fn with_step(first: Step, via: &[Step]) -> Vec<Step> {
    let mut out = vec![first];
    out.extend_from_slice(via);
    out
}

/// The walk over one binding.
pub(crate) struct Walk<'p> {
    core: &'p Core,
    binding: &'p mut Binding,
    /// The graph the extensions' values belong to, for the handles they are given.
    overrides: BTreeMap<String, DefId>,
    scopes: Vec<Scope>,
    definitions: Vec<Definition>,
    snippets: Vec<SnippetDef<'p>>,
    count: usize,
    stopped: bool,
}

impl<'p> Walk<'p> {
    /// A walk filling `binding`, which starts with a copy of the overrides' records.
    pub fn new(core: &'p Core, binding: &'p mut Binding) -> Self {
        let mut w = Walk {
            core,
            binding,
            overrides: BTreeMap::new(),
            scopes: Vec::new(),
            definitions: Vec::new(),
            snippets: Vec::new(),
            count: 0,
            stopped: false,
        };
        for (name, values) in &core.overrides {
            let Some(&variable) = core.override_variables.get(name) else {
                continue;
            };
            let def = w.keep(Definition {
                variable,
                values: values.values.clone(),
                written: Vec::new(),
                problem: values.problem.clone(),
            });
            w.overrides.insert(name.clone(), def);
        }
        w
    }

    fn keep(&mut self, def: Definition) -> DefId {
        self.definitions.push(def);
        self.definitions.len() - 1
    }

    fn make_scope(&mut self, outer: Option<ScopeId>) -> ScopeId {
        self.scopes.push(Scope::Block {
            outer,
            vars: BTreeMap::new(),
            params: BTreeMap::new(),
            claimed: BTreeSet::new(),
            defined: BTreeMap::new(),
        });
        self.scopes.len() - 1
    }

    fn entries(&self, scope: ScopeId, name: &str, out: &mut Vec<ScopeEntry>) {
        match &self.scopes[scope] {
            Scope::Block {
                outer,
                vars,
                params,
                ..
            } => {
                if let Some(&d) = params.get(name) {
                    out.push(ScopeEntry {
                        tag: EntryTag::Parameter,
                        def: d,
                    });
                }
                if let Some(&d) = vars.get(name) {
                    out.push(ScopeEntry {
                        tag: EntryTag::Set,
                        def: d,
                    });
                }
                if let Some(o) = *outer {
                    self.entries(o, name, out);
                }
            }
            Scope::Splice { target, forced } => {
                if let Some(&d) = forced.get(name) {
                    out.push(ScopeEntry {
                        tag: EntryTag::Forced,
                        def: d,
                    });
                }
                self.entries(*target, name, out);
            }
        }
    }

    fn snippets_named(&self, scope: ScopeId, name: &str, out: &mut Vec<SnippetId>) {
        match &self.scopes[scope] {
            Scope::Block { outer, defined, .. } => {
                if let Some(&s) = defined.get(name) {
                    out.push(s);
                }
                if let Some(o) = *outer {
                    self.snippets_named(o, name, out);
                }
            }
            Scope::Splice { target, .. } => self.snippets_named(*target, name, out),
        }
    }

    /// The block scope a claim, bind or define reaches: a splice passes them to its target.
    fn block_of(&self, scope: ScopeId) -> ScopeId {
        match &self.scopes[scope] {
            Scope::Block { .. } => scope,
            Scope::Splice { target, .. } => self.block_of(*target),
        }
    }

    fn claim(&mut self, scope: ScopeId, name: &str) -> bool {
        let b = self.block_of(scope);
        match &mut self.scopes[b] {
            Scope::Block { claimed, .. } => claimed.insert(name.to_string()),
            Scope::Splice { .. } => unreachable!(),
        }
    }

    fn bind(&mut self, scope: ScopeId, name: &str, def: DefId) {
        let b = self.block_of(scope);
        if let Scope::Block { vars, .. } = &mut self.scopes[b] {
            vars.insert(name.to_string(), def);
        }
    }

    fn param(&mut self, scope: ScopeId, name: &str, def: DefId) {
        if let Scope::Block {
            claimed, params, ..
        } = &mut self.scopes[scope]
        {
            claimed.insert(name.to_string());
            params.insert(name.to_string(), def);
        }
    }

    fn define(&mut self, scope: ScopeId, name: &str, snippet: SnippetId) -> bool {
        let b = self.block_of(scope);
        match &mut self.scopes[b] {
            Scope::Block { defined, .. } => {
                if defined.contains_key(name) {
                    false
                } else {
                    defined.insert(name.to_string(), snippet);
                    true
                }
            }
            Scope::Splice { .. } => unreachable!(),
        }
    }

    fn own_vars(&self, scope: ScopeId) -> BTreeMap<String, DefId> {
        match &self.scopes[scope] {
            Scope::Block { vars, .. } => vars.clone(),
            Scope::Splice { .. } => BTreeMap::new(),
        }
    }

    fn document_text(&self, doc: DocId) -> TextRef<'p> {
        let d = &self.core.documents[doc];
        TextRef {
            doc: Some(doc),
            parsed: &d.parsed,
            resolved_path: d.path.to_string(),
            override_name: String::new(),
        }
    }

    fn target_vec(&mut self, path: &[usize]) -> &mut Vec<BoundItem> {
        let mut v = &mut self.binding.items;
        for &i in path {
            v = &mut v[i].children;
        }
        v
    }

    /// The root document's top level at the root copy, includes and uses spliced in place.
    pub fn run(&mut self, root: DocId) {
        let top = self.make_scope(None);
        let text = self.document_text(root);
        let block = self.core.documents[root].parsed.syntax.root().clone();
        let context = PlaceContext {
            text,
            scope: top,
            via: Vec::new(),
            open: vec![OpenItem::File(self.core.documents[root].path.to_string())],
            into: Vec::new(),
            nesting: 0,
        };
        self.walk_from(Opened { block, context });
    }

    fn value_of(&self, text: &TextRef, token: usize) -> Option<ValId> {
        let doc = text.doc?;
        self.core.documents[doc]
            .values_by_token
            .get(&token)
            .copied()
    }

    fn copy_of(&mut self, statement: StmtId, via: &[Step]) -> CopyId {
        self.binding.copies.push(CopyNode {
            statement,
            via: via.to_vec(),
        });
        let id = self.binding.copies.len() - 1;
        self.binding
            .copies_of
            .entry(statement)
            .or_default()
            .push(id);
        id
    }

    fn at(
        &self,
        code: DiagnosticCode,
        text: &TextRef,
        span: SourceSpan,
        via: &[Step],
        detail: Option<&str>,
    ) -> Problem {
        located(code, text.place(span), via, detail)
    }

    /// Walk statements depth first in written order. A loop over a stack of open blocks, not a recursion.
    fn walk_from(&mut self, start: Opened<'p>) {
        struct OpenBlock<'p> {
            items: Vec<Node>,
            next: usize,
            context: PlaceContext<'p>,
        }
        let mut stack = vec![OpenBlock {
            items: start.block.children().to_vec(),
            next: 0,
            context: start.context,
        }];
        while !self.stopped {
            let Some(top) = stack.last_mut() else { break };
            if top.next == top.items.len() {
                stack.pop();
                continue;
            }
            let n = top.items[top.next].clone();
            top.next += 1;
            let mut context = top.context.clone();
            let mut blocks: Vec<Opened<'p>> = Vec::new();
            self.item(&n, &mut context, &mut blocks);
            for o in blocks.into_iter().rev() {
                stack.push(OpenBlock {
                    items: o.block.children().to_vec(),
                    next: 0,
                    context: o.context,
                });
            }
        }
    }

    fn unreadable_item(copy: CopyId, reason: UnreadableReason) -> BoundItem {
        BoundItem {
            directive: false,
            copy,
            has_children: false,
            children: Vec::new(),
            reason,
        }
    }

    /// One statement of a walked block, kept readable or unreadable; the blocks it opens go to `blocks`.
    fn item(&mut self, n: &Node, context: &mut PlaceContext<'p>, blocks: &mut Vec<Opened<'p>>) {
        if !matches!(n.kind(), NodeKind::Directive | NodeKind::Error) {
            return;
        }
        let doc = context.text.doc.expect("a walked block is a document's");
        let statement = self.core.documents[doc].statements_by_token[&n.start()];
        let copy = self.copy_of(statement, &context.via);
        if n.kind() == NodeKind::Error {
            let into = context.into.clone();
            self.target_vec(&into)
                .push(Self::unreadable_item(copy, UnreadableReason::Syntax));
            return;
        }
        if let Some(f) = self.statement(n, copy, context, blocks) {
            blocks.clear();
            if let Some(d) = f.diagnostic {
                self.binding.diagnostics.push(d);
            }
            if f.value {
                self.binding.expanded.remove(&copy);
            }
            let into = context.into.clone();
            self.target_vec(&into)
                .push(Self::unreadable_item(copy, f.reason));
        }
    }

    /// One directive node. Its head's token kind decides: an @ statement does its work; a WORD head is a directive.
    fn statement(
        &mut self,
        n: &Node,
        copy: CopyId,
        context: &mut PlaceContext<'p>,
        blocks: &mut Vec<Opened<'p>>,
    ) -> Failure {
        let p = context.text.parsed;
        let a = anatomy_of(p, n);
        let name = p.at(a.name).clone();
        if name.kind == TokenKind::AtWord {
            let keyword = p.text_at(a.name)[1..].to_string();
            match statement_of_keyword(&keyword) {
                Some(StatementKind::Set) => {
                    let (text, scope, via, nesting) = (
                        context.text.clone(),
                        context.scope,
                        context.via.clone(),
                        context.nesting,
                    );
                    return self.set(&a, copy, &text, scope, &via, nesting);
                }
                Some(StatementKind::Snippet) => return self.snippet(&a, copy, context),
                Some(StatementKind::Use) => return self.use_line(&a, &name, copy, context, blocks),
                _ => {}
            }
            let found = self
                .core
                .extensions
                .iter()
                .find(|(d, _)| *d == keyword)
                .cloned();
            if let Some((directive, extension)) = found {
                return self.extension(&directive, extension, &a, &name, copy, context, blocks);
            }
            return Some(self.at(
                DiagnosticCode::UnknownExtension,
                &context.text,
                name.span,
                &context.via,
                Some(p.text_at(a.name)),
            ));
        }
        let statement = self.binding.copies[copy].statement;
        let mut values: HashMap<ValId, Vec<ExpId>> = HashMap::new();
        let mut all: Vec<ExpId> = Vec::new();
        for &v in &self.core.statements[statement].values {
            let mut out = Vec::new();
            let vref = self.core.values[v].vref.clone();
            if let Some(mut f) = self.value(
                &context.text,
                &vref,
                context.scope,
                &context.via,
                Some(copy),
                &mut out,
            ) {
                f.value = true;
                return Some(f);
            }
            all.extend_from_slice(&out);
            values.insert(v, out);
        }
        if let Some(f) = self.check_nesting(
            context.nesting,
            a.block.is_some(),
            &all,
            &context.text,
            &name,
            &context.via,
        ) {
            return Some(f);
        }
        self.binding.expanded.insert(copy, values);
        self.count += 1;
        if self.count > MAX_DIRECTIVES as usize {
            self.stopped = true;
            return Some(self.at(
                DiagnosticCode::TooManyDirectives,
                &context.text,
                name.span,
                &context.via,
                Some(&format!("more than {}", MAX_DIRECTIVES)),
            ));
        }
        let into = context.into.clone();
        let list = self.target_vec(&into);
        list.push(BoundItem {
            directive: true,
            copy,
            has_children: a.block.is_some(),
            children: Vec::new(),
            reason: UnreadableReason::Syntax,
        });
        let index = list.len() - 1;
        if let Some(block) = a.block {
            let scope = self.make_scope(Some(context.scope));
            let mut child_into = into;
            child_into.push(index);
            blocks.push(Opened {
                block,
                context: PlaceContext {
                    text: context.text.clone(),
                    scope,
                    via: context.via.clone(),
                    open: context.open.clone(),
                    into: child_into,
                    nesting: context.nesting + 1,
                },
            });
        }
        None
    }

    /// A set, snippet or use line's text-alone shape, or its problem.
    fn well_formed(&self, a: &Anatomy, text: &TextRef, via: &[Step]) -> Failure {
        let s = shape_of_anatomy(text.parsed, a, &BTreeSet::new());
        s.fault.map(|f| self.at(f.code, text, f.span, via, None))
    }

    /// @set $name value...; binds from this line to the end of the enclosing block.
    fn set(
        &mut self,
        a: &Anatomy,
        copy: CopyId,
        text: &TextRef<'p>,
        scope: ScopeId,
        via: &[Step],
        nesting: i64,
    ) -> Failure {
        if let Some(f) = self.well_formed(a, text, via) {
            return Some(f);
        }
        let p = text.parsed;
        let variable = a.values[0].start;
        let name = p.text_at(variable)[1..].to_string();
        if !self.claim(scope, &name) {
            return Some(self.at(
                DiagnosticCode::VariableSetTwice,
                text,
                p.at(variable).span,
                via,
                Some(p.text_at(variable)),
            ));
        }
        let line = self.binding.copies[copy].statement;
        let mut bound = Vec::new();
        for r in &a.values[1..] {
            if let Some(f) = self.value(text, r, scope, via, Some(copy), &mut bound) {
                return Some(f);
            }
        }
        let head = p.at(a.name).clone();
        if let Some(f) = self.check_nesting(nesting, false, &bound, text, &head, via) {
            return Some(f);
        }
        let st = &self.core.statements[line];
        let mut def = Definition {
            variable: st.variable.unwrap(),
            values: Vec::new(),
            written: st.values.clone(),
            problem: None,
        };
        for v in bound {
            def.values
                .push(rebase(&mut self.binding.exp, v, via.len(), &[], None));
        }
        let d = self.keep(def);
        self.bind(scope, &name, d);
        None
    }

    /// @snippet name $param... { body }: visible from this line to the end of its block.
    fn snippet(&mut self, a: &Anatomy, copy: CopyId, context: &mut PlaceContext<'p>) -> Failure {
        if let Some(f) = self.well_formed(a, &context.text, &context.via) {
            return Some(f);
        }
        let p = context.text.parsed;
        let name = a.values[0].start;
        let params: Vec<String> = a.values[1..]
            .iter()
            .map(|r| p.text_at(r.start)[1..].to_string())
            .collect();
        let line = self.binding.copies[copy].statement;
        let mut defined = false;
        if self.core.statements[line].kind == StatementKind::Snippet {
            self.snippets.push(SnippetDef {
                name: p.text_at(name).to_string(),
                params,
                block: a.block.clone().unwrap(),
                text: context.text.clone(),
                scope: context.scope,
                line,
            });
            let id = self.snippets.len() - 1;
            defined = self.define(context.scope, p.text_at(name), id);
        }
        if !defined {
            return Some(self.at(
                DiagnosticCode::SnippetDefinedTwice,
                &context.text,
                p.at(name).span,
                &context.via,
                Some(p.text_at(name)),
            ));
        }
        None
    }

    /// E5013 at the statement's name: the line's block or a list among its values would sit deeper than the limit.
    fn check_nesting(
        &self,
        nesting: i64,
        block: bool,
        values: &[ExpId],
        text: &TextRef,
        name: &TokenInfo,
        via: &[Step],
    ) -> Failure {
        let mut deepest = 0i64;
        let mut stack: Vec<(ExpId, i64)> = values.iter().map(|&v| (v, 1)).collect();
        while let Some((v, level)) = stack.pop() {
            let node = &self.binding.exp[v];
            if node.kind != ValueKind::List {
                continue;
            }
            deepest = deepest.max(level);
            for &item in &node.items {
                stack.push((item, level + 1));
            }
        }
        if (nesting + i64::from(block)).max(nesting + deepest) > MAX_EXPANDED_NESTING {
            return Some(self.at(
                DiagnosticCode::ExpandedNestingTooDeep,
                text,
                name.span,
                via,
                None,
            ));
        }
        None
    }

    fn check_depth(
        &self,
        open: &[OpenItem],
        text: &TextRef,
        name: &TokenInfo,
        via: &[Step],
    ) -> Failure {
        if open.len() as i64 > MAX_DEPTH {
            return Some(self.at(
                DiagnosticCode::ExpansionTooDeep,
                text,
                name.span,
                via,
                Some(&format!("more than {}", MAX_DEPTH)),
            ));
        }
        None
    }

    /// @use name value...; the snippet's body, spliced in place with its parameters bound.
    fn use_line(
        &mut self,
        a: &Anatomy,
        keyword: &TokenInfo,
        copy: CopyId,
        context: &mut PlaceContext<'p>,
        blocks: &mut Vec<Opened<'p>>,
    ) -> Failure {
        let text = context.text.clone();
        if let Some(f) = self.well_formed(a, &text, &context.via) {
            return Some(f);
        }
        let p = text.parsed;
        let name_token = a.values[0].start;
        let name = p.text_at(name_token).to_string();
        let mut visible = Vec::new();
        self.snippets_named(context.scope, &name, &mut visible);
        let mut res = ResNode {
            copy,
            winner: None,
            shadowed: Vec::new(),
            reference: None,
            values: Vec::new(),
        };
        if let Some(&first) = visible.first() {
            res.winner = Some(Winner::Snippet(self.snippets[first].line));
            res.shadowed = visible[1..]
                .iter()
                .map(|&s| Winner::Snippet(self.snippets[s].line))
                .collect();
        }
        self.binding.resolutions.push(res);
        let rid = self.binding.resolutions.len() - 1;
        let statement = self.binding.copies[copy].statement;
        self.binding.by_use.entry(statement).or_default().push(rid);
        let Some(&snippet) = visible.first() else {
            return Some(self.at(
                DiagnosticCode::UnknownSnippet,
                &text,
                p.at(name_token).span,
                &context.via,
                Some(&name),
            ));
        };
        let mut written: Vec<Option<ValId>> = Vec::new();
        let mut values: Vec<ExpId> = Vec::new();
        for r in &a.values[1..] {
            let before = values.len();
            if let Some(f) = self.value(
                &text,
                r,
                context.scope,
                &context.via,
                Some(copy),
                &mut values,
            ) {
                return Some(f);
            }
            let handle = self.value_of(&text, r.start);
            written.extend(std::iter::repeat_n(handle, values.len() - before));
        }
        if let Some(f) = self.check_nesting(
            context.nesting,
            false,
            &values,
            &text,
            keyword,
            &context.via,
        ) {
            return Some(f);
        }
        let param_count = self.snippets[snippet].params.len();
        if values.len() != param_count {
            return Some(self.at(
                DiagnosticCode::SnippetArity,
                &text,
                keyword.span,
                &context.via,
                Some(&format!(
                    "{name} takes {param_count}, given {}",
                    values.len()
                )),
            ));
        }
        if context.open.contains(&OpenItem::Snippet(snippet)) {
            return Some(self.at(
                DiagnosticCode::ExpansionCycle,
                &text,
                keyword.span,
                &context.via,
                Some(&name),
            ));
        }
        if let Some(f) = self.check_depth(&context.open, &text, keyword, &context.via) {
            return Some(f);
        }
        let body = self.make_scope(Some(self.snippets[snippet].scope));
        let line = self.snippets[snippet].line;
        let parameters = self.core.statements[line].parameters.clone();
        for i in 0..param_count {
            if i >= parameters.len() {
                break;
            }
            let value = rebase(
                &mut self.binding.exp,
                values[i],
                context.via.len(),
                &[],
                None,
            );
            let def = Definition {
                variable: parameters[i],
                values: vec![value],
                written: written[i].into_iter().collect(),
                problem: None,
            };
            let d = self.keep(def);
            let pname = self.snippets[snippet].params[i].clone();
            self.param(body, &pname, d);
        }
        let mut open = context.open.clone();
        open.push(OpenItem::Snippet(snippet));
        let s = &self.snippets[snippet];
        blocks.push(Opened {
            block: s.block.clone(),
            context: PlaceContext {
                text: s.text.clone(),
                scope: body,
                via: with_step(
                    Step::new(StepKind::Use, name, text.place(keyword.span)),
                    &context.via,
                ),
                open,
                into: context.into.clone(),
                nesting: context.nesting,
            },
        });
        None
    }

    /// An extension directive's block: only set lines (E5012), bound for the spliced files.
    fn extension_block(
        &mut self,
        block: &Option<Node>,
        text: &TextRef<'p>,
        scope: ScopeId,
        via: &[Step],
        nesting: i64,
        forced: &mut BTreeMap<String, DefId>,
    ) -> Failure {
        let Some(block) = block else { return None };
        let own = self.make_scope(Some(scope));
        let p = text.parsed;
        for n in block.children() {
            if n.kind() == NodeKind::Error {
                return Some(Problem {
                    reason: UnreadableReason::Syntax,
                    diagnostic: None,
                    value: false,
                });
            }
            let Some(doc) = text.doc else { continue };
            if n.kind() != NodeKind::Directive {
                continue;
            }
            let a = anatomy_of(p, n);
            let name = p.at(a.name);
            if name.kind != TokenKind::AtWord
                || statement_of_keyword(&p.text_at(a.name)[1..]) != Some(StatementKind::Set)
            {
                return Some(self.at(
                    DiagnosticCode::ExtensionBlockNotSet,
                    text,
                    name.span,
                    via,
                    None,
                ));
            }
            let statement = self.core.documents[doc].statements_by_token[&n.start()];
            let copy = self.copy_of(statement, via);
            if let Some(f) = self.set(&a, copy, text, own, via, nesting) {
                return Some(f);
            }
        }
        *forced = self.own_vars(own);
        None
    }

    /// An extension directive: the files its specs name, spliced in place.
    #[allow(clippy::too_many_arguments)]
    fn extension(
        &mut self,
        directive: &str,
        ext: Arc<dyn crate::written::Extension>,
        a: &Anatomy,
        name: &TokenInfo,
        copy: CopyId,
        context: &mut PlaceContext<'p>,
        blocks: &mut Vec<Opened<'p>>,
    ) -> Failure {
        let text = context.text.clone();
        self.binding.edges.push(EdgeNode {
            copy,
            specs: Vec::new(),
            targets: Vec::new(),
        });
        let edge = self.binding.edges.len() - 1;
        let mut values = Vec::new();
        for r in &a.values {
            if let Some(f) = self.value(
                &text,
                r,
                context.scope,
                &context.via,
                Some(copy),
                &mut values,
            ) {
                return Some(f);
            }
        }
        if let Some(f) =
            self.check_nesting(context.nesting, false, &values, &text, name, &context.via)
        {
            return Some(f);
        }
        let mut forced = BTreeMap::new();
        if let Some(f) = self.extension_block(
            &a.block,
            &text,
            context.scope,
            &context.via,
            context.nesting,
            &mut forced,
        ) {
            return Some(f);
        }
        let fail = |w: &Self, code: DiagnosticCode, detail: String| {
            w.at(code, &text, name.span, &context.via, Some(&detail))
        };
        let handles: Vec<ExpandedValue> = values
            .iter()
            .map(|&v| ExpandedValue::copied_out(&self.binding.exp, v))
            .collect();
        let use_ = ExtensionUse::new(
            handles,
            DirectiveOrigin::new(text.place(name.span), context.via.clone()),
        );
        let given = match ext.specs(&use_) {
            Ok(given) => given,
            Err(ExtensionFailure::Error(Error::Diagnostic(e))) => {
                let own = e.diagnostic().clone();
                if own.severity() == Severity::Warning {
                    return Some(fail(
                        self,
                        DiagnosticCode::ExtensionFailed,
                        format!("{directive}: threw the warning {}", own.code()),
                    ));
                }
                return Some(Problem {
                    reason: UnreadableReason::Extension,
                    diagnostic: Some(own),
                    value: false,
                });
            }
            Err(ExtensionFailure::Error(e)) => {
                return Some(fail(
                    self,
                    DiagnosticCode::ExtensionFailed,
                    format!("{directive}: {e}"),
                ));
            }
            Err(ExtensionFailure::Other(message)) => {
                return Some(fail(
                    self,
                    DiagnosticCode::ExtensionFailed,
                    format!("{directive}: {message}"),
                ));
            }
        };
        self.binding.edges[edge].specs = given.clone();
        let mut found: Vec<String> = Vec::new();
        for spec in &given {
            let Some(resolved) = self
                .core
                .resolved
                .get(&(text.resolved_path.clone(), spec.clone()))
            else {
                let need = ReadNeed {
                    resolve: true,
                    parent_path: text.resolved_path.clone(),
                    specs: given.clone(),
                    paths: Vec::new(),
                };
                self.binding.needs.insert(edge, need);
                self.binding.unread.push(edge);
                return Some(fail(
                    self,
                    DiagnosticCode::UnreadCopy,
                    directive.to_string(),
                ));
            };
            if let Some(failure) = &resolved.failure {
                return Some(fail(
                    self,
                    DiagnosticCode::IncludeResolverFailed,
                    format!("{spec}: {failure}"),
                ));
            }
            if resolved.paths.is_empty() {
                if !has_glob(spec) {
                    return Some(fail(self, DiagnosticCode::IncludeNotFound, spec.clone()));
                }
                self.binding.diagnostics.push(located_diagnostic(
                    DiagnosticCode::IncludeMatchedNothing,
                    text.place(name.span),
                    &context.via,
                    Some(spec),
                ));
                continue;
            }
            let mut paths = resolved.paths.clone();
            paths.sort();
            found.extend(paths);
        }
        for path in &found {
            if context.open.contains(&OpenItem::File(path.clone())) {
                return Some(self.at(
                    DiagnosticCode::ExpansionCycle,
                    &text,
                    name.span,
                    &context.via,
                    Some(path),
                ));
            }
        }
        if let Some(f) = self.check_depth(&context.open, &text, name, &context.via) {
            return Some(f);
        }
        let mut files = Vec::new();
        for path in &found {
            if let Some(doc) = self.core.document(path) {
                files.push(doc);
                continue;
            }
            match self.core.failed_reads.get(path) {
                None => {
                    let need = ReadNeed {
                        resolve: false,
                        parent_path: String::new(),
                        specs: Vec::new(),
                        paths: found.clone(),
                    };
                    self.binding.needs.insert(edge, need);
                    self.binding.unread.push(edge);
                    return Some(fail(
                        self,
                        DiagnosticCode::UnreadCopy,
                        directive.to_string(),
                    ));
                }
                Some(failure) => {
                    return Some(fail(
                        self,
                        DiagnosticCode::IncludeResolverFailed,
                        format!("{path}: {failure}"),
                    ));
                }
            }
        }
        self.binding.edges[edge].targets = found;
        let step = Step::new(StepKind::Extension, directive, text.place(name.span));
        self.scopes.push(Scope::Splice {
            target: context.scope,
            forced,
        });
        let spliced = self.scopes.len() - 1;
        for doc in files {
            let mut open = context.open.clone();
            open.push(OpenItem::File(self.core.documents[doc].path.to_string()));
            blocks.push(Opened {
                block: self.core.documents[doc].parsed.syntax.root().clone(),
                context: PlaceContext {
                    text: self.document_text(doc),
                    scope: spliced,
                    via: with_step(step.clone(), &context.via),
                    open,
                    into: context.into.clone(),
                    nesting: context.nesting,
                },
            });
        }
        None
    }

    /// One written value, expanded: a $name becomes all its values; a list's items expand the same way.
    fn value(
        &mut self,
        text: &TextRef<'p>,
        r: &ValueRef,
        scope: ScopeId,
        via: &[Step],
        copy: Option<CopyId>,
        out: &mut Vec<ExpId>,
    ) -> Failure {
        let p = text.parsed;
        let origin = Origin::new(text.written(p.span_of(r.start, r.end)), via.to_vec());
        let written = self.value_of(text, r.start);
        if let Some(tree) = &r.tree {
            if tree.kind() == NodeKind::List {
                let mut items = Vec::new();
                for item in items_of(p, tree) {
                    if let Some(f) = self.value(text, &item, scope, via, copy, &mut items) {
                        return Some(f);
                    }
                }
                let data = ExpData {
                    kind: Some(ValueKind::List),
                    items,
                    ..Default::default()
                };
                out.push(make_expanded(
                    &mut self.binding.exp,
                    data,
                    origin,
                    written,
                    Vec::new(),
                ));
                return None;
            }
            return self.slice(text, tree, scope, via, copy, written, out);
        }
        let token = p.at(r.start);
        if is_word_kind(token.kind) {
            let data = ExpData {
                value: p.text_at(r.start).to_string(),
                ..Default::default()
            };
            out.push(make_expanded(
                &mut self.binding.exp,
                data,
                origin,
                written,
                Vec::new(),
            ));
            return None;
        }
        if token.kind == TokenKind::String {
            let data = ExpData {
                kind: Some(ValueKind::String),
                value: rules::decode_string(p.text_at(r.start)),
                ..Default::default()
            };
            out.push(make_expanded(
                &mut self.binding.exp,
                data,
                origin,
                written,
                Vec::new(),
            ));
            return None;
        }
        let reference = written.filter(|&w| self.core.values[w].kind == ValueKind::Reference);
        self.variable(text, r.start, scope, via, copy, reference, out)
    }

    /// $name's values as read here: each with the variable step, then the reading place's steps.
    #[allow(clippy::too_many_arguments)]
    fn variable(
        &mut self,
        text: &TextRef<'p>,
        token: usize,
        scope: ScopeId,
        via: &[Step],
        copy: Option<CopyId>,
        reference: Option<ValId>,
        out: &mut Vec<ExpId>,
    ) -> Failure {
        let p = text.parsed;
        let name = p.text_at(token)[1..].to_string();
        let mut entries = Vec::new();
        self.entries(scope, &name, &mut entries);
        let given = self.overrides.get(&name).copied();
        let picked = ordered(entries, given);
        let winner = picked.first().copied();
        let mut resolution = None;
        if let (Some(copy), Some(reference)) = (copy, reference) {
            let res = ResNode {
                copy,
                winner: winner.map(|w| Winner::Variable(self.definitions[w].variable)),
                shadowed: picked[1.min(picked.len())..]
                    .iter()
                    .map(|&d| Winner::Variable(self.definitions[d].variable))
                    .collect(),
                reference: Some(reference),
                values: winner
                    .map(|w| self.definitions[w].written.clone())
                    .unwrap_or_default(),
            };
            self.binding.resolutions.push(res);
            let rid = self.binding.resolutions.len() - 1;
            self.binding.reference_resolutions.push(rid);
            self.binding
                .by_reference
                .entry(reference)
                .or_default()
                .push(rid);
            resolution = Some(rid);
        }
        let Some(winner) = winner else {
            return Some(self.at(
                DiagnosticCode::UnknownVariable,
                text,
                p.at(token).span,
                via,
                Some(p.text_at(token)),
            ));
        };
        if let Some(problem) = &self.definitions[winner].problem {
            return Some(Problem {
                reason: UnreadableReason::Value,
                diagnostic: Some(LocatedDiagnostic::new(
                    Code::Knobly(DiagnosticCode::NonIntegerBound),
                    problem.clone(),
                    text.place(p.at(token).span),
                    via.to_vec(),
                )),
                value: false,
            });
        }
        let steps = with_step(
            Step::new(StepKind::Variable, name, text.place(p.at(token).span)),
            via,
        );
        for v in self.definitions[winner].values.clone() {
            out.push(rebase(&mut self.binding.exp, v, 0, &steps, resolution));
        }
        None
    }

    /// name[bounds]: the name a word, or a variable holding exactly one word (E4007 otherwise); each bound a literal
    /// INTEGER or a variable holding exactly one IntegerText (E4001 otherwise). Read where written.
    #[allow(clippy::too_many_arguments)]
    fn slice(
        &mut self,
        text: &TextRef<'p>,
        n: &Node,
        scope: ScopeId,
        via: &[Step],
        copy: Option<CopyId>,
        written: Option<ValId>,
        out: &mut Vec<ExpId>,
    ) -> Failure {
        let p = text.parsed;
        let written_name = written
            .filter(|&w| {
                matches!(
                    self.core.values[w].kind,
                    ValueKind::Slice | ValueKind::Index
                )
            })
            .and_then(|w| self.core.values[w].name);
        let name_reference =
            written_name.filter(|&w| self.core.values[w].kind == ValueKind::Reference);
        let mut name = String::new();
        if let Some(f) =
            self.slice_name(text, n.start(), scope, via, copy, name_reference, &mut name)
        {
            return Some(f);
        }
        let inner: Vec<usize> = (n.start() + 2..n.end() - 1).collect();
        let origin = Origin::new(text.written(p.span_of(n.start(), n.end())), via.to_vec());
        let tilde = inner.iter().position(|&i| p.is(i, TokenKind::Tilde));
        let mut data = ExpData {
            name,
            ..Default::default()
        };
        match tilde {
            None => {
                let mut index = None;
                if let Some(&t) = inner.first() {
                    let mut read = 0;
                    if let Some(f) = self.bound(text, t, scope, via, copy, &mut read) {
                        return Some(f);
                    }
                    index = Some(read);
                }
                data.kind = Some(ValueKind::Index);
                data.index = index.unwrap_or(0);
            }
            Some(t) => {
                data.kind = Some(ValueKind::Slice);
                if t != 0 {
                    let mut read = 0;
                    if let Some(f) = self.bound(text, inner[0], scope, via, copy, &mut read) {
                        return Some(f);
                    }
                    data.start = Some(read);
                }
                if t + 1 < inner.len() {
                    let mut read = 0;
                    if let Some(f) = self.bound(text, inner[t + 1], scope, via, copy, &mut read) {
                        return Some(f);
                    }
                    data.end = Some(read);
                }
            }
        }
        out.push(make_expanded(
            &mut self.binding.exp,
            data,
            origin,
            written,
            Vec::new(),
        ));
        None
    }

    /// A slice's name: a word's text, or the one word its variable holds that may name a slice; E4007 otherwise.
    #[allow(clippy::too_many_arguments)]
    fn slice_name(
        &mut self,
        text: &TextRef<'p>,
        token: usize,
        scope: ScopeId,
        via: &[Step],
        copy: Option<CopyId>,
        reference: Option<ValId>,
        name: &mut String,
    ) -> Failure {
        let p = text.parsed;
        if !p.is(token, TokenKind::Variable) {
            *name = p.text_at(token).to_string();
            return None;
        }
        let mut values = Vec::new();
        if let Some(f) = self.variable(text, token, scope, via, copy, reference, &mut values) {
            return Some(f);
        }
        let only = values.first().copied();
        if values.len() == 1 {
            let node = &self.binding.exp[only.unwrap()];
            if node.kind == ValueKind::Word
                && parse_entry(&node.text, Entry::SliceNameText)
                    .syntax
                    .diagnostics()
                    .is_empty()
            {
                *name = node.text.clone();
                return None;
            }
        }
        Some(self.through_variable(DiagnosticCode::BadSliceName, text, token, via, only))
    }

    /// One slice bound's integer: E4001 at a literal beyond the integer range, or for a variable at its value's place.
    fn bound(
        &mut self,
        text: &TextRef<'p>,
        token: usize,
        scope: ScopeId,
        via: &[Step],
        copy: Option<CopyId>,
        read: &mut i64,
    ) -> Failure {
        let p = text.parsed;
        if p.is(token, TokenKind::Integer) {
            return match rules::integer_of(p.text_at(token)) {
                Some(v) => {
                    *read = v;
                    None
                }
                None => Some(self.at(
                    DiagnosticCode::NonIntegerBound,
                    text,
                    p.at(token).span,
                    via,
                    Some(p.text_at(token)),
                )),
            };
        }
        let written = self
            .value_of(text, token)
            .filter(|&w| self.core.values[w].kind == ValueKind::Reference);
        let mut values = Vec::new();
        if let Some(f) = self.variable(text, token, scope, via, copy, written, &mut values) {
            return Some(f);
        }
        let only = values.first().copied();
        if values.len() == 1 {
            let node = &self.binding.exp[only.unwrap()];
            if node.kind == ValueKind::Word {
                if let Some(v) = rules::integer_of(&node.text) {
                    *read = v;
                    return None;
                }
            }
        }
        Some(self.through_variable(DiagnosticCode::NonIntegerBound, text, token, via, only))
    }

    /// A slice name's or bound's problem through a variable: at its value's place via the variable, or at the $name
    /// when that value is an override's.
    fn through_variable(
        &self,
        code: DiagnosticCode,
        text: &TextRef,
        token: usize,
        via: &[Step],
        only: Option<ExpId>,
    ) -> Problem {
        let p = text.parsed;
        let Some(only) = only else {
            return self.at(code, text, p.at(token).span, via, Some(p.text_at(token)));
        };
        let node = &self.binding.exp[only];
        match node.origin.place() {
            PlaceOrOverride::Place(file) => located(
                code,
                file.clone(),
                node.origin.via(),
                Some(&format!("{} is {}", p.text_at(token), node.text)),
            ),
            PlaceOrOverride::Override(_) => {
                self.at(code, text, p.at(token).span, via, Some(p.text_at(token)))
            }
        }
    }

    /// An override's values, from its checked text: records go to the walk's binding arena.
    pub fn read_override(&mut self, name: &str, parsed: &'p Parsed) -> OverrideValues {
        let text = TextRef {
            doc: None,
            parsed,
            resolved_path: String::new(),
            override_name: name.to_string(),
        };
        let empty = self.make_scope(None);
        let mut out = OverrideValues::default();
        for r in values_of(parsed) {
            if let Some(f) = self.value(&text, &r, empty, &[], None, &mut out.values) {
                if let Some(d) = f.diagnostic {
                    return OverrideValues {
                        values: Vec::new(),
                        problem: Some(d.message().to_string()),
                    };
                }
            }
        }
        out
    }
}
