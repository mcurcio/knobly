//! The written layer's handles. A live handle (a document, block, statement, value or variable) is its graph's
//! shared state and a slot: cheap to clone, `Send` and `Sync`, equal when it names the same object of the same graph.
//! An edit keeps the slots of the things whose tokens it leaves (spec 6.1) and detaches the rest; a detached handle
//! panics with a [`DetachedError`](crate::DetachedError) in every member but `kind` and `is_detached`. Every member
//! takes the graph's lock for the whole call. A snapshot (a copy, an edge, a resolution, the expansion and its items,
//! an expanded value) keeps the worked-out state it came from, so its getters borrow; the handles it hands out are
//! live.

use std::fmt;
use std::sync::Arc;

use crate::api::{DiagnosticCode, StatementKind, UnreadableReason, ValueKind, VariableKind};
use crate::diagnostic::describe;
use crate::error::{index_out_of_range, misuse, DiagnosticError, Error, SaveError};
use crate::io::{DocumentWriter, FileWrite, WriteError};
use crate::rules;
use crate::shared::{
    Code, DirectiveOrigin, LocatedDiagnostic, Origin, Place, PlaceOrOverride, ProgramCode, Step,
};
use crate::syntax::Syntax;
use crate::written::bind::{ExpId, ExpNode, Winner};
use crate::written::core::{owned_range, Core, StmtId, ValId, VarId};
use crate::written::edits;
use crate::written::state::{GraphRef, Worked};
use crate::written::{
    check_directive_name, check_override, check_variable_name, read_unread, ConfigText,
};

macro_rules! live_handle {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone)]
        pub struct $name {
            pub(crate) g: GraphRef,
            pub(crate) id: usize,
        }

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                self.g.same(&other.g) && self.id == other.id
            }
        }

        impl Eq for $name {}

        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                self.g.address().hash(state);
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

macro_rules! snapshot {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Clone)]
        pub struct $name {
            pub(crate) g: GraphRef,
            pub(crate) w: Arc<Worked>,
            pub(crate) id: usize,
        }

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.w, &other.w) && self.id == other.id
            }
        }

        impl Eq for $name {}

        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                (Arc::as_ptr(&self.w) as usize).hash(state);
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

fn statements(g: &GraphRef, ids: impl IntoIterator<Item = StmtId>) -> Vec<Statement> {
    ids.into_iter()
        .map(|id| Statement { g: g.clone(), id })
        .collect()
}

fn values(g: &GraphRef, ids: impl IntoIterator<Item = ValId>) -> Vec<WrittenValue> {
    ids.into_iter()
        .map(|id| WrittenValue { g: g.clone(), id })
        .collect()
}

fn variables(g: &GraphRef, ids: impl IntoIterator<Item = VarId>) -> Vec<Variable> {
    ids.into_iter()
        .map(|id| Variable { g: g.clone(), id })
        .collect()
}

fn snapshots<T>(
    g: &GraphRef,
    w: &Arc<Worked>,
    ids: impl IntoIterator<Item = usize>,
    make: fn(GraphRef, Arc<Worked>, usize) -> T,
) -> Vec<T> {
    ids.into_iter()
        .map(|id| make(g.clone(), w.clone(), id))
        .collect()
}

fn document(g: &GraphRef, core: &Core, id: usize) -> Document {
    Document {
        g: g.clone(),
        id,
        path: core.documents[id].path.clone(),
    }
}

/// A statement's name: a directive's; an extension line's without its '@'; a snippet line's snippet name. Empty for
/// the others.
pub(super) fn statement_name(core: &Core, id: StmtId) -> String {
    let node = &core.statements[id];
    let parsed = &core.documents[node.doc].parsed;
    match node.kind {
        StatementKind::Directive => parsed.text_at(node.tree.start()).to_string(),
        StatementKind::Extension => parsed.text_at(node.tree.start())[1..].to_string(),
        StatementKind::Snippet => parsed.text_at(core.first_arg_token(id)).to_string(),
        _ => String::new(),
    }
}

/// Every set line's and snippet line's variables (documents in order, then text order), then the overrides'.
fn all_variables(core: &Core) -> Vec<VarId> {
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
    all
}

/// The variable a reference binds to by where it is written; None when free. Nearest first, as the binding picks:
/// block by block outward, the set lines above in that block, then the parameters of the snippet whose body it is.
fn declaration_of(core: &Core, reference: ValId, name: &str) -> Option<VarId> {
    let value = &core.values[reference];
    let doc = &core.documents[value.doc];
    let mut s = Some(value.statement);
    while let Some(at) = s {
        let parent = core.statements[at].parent;
        let items = match parent.and_then(|p| core.statements[p].block) {
            Some(b) => &core.blocks[b].handles,
            None => &core.blocks[doc.block].handles,
        };
        if let Some(pos) = items.iter().position(|&x| x == at) {
            for &candidate in items[..pos].iter().rev() {
                let c = &core.statements[candidate];
                if c.kind == StatementKind::Set && core.variable_name(c.variable.unwrap()) == name {
                    return c.variable;
                }
            }
        }
        if let Some(p) = parent {
            if core.statements[p].kind == StatementKind::Snippet {
                for &param in &core.statements[p].parameters {
                    if core.variable_name(param) == name {
                        return Some(param);
                    }
                }
            }
        }
        s = parent;
    }
    None
}

// ---- the graph

/// A loaded config as written: every document, its overrides, its edges, variables and diagnostics, and its
/// expansion; edited through its handles, read again and saved. A clone is the same graph. One lock inside is held for
/// each whole call on the graph or its handles (sources, writers and extensions included), so calls from several
/// threads take turns. Re-entry on the same thread (a source, writer or extension that calls back into the graph it
/// serves) panics with a misuse error; a call from another thread while a source, writer or extension runs waits for
/// it, so a port that waits on such a call deadlocks.
#[derive(Clone)]
pub struct DocumentGraph(pub(crate) GraphRef);

impl fmt::Debug for DocumentGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DocumentGraph({})", self.0.version())
    }
}

impl DocumentGraph {
    /// The root document.
    pub fn root(&self) -> Document {
        let state = self.0.lock();
        document(&self.0, &state.core, 0)
    }
    /// Every document, in read order (the root first).
    pub fn documents(&self) -> Vec<Document> {
        let state = self.0.lock();
        (0..state.core.documents.len())
            .map(|id| document(&self.0, &state.core, id))
            .collect()
    }
    /// The document of a resolved path.
    pub fn document(&self, resolved_path: &str) -> Option<Document> {
        let state = self.0.lock();
        state
            .core
            .document(resolved_path)
            .map(|id| document(&self.0, &state.core, id))
    }
    /// The fingerprint of this load (spec 6.3, 6.11): the SHA-256, as 64 lowercase hex digits, of every answer the
    /// document source gave the load, in the order it asked. Two loads that got the same answers have the same
    /// version, whatever their overrides. Edits, `read` and `save` leave it as the load fixed it.
    pub fn version(&self) -> &str {
        self.0.version()
    }
    /// The overrides, by name, in order: those it was loaded with, as `set_override` left them.
    pub fn overrides(&self) -> Vec<(String, String)> {
        self.0.lock().core.override_texts.clone()
    }
    /// Every extension line's copy that splices files in, in walk order.
    pub fn edges(&self) -> Vec<DocumentEdge> {
        let w = self.0.lock().worked();
        snapshots(&self.0, &w, 0..w.binding.edges.len(), |g, w, id| {
            DocumentEdge { g, w, id }
        })
    }
    /// The edges whose files are not read (E3007): none after a load or a `read`, which read every file they can.
    pub fn unread(&self) -> Vec<DocumentEdge> {
        let w = self.0.lock().worked();
        let ids = w.binding.unread.clone();
        snapshots(&self.0, &w, ids, |g, w, id| DocumentEdge { g, w, id })
    }
    /// Every set line's and snippet line's variables (documents in order, then text order), then the overrides'.
    pub fn variables(&self) -> Vec<Variable> {
        let state = self.0.lock();
        variables(&self.0, all_variables(&state.core))
    }
    /// The variables of one name.
    pub fn variables_named(&self, name: &str) -> Vec<Variable> {
        let state = self.0.lock();
        let core = &state.core;
        let ids = all_variables(core)
            .into_iter()
            .filter(|&v| core.variable_name(v) == name);
        variables(&self.0, ids)
    }
    /// Every document's syntax diagnostics (documents in order), then what the expansion found, in walk order.
    pub fn diagnostics(&self) -> Vec<LocatedDiagnostic> {
        self.0.lock().worked().diagnostics.clone()
    }
    /// The expansion: every directive after variables, snippets and extensions, with the unreadable statements.
    pub fn expand(&self) -> Expansion {
        Expansion {
            g: self.0.clone(),
            w: self.0.lock().worked(),
        }
    }

    /// Adds, changes or (with `None`) removes one override (spec 6.3), through the check of an override. A changed
    /// name keeps its place in `overrides()`; a new one, or one removed before, goes at the end. One name keeps one
    /// variable for the graph's life.
    ///
    /// # Errors
    /// A bad text error for a text that is not values, that names a `$name`, or that holds no value; nothing changes.
    ///
    /// # Panics
    /// For a name that is not a variable name (a misuse error; [`is_variable_name`](crate::written::is_variable_name)
    /// checks first).
    pub fn set_override(&self, name: &str, text: Option<&ConfigText>) -> Result<(), Error> {
        check_variable_name(name);
        let mut state = self.0.lock();
        let mut core = state.core.clone();
        match text {
            None => {
                let Some(at) = core.override_texts.iter().position(|(n, _)| n == name) else {
                    return Ok(());
                };
                core.override_texts.remove(at);
                core.overrides.remove(name);
            }
            Some(text) => check_override(&mut core, name, text.as_str())?,
        }
        state.commit(core, None);
        Ok(())
    }

    /// Resolves and reads what `unread()` names, through the graph's document source, until nothing new is named
    /// (spec 6.3); keeps every text and every failure it already had. Returns the resolved paths this call read, in
    /// read order.
    pub fn read(&self) -> Vec<String> {
        let mut state = self.0.lock();
        let mut core = state.core.clone();
        let (read, binding) = read_unread(&mut core, &mut Vec::new());
        let worked = Arc::new(Worked::of(&core, binding));
        state.commit(core, Some(worked));
        read
    }

    /// Hands every document whose text differs from its saved text to `writer` in one batch (spec 6.8), in
    /// documents order; with none, the writer is not called. When the writer succeeds, each written document's saved
    /// text becomes the text handed over. Returns the resolved paths handed over.
    ///
    /// # Errors
    /// A save error when the writer fails: its lost update unchanged, or any other failure with the paths handed over
    /// and the failure as its cause. No saved text changes.
    pub fn save(&self, writer: &dyn DocumentWriter) -> Result<Vec<String>, Error> {
        let mut state = self.0.lock();
        let mut changed = Vec::new();
        let mut files = Vec::new();
        for (id, doc) in state.core.documents.iter().enumerate() {
            if doc.parsed.text != *doc.saved {
                changed.push(id);
                files.push(FileWrite {
                    resolved_path: doc.path.to_string(),
                    text: doc.parsed.text.clone(),
                    saved_text: doc.saved.to_string(),
                });
            }
        }
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<String> = files.iter().map(|f| f.resolved_path.clone()).collect();
        match writer.write(&files) {
            Ok(()) => {}
            Err(WriteError::LostUpdate(e)) => return Err(SaveError::LostUpdate(e).into()),
            Err(WriteError::Failed(cause)) => return Err(SaveError::Failed { paths, cause }.into()),
        }
        let saved: Vec<Arc<str>> = files.into_iter().map(|f| Arc::from(f.text)).collect();
        for (id, text) in changed.into_iter().zip(saved) {
            state.core.documents[id].saved = text;
        }
        Ok(paths)
    }
}

// ---- documents

/// One file of the graph. Never detached: an edit changes its text, not the document.
#[derive(Clone)]
pub struct Document {
    pub(crate) g: GraphRef,
    pub(crate) id: usize,
    path: Arc<str>,
}

impl PartialEq for Document {
    fn eq(&self, other: &Self) -> bool {
        self.g.same(&other.g) && self.id == other.id
    }
}

impl Eq for Document {}

impl std::hash::Hash for Document {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.g.address().hash(state);
        self.id.hash(state);
    }
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Document({})", self.path)
    }
}

impl Document {
    /// The path the source resolved it to.
    pub fn resolved_path(&self) -> &str {
        &self.path
    }
    /// Its text when read or last saved.
    pub fn saved_text(&self) -> String {
        self.g.lock().core.documents[self.id].saved.to_string()
    }
    /// Its current text.
    pub fn text(&self) -> String {
        self.g.lock().core.documents[self.id].parsed.text.clone()
    }
    /// Its current parse.
    pub fn syntax(&self) -> Syntax {
        self.g.lock().core.documents[self.id].parsed.syntax.clone()
    }
    /// Its top-level statements.
    pub fn block(&self) -> WrittenBlock {
        WrittenBlock {
            g: self.g.clone(),
            id: self.g.lock().core.documents[self.id].block,
        }
    }
    /// The edges that splice it in, in walk order.
    pub fn included_by(&self) -> Vec<DocumentEdge> {
        let w = self.g.lock().worked();
        let ids: Vec<usize> = w
            .binding
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.targets.iter().any(|t| **t == *self.path))
            .map(|(i, _)| i)
            .collect();
        snapshots(&self.g, &w, ids, |g, w, id| DocumentEdge { g, w, id })
    }
    /// Replaces its whole text with any text, broken or not (spec 6.4). Every handle into it but the document itself
    /// detaches; its saved text is untouched.
    pub fn replace_with_text(&self, text: &ConfigText) {
        let mut state = self.g.lock();
        let mut core = state.core.clone();
        edits::replace_document(&mut core, self.id, text.as_str());
        state.commit(core, None);
    }
}

live_handle!(
    /// The statements of a document's top level or of a statement's block.
    WrittenBlock
);

impl WrittenBlock {
    fn with<T>(&self, read: impl FnOnce(&Core, &[StmtId]) -> T) -> T {
        let state = self.g.lock();
        read(&state.core, &state.core.live_block(self.id).handles)
    }
    /// Its statements, in order.
    ///
    /// # Panics
    /// When its owner is detached (a detached error), as in every member but `is_detached`.
    pub fn statements(&self) -> Vec<Statement> {
        self.with(|_, ids| statements(&self.g, ids.iter().copied()))
    }
    /// How many statements it holds.
    pub fn len(&self) -> usize {
        self.with(|_, ids| ids.len())
    }
    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.with(|_, ids| ids.is_empty())
    }
    /// The statement at an index.
    pub fn get(&self, index: usize) -> Option<Statement> {
        self.with(|_, ids| {
            ids.get(index).map(|&id| Statement {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// Its directives, of one name when given.
    pub fn directives(&self, name: Option<&str>) -> Vec<Statement> {
        self.with(|core, ids| {
            let found = ids.iter().copied().filter(|&s| {
                core.statements[s].kind == StatementKind::Directive
                    && name.is_none_or(|n| statement_name(core, s) == n)
            });
            statements(&self.g, found)
        })
    }
    /// Whether an edit detached the statement whose block it is.
    pub fn is_detached(&self) -> bool {
        self.g.lock().core.block_detached(self.id)
    }
    /// Inserts statements before the one at `index` (`len()` appends), on lines of their own, indented as their
    /// siblings (spec 6.5); returns the new statements.
    ///
    /// # Errors
    /// A bad text error for a text that is not statements, or that breaks a statement rule; nothing changes.
    ///
    /// # Panics
    /// For an index past `len()` (an index out of range); when its owner is detached (a detached error).
    pub fn insert_statements(
        &self,
        index: usize,
        text: &ConfigText,
    ) -> Result<Vec<Statement>, Error> {
        let mut state = self.g.lock();
        let count = state.core.live_block(self.id).handles.len();
        if index > count {
            index_out_of_range(format!("statement index {index} is outside 0..{count}"));
        }
        let mut core = state.core.clone();
        let made = edits::insert_statements(&mut core, self.id, index, text.as_str())?;
        state.commit(core, None);
        Ok(statements(&self.g, made))
    }
    /// Inserts statements at the end, as `insert_statements(len(), text)` does.
    ///
    /// # Errors
    /// As [`WrittenBlock::insert_statements`].
    ///
    /// # Panics
    /// When its owner is detached (a detached error).
    pub fn add_statements(&self, text: &ConfigText) -> Result<Vec<Statement>, Error> {
        let mut state = self.g.lock();
        let count = state.core.live_block(self.id).handles.len();
        let mut core = state.core.clone();
        let made = edits::insert_statements(&mut core, self.id, count, text.as_str())?;
        state.commit(core, None);
        Ok(statements(&self.g, made))
    }
}

// ---- statements

live_handle!(
    /// One statement as written: a directive, an extension line, a set, snippet or use line, or a line that cannot be
    /// read. Its kind's own members are on it; each says which kinds have it. Every member but `kind` and
    /// `is_detached` panics with a detached error once an edit detached it.
    Statement
);

impl Statement {
    /// Runs `read` on the live statement's core, under the graph's lock.
    fn with<T>(&self, read: impl FnOnce(&Core) -> T) -> T {
        let state = self.g.lock();
        state.core.live_statement(self.id);
        read(&state.core)
    }
    /// Runs an edit on a clone of the core, under the lock, and commits it when it succeeds.
    fn edit<T>(&self, change: impl FnOnce(&mut Core) -> Result<T, Error>) -> Result<T, Error> {
        let mut state = self.g.lock();
        state.core.live_statement(self.id);
        let mut core = state.core.clone();
        let out = change(&mut core)?;
        state.commit(core, None);
        Ok(out)
    }
    /// Its kind (also when detached).
    pub fn kind(&self) -> StatementKind {
        self.g.lock().core.statements[self.id].kind
    }
    /// Whether an edit detached it.
    pub fn is_detached(&self) -> bool {
        self.g.lock().core.statement_detached(self.id)
    }
    /// Its document.
    pub fn document(&self) -> Document {
        self.with(|core| document(&self.g, core, core.statements[self.id].doc))
    }
    /// The statement whose block holds it; None at a document's top level.
    pub fn parent(&self) -> Option<Statement> {
        self.with(|core| {
            core.statements[self.id].parent.map(|id| Statement {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// Its owned span: from a comment line directly above it to its trailing comment.
    pub fn place(&self) -> Place {
        self.with(|core| {
            let node = &core.statements[self.id];
            let doc = &core.documents[node.doc];
            let (a, b) = owned_range(&doc.parsed, &node.tree);
            Place::new(&*doc.path, doc.parsed.span_of(a, b))
        })
    }
    /// Its owned text.
    pub fn text(&self) -> String {
        self.with(|core| {
            let node = &core.statements[self.id];
            let parsed = &core.documents[node.doc].parsed;
            let (a, b) = owned_range(parsed, &node.tree);
            parsed.text_of(a, b)
        })
    }
    /// Every copy of it the expansion made, in walk order.
    pub fn copies(&self) -> Vec<Copy> {
        let w = {
            let mut state = self.g.lock();
            state.core.live_statement(self.id);
            state.worked()
        };
        let ids = w
            .binding
            .copies_of
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        snapshots(&self.g, &w, ids, |g, w, id| Copy { g, w, id })
    }
    /// A directive's name; an extension line's without its '@'; a snippet line's snippet name. Empty for the others.
    pub fn name(&self) -> String {
        self.with(|core| statement_name(core, self.id))
    }
    /// A use line's snippet name; empty for the others.
    pub fn snippet_name(&self) -> String {
        self.with(|core| match core.statements[self.id].kind {
            StatementKind::Use => {
                let parsed = &core.documents[core.statements[self.id].doc].parsed;
                parsed.text_at(core.first_arg_token(self.id)).to_string()
            }
            _ => String::new(),
        })
    }
    /// Its values as written: a directive's and an extension line's; a set or use line's after its first argument.
    pub fn values(&self) -> Vec<WrittenValue> {
        self.with(|core| values(&self.g, core.statements[self.id].values.iter().copied()))
    }
    /// Its block: a directive's or an extension line's when written with one; a snippet line's body.
    pub fn block(&self) -> Option<WrittenBlock> {
        self.with(|core| {
            core.statements[self.id].block.map(|id| WrittenBlock {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// A set line's variable.
    pub fn variable(&self) -> Option<Variable> {
        self.with(|core| {
            core.statements[self.id].variable.map(|id| Variable {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// A snippet line's parameters.
    pub fn parameters(&self) -> Vec<Variable> {
        self.with(|core| variables(&self.g, core.statements[self.id].parameters.iter().copied()))
    }
    /// A use line's resolutions, one per copy.
    pub fn snippets(&self) -> Vec<Resolution> {
        let w = {
            let mut state = self.g.lock();
            state.core.live_statement(self.id);
            state.worked()
        };
        let ids = w.binding.by_use.get(&self.id).cloned().unwrap_or_default();
        snapshots(&self.g, &w, ids, |g, w, id| Resolution { g, w, id })
    }

    /// Replaces it and its owned comments with zero or more statements, indented as it was (spec 6.4); returns the
    /// new statements. This handle detaches; blank text removes it.
    ///
    /// # Errors
    /// A bad text error for a text that is not statements, or that breaks a statement rule; nothing changes.
    pub fn replace_with_text(&self, text: &ConfigText) -> Result<Vec<Statement>, Error> {
        let made = self.edit(|core| edits::replace_statement(core, self.id, text.as_str()))?;
        Ok(statements(&self.g, made))
    }
    /// Removes it with its owned comments, and its line when nothing else is on it (spec 6.4); then it is detached.
    ///
    /// # Errors
    /// A bad text error (E2010) when the document, already nested past MAX_NESTING, would still be past it (spec 2.8);
    /// nothing changes.
    pub fn remove(&self) -> Result<(), Error> {
        self.edit(|core| edits::remove_statement(core, self.id))
    }
    /// Inserts statements before this one, as its block's `insert_statements` does at this one's index.
    ///
    /// # Errors
    /// As [`WrittenBlock::insert_statements`].
    pub fn insert_before(&self, text: &ConfigText) -> Result<Vec<Statement>, Error> {
        let made = self.edit(|core| {
            let block = edits::containing_block(core, self.id);
            let at = edits::position_of(core, block, self.id);
            edits::insert_statements(core, block, at, text.as_str())
        })?;
        Ok(statements(&self.g, made))
    }
    /// Inserts statements after this one, as its block's `insert_statements` does at the index after this one's.
    ///
    /// # Errors
    /// As [`WrittenBlock::insert_statements`].
    pub fn insert_after(&self, text: &ConfigText) -> Result<Vec<Statement>, Error> {
        let made = self.edit(|core| {
            let block = edits::containing_block(core, self.id);
            let at = edits::position_of(core, block, self.id);
            edits::insert_statements(core, block, at + 1, text.as_str())
        })?;
        Ok(statements(&self.g, made))
    }
    /// The statement as its kind's own type, with that kind's reads and edits.
    pub fn view(&self) -> StatementView {
        let kind = self.with(|core| core.statements[self.id].kind);
        let s = self.clone();
        match kind {
            StatementKind::Directive => StatementView::Directive(WrittenDirective(s)),
            StatementKind::Extension => StatementView::Extension(ExtensionLine(s)),
            StatementKind::Set => StatementView::Set(SetLine(s)),
            StatementKind::Snippet => StatementView::Snippet(SnippetLine(s)),
            StatementKind::Use => StatementView::Use(UseLine(s)),
            StatementKind::Unreadable => StatementView::Unreadable(UnreadableLine(s)),
        }
    }
    /// Panics with a detached error when an edit detached it; the views' `as_statement` checks through it.
    fn live(&self) -> Statement {
        self.with(|_| ());
        self.clone()
    }
    /// A directive's rename: its name token; the handle stays. Only [`WrittenDirective`] calls it.
    fn rename_directive(&self, name: &str) -> Result<(), Error> {
        self.edit(|core| {
            check_directive_name(name);
            edits::rename_statement(core, self.id, name)
        })
    }
    /// Replaces its values with `text`: a directive's and an extension line's values, a set or use line's values after
    /// its first argument. Only the views of those four kinds call it.
    fn set_values(&self, text: &ConfigText) -> Result<(), Error> {
        self.edit(|core| {
            let after = match core.statements[self.id].kind {
                StatementKind::Directive | StatementKind::Extension => {
                    core.statements[self.id].tree.start()
                }
                _ => core.first_arg_token(self.id),
            };
            edits::replace_values(core, self.id, after, text.as_str())
        })
    }
}

/// A statement as its kind's own type ([`Statement::view`]): each kind's type has that kind's reads and its edits, so
/// an edit a kind does not have does not compile. No edit changes a statement's kind, so a view never goes stale.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StatementView {
    /// A directive.
    Directive(WrittenDirective),
    /// An extension line (`@include "x.conf";`).
    Extension(ExtensionLine),
    /// A set line (`@set $name values;`).
    Set(SetLine),
    /// A snippet line (`@snippet name $param { body }`).
    Snippet(SnippetLine),
    /// A use line (`@use name values;`).
    Use(UseLine),
    /// A statement that cannot be read by its text alone.
    Unreadable(UnreadableLine),
}

/// A kind's own type over a live handle: equal, hashed and cloned as the handle it wraps. Every member but `kind` and
/// `is_detached` panics with a detached error once an edit detached it.
macro_rules! view {
    ($(#[$m:meta])* $name:ident($inner:ident) -> $kind:ident, $as:ident) => {
        $(#[$m])*
        #[derive(Clone, PartialEq, Eq, Hash)]
        pub struct $name($inner);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0.id)
            }
        }

        impl $name {
            /// Its kind (spec 2.10), as its handle's (also when detached).
            pub fn kind(&self) -> $kind {
                self.0.kind()
            }
            /// Whether an edit detached it.
            pub fn is_detached(&self) -> bool {
                self.0.is_detached()
            }
            #[doc = concat!("The same object as a [`", stringify!($inner), "`], for the members every kind has.")]
            pub fn $as(&self) -> $inner {
                self.0.live()
            }
        }
    };
}

view!(
    /// A directive (spec 6.5): its name, values and block; `rename` and `set`.
    WrittenDirective(Statement) -> StatementKind,
    as_statement
);
view!(
    /// A line headed by `@` and a registered extension's name: its name, values and block; `set`. No rename: a new
    /// name would change its kind.
    ExtensionLine(Statement) -> StatementKind,
    as_statement
);
view!(
    /// A set line, `@set $name values;`: its variable and values; `set`.
    SetLine(Statement) -> StatementKind,
    as_statement
);
view!(
    /// A snippet line, `@snippet name $param... { body }`: its name, parameters and body. No edits of its own.
    SnippetLine(Statement) -> StatementKind,
    as_statement
);
view!(
    /// A use line, `@use name values;`: its snippet's name, its resolutions and values; `set`.
    UseLine(Statement) -> StatementKind,
    as_statement
);
view!(
    /// A statement that cannot be read by its text alone. No reads or edits of its own.
    UnreadableLine(Statement) -> StatementKind,
    as_statement
);

impl WrittenDirective {
    /// Its name.
    pub fn name(&self) -> String {
        self.0.name()
    }
    /// Its values, in order.
    pub fn values(&self) -> Vec<WrittenValue> {
        self.0.values()
    }
    /// Its block; None when written without one.
    pub fn block(&self) -> Option<WrittenBlock> {
        self.0.block()
    }
    /// Changes its name token (spec 6.5); the handle stays. No name is reserved.
    ///
    /// # Errors
    /// A bad text error (E2010) only for a document already nested past MAX_NESTING (spec 2.8); nothing changes.
    ///
    /// # Panics
    /// When `name` is not one word (a misuse error; [`is_directive_name`](crate::written::is_directive_name) checks
    /// first).
    pub fn rename(&self, name: &str) -> Result<(), Error> {
        self.0.rename_directive(name)
    }
    /// Replaces its values with `text`, comments between them included (spec 6.5); the empty text removes them.
    ///
    /// # Errors
    /// A bad text error for a text that is not values, or that breaks a statement rule; nothing changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.0.set_values(text)
    }
}

impl ExtensionLine {
    /// The extension's name, without its '@'.
    pub fn name(&self) -> String {
        self.0.name()
    }
    /// Its values, in order: the extension's.
    pub fn values(&self) -> Vec<WrittenValue> {
        self.0.values()
    }
    /// Its block; None when written without one.
    pub fn block(&self) -> Option<WrittenBlock> {
        self.0.block()
    }
    /// Replaces its values with `text`, comments between them included (spec 6.5); the empty text removes them.
    ///
    /// # Errors
    /// A bad text error for a text that is not values, or that breaks a statement rule; nothing changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.0.set_values(text)
    }
}

impl SetLine {
    /// Its $name, as a set variable.
    pub fn variable(&self) -> SetVariable {
        SetVariable(self.0.variable().expect("a set line has a variable"))
    }
    /// The values after its $name.
    pub fn values(&self) -> Vec<WrittenValue> {
        self.0.values()
    }
    /// Replaces the values after its $name (spec 6.5); the line stays a set line.
    ///
    /// # Errors
    /// A bad text error for a text that is not values, an empty one (E5009), or one that breaks a statement rule;
    /// nothing changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.0.set_values(text)
    }
}

impl SnippetLine {
    /// The snippet's name.
    pub fn name(&self) -> String {
        self.0.name()
    }
    /// Its $params, in order.
    pub fn parameters(&self) -> Vec<Parameter> {
        self.0.parameters().into_iter().map(Parameter).collect()
    }
    /// Its body.
    pub fn block(&self) -> WrittenBlock {
        self.0.block().expect("a snippet line has a body")
    }
}

impl UseLine {
    /// The name of the snippet it uses.
    pub fn snippet_name(&self) -> String {
        self.0.snippet_name()
    }
    /// Which snippet it splices at each copy: one resolution per copy.
    pub fn snippets(&self) -> Vec<Resolution> {
        self.0.snippets()
    }
    /// Its values, bound to the snippet's parameters by position.
    pub fn values(&self) -> Vec<WrittenValue> {
        self.0.values()
    }
    /// Replaces the values after the snippet name (spec 6.5).
    ///
    /// # Errors
    /// A bad text error for a text that is not values, or that breaks a statement rule; nothing changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.0.set_values(text)
    }
}

// ---- values

live_handle!(
    /// One value as written: a word, a string, a list, a slice, an index or a reference ($name). Its `set` keeps the
    /// handle, which then reads as the new value's kind. Every member but `kind` and `is_detached` panics with a
    /// detached error once an edit detached it.
    WrittenValue
);

impl WrittenValue {
    fn with<T>(&self, read: impl FnOnce(&Core, &crate::written::core::ValNode) -> T) -> T {
        let state = self.g.lock();
        read(&state.core, state.core.live_value(self.id))
    }
    fn edit<T>(&self, change: impl FnOnce(&mut Core) -> Result<T, Error>) -> Result<T, Error> {
        let mut state = self.g.lock();
        state.core.live_value(self.id);
        let mut core = state.core.clone();
        let out = change(&mut core)?;
        state.commit(core, None);
        Ok(out)
    }
    fn one(&self, id: Option<ValId>) -> Option<WrittenValue> {
        id.map(|id| WrittenValue {
            g: self.g.clone(),
            id,
        })
    }
    /// Its kind (also when detached): after a `set`, the new value's.
    pub fn kind(&self) -> ValueKind {
        self.g.lock().core.values[self.id].kind
    }
    /// Whether an edit detached it.
    pub fn is_detached(&self) -> bool {
        self.g.lock().core.value_detached(self.id)
    }
    /// Its exact text.
    pub fn text(&self) -> String {
        self.with(|core, v| {
            core.documents[v.doc]
                .parsed
                .text_of(v.vref.start, v.vref.end)
        })
    }
    /// Where it is written.
    pub fn place(&self) -> Place {
        self.with(|core, v| {
            let doc = &core.documents[v.doc];
            Place::new(&*doc.path, doc.parsed.span_of(v.vref.start, v.vref.end))
        })
    }
    /// The statement it is written on.
    pub fn statement(&self) -> Statement {
        self.with(|_, v| Statement {
            g: self.g.clone(),
            id: v.statement,
        })
    }
    /// The list holding it, when it is an item.
    pub fn list(&self) -> Option<WrittenValue> {
        self.with(|_, v| self.one(v.list))
    }
    /// A list's items.
    pub fn items(&self) -> Vec<WrittenValue> {
        self.with(|_, v| values(&self.g, v.items.iter().copied()))
    }
    /// A slice's or an index's name: a word or a reference.
    pub fn name_value(&self) -> Option<WrittenValue> {
        self.with(|_, v| self.one(v.name))
    }
    /// A slice's start bound.
    pub fn start(&self) -> Option<WrittenValue> {
        self.with(|_, v| self.one(v.start))
    }
    /// A slice's end bound.
    pub fn end(&self) -> Option<WrittenValue> {
        self.with(|_, v| self.one(v.end))
    }
    /// An index's bound.
    pub fn index(&self) -> Option<WrittenValue> {
        self.with(|_, v| self.one(v.index))
    }
    /// A reference's variable name, without its '$'.
    pub fn reference_name(&self) -> Option<String> {
        self.with(|core, v| {
            (v.kind == ValueKind::Reference).then(|| {
                core.documents[v.doc]
                    .parsed
                    .text_of(v.vref.start, v.vref.end)[1..]
                    .to_string()
            })
        })
    }
    /// A reference's declaration: the variable it binds to by where it is written; None when free.
    pub fn declaration(&self) -> Option<Variable> {
        self.with(|core, v| {
            if v.kind != ValueKind::Reference {
                return None;
            }
            let text = core.documents[v.doc]
                .parsed
                .text_of(v.vref.start, v.vref.end);
            declaration_of(core, self.id, &text[1..]).map(|id| Variable {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// A reference's resolutions, one per copy.
    pub fn resolutions(&self) -> Vec<Resolution> {
        let w = {
            let mut state = self.g.lock();
            state.core.live_value(self.id);
            state.worked()
        };
        let ids = w
            .binding
            .by_reference
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        snapshots(&self.g, &w, ids, |g, w, id| Resolution { g, w, id })
    }

    /// Replaces it with exactly one value and keeps this handle (spec 6.1, 6.6), which takes the new value's kind:
    /// the same object stays where it was. A slice's or index's bound takes an integer word or a `$name`; a slice's
    /// or index's name a word or a `$name`.
    ///
    /// # Errors
    /// A bad text error for a text that is not one value of that place, or that breaks a statement rule; nothing
    /// changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.edit(|core| edits::set_value(core, self.id, text.as_str()))
    }
    /// Replaces it with values written as config text, separated by spaces on a line or by commas in a list (spec
    /// 6.6); returns the new values. This handle detaches; blank text removes it.
    ///
    /// # Errors
    /// A bad text error for a text that is not values of that place, or that breaks a statement rule; nothing
    /// changes.
    pub fn replace_with_text(&self, text: &ConfigText) -> Result<Vec<WrittenValue>, Error> {
        let made = self.edit(|core| edits::replace_value(core, self.id, text.as_str()))?;
        Ok(values(&self.g, made))
    }
    /// Removes it and its separator (spec 6.6); then it is detached.
    ///
    /// # Errors
    /// A bad text error when that breaks a rule (a set line left with no value); nothing changes.
    ///
    /// # Panics
    /// For a slice's or index's name, or its only bound (a misuse error); the text is unchanged.
    pub fn remove(&self) -> Result<(), Error> {
        self.edit(|core| edits::remove_value(core, self.id))
    }
}

// ---- variables

live_handle!(
    /// A variable: a set line's $name, a snippet's parameter or an override. A set variable is detached with its set
    /// line, a parameter with its snippet line or alone; an override never.
    Variable
);

impl Variable {
    fn with<T>(&self, read: impl FnOnce(&Core) -> T) -> T {
        let state = self.g.lock();
        state.core.live_variable(self.id);
        read(&state.core)
    }
    fn wins_where(
        &self,
        pick: impl Fn(&crate::written::bind::ResNode, Winner) -> bool,
    ) -> Vec<Resolution> {
        let w = {
            let mut state = self.g.lock();
            state.core.live_variable(self.id);
            state.worked()
        };
        let me = Winner::Variable(self.id);
        let ids: Vec<usize> = w
            .binding
            .reference_resolutions
            .iter()
            .copied()
            .filter(|&r| pick(&w.binding.resolutions[r], me))
            .collect();
        snapshots(&self.g, &w, ids, |g, w, id| Resolution { g, w, id })
    }
    /// Its kind (also when detached).
    pub fn kind(&self) -> VariableKind {
        self.g.lock().core.variables[self.id].kind
    }
    /// Whether an edit detached it.
    pub fn is_detached(&self) -> bool {
        self.g.lock().core.variable_detached(self.id)
    }
    /// Its name, without '$'.
    pub fn name(&self) -> String {
        self.with(|core| core.variable_name(self.id))
    }
    /// Where its $name is written; None for an override.
    pub fn place(&self) -> Option<Place> {
        self.with(|core| {
            let line = core.variables[self.id].line?;
            let doc = &core.documents[core.statements[line].doc];
            let token = core.variable_token(self.id);
            Some(Place::new(&*doc.path, doc.parsed.span_of(token, token + 1)))
        })
    }
    /// A set variable's set line, or a parameter's snippet line.
    pub fn line(&self) -> Option<Statement> {
        self.with(|core| {
            core.variables[self.id].line.map(|id| Statement {
                g: self.g.clone(),
                id,
            })
        })
    }
    /// The reference resolutions it wins, in walk order.
    pub fn wins(&self) -> Vec<Resolution> {
        self.wins_where(|r, me| r.winner == Some(me))
    }
    /// The reference resolutions where it is shadowed, in walk order.
    pub fn shadowed_at(&self) -> Vec<Resolution> {
        self.wins_where(|r, me| r.shadowed.contains(&me))
    }
    /// The variable as its kind's own type, with that kind's reads and edits.
    pub fn view(&self) -> VariableView {
        let kind = self.with(|core| core.variables[self.id].kind);
        let v = self.clone();
        match kind {
            VariableKind::Set => VariableView::Set(SetVariable(v)),
            VariableKind::Parameter => VariableView::Parameter(Parameter(v)),
            VariableKind::Override => VariableView::Override(OverrideVariable(v)),
        }
    }
    /// Panics with a detached error when an edit detached it; the views' `as_variable` checks through it.
    fn live(&self) -> Variable {
        self.with(|_| ());
        self.clone()
    }
    /// Its $name token's rename; references keep theirs and are bound again by name. Only [`SetVariable`] and
    /// [`Parameter`] call it.
    fn rename_variable(&self, name: &str) -> Result<(), Error> {
        let mut state = self.g.lock();
        state.core.live_variable(self.id);
        check_variable_name(name);
        let mut core = state.core.clone();
        edits::rename_variable(&mut core, self.id, name)?;
        state.commit(core, None);
        Ok(())
    }
    /// A set variable's line's values, replaced as that line's `set` does. Only [`SetVariable`] calls it.
    fn set_values(&self, text: &ConfigText) -> Result<(), Error> {
        let mut state = self.g.lock();
        let line = state
            .core
            .live_variable(self.id)
            .line
            .expect("a set variable has a line");
        let mut core = state.core.clone();
        let after = core.first_arg_token(line);
        edits::replace_values(&mut core, line, after, text.as_str())?;
        state.commit(core, None);
        Ok(())
    }
    /// Where its $name is written, for a kind that has one.
    fn written_place(&self) -> Place {
        self.place()
            .expect("a set variable or parameter is written")
    }
    /// Its line, for a kind that has one.
    fn written_line(&self) -> Statement {
        self.line().expect("a set variable or parameter has a line")
    }
}

/// A variable as its kind's own type ([`Variable::view`]): `rename` and `set` exist only on the kinds that have them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VariableView {
    /// A set line's $name.
    Set(SetVariable),
    /// A snippet's parameter.
    Parameter(Parameter),
    /// An override: no edits (the graph's `set_override` changes it).
    Override(OverrideVariable),
}

view!(
    /// A set line's $name: where it is written and its line; `rename` and `set`. It detaches with its line.
    SetVariable(Variable) -> VariableKind,
    as_variable
);
view!(
    /// A snippet's parameter: where it is written and its snippet line; `rename`. No set: edit a use line's values.
    Parameter(Variable) -> VariableKind,
    as_variable
);
view!(
    /// An override as a variable: no place, no line, no edits (the graph's `set_override` changes it). Never
    /// detached.
    OverrideVariable(Variable) -> VariableKind,
    as_variable
);

impl SetVariable {
    /// Where its $name is written.
    pub fn place(&self) -> Place {
        self.0.written_place()
    }
    /// Its set line.
    pub fn line(&self) -> SetLine {
        SetLine(self.0.written_line())
    }
    /// Changes its $name only (spec 6.7): references keep theirs and are bound again by name. The handle stays.
    ///
    /// # Errors
    /// A bad text error (E5002) when it would make a second set of the name in its block; nothing changes.
    ///
    /// # Panics
    /// When `name` is not a variable name (a misuse error; [`is_variable_name`](crate::written::is_variable_name)
    /// checks first).
    pub fn rename(&self, name: &str) -> Result<(), Error> {
        self.0.rename_variable(name)
    }
    /// Replaces its set line's values, as that line's `set` does (spec 6.7).
    ///
    /// # Errors
    /// A bad text error for a text that is not values, or an empty one (E5009); nothing changes.
    pub fn set(&self, text: &ConfigText) -> Result<(), Error> {
        self.0.set_values(text)
    }
}

impl Parameter {
    /// Where its $name is written in its snippet line.
    pub fn place(&self) -> Place {
        self.0.written_place()
    }
    /// Its snippet line.
    pub fn line(&self) -> SnippetLine {
        SnippetLine(self.0.written_line())
    }
    /// Changes its $name only (spec 6.7); the handle stays.
    ///
    /// # Errors
    /// A bad text error (E2010) only for a document already nested past MAX_NESTING (spec 2.8); nothing changes.
    ///
    /// # Panics
    /// When `name` is not a variable name (a misuse error; [`is_variable_name`](crate::written::is_variable_name)
    /// checks first).
    pub fn rename(&self, name: &str) -> Result<(), Error> {
        self.0.rename_variable(name)
    }
}

// ---- snapshots of the worked-out state

snapshot!(
    /// One copy of a statement: the statement, and the steps that brought it there.
    Copy
);

impl Copy {
    /// The statement (a live handle).
    pub fn statement(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.w.binding.copies[self.id].statement,
        }
    }
    /// The steps that brought it there, innermost first.
    pub fn via(&self) -> &[Step] {
        &self.w.binding.copies[self.id].via
    }
}

snapshot!(
    /// An extension line's copy that splices files in: its specs and the files they matched.
    DocumentEdge
);

impl DocumentEdge {
    /// The extension line's copy.
    pub fn copy(&self) -> Copy {
        Copy {
            g: self.g.clone(),
            w: self.w.clone(),
            id: self.w.binding.edges[self.id].copy,
        }
    }
    /// The specs the extension gave.
    pub fn specs(&self) -> &[String] {
        &self.w.binding.edges[self.id].specs
    }
    /// The resolved paths it splices in.
    pub fn targets(&self) -> &[String] {
        &self.w.binding.edges[self.id].targets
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

snapshot!(
    /// What a reference or a use line resolves to at one copy.
    Resolution
);

impl Resolution {
    fn node(&self) -> &crate::written::bind::ResNode {
        &self.w.binding.resolutions[self.id]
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
            w: self.w.clone(),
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
        values(&self.g, self.node().values.iter().copied())
    }
}

/// The expansion (spec 6.10): every directive after variables, snippets and extensions, with the unreadable
/// statements and the graph's diagnostics. A snapshot of the graph when it was made.
#[derive(Clone)]
pub struct Expansion {
    g: GraphRef,
    w: Arc<Worked>,
}

impl Expansion {
    /// The top-level directives.
    pub fn block(&self) -> ExpansionBlock {
        ExpansionBlock {
            g: self.g.clone(),
            w: self.w.clone(),
            id: self.w.expansion.top,
        }
    }
    /// The top level's unreadable statements.
    pub fn unreadable(&self) -> Vec<UnreadableExpansion> {
        snapshots(
            &self.g,
            &self.w,
            self.w.expansion.top_unreadable.iter().copied(),
            |g, w, id| UnreadableExpansion { g, w, id },
        )
    }
    /// The graph's diagnostics.
    pub fn diagnostics(&self) -> &[LocatedDiagnostic] {
        &self.w.diagnostics
    }
}

snapshot!(
    /// A block of directive expansions.
    ExpansionBlock
);

impl ExpansionBlock {
    /// Its directive expansions, in order.
    pub fn items(&self) -> Vec<DirectiveExpansion> {
        snapshots(
            &self.g,
            &self.w,
            self.w.expansion.blocks[self.id].iter().copied(),
            |g, w, id| DirectiveExpansion { g, w, id },
        )
    }
}

snapshot!(
    /// One directive after expansion: its written directive, origin, values and block.
    DirectiveExpansion
);

impl DirectiveExpansion {
    fn node(&self) -> &crate::written::DirExpNode {
        &self.w.expansion.directives[self.id]
    }
    /// The directive as written (a live handle).
    pub fn written(&self) -> Statement {
        Statement {
            g: self.g.clone(),
            id: self.node().written,
        }
    }
    /// Its name as the snapshot holds it: the directive's name when the expansion was made, whatever an edit did
    /// since (the rendered layer reads it here, never through the live handle).
    pub(crate) fn name(&self) -> &str {
        &self.node().name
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
            .map(|&id| ExpandedValue::of(&self.g, &self.w, id))
            .collect()
    }
    /// Its block, when written with one.
    pub fn block(&self) -> Option<ExpansionBlock> {
        self.node().block.map(|id| ExpansionBlock {
            g: self.g.clone(),
            w: self.w.clone(),
            id,
        })
    }
    /// Its block's unreadable statements.
    pub fn unreadable(&self) -> Vec<UnreadableExpansion> {
        snapshots(
            &self.g,
            &self.w,
            self.node().unreadable.iter().copied(),
            |g, w, id| UnreadableExpansion { g, w, id },
        )
    }
}

snapshot!(
    /// A statement the expansion could not read at one copy.
    UnreadableExpansion
);

impl UnreadableExpansion {
    fn node(&self) -> &crate::written::UnrNode {
        &self.w.expansion.unreadables[self.id]
    }
    /// The statement as written (a live handle).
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
    Graph(GraphRef, Arc<Worked>),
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
                (ExpSource::Graph(_, a), ExpSource::Graph(_, b)) => Arc::ptr_eq(a, b),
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
    pub(crate) fn of(g: &GraphRef, w: &Arc<Worked>, id: ExpId) -> Self {
        ExpandedValue {
            src: ExpSource::Graph(g.clone(), w.clone()),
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
            ExpSource::Graph(_, w) => &w.binding.exp[self.id],
            ExpSource::Copied(a) => &a[self.id],
        }
    }

    fn sibling(&self, id: ExpId) -> ExpandedValue {
        ExpandedValue {
            src: self.src.clone(),
            id,
        }
    }

    fn graph(&self, member: &str) -> (&GraphRef, &Arc<Worked>) {
        match &self.src {
            ExpSource::Graph(g, w) => (g, w),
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
        let (g, w) = self.graph("written");
        let node = self.node();
        if let Some(&first) = node.chain.first() {
            if let Some(reference) = w.binding.resolutions[first].reference {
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
        let (g, _) = self.graph("definition");
        self.node()
            .definition
            .map(|id| WrittenValue { g: g.clone(), id })
    }
    /// One resolution per variable step, the statement's own $name first.
    pub fn chain(&self) -> Vec<Resolution> {
        let (g, w) = self.graph("chain");
        snapshots(g, w, self.node().chain.iter().copied(), |g, w, id| {
            Resolution { g, w, id }
        })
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
    is::<Document>();
    is::<Statement>();
    is::<WrittenValue>();
    is::<Variable>();
    is::<WrittenBlock>();
    is::<Expansion>();
    is::<ExpandedValue>();
}
