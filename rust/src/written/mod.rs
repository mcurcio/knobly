//! The low level (spec 6): the config as written. A [`Processor`] loads a root file and every file its extension
//! lines name into a [`DocumentGraph`]: its documents, statements, values, variables, copies, edges, resolutions and
//! diagnostics, and its expansion ([`DocumentGraph::expand`]), which the rendered layer builds on.
//!
//! This binding's low level reads: a graph is immutable once loaded. The edits, overrides changed after load,
//! `read` after an edit, and `save` of the other bindings are not built yet. A [`Watch`] loads again each time the
//! files change (spec 6.11).

mod answers;
pub(crate) mod bind;
pub(crate) mod core;
mod handles;
mod sha256;
mod watch;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use crate::api::{DiagnosticCode, TokenKind, RESERVED};
use crate::diagnostic::{describe, Diagnostic};
use crate::error::{misuse, BadTextError, Error, ReadError};
use crate::io::{DocumentSource, LoadContext};
use crate::position::{SourcePosition, SourceSpan};
use crate::shared::{Code, DirectiveOrigin, LocatedDiagnostic, Place};
use crate::syntax::parse::Entry;
use bind::{Binding, ExpId, ExpNode, Walk};
use core::{parse_entry, Core, DocId, StmtId};

pub(crate) use handles::locate as handles_locate;
pub use handles::*;
pub use watch::*;

use answers::Answer;

/// An extension (spec 5): it owns the `@<directive>` lines and says which files each one splices in.
pub trait Extension: Send + Sync {
    /// The directive it owns, without its '@' (include).
    fn directive(&self) -> String;
    /// The specs (paths or globs) one use names; the source resolves each from the line's file.
    fn specs(&self, use_: &ExtensionUse) -> Result<Vec<String>, ExtensionFailure>;
}

/// Why an extension's `specs` failed: one of knobly's errors (a diagnostic error places its own diagnostic on the
/// line; any other is E3006), or any other failure, by its message (E3006).
#[derive(Clone, Debug)]
pub enum ExtensionFailure {
    /// One of knobly's errors.
    Error(Error),
    /// Any other failure.
    Other(String),
}

impl From<Error> for ExtensionFailure {
    fn from(e: Error) -> Self {
        ExtensionFailure::Error(e)
    }
}

impl From<crate::error::DiagnosticError> for ExtensionFailure {
    fn from(e: crate::error::DiagnosticError) -> Self {
        ExtensionFailure::Error(Error::Diagnostic(e))
    }
}

impl From<String> for ExtensionFailure {
    fn from(s: String) -> Self {
        ExtensionFailure::Other(s)
    }
}

/// What an extension is given for one line: its values, expanded, and where the line is.
#[derive(Clone, Debug)]
pub struct ExtensionUse {
    values: Vec<ExpandedValue>,
    origin: DirectiveOrigin,
}

impl ExtensionUse {
    pub(crate) fn new(values: Vec<ExpandedValue>, origin: DirectiveOrigin) -> Self {
        ExtensionUse { values, origin }
    }
    /// The line's values, expanded.
    pub fn values(&self) -> &[ExpandedValue] {
        &self.values
    }
    /// The line's name and the steps that brought it there.
    pub fn origin(&self) -> &DirectiveOrigin {
        &self.origin
    }
}

/// Text that goes into a config (spec 6.9): made only by [`quote`] and [`text`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConfigText(String);

impl ConfigText {
    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConfigText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A program string as config text: a double-quoted string with its escapes.
pub fn quote(text: &str) -> ConfigText {
    ConfigText(crate::rules::canonical_string(text))
}

/// Raw config text, as written: `text("my host")` is two values.
pub fn text(raw: &str) -> ConfigText {
    ConfigText(raw.to_string())
}

/// Makes graphs: a document source and the extensions it knows (spec 6.2).
#[derive(Clone)]
pub struct Processor {
    source: Arc<dyn DocumentSource>,
    extensions: Vec<(String, Arc<dyn Extension>)>,
}

impl Processor {
    /// A processor over a source and extensions.
    ///
    /// # Panics
    /// When an extension's directive is not one word, is reserved (set, snippet, use) or is taken (a misuse error).
    pub fn new(source: Arc<dyn DocumentSource>, extensions: Vec<Arc<dyn Extension>>) -> Self {
        let mut named: Vec<(String, Arc<dyn Extension>)> = Vec::new();
        for extension in extensions {
            let name = extension.directive();
            check_directive_name(&name);
            if RESERVED.contains(&name.as_str()) || named.iter().any(|(n, _)| *n == name) {
                misuse(format!(
                    "extension directive name taken: {}",
                    crate::rules::quoted_for_message(&name)
                ));
            }
            named.push((name, extension));
        }
        Processor {
            source,
            extensions: named,
        }
    }

    /// Loads the root file and every file its extension lines name, with no overrides.
    pub fn load(&self, path: &str) -> Result<DocumentGraph, Error> {
        self.load_with(path, &[])
    }

    /// Loads the root file and every file its extension lines name, with overrides (name without '$', config text),
    /// in order.
    ///
    /// # Errors
    /// A read error when the source cannot resolve the root path to exactly one file or read it; a bad text error
    /// for an override's text that is not values.
    ///
    /// # Panics
    /// For an override name that is not a variable name (a misuse error).
    pub fn load_with(
        &self,
        path: &str,
        overrides: &[(String, ConfigText)],
    ) -> Result<DocumentGraph, Error> {
        match self.load_recorded(path, overrides)? {
            Recorded::Loaded(graph) => Ok(graph),
            Recorded::Unreadable(error, _) => Err(error.into()),
        }
    }

    /// One load, recording every question it asks the source and the answer, in order (spec 6.2, 6.11): the graph,
    /// its version fixed from them; or the read error that ended it, with the answers it got so far. `Err` only for
    /// an override's text.
    pub(crate) fn load_recorded(
        &self,
        path: &str,
        overrides: &[(String, ConfigText)],
    ) -> Result<Recorded, Error> {
        let mut core = self.core_with(overrides)?;
        let mut answers = Vec::new();
        Ok(match read_root(&mut core, path, &mut answers) {
            Ok(()) => Recorded::Loaded(DocumentGraph(Arc::new(GraphData::finish(core, answers)))),
            Err(error) => Recorded::Unreadable(error, answers),
        })
    }

    /// An empty core with the overrides checked and kept, in order (the check of an override, spec 6.3).
    fn core_with(&self, overrides: &[(String, ConfigText)]) -> Result<Core, Error> {
        let mut core = Core {
            source: self.source.clone(),
            extensions: self.extensions.clone(),
            extension_names: self
                .extensions
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<BTreeSet<_>>(),
            documents: Vec::new(),
            statements: Vec::new(),
            values: Vec::new(),
            variables: Vec::new(),
            blocks: Vec::new(),
            override_texts: Vec::new(),
            overrides: Default::default(),
            override_variables: Default::default(),
            override_records: Vec::new(),
            resolved: Default::default(),
            failed_reads: Default::default(),
        };
        for (name, text) in overrides {
            check_override(&mut core, name, text.as_str())?;
        }
        Ok(core)
    }
}

/// What one recorded load gave: the graph (its answers inside it), or the read error that ended it with the answers
/// it got (so a watch's look sees the root come back).
pub(crate) enum Recorded {
    Loaded(DocumentGraph),
    Unreadable(ReadError, Vec<Answer>),
}

impl Recorded {
    /// The questions the load asked and their answers, in order.
    pub(crate) fn answers(&self) -> &[Answer] {
        match self {
            Recorded::Loaded(graph) => &graph.0.answers,
            Recorded::Unreadable(_, answers) => answers,
        }
    }
}

/// Every bad name a program passes is a misuse error.
/// Whether a text is a variable name (the variable name pattern): a $name without its $, an override name.
pub fn is_variable_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether a text is one directive name (one word): an extension's name, a directive's new name.
pub fn is_directive_name(name: &str) -> bool {
    parse_entry(name, Entry::NameText)
        .syntax
        .diagnostics()
        .is_empty()
}

fn check_variable_name(name: &str) {
    if !is_variable_name(name) {
        misuse(format!(
            "not a variable name (letters, digits and _): {}",
            crate::rules::quoted_for_message(name)
        ));
    }
}

fn check_directive_name(name: &str) {
    if !is_directive_name(name) {
        misuse(format!(
            "not a directive name: {}",
            crate::rules::quoted_for_message(name)
        ));
    }
}

/// The check of an override: the name, then the text with the valuesText entry rule; else E2001 at a $name, or at
/// 0:0 when it holds no value. Then its values are read and kept.
fn check_override(core: &mut Core, name: &str, text: &str) -> Result<(), Error> {
    check_variable_name(name);
    let parsed = parse_entry(text, Entry::ValuesText);
    if !parsed.syntax.diagnostics().is_empty() {
        return Err(BadTextError {
            diagnostics: parsed.syntax.diagnostics().to_vec(),
        }
        .into());
    }
    let mut first_value = None;
    let mut variable = None;
    for token in &parsed.tokens {
        if matches!(
            token.kind,
            TokenKind::Space | TokenKind::Newline | TokenKind::Comment
        ) {
            continue;
        }
        first_value.get_or_insert(token.span);
        if token.kind == TokenKind::Variable {
            variable.get_or_insert(token.span);
        }
    }
    if first_value.is_none() || variable.is_some() {
        let code = DiagnosticCode::UnexpectedToken;
        let at = variable.map_or(SourcePosition::default(), |s| s.start());
        return Err(BadTextError {
            diagnostics: vec![Diagnostic::new(
                code,
                describe(code, None),
                SourceSpan::new(at, at),
            )],
        }
        .into());
    }
    let mut binding = Binding {
        exp: std::mem::take(&mut core.override_records),
        ..Default::default()
    };
    let values = {
        let mut walk = Walk::new(core, &mut binding);
        walk.read_override(name, &parsed)
    };
    core.override_records = binding.exp;
    if let Some(at) = core.override_texts.iter().position(|(n, _)| n == name) {
        core.override_texts[at].1 = text.to_string();
    } else {
        core.override_texts
            .push((name.to_string(), text.to_string()));
    }
    core.overrides.insert(name.to_string(), values);
    if !core.override_variables.contains_key(name) {
        core.variables.push(core::VarNode {
            kind: crate::api::VariableKind::Override,
            line: None,
            token: 0,
            name: name.to_string(),
        });
        core.override_variables
            .insert(name.to_string(), core.variables.len() - 1);
    }
    Ok(())
}

/// The binding of the core's current state.
fn derive(core: &Core) -> Binding {
    let mut binding = Binding {
        exp: core.override_records.clone(),
        ..Default::default()
    };
    if !core.documents.is_empty() {
        Walk::new(core, &mut binding).run(0);
    }
    binding
}

/// Resolves and reads what the binding names as unread, until nothing new is named; each question asked and its
/// answer go into `answers`, in order, the failed ones too.
fn read_unread(core: &mut Core, answers: &mut Vec<Answer>) -> Vec<String> {
    let mut read = Vec::new();
    loop {
        let binding = derive(core);
        let Some(&first) = binding.unread.first() else {
            return read;
        };
        let need = binding.needs[&first].clone();
        if need.resolve {
            for spec in &need.specs {
                let key = (need.parent_path.clone(), spec.clone());
                if core.resolved.contains_key(&key) {
                    continue;
                }
                let outcome = core
                    .source
                    .resolve(spec, &LoadContext::new(need.parent_path.clone()));
                answers.push(Answer::resolve(spec, &need.parent_path, &outcome));
                let entry = match outcome {
                    Ok(paths) => core::Ledger {
                        paths,
                        failure: None,
                    },
                    Err(e) => core::Ledger {
                        paths: Vec::new(),
                        failure: Some(e.0),
                    },
                };
                let stop = entry.failure.is_some() || entry.paths.is_empty();
                core.resolved.insert(key, entry);
                if stop {
                    break;
                }
            }
            continue;
        }
        for path in &need.paths {
            if core.document(path).is_some() || core.failed_reads.contains_key(path) {
                continue;
            }
            let outcome = core.source.read(path).map(Arc::<str>::from);
            answers.push(Answer::read(path, &outcome));
            match outcome {
                Ok(text) => {
                    core.make_document(path.clone(), text);
                    read.push(path.clone());
                }
                Err(e) => {
                    core.failed_reads.insert(path.clone(), e.0);
                    break;
                }
            }
        }
    }
}

/// Reads the root file into an empty graph, then every file its extension lines name, recording each question and
/// answer in `answers` (also when it fails).
fn read_root(core: &mut Core, path: &str, answers: &mut Vec<Answer>) -> Result<(), ReadError> {
    let fail = |reason: String| -> ReadError {
        ReadError::new(
            format!("cannot read the root file {path}: {reason}"),
            vec![path.to_string()],
        )
    };
    let outcome = core.source.resolve(path, &LoadContext::new(""));
    answers.push(Answer::resolve(path, "", &outcome));
    let paths = outcome.map_err(|e| fail(e.0))?;
    if paths.len() != 1 {
        return Err(fail(if paths.is_empty() {
            "the source resolved no file".to_string()
        } else {
            format!("the source resolved {} files", paths.len())
        }));
    }
    let resolved = paths.into_iter().next().unwrap();
    let outcome = core.source.read(&resolved).map(Arc::<str>::from);
    answers.push(Answer::read(&resolved, &outcome));
    let text = outcome.map_err(|e| fail(e.0))?;
    core.make_document(resolved, text);
    read_unread(core, answers);
    Ok(())
}

// ---- the finished graph

/// One directive expansion's record.
pub(crate) struct DirExpNode {
    pub written: StmtId,
    pub origin: DirectiveOrigin,
    pub values: Vec<ExpId>,
    pub block: Option<usize>,
    pub unreadable: Vec<usize>,
}

/// One unreadable statement's record.
pub(crate) struct UnrNode {
    pub written: StmtId,
    pub reason: crate::api::UnreadableReason,
    pub origin: DirectiveOrigin,
}

/// The expansion: its blocks (each a list of directive expansions), its records, the top block and unreadables.
#[derive(Default)]
pub(crate) struct ExpansionData {
    pub blocks: Vec<Vec<usize>>,
    pub directives: Vec<DirExpNode>,
    pub unreadables: Vec<UnrNode>,
    pub top: usize,
    pub top_unreadable: Vec<usize>,
}

/// A loaded graph: its core, its binding, its diagnostics and its expansion, and the answers its load got (spec 6.11),
/// and their version, hashed at load. Immutable, with no interior mutability: a graph's handles are hash keys in
/// programs (a `HashMap<Directive, _>`), and a cell here would trip clippy's `mutable_key_type` for every one of them.
pub(crate) struct GraphData {
    pub core: Core,
    pub binding: Binding,
    pub diagnostics: Vec<LocatedDiagnostic>,
    pub expansion: ExpansionData,
    pub answers: Vec<Answer>,
    pub version: String,
}

impl GraphData {
    fn finish(core: Core, answers: Vec<Answer>) -> Self {
        let binding = derive(&core);
        let mut diagnostics = Vec::new();
        for doc in &core.documents {
            for d in doc.parsed.syntax.diagnostics() {
                diagnostics.push(LocatedDiagnostic::new(
                    Code::Knobly(d.code()),
                    d.message(),
                    Place::new(doc.path.clone(), d.span()),
                    Vec::new(),
                ));
            }
        }
        diagnostics.extend(binding.diagnostics.iter().cloned());
        let expansion = fill(&core, &binding);
        let version = answers::version_of(&answers);
        GraphData {
            core,
            binding,
            diagnostics,
            expansion,
            answers,
            version,
        }
    }

    /// The version (spec 6.11): the answers' fingerprint, hashed at load.
    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub(crate) fn exp(&self, id: ExpId) -> &ExpNode {
        &self.binding.exp[id]
    }

    pub(crate) fn doc_of_path(&self, path: &str) -> Option<DocId> {
        self.core.document(path)
    }
}

/// The directive and unreadable expansions of the binding's items. A loop over the blocks still to fill.
fn fill(core: &Core, binding: &Binding) -> ExpansionData {
    let mut out = ExpansionData::default();
    out.blocks.push(Vec::new());
    out.top = 0;
    // (items, block index, owner directive index or None for the top level)
    let mut tasks: Vec<(&Vec<bind::BoundItem>, usize, Option<usize>)> =
        vec![(&binding.items, 0, None)];
    while let Some((items, block, owner)) = tasks.pop() {
        for item in items {
            let copy = &binding.copies[item.copy];
            let statement = &core.statements[copy.statement];
            let doc = &core.documents[statement.doc];
            let p = &doc.parsed;
            if !item.directive {
                let place = Place::new(
                    doc.path.clone(),
                    p.span_of(statement.tree.start(), statement.tree.end()),
                );
                out.unreadables.push(UnrNode {
                    written: copy.statement,
                    reason: item.reason,
                    origin: DirectiveOrigin::new(place, copy.via.clone()),
                });
                let u = out.unreadables.len() - 1;
                match owner {
                    None => out.top_unreadable.push(u),
                    Some(d) => out.directives[d].unreadable.push(u),
                }
                continue;
            }
            let mut values = Vec::new();
            if let Some(found) = binding.expanded.get(&item.copy) {
                for v in &statement.values {
                    if let Some(vs) = found.get(v) {
                        values.extend_from_slice(vs);
                    }
                }
            }
            out.directives.push(DirExpNode {
                written: copy.statement,
                origin: DirectiveOrigin::new(
                    Place::new(doc.path.clone(), p.at(statement.tree.start()).span),
                    copy.via.clone(),
                ),
                values,
                block: None,
                unreadable: Vec::new(),
            });
            let d = out.directives.len() - 1;
            if item.has_children {
                out.blocks.push(Vec::new());
                let b = out.blocks.len() - 1;
                out.directives[d].block = Some(b);
                tasks.push((&item.children, b, Some(d)));
            }
            out.blocks[block].push(d);
        }
    }
    out
}

/// A located diagnostic as text for people: its first line, the source line with carets when `graph` holds its file,
/// then a line per step (spec 2.3, 7.7). Columns and carets count bytes.
pub fn format_diagnostic(diagnostic: &LocatedDiagnostic, graph: Option<&DocumentGraph>) -> String {
    let mut out = diagnostic.to_string();
    let place = diagnostic.place();
    let doc = graph.and_then(|g| {
        g.0.doc_of_path(place.resolved_path())
            .map(|d| &g.0.core.documents[d])
    });
    if let Some(doc) = doc {
        let source = doc.parsed.text.as_str();
        let start = place.span().start();
        let end = place.span().end();
        let line_start = start
            .offset()
            .saturating_sub(start.column())
            .min(source.len());
        let mut line_end = source[line_start..]
            .find('\n')
            .map_or(source.len(), |i| line_start + i);
        if line_end < source.len()
            && line_end > line_start
            && source.as_bytes()[line_end - 1] == b'\r'
        {
            line_end -= 1;
        }
        let text = &source[line_start..line_end];
        let width: i64 = if end.line() == start.line() {
            end.column() as i64 - start.column() as i64
        } else {
            text.len() as i64 - start.column() as i64
        };
        let pad: String = text.as_bytes()[..start.column().min(text.len())]
            .iter()
            .map(|&b| if b == b'\t' { '\t' } else { ' ' })
            .collect();
        out.push('\n');
        out.push_str(text);
        out.push('\n');
        out.push_str(&pad);
        out.push_str(&"^".repeat(width.max(1) as usize));
    }
    for step in diagnostic.via() {
        out.push_str("\n  via ");
        out.push_str(&step.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    use super::answers::Answer;
    use super::Processor;
    use crate::io::memory_source;

    /// A plain load hashes nothing: the version is computed when first asked for, then kept; and each read's text is
    /// held once, shared by the document's saved text and the load's answer.
    #[test]
    fn each_text_is_held_once() {
        let files = Arc::new(RwLock::new(BTreeMap::from([(
            "main.conf".to_string(),
            "x 1;\n".to_string(),
        )])));
        let graph = Processor::new(memory_source(files), vec![])
            .load("main.conf")
            .unwrap();
        assert_eq!(
            graph.version(),
            super::answers::version_of(&graph.0.answers)
        );
        let Some(Answer::Read {
            text: Some(text), ..
        }) = graph.0.answers.get(1)
        else {
            panic!("the root's read answer");
        };
        assert!(Arc::ptr_eq(text, &graph.0.core.documents[0].saved));
    }
}
