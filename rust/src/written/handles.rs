//! The written layer's handles: each is the graph (shared) and an index. Cheap to clone, `Send` and `Sync`.

use std::fmt;
use std::sync::Arc;

use crate::api::{DiagnosticCode, StatementKind, UnreadableReason, ValueKind, VariableKind};
use crate::diagnostic::describe;
use crate::error::{misuse, DiagnosticError, Error};
use crate::rules;
use crate::shared::{
    Code, DirectiveOrigin, LocatedDiagnostic, Origin, Place, PlaceOrOverride, ProgramCode, Step,
};
use crate::syntax::Syntax;
use crate::written::bind::{ExpId, ExpNode, Winner};
use crate::written::core::{owned_range, BlockId, DocId, StmtId, ValId, VarId};
use crate::written::GraphData;

macro_rules! handle {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone)]
        pub struct $name {
            pub(crate) g: Arc<GraphData>,
            pub(crate) id: usize,
        }

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.g, &other.g) && self.id == other.id
            }
        }

        impl Eq for $name {}

        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                (Arc::as_ptr(&self.g) as usize).hash(state);
                self.id.hash(state);
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.id)
            }
        }
    };
}

fn many<T>(
    g: &Arc<GraphData>,
    ids: impl IntoIterator<Item = usize>,
    make: fn(Arc<GraphData>, usize) -> T,
) -> Vec<T> {
    ids.into_iter().map(|id| make(g.clone(), id)).collect()
}

/// A loaded config as written: every document, its overrides, its edges, variables and diagnostics, and its
/// expansion.
#[derive(Clone)]
pub struct DocumentGraph(pub(crate) Arc<GraphData>);

impl fmt::Debug for DocumentGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DocumentGraph({})", self.0.core.documents[0].path)
    }
}

impl DocumentGraph {
    /// The root document.
    pub fn root(&self) -> Document {
        Document {
            g: self.0.clone(),
            id: 0,
        }
    }
    /// Every document, in read order (the root first).
    pub fn documents(&self) -> Vec<Document> {
        many(&self.0, 0..self.0.core.documents.len(), |g, id| Document {
            g,
            id,
        })
    }
    /// The document of a resolved path.
    pub fn document(&self, resolved_path: &str) -> Option<Document> {
        self.0.doc_of_path(resolved_path).map(|id| Document {
            g: self.0.clone(),
            id,
        })
    }
    /// The fingerprint of this load (spec 6.3, 6.11): the SHA-256, as 64 lowercase hex digits, of every answer the
    /// document source gave the load, in the order it asked. Two loads that got the same answers have the same
    /// version, whatever their overrides.
    pub fn version(&self) -> &str {
        self.0.version()
    }
    /// The overrides it was loaded with, by name, in order.
    pub fn overrides(&self) -> Vec<(String, String)> {
        self.0.core.override_texts.clone()
    }
    /// Every extension line's copy that splices files in, in walk order.
    pub fn edges(&self) -> Vec<DocumentEdge> {
        many(&self.0, 0..self.0.binding.edges.len(), |g, id| {
            DocumentEdge { g, id }
        })
    }
    /// The edges whose files are not read (E3007): none after a load, which reads every file it can.
    pub fn unread(&self) -> Vec<DocumentEdge> {
        many(&self.0, self.0.binding.unread.iter().copied(), |g, id| {
            DocumentEdge { g, id }
        })
    }
    /// Every set line's and snippet line's variables (documents in order, then text order), then the overrides'.
    pub fn variables(&self) -> Vec<Variable> {
        let core = &self.0.core;
        let mut all = Vec::new();
        for doc in &core.documents {
            let mut stack: Vec<StmtId> = core.blocks[doc.block]
                .handles
                .iter()
                .rev()
                .copied()
                .collect();
            while let Some(s) = stack.pop() {
                let st = &core.statements[s];
                if st.kind == StatementKind::Set {
                    all.push(st.variable.unwrap());
                }
                if st.kind == StatementKind::Snippet {
                    all.extend_from_slice(&st.parameters);
                }
                if let Some(b) = st.block {
                    stack.extend(core.blocks[b].handles.iter().rev().copied());
                }
            }
        }
        for (name, _) in &core.override_texts {
            all.push(core.override_variables[name]);
        }
        many(&self.0, all, |g, id| Variable { g, id })
    }
    /// The variables of one name.
    pub fn variables_named(&self, name: &str) -> Vec<Variable> {
        self.variables()
            .into_iter()
            .filter(|v| v.name() == name)
            .collect()
    }
    /// Every document's syntax diagnostics (documents in order), then what the expansion found, in walk order.
    pub fn diagnostics(&self) -> &[LocatedDiagnostic] {
        &self.0.diagnostics
    }
    /// The expansion: every directive after variables, snippets and extensions, with the unreadable statements.
    pub fn expand(&self) -> Expansion {
        Expansion(self.0.clone())
    }
}

handle!(
    /// One file of the graph.
    Document
);

impl Document {
    fn node(&self) -> &crate::written::core::DocNode {
        &self.g.core.documents[self.id]
    }
    /// The path the source resolved it to.
    pub fn resolved_path(&self) -> &str {
        &self.node().path
    }
    /// Its text when read.
    pub fn saved_text(&self) -> &str {
        &self.node().saved
    }
    /// Its current text.
    pub fn text(&self) -> &str {
        &self.node().parsed.text
    }
    /// Its parse.
    pub fn syntax(&self) -> &Syntax {
        &self.node().parsed.syntax
    }
    /// Its top-level statements.
    pub fn block(&self) -> WrittenBlock {
        WrittenBlock {
            g: self.g.clone(),
            id: self.node().block,
        }
    }
    /// The edges that splice it in, in walk order.
    pub fn included_by(&self) -> Vec<DocumentEdge> {
        let path = self.resolved_path();
        let ids = self
            .g
            .binding
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.targets.iter().any(|t| t == path))
            .map(|(i, _)| i);
        many(&self.g, ids.collect::<Vec<_>>(), |g, id| DocumentEdge {
            g,
            id,
        })
    }
}

handle!(
    /// The statements of a document's top level or of a statement's block.
    WrittenBlock
);

impl WrittenBlock {
    fn ids(&self) -> &[StmtId] {
        let _: BlockId = self.id;
        &self.g.core.blocks[self.id].handles
    }
    /// Its statements, in order.
    pub fn statements(&self) -> Vec<Statement> {
        many(&self.g, self.ids().to_vec(), |g, id| Statement { g, id })
    }
    /// How many statements it holds.
    pub fn len(&self) -> usize {
        self.ids().len()
    }
    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.ids().is_empty()
    }
    /// The statement at an index.
    pub fn get(&self, index: usize) -> Option<Statement> {
        self.ids().get(index).map(|&id| Statement {
            g: self.g.clone(),
            id,
        })
    }
    /// Its directives, of one name when given.
    pub fn directives(&self, name: Option<&str>) -> Vec<Statement> {
        self.statements()
            .into_iter()
            .filter(|s| s.kind() == StatementKind::Directive && name.is_none_or(|n| s.name() == n))
            .collect()
    }
}

handle!(
    /// One statement as written: a directive, an extension line, a set, snippet or use line, or a line that cannot be
    /// read. Its kind's own members are on it; each says which kinds have it.
    Statement
);

impl Statement {
    fn node(&self) -> &crate::written::core::StmtNode {
        &self.g.core.statements[self.id]
    }
    fn parsed(&self) -> &crate::written::core::Parsed {
        &self.g.core.documents[self.node().doc].parsed
    }
    /// Its kind.
    pub fn kind(&self) -> StatementKind {
        self.node().kind
    }
    /// Its document.
    pub fn document(&self) -> Document {
        Document {
            g: self.g.clone(),
            id: self.node().doc,
        }
    }
    /// The statement whose block holds it; None at a document's top level.
    pub fn parent(&self) -> Option<Statement> {
        self.node().parent.map(|id| Statement {
            g: self.g.clone(),
            id,
        })
    }
    /// Its owned span: from a comment line directly above it to its trailing comment.
    pub fn place(&self) -> Place {
        let (a, b) = owned_range(self.parsed(), &self.node().tree);
        Place::new(
            self.document().resolved_path().to_string(),
            self.parsed().span_of(a, b),
        )
    }
    /// Its owned text.
    pub fn text(&self) -> String {
        let (a, b) = owned_range(self.parsed(), &self.node().tree);
        self.parsed().text_of(a, b)
    }
    /// Every copy of it the expansion made, in walk order.
    pub fn copies(&self) -> Vec<Copy> {
        let ids = self
            .g
            .binding
            .copies_of
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        many(&self.g, ids, |g, id| Copy { g, id })
    }
    /// A directive's name; an extension line's without its '@'; a snippet line's snippet name. Empty for the others.
    pub fn name(&self) -> String {
        match self.kind() {
            StatementKind::Directive => self.parsed().text_at(self.node().tree.start()).to_string(),
            StatementKind::Extension => {
                self.parsed().text_at(self.node().tree.start())[1..].to_string()
            }
            StatementKind::Snippet => self
                .parsed()
                .text_at(self.g.core.first_arg_token(self.id))
                .to_string(),
            _ => String::new(),
        }
    }
    /// A use line's snippet name; empty for the others.
    pub fn snippet_name(&self) -> String {
        match self.kind() {
            StatementKind::Use => self
                .parsed()
                .text_at(self.g.core.first_arg_token(self.id))
                .to_string(),
            _ => String::new(),
        }
    }
    /// Its values as written: a directive's and an extension line's; a set or use line's after its first argument.
    pub fn values(&self) -> Vec<WrittenValue> {
        many(&self.g, self.node().values.clone(), |g, id| WrittenValue {
            g,
            id,
        })
    }
    /// Its block: a directive's or an extension line's when written with one; a snippet line's body.
    pub fn block(&self) -> Option<WrittenBlock> {
        self.node().block.map(|id| WrittenBlock {
            g: self.g.clone(),
            id,
        })
    }
    /// A set line's variable.
    pub fn variable(&self) -> Option<Variable> {
        self.node().variable.map(|id| Variable {
            g: self.g.clone(),
            id,
        })
    }
    /// A snippet line's parameters.
    pub fn parameters(&self) -> Vec<Variable> {
        many(&self.g, self.node().parameters.clone(), |g, id| Variable {
            g,
            id,
        })
    }
    /// A use line's resolutions, one per copy.
    pub fn snippets(&self) -> Vec<Resolution> {
        let ids = self
            .g
            .binding
            .by_use
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        many(&self.g, ids, |g, id| Resolution { g, id })
    }
}

handle!(
    /// One value as written: a word, a string, a list, a slice, an index or a reference ($name).
    WrittenValue
);

impl WrittenValue {
    fn node(&self) -> &crate::written::core::ValNode {
        &self.g.core.values[self.id]
    }
    fn parsed(&self) -> &crate::written::core::Parsed {
        &self.g.core.documents[self.node().doc].parsed
    }
    /// Its kind.
    pub fn kind(&self) -> ValueKind {
        self.node().kind
    }
    /// Its exact text.
    pub fn text(&self) -> String {
        self.parsed()
            .text_of(self.node().vref.start, self.node().vref.end)
    }
    /// Where it is written.
    pub fn place(&self) -> Place {
        let path = self.g.core.documents[self.node().doc].path.clone();
        Place::new(
            path,
            self.parsed()
                .span_of(self.node().vref.start, self.node().vref.end),
        )
    }
    /// The statement it is written on.
    pub fn statement(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.node().statement,
        }
    }
    /// The list holding it, when it is an item.
    pub fn list(&self) -> Option<WrittenValue> {
        self.node().list.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// A list's items.
    pub fn items(&self) -> Vec<WrittenValue> {
        many(&self.g, self.node().items.clone(), |g, id| WrittenValue {
            g,
            id,
        })
    }
    /// A slice's or an index's name: a word or a reference.
    pub fn name_value(&self) -> Option<WrittenValue> {
        self.node().name.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// A slice's start bound.
    pub fn start(&self) -> Option<WrittenValue> {
        self.node().start.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// A slice's end bound.
    pub fn end(&self) -> Option<WrittenValue> {
        self.node().end.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// An index's bound.
    pub fn index(&self) -> Option<WrittenValue> {
        self.node().index.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// A reference's variable name, without its '$'.
    pub fn reference_name(&self) -> Option<String> {
        (self.kind() == ValueKind::Reference).then(|| self.text()[1..].to_string())
    }
    /// A reference's declaration: the variable it binds to by where it is written; None when free.
    pub fn declaration(&self) -> Option<Variable> {
        let name = self.reference_name()?;
        let core = &self.g.core;
        let doc = &core.documents[self.node().doc];
        let mut s = Some(self.node().statement);
        while let Some(at) = s {
            let parent = core.statements[at].parent;
            let items = match parent.and_then(|p| core.statements[p].block) {
                Some(b) => &core.blocks[b].handles,
                None => &core.blocks[doc.block].handles,
            };
            if let Some(pos) = items.iter().position(|&x| x == at) {
                for &candidate in items[..pos].iter().rev() {
                    let c = &core.statements[candidate];
                    if c.kind == StatementKind::Set
                        && core.variable_name(c.variable.unwrap()) == name
                    {
                        return Some(Variable {
                            g: self.g.clone(),
                            id: c.variable.unwrap(),
                        });
                    }
                }
            }
            if let Some(p) = parent {
                if core.statements[p].kind == StatementKind::Snippet {
                    for &param in &core.statements[p].parameters {
                        if core.variable_name(param) == name {
                            return Some(Variable {
                                g: self.g.clone(),
                                id: param,
                            });
                        }
                    }
                }
            }
            s = parent;
        }
        None
    }
    /// A reference's resolutions, one per copy.
    pub fn resolutions(&self) -> Vec<Resolution> {
        let ids = self
            .g
            .binding
            .by_reference
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        many(&self.g, ids, |g, id| Resolution { g, id })
    }
}

handle!(
    /// A variable: a set line's $name, a snippet's parameter or an override.
    Variable
);

impl Variable {
    fn node(&self) -> &crate::written::core::VarNode {
        &self.g.core.variables[self.id]
    }
    /// Its kind.
    pub fn kind(&self) -> VariableKind {
        self.node().kind
    }
    /// Its name, without '$'.
    pub fn name(&self) -> String {
        self.g.core.variable_name(self.id)
    }
    /// Where its $name is written; None for an override.
    pub fn place(&self) -> Option<Place> {
        let line = self.node().line?;
        let core = &self.g.core;
        let doc = &core.documents[core.statements[line].doc];
        let token = core.variable_token(self.id);
        Some(Place::new(
            doc.path.clone(),
            doc.parsed.span_of(token, token + 1),
        ))
    }
    /// A set variable's set line, or a parameter's snippet line.
    pub fn line(&self) -> Option<Statement> {
        self.node().line.map(|id| Statement {
            g: self.g.clone(),
            id,
        })
    }
    /// The reference resolutions it wins, in walk order.
    pub fn wins(&self) -> Vec<Resolution> {
        let me = Winner::Variable(self.id);
        let ids: Vec<usize> = self
            .g
            .binding
            .reference_resolutions
            .iter()
            .copied()
            .filter(|&r| self.g.binding.resolutions[r].winner == Some(me))
            .collect();
        many(&self.g, ids, |g, id| Resolution { g, id })
    }
    /// The reference resolutions where it is shadowed, in walk order.
    pub fn shadowed_at(&self) -> Vec<Resolution> {
        let me = Winner::Variable(self.id);
        let ids: Vec<usize> = self
            .g
            .binding
            .reference_resolutions
            .iter()
            .copied()
            .filter(|&r| self.g.binding.resolutions[r].shadowed.contains(&me))
            .collect();
        many(&self.g, ids, |g, id| Resolution { g, id })
    }
}

handle!(
    /// One copy of a statement: the statement, and the steps that brought it there.
    Copy
);

impl Copy {
    /// The statement.
    pub fn statement(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.g.binding.copies[self.id].statement,
        }
    }
    /// The steps that brought it there, innermost first.
    pub fn via(&self) -> &[Step] {
        &self.g.binding.copies[self.id].via
    }
}

handle!(
    /// An extension line's copy that splices files in: its specs and the files they matched.
    DocumentEdge
);

impl DocumentEdge {
    /// The extension line's copy.
    pub fn copy(&self) -> Copy {
        Copy {
            g: self.g.clone(),
            id: self.g.binding.edges[self.id].copy,
        }
    }
    /// The specs the extension gave.
    pub fn specs(&self) -> &[String] {
        &self.g.binding.edges[self.id].specs
    }
    /// The resolved paths it splices in.
    pub fn targets(&self) -> &[String] {
        &self.g.binding.edges[self.id].targets
    }
}

/// What a resolution picked: a variable (a reference's) or a snippet line (a use line's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    /// A variable.
    Variable(Variable),
    /// A snippet line.
    Snippet(Statement),
}

handle!(
    /// What a reference or a use line resolves to at one copy.
    Resolution
);

impl Resolution {
    fn node(&self) -> &crate::written::bind::ResNode {
        &self.g.binding.resolutions[self.id]
    }
    fn resolved(&self, w: Winner) -> Resolved {
        match w {
            Winner::Variable(id) => Resolved::Variable(Variable {
                g: self.g.clone(),
                id,
            }),
            Winner::Snippet(id) => Resolved::Snippet(Statement {
                g: self.g.clone(),
                id,
            }),
        }
    }
    /// The copy it was made at.
    pub fn copy(&self) -> Copy {
        Copy {
            g: self.g.clone(),
            id: self.node().copy,
        }
    }
    /// The winner; None when nothing is visible.
    pub fn winner(&self) -> Option<Resolved> {
        self.node().winner.map(|w| self.resolved(w))
    }
    /// The definitions it shadows, in the order the rule picks them.
    pub fn shadowed(&self) -> Vec<Resolved> {
        self.node()
            .shadowed
            .iter()
            .map(|&w| self.resolved(w))
            .collect()
    }
    /// A reference resolution's reference.
    pub fn reference(&self) -> Option<WrittenValue> {
        self.node().reference.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// A reference resolution's winner's values as written.
    pub fn values(&self) -> Vec<WrittenValue> {
        let ids: Vec<ValId> = self.node().values.clone();
        many(&self.g, ids, |g, id| WrittenValue { g, id })
    }
}

/// The expansion (spec 6.10): every directive after variables, snippets and extensions, with the unreadable
/// statements and the graph's diagnostics.
#[derive(Clone)]
pub struct Expansion(pub(crate) Arc<GraphData>);

impl Expansion {
    /// The top-level directives.
    pub fn block(&self) -> ExpansionBlock {
        ExpansionBlock {
            g: self.0.clone(),
            id: self.0.expansion.top,
        }
    }
    /// The top level's unreadable statements.
    pub fn unreadable(&self) -> Vec<UnreadableExpansion> {
        many(&self.0, self.0.expansion.top_unreadable.clone(), |g, id| {
            UnreadableExpansion { g, id }
        })
    }
    /// The graph's diagnostics.
    pub fn diagnostics(&self) -> &[LocatedDiagnostic] {
        &self.0.diagnostics
    }
}

handle!(
    /// A block of directive expansions.
    ExpansionBlock
);

impl ExpansionBlock {
    /// Its directive expansions, in order.
    pub fn items(&self) -> Vec<DirectiveExpansion> {
        many(
            &self.g,
            self.g.expansion.blocks[self.id].clone(),
            |g, id| DirectiveExpansion { g, id },
        )
    }
}

handle!(
    /// One directive after expansion: its written directive, origin, values and block.
    DirectiveExpansion
);

impl DirectiveExpansion {
    fn node(&self) -> &crate::written::DirExpNode {
        &self.g.expansion.directives[self.id]
    }
    /// The directive as written.
    pub fn written(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.node().written,
        }
    }
    /// Where its name is, and the steps that brought it there.
    pub fn origin(&self) -> &DirectiveOrigin {
        &self.node().origin
    }
    /// Its values, expanded.
    pub fn values(&self) -> Vec<ExpandedValue> {
        self.node()
            .values
            .iter()
            .map(|&id| ExpandedValue::of(&self.g, id))
            .collect()
    }
    /// Its block, when written with one.
    pub fn block(&self) -> Option<ExpansionBlock> {
        self.node().block.map(|id| ExpansionBlock {
            g: self.g.clone(),
            id,
        })
    }
    /// Its block's unreadable statements.
    pub fn unreadable(&self) -> Vec<UnreadableExpansion> {
        many(&self.g, self.node().unreadable.clone(), |g, id| {
            UnreadableExpansion { g, id }
        })
    }
}

handle!(
    /// A statement the expansion could not read at one copy.
    UnreadableExpansion
);

impl UnreadableExpansion {
    fn node(&self) -> &crate::written::UnrNode {
        &self.g.expansion.unreadables[self.id]
    }
    /// The statement as written.
    pub fn written(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.node().written,
        }
    }
    /// Why it cannot be read.
    pub fn reason(&self) -> UnreadableReason {
        self.node().reason
    }
    /// Where it is, and the steps that brought it there.
    pub fn origin(&self) -> &DirectiveOrigin {
        &self.node().origin
    }
}

impl fmt::Debug for Expansion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Expansion")
    }
}

// ---- expanded values

#[derive(Clone)]
enum ExpSource {
    Graph(Arc<GraphData>),
    Copied(Arc<Vec<ExpNode>>),
}

/// One value after expansion (spec 2.9): its kind, canonical text and origin, and the readers.
#[derive(Clone)]
pub struct ExpandedValue {
    src: ExpSource,
    id: ExpId,
}

/// A slice's or an index's reading: name[start~end] or name[i].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SliceOrIndex {
    /// A slice: its name and bounds, either absent.
    Slice {
        name: String,
        start: Option<i64>,
        end: Option<i64>,
    },
    /// An index: its name and index.
    Index { name: String, index: i64 },
}

impl PartialEq for ExpandedValue {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && match (&self.src, &other.src) {
                (ExpSource::Graph(a), ExpSource::Graph(b)) => Arc::ptr_eq(a, b),
                (ExpSource::Copied(a), ExpSource::Copied(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl fmt::Debug for ExpandedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ExpandedValue({})", self.text())
    }
}

impl fmt::Display for ExpandedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

impl ExpandedValue {
    pub(crate) fn of(g: &Arc<GraphData>, id: ExpId) -> Self {
        ExpandedValue {
            src: ExpSource::Graph(g.clone()),
            id,
        }
    }

    /// A value's subtree copied out of a binding being built, for an extension's use.
    pub(crate) fn copied_out(exp: &[ExpNode], id: ExpId) -> Self {
        let mut out: Vec<ExpNode> = Vec::new();
        fn copy(exp: &[ExpNode], id: ExpId, out: &mut Vec<ExpNode>) -> ExpId {
            let mut node = exp[id].clone();
            node.items = node.items.iter().map(|&i| copy(exp, i, out)).collect();
            out.push(node);
            out.len() - 1
        }
        let root = copy(exp, id, &mut out);
        ExpandedValue {
            src: ExpSource::Copied(Arc::new(out)),
            id: root,
        }
    }

    fn node(&self) -> &ExpNode {
        match &self.src {
            ExpSource::Graph(g) => g.exp(self.id),
            ExpSource::Copied(a) => &a[self.id],
        }
    }

    fn sibling(&self, id: ExpId) -> ExpandedValue {
        ExpandedValue {
            src: self.src.clone(),
            id,
        }
    }

    fn graph(&self, member: &str) -> &Arc<GraphData> {
        match &self.src {
            ExpSource::Graph(g) => g,
            ExpSource::Copied(_) => misuse(format!(
                "{member}(): not available on a value given to an extension"
            )),
        }
    }

    /// Its kind: any value kind but a reference.
    pub fn kind(&self) -> ValueKind {
        self.node().kind
    }
    /// Its canonical text (spec 2.9).
    pub fn text(&self) -> &str {
        &self.node().text
    }
    /// Where its text is, and the steps that brought it there.
    pub fn origin(&self) -> &Origin {
        &self.node().origin
    }
    /// The $name on the statement's own line that brought it, else the written value itself.
    ///
    /// # Panics
    /// For an override's value read on no line, or a value given to an extension (a misuse error).
    pub fn written(&self) -> WrittenValue {
        let g = self.graph("written");
        let node = self.node();
        if let Some(&first) = node.chain.first() {
            if let Some(reference) = g.binding.resolutions[first].reference {
                return WrittenValue {
                    g: g.clone(),
                    id: reference,
                };
            }
        }
        match node.definition {
            Some(id) => WrittenValue { g: g.clone(), id },
            None => misuse("written(): an expanded value read on no line".to_string()),
        }
    }
    /// The written value at the end of its chain; None for an override's.
    pub fn definition(&self) -> Option<WrittenValue> {
        let g = self.graph("definition");
        self.node()
            .definition
            .map(|id| WrittenValue { g: g.clone(), id })
    }
    /// One resolution per variable step, the statement's own $name first.
    pub fn chain(&self) -> Vec<Resolution> {
        let g = self.graph("chain");
        many(g, self.node().chain.clone(), |g, id| Resolution { g, id })
    }

    fn wrong_kind(&self, wanted: &str) -> Error {
        let n = self.node();
        code_error(
            &n.origin,
            DiagnosticCode::WrongValueKind,
            &format!("wanted {wanted}, found a {}: {}", n.kind, n.text),
        )
        .into()
    }

    /// A word's text; E4002 for any other kind.
    pub fn word(&self) -> Result<String, Error> {
        let n = self.node();
        if n.kind != ValueKind::Word {
            return Err(self.wrong_kind("a word"));
        }
        Ok(n.value.clone())
    }
    /// A word's text or a string's decoded value; E4002 for any other kind.
    pub fn string(&self) -> Result<String, Error> {
        let n = self.node();
        if n.kind != ValueKind::Word && n.kind != ValueKind::String {
            return Err(self.wrong_kind("a word or a string"));
        }
        Ok(n.value.clone())
    }
    /// The number a word spells (NumberText); E4004 when it spells none.
    pub fn number(&self) -> Result<f64, Error> {
        let word = self.word()?;
        rules::number_of(&word).ok_or_else(|| {
            code_error(self.origin(), DiagnosticCode::NotANumber, self.text()).into()
        })
    }
    /// The integer a word spells (IntegerText, within plus or minus 2^53-1); E4005 otherwise.
    pub fn integer(&self) -> Result<i64, Error> {
        let word = self.word()?;
        rules::integer_of(&word).ok_or_else(|| {
            code_error(self.origin(), DiagnosticCode::NotAnInteger, self.text()).into()
        })
    }
    /// true or false; E4006 for any other word.
    pub fn boolean(&self) -> Result<bool, Error> {
        let word = self.word()?;
        rules::boolean_of(&word).ok_or_else(|| {
            code_error(self.origin(), DiagnosticCode::NotABoolean, self.text()).into()
        })
    }
    /// A list's items; E4002 for any other kind.
    pub fn list(&self) -> Result<Vec<ExpandedValue>, Error> {
        let n = self.node();
        if n.kind != ValueKind::List {
            return Err(self.wrong_kind("a list"));
        }
        Ok(n.items.iter().map(|&i| self.sibling(i)).collect())
    }
    /// A slice's or an index's reading; E4002 for any other kind.
    pub fn slice(&self) -> Result<SliceOrIndex, Error> {
        let n = self.node();
        match n.kind {
            ValueKind::Index => Ok(SliceOrIndex::Index {
                name: n.name.clone(),
                index: n.index,
            }),
            ValueKind::Slice => Ok(SliceOrIndex::Slice {
                name: n.name.clone(),
                start: n.start,
                end: n.end,
            }),
            _ => Err(self.wrong_kind("a slice or an index")),
        }
    }
    /// A program's own problem placed on this value: returned, not raised.
    pub fn error(&self, message: &str, code: ProgramCode) -> DiagnosticError {
        let (place, via) = locate(self.origin());
        DiagnosticError::new(LocatedDiagnostic::new(
            Code::Program(code),
            message,
            place,
            via,
        ))
    }
    /// A list's items (no check: empty for another kind).
    pub fn items(&self) -> Vec<ExpandedValue> {
        self.node().items.iter().map(|&i| self.sibling(i)).collect()
    }
}

/// The file place and steps of an origin: an override is placed on the $name that used it (its first step).
pub(crate) fn locate(origin: &Origin) -> (Place, Vec<Step>) {
    match origin.place() {
        PlaceOrOverride::Place(p) => (p.clone(), origin.via().to_vec()),
        PlaceOrOverride::Override(o) => {
            let via = origin.via();
            if via.is_empty() {
                misuse(format!("override {} has no variable step", o.variable()));
            }
            (via[0].place().clone(), via[1..].to_vec())
        }
    }
}

/// knobly's own located error for a value.
pub(crate) fn code_error(origin: &Origin, code: DiagnosticCode, detail: &str) -> DiagnosticError {
    let (place, via) = locate(origin);
    DiagnosticError::new(LocatedDiagnostic::new(
        Code::Knobly(code),
        describe(code, Some(detail)),
        place,
        via,
    ))
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn is<T: Send + Sync>() {}
    is::<DocumentGraph>();
    is::<Statement>();
    is::<ExpandedValue>();
    let _: Option<DocId> = None;
    let _: Option<VarId> = None;
}
