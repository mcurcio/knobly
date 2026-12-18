//! The rendered layer (spec 7): the expansion as a tree of directives a program reads, addresses under a key rule,
//! and what differs between two renders. Built on the written layer's objects only: its public ones, and the
//! name each directive expansion holds in its snapshot.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use crate::api::ChangeKind;
use crate::error::DiagnosticError;
use crate::rules::json_string;
use crate::shared::{Code, DirectiveOrigin, LocatedDiagnostic, Place, ProgramCode};
use crate::written::{
    DocumentGraph, ExpandedValue, ExpansionBlock, Statement, UnreadableExpansion,
};
use crate::SourcePosition;
use crate::SourceSpan;

struct DirNode {
    name: String,
    values: Vec<ExpandedValue>,
    unreadable: Vec<UnreadableExpansion>,
    parent: Option<usize>,
    origin: DirectiveOrigin,
    written: Statement,
    block: Option<usize>,
}

struct RenderData {
    graph: DocumentGraph,
    origin: DirectiveOrigin,
    unreadable: Vec<UnreadableExpansion>,
    diagnostics: Vec<LocatedDiagnostic>,
    blocks: Vec<Vec<usize>>,
    directives: Vec<DirNode>,
}

/// A render of a graph (spec 7.0): its top-level block, the top level's unreadable statements, and the graph's
/// diagnostics. Cheap to clone; keeps the graph alive.
#[derive(Clone)]
pub struct Rendered(Arc<RenderData>);

/// One rendered directive: its name, its values, its block, and where it came from.
#[derive(Clone)]
pub struct Directive {
    r: Arc<RenderData>,
    id: usize,
}

/// A rendered block: the top level's or a directive's directives.
#[derive(Clone)]
pub struct RenderedBlock {
    r: Arc<RenderData>,
    id: usize,
}

/// Renders a graph (spec 7.0). It looks no name up, reads no file and names nothing.
pub fn render(graph: &DocumentGraph) -> Rendered {
    let expansion = graph.expand();
    let start = SourcePosition::new(0, 0, 0);
    let origin = DirectiveOrigin::new(
        Place::new(graph.root().resolved_path(), SourceSpan::new(start, start)),
        Vec::new(),
    );
    let mut data = RenderData {
        graph: graph.clone(),
        origin,
        unreadable: expansion.unreadable(),
        diagnostics: expansion.diagnostics().to_vec(),
        blocks: vec![Vec::new()],
        directives: Vec::new(),
    };
    // A loop over the blocks still to build, not a recursion: the tree may be MAX_EXPANDED_NESTING deep.
    let mut tasks: Vec<(ExpansionBlock, Option<usize>, usize)> = vec![(expansion.block(), None, 0)];
    while let Some((items, owner, out)) = tasks.pop() {
        for item in items.items() {
            // Everything here comes from the snapshot: another thread's edit may already have detached `written`.
            let written = item.written();
            let id = data.directives.len();
            data.directives.push(DirNode {
                name: item.name().to_string(),
                values: item.values(),
                unreadable: item.unreadable(),
                parent: owner,
                origin: item.origin().clone(),
                written,
                block: None,
            });
            if let Some(inner) = item.block() {
                let b = data.blocks.len();
                data.blocks.push(Vec::new());
                data.directives[id].block = Some(b);
                tasks.push((inner, Some(id), b));
            }
            data.blocks[out].push(id);
        }
    }
    Rendered(Arc::new(data))
}

fn no_key(_: &Directive) -> Result<Option<String>, std::convert::Infallible> {
    Ok(None)
}

fn no_failure<T>(r: Result<T, std::convert::Infallible>) -> T {
    match r {
        Ok(v) => v,
        Err(never) => match never {},
    }
}

fn program_error(origin: &DirectiveOrigin, message: &str, code: ProgramCode) -> DiagnosticError {
    DiagnosticError::new(LocatedDiagnostic::new(
        Code::Program(code),
        message,
        origin.place().clone(),
        origin.via().to_vec(),
    ))
}

impl Rendered {
    /// The top-level directives.
    pub fn block(&self) -> RenderedBlock {
        RenderedBlock {
            r: self.0.clone(),
            id: 0,
        }
    }
    /// The top level's unreadable statements.
    pub fn unreadable(&self) -> &[UnreadableExpansion] {
        &self.0.unreadable
    }
    /// The root file's start, with no steps.
    pub fn origin(&self) -> &DirectiveOrigin {
        &self.0.origin
    }
    /// The graph's diagnostics.
    pub fn diagnostics(&self) -> &[LocatedDiagnostic] {
        &self.0.diagnostics
    }
    /// The graph it renders.
    pub fn graph(&self) -> &DocumentGraph {
        &self.0.graph
    }
    /// A program's own problem placed on the whole config: returned, not raised.
    pub fn error(&self, message: &str, code: ProgramCode) -> DiagnosticError {
        program_error(&self.0.origin, message, code)
    }
    /// Every directive's address with no key rule (every key absent), in walk order.
    pub fn addresses(&self) -> Vec<(Directive, Address)> {
        no_failure(self.addresses_by(no_key))
    }
    /// Every directive's address under a key rule (spec 7.4), in walk order. The rule gives a directive's key among
    /// its siblings of the same name, or None; it is called once per directive, parents first. A key rule may fail
    /// (spec 7.3): its first failure is returned unchanged.
    pub fn addresses_by<E>(
        &self,
        key: impl Fn(&Directive) -> Result<Option<String>, E>,
    ) -> Result<Vec<(Directive, Address)>, E> {
        Ok(address_all(&self.0, &key)?
            .into_iter()
            .map(|(id, a)| {
                (
                    Directive {
                        r: self.0.clone(),
                        id,
                    },
                    a,
                )
            })
            .collect())
    }
    /// What differs from this render to `after`, matched by address with no key rule (spec 7.6): removed and unknown
    /// in this render's walk order, then added and changed in after's.
    pub fn diff(&self, after: &Rendered) -> Vec<Change> {
        no_failure(self.diff_by(after, no_key))
    }
    /// What differs from this render to `after`, matched by address under a key rule (spec 7.6); the rule's first
    /// failure is returned unchanged.
    pub fn diff_by<E>(
        &self,
        after: &Rendered,
        key: impl Fn(&Directive) -> Result<Option<String>, E>,
    ) -> Result<Vec<Change>, E> {
        diff(&self.0, &after.0, &key)
    }
}

impl fmt::Debug for Rendered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Rendered({})", self.0.origin.place().resolved_path())
    }
}

impl Directive {
    fn node(&self) -> &DirNode {
        &self.r.directives[self.id]
    }
    /// Its name.
    pub fn name(&self) -> &str {
        &self.node().name
    }
    /// Its values, expanded.
    pub fn values(&self) -> &[ExpandedValue] {
        &self.node().values
    }
    /// Its block, when written with one.
    pub fn block(&self) -> Option<RenderedBlock> {
        self.node().block.map(|id| RenderedBlock {
            r: self.r.clone(),
            id,
        })
    }
    /// Its block's unreadable statements.
    pub fn unreadable(&self) -> &[UnreadableExpansion] {
        &self.node().unreadable
    }
    /// The directive whose block holds it; None at the top level.
    pub fn parent(&self) -> Option<Directive> {
        self.node().parent.map(|id| Directive {
            r: self.r.clone(),
            id,
        })
    }
    /// Where its name is, and the steps that brought it there.
    pub fn origin(&self) -> &DirectiveOrigin {
        &self.node().origin
    }
    /// The directive as written.
    pub fn written(&self) -> &Statement {
        &self.node().written
    }
    /// The first of it and its ancestors, nearest first, that the predicate accepts.
    pub fn closest(&self, predicate: impl Fn(&Directive) -> bool) -> Option<Directive> {
        let mut at = Some(self.clone());
        while let Some(d) = at {
            if predicate(&d) {
                return Some(d);
            }
            at = d.parent();
        }
        None
    }
    /// A program's own problem placed on this directive: returned, not raised.
    pub fn error(&self, message: &str, code: ProgramCode) -> DiagnosticError {
        program_error(&self.node().origin, message, code)
    }
}

impl PartialEq for Directive {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.r, &other.r) && self.id == other.id
    }
}

impl Eq for Directive {}

impl std::hash::Hash for Directive {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.r) as usize).hash(state);
        self.id.hash(state);
    }
}

impl fmt::Debug for Directive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Directive({} at {})", self.name(), self.origin().place())
    }
}

impl RenderedBlock {
    fn ids(&self) -> &[usize] {
        &self.r.blocks[self.id]
    }
    /// Its directives, in order.
    pub fn iter(&self) -> impl Iterator<Item = Directive> + '_ {
        self.ids().iter().map(|&id| Directive {
            r: self.r.clone(),
            id,
        })
    }
    /// How many directives it holds.
    pub fn len(&self) -> usize {
        self.ids().len()
    }
    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.ids().is_empty()
    }
    /// The directive at an index.
    pub fn get(&self, index: usize) -> Option<Directive> {
        self.ids().get(index).map(|&id| Directive {
            r: self.r.clone(),
            id,
        })
    }
    /// Its directives, of one name when given.
    pub fn directives(&self, name: Option<&str>) -> Vec<Directive> {
        self.iter()
            .filter(|d| name.is_none_or(|n| d.name() == n))
            .collect()
    }
    /// Every directive at any depth, depth first.
    pub fn walk(&self) -> Walk<'static> {
        self.walk_with(|_| true)
    }
    /// Every directive at any depth, depth first, entering a directive's block only when `descend` accepts it.
    pub fn walk_with<'a>(&self, descend: impl Fn(&Directive) -> bool + 'a) -> Walk<'a> {
        Walk {
            r: self.r.clone(),
            stack: vec![(self.id, 0)],
            descend: Box::new(descend),
        }
    }
}

impl fmt::Debug for RenderedBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// A depth-first walk over a rendered block (a loop over open blocks: the tree may be deep).
pub struct Walk<'a> {
    r: Arc<RenderData>,
    stack: Vec<(usize, usize)>,
    descend: Box<dyn Fn(&Directive) -> bool + 'a>,
}

impl Iterator for Walk<'_> {
    type Item = Directive;
    fn next(&mut self) -> Option<Directive> {
        loop {
            let (block, next) = self.stack.last_mut()?;
            let items = &self.r.blocks[*block];
            if *next == items.len() {
                self.stack.pop();
                continue;
            }
            let id = items[*next];
            *next += 1;
            let d = Directive {
                r: self.r.clone(),
                id,
            };
            if let Some(b) = self.r.directives[id].block {
                if (self.descend)(&d) {
                    self.stack.push((b, 0));
                }
            }
            return Some(d);
        }
    }
}

// ---- addresses

/// One step of an address: a directive's name, its key under the rule, and how many earlier siblings had both.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AddressStep {
    name: String,
    key: Option<String>,
    occurrence: i64,
}

impl AddressStep {
    /// A step.
    pub fn new(name: impl Into<String>, key: Option<String>, occurrence: i64) -> Self {
        AddressStep {
            name: name.into(),
            key,
            occurrence,
        }
    }
    /// The directive's name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Its key, or None.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }
    /// How many earlier siblings had the same name and key.
    pub fn occurrence(&self) -> i64 {
        self.occurrence
    }
}

/// Where a directive is in a render under a key rule (spec 7.4): its steps from the top, and their canonical text
/// (the same bytes in every binding). Two addresses are equal when their texts are.
#[derive(Clone, Debug)]
pub struct Address {
    steps: Vec<AddressStep>,
    text: String,
}

impl Address {
    /// Its steps, from the top.
    pub fn steps(&self) -> &[AddressStep] {
        &self.steps
    }
    /// Its canonical text: a JSON array of [name, key or null, occurrence].
    pub fn text(&self) -> &str {
        &self.text
    }
    /// The address of the directive's parent; None at the top level.
    pub fn parent(&self) -> Option<Address> {
        if self.steps.len() <= 1 {
            return None;
        }
        let steps = self.steps[..self.steps.len() - 1].to_vec();
        let mut out: Option<Address> = None;
        for s in steps {
            out = Some(make_address(out.as_ref(), s));
        }
        out
    }
}

impl PartialEq for Address {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Address {}

impl std::hash::Hash for Address {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

/// People's form: `name "key" #n` per step, joined by " > " (the key and a zero occurrence left out).
impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        for step in &self.steps {
            if !out.is_empty() {
                out.push_str(" > ");
            }
            out.push_str(&step.name);
            if let Some(key) = &step.key {
                out.push(' ');
                json_string(&mut out, key);
            }
            if step.occurrence != 0 {
                out.push_str(&format!(" #{}", step.occurrence));
            }
        }
        f.write_str(&out)
    }
}

fn make_address(parent: Option<&Address>, step: AddressStep) -> Address {
    let mut item = String::from("[");
    json_string(&mut item, &step.name);
    item.push(',');
    match &step.key {
        Some(k) => json_string(&mut item, k),
        None => item.push_str("null"),
    }
    item.push_str(&format!(",{}]", step.occurrence));
    let (mut steps, mut text) = match parent {
        Some(p) => {
            let mut t = p.text.clone();
            t.pop();
            t.push(',');
            (p.steps.clone(), t)
        }
        None => (Vec::new(), String::from("[")),
    };
    steps.push(step);
    text.push_str(&item);
    text.push(']');
    Address { steps, text }
}

fn address_all<E>(
    r: &Arc<RenderData>,
    key: &dyn Fn(&Directive) -> Result<Option<String>, E>,
) -> Result<Vec<(usize, Address)>, E> {
    struct Open {
        block: usize,
        next: usize,
        parent: Option<Address>,
        occurrences: BTreeMap<(String, Option<String>), i64>,
    }
    let mut out = Vec::new();
    let mut stack = vec![Open {
        block: 0,
        next: 0,
        parent: None,
        occurrences: BTreeMap::new(),
    }];
    while let Some(top) = stack.last_mut() {
        if top.next == r.blocks[top.block].len() {
            stack.pop();
            continue;
        }
        let id = r.blocks[top.block][top.next];
        top.next += 1;
        let node = &r.directives[id];
        let key_text = key(&Directive { r: r.clone(), id })?;
        let count = top
            .occurrences
            .entry((node.name.clone(), key_text.clone()))
            .or_insert(0);
        let occurrence = *count;
        *count += 1;
        let address = make_address(
            top.parent.as_ref(),
            AddressStep::new(node.name.clone(), key_text, occurrence),
        );
        out.push((id, address.clone()));
        if let Some(b) = node.block {
            stack.push(Open {
                block: b,
                next: 0,
                parent: Some(address),
                occurrences: BTreeMap::new(),
            });
        }
    }
    Ok(out)
}

// ---- diff

/// One difference between two renders (spec 7.6), by kind; each names the directives it compares.
#[derive(Clone, Debug)]
pub enum Change {
    /// Only in after.
    Added { address: Address, after: Directive },
    /// Only in before.
    Removed { address: Address, before: Directive },
    /// In both, with other values or with a block on one side only.
    Changed {
        address: Address,
        before: Directive,
        after: Directive,
    },
    /// Only in before, and the container it would stand in, in after, has an unreadable statement.
    Unknown { address: Address, before: Directive },
}

impl Change {
    /// Its kind.
    pub fn kind(&self) -> ChangeKind {
        match self {
            Change::Added { .. } => ChangeKind::Added,
            Change::Removed { .. } => ChangeKind::Removed,
            Change::Changed { .. } => ChangeKind::Changed,
            Change::Unknown { .. } => ChangeKind::Unknown,
        }
    }
    /// Its address.
    pub fn address(&self) -> &Address {
        match self {
            Change::Added { address, .. }
            | Change::Removed { address, .. }
            | Change::Changed { address, .. }
            | Change::Unknown { address, .. } => address,
        }
    }
    /// The directive before, when there is one.
    pub fn before(&self) -> Option<&Directive> {
        match self {
            Change::Added { .. } => None,
            Change::Removed { before, .. }
            | Change::Changed { before, .. }
            | Change::Unknown { before, .. } => Some(before),
        }
    }
    /// The directive after, when there is one.
    pub fn after(&self) -> Option<&Directive> {
        match self {
            Change::Added { after, .. } | Change::Changed { after, .. } => Some(after),
            _ => None,
        }
    }
}

fn same_own(before: &DirNode, after: &DirNode) -> bool {
    before.block.is_some() == after.block.is_some()
        && before.values.len() == after.values.len()
        && before
            .values
            .iter()
            .zip(&after.values)
            .all(|(a, b)| a.text() == b.text())
}

struct ByAddress {
    of: Vec<Option<Address>>,
    by_text: HashMap<String, usize>,
}

impl ByAddress {
    fn new<E>(
        r: &Arc<RenderData>,
        key: &dyn Fn(&Directive) -> Result<Option<String>, E>,
    ) -> Result<Self, E> {
        let mut of = vec![None; r.directives.len()];
        let mut by_text = HashMap::new();
        for (id, address) in address_all(r, key)? {
            by_text.insert(address.text.clone(), id);
            of[id] = Some(address);
        }
        Ok(ByAddress { of, by_text })
    }
    fn text(&self, id: usize) -> &str {
        &self.of[id].as_ref().unwrap().text
    }
}

fn diff<E>(
    before: &Arc<RenderData>,
    after: &Arc<RenderData>,
    key: &dyn Fn(&Directive) -> Result<Option<String>, E>,
) -> Result<Vec<Change>, E> {
    let was = ByAddress::new(before, key)?;
    let is = ByAddress::new(after, key)?;
    let mut changes = Vec::new();
    let unreadable_after = |id: usize| -> bool {
        match before.directives[id].parent {
            None => !after.unreadable.is_empty(),
            Some(p) => is
                .by_text
                .get(was.text(p))
                .is_some_and(|&a| !after.directives[a].unreadable.is_empty()),
        }
    };
    let before_block = RenderedBlock {
        r: before.clone(),
        id: 0,
    };
    for d in before_block.walk_with(|d| is.by_text.contains_key(was.text(d.id))) {
        let address = was.of[d.id].clone().unwrap();
        if is.by_text.contains_key(&address.text) {
            continue;
        }
        changes.push(if unreadable_after(d.id) {
            Change::Unknown { address, before: d }
        } else {
            Change::Removed { address, before: d }
        });
    }
    let after_block = RenderedBlock {
        r: after.clone(),
        id: 0,
    };
    for d in after_block.walk_with(|d| was.by_text.contains_key(is.text(d.id))) {
        let address = is.of[d.id].clone().unwrap();
        match was.by_text.get(&address.text) {
            None => changes.push(Change::Added { address, after: d }),
            Some(&old) => {
                if !same_own(&before.directives[old], &after.directives[d.id]) {
                    changes.push(Change::Changed {
                        address,
                        before: Directive {
                            r: before.clone(),
                            id: old,
                        },
                        after: d,
                    });
                }
            }
        }
    }
    Ok(changes)
}
