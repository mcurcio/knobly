//! The requests and the dumps (spec/conformance.md sections 3 and 4).

use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::{json, Map, Value};

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use knobly::io::{
    memory_source, memory_writer, DocumentSource, DocumentWriter, FileWrite, Files, LoadContext,
    PortError, WriteError,
};
use knobly::rendered::{self, Directive, Rendered, RenderedBlock};
use knobly::shared::{
    Code, DirectiveOrigin, LocatedDiagnostic, Origin, Override, Place, PlaceOrOverride, Step,
};
use knobly::syntax::{self, Syntax};
use knobly::written::{
    self, DocumentGraph, ExpandedValue, Extension, ExtensionFailure, ExtensionUse, Processor,
    Resolution, Resolved, SliceOrIndex, Statement, StatementView, UnreadableExpansion, Variable,
    VariableView, WrittenBlock, WrittenValue,
};
use knobly::{Diagnostic, DiagnosticCode, DiagnosticError, Error, SourcePosition, ValueKind};

/// What the adapter has dumped, by id (an index into `objects`).
#[allow(dead_code)]
#[derive(Clone)]
pub enum Obj {
    Diagnostic(Diagnostic),
    Place(Place),
    Override(Override),
    Step(Step),
    Located(LocatedDiagnostic),
    Graph(DocumentGraph),
    Document(written::Document),
    Block(WrittenBlock),
    Statement(Statement),
    Value(WrittenValue),
    Variable(Variable),
    Expanded(ExpandedValue),
    Rendered(Rendered),
    Directive(Directive),
}

#[derive(Default)]
pub struct Adapter {
    objects: Vec<Obj>,
    /// This request's strings that are not UTF-8 (lone surrogates), by member name, as WTF-8 bytes.
    raw_in: std::collections::HashMap<String, Vec<u8>>,
    /// This response's token texts that are not UTF-8, written in place of `raw_placeholder(n)`.
    raw_out: Vec<Vec<u8>>,
}

/// A string that stands for `raw_out[n]` until the response is written (NUL never occurs in the corpus's texts
/// next to these letters).
fn raw_placeholder(n: usize) -> String {
    format!("\u{0}knobly-raw-{n}\u{0}")
}

mod indexmap_like {
    /// A request's top-level members, each left unparsed.
    pub type Members = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;
}

/// A response's failure: an error of a spec group (`thrown`) or anything else (`fault`).
pub enum Failure {
    Thrown(Value),
    Fault(String),
}

impl From<String> for Failure {
    fn from(s: String) -> Self {
        Failure::Fault(s)
    }
}

impl From<&str> for Failure {
    fn from(s: &str) -> Self {
        Failure::Fault(s.to_string())
    }
}

pub type Answer = Result<Value, Failure>;

/// A program-bug panic's group, by the payload's type (spec 2.8: each group has its own type).
fn panic_group(payload: &(dyn std::any::Any + Send)) -> Option<&'static str> {
    if payload.is::<knobly::MisuseError>() {
        Some("misuse error")
    } else if payload.is::<knobly::IndexOutOfRangeError>() {
        Some("index out of range")
    } else if payload.is::<knobly::DetachedError>() {
        Some("detached error")
    } else {
        None
    }
}

impl Adapter {
    pub fn answer(&mut self, line: &str) -> String {
        self.raw_in.clear();
        self.raw_out.clear();
        let request: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => match self.with_raw_strings(line) {
                Some(v) => v,
                None => {
                    return json!({"id": null, "fault": format!("bad request: {e}")}).to_string()
                }
            },
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let result = catch_unwind(AssertUnwindSafe(|| self.dispatch(&request)));
        let response = match result {
            Ok(Ok(v)) => json!({"id": id, "ok": v}),
            Ok(Err(Failure::Thrown(e))) => json!({"id": id, "thrown": e}),
            Ok(Err(Failure::Fault(m))) => json!({"id": id, "fault": m}),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "panic".to_string());
                match panic_group(payload.as_ref()) {
                    Some(group) => json!({"id": id, "thrown": {"group": group}}),
                    None => json!({"id": id, "fault": format!("panic: {message}")}),
                }
            }
        };
        let mut text = response.to_string();
        for (n, bytes) in self.raw_out.iter().enumerate() {
            let placeholder = serde_json::to_string(&raw_placeholder(n)).unwrap();
            text = text.replacen(&placeholder, &crate::wtf8::encode_string(bytes), 1);
        }
        text
    }

    /// A request whose strings serde_json refuses (a lone surrogate escape): each top-level string member it refuses
    /// is decoded to its WTF-8 bytes and kept in `raw_in`.
    fn with_raw_strings(&mut self, line: &str) -> Option<Value> {
        let members: serde_json::Map<String, Value> =
            serde_json::from_str::<indexmap_like::Members>(line)
                .ok()?
                .into_iter()
                .map(|(name, raw)| {
                    let value = serde_json::from_str(raw.get()).unwrap_or_else(|_| {
                        let bytes = crate::wtf8::decode_string(raw.get()).unwrap_or_default();
                        self.raw_in.insert(name.clone(), bytes);
                        Value::Null
                    });
                    (name, value)
                })
                .collect();
        Some(Value::Object(members))
    }

    fn dispatch(&mut self, request: &Value) -> Answer {
        let op = request.get("op").and_then(Value::as_str).ok_or("no op")?;
        match op {
            "hello" => Ok(json!({"protocol": 1, "binding": "rust", "unit": "byte", "level": 3})),
            "parse" => {
                let syntax = match self.raw_in.get("text") {
                    Some(bytes) => syntax::parse_bytes(&bytes.clone()),
                    None => syntax::parse(str_arg(request, "text")?),
                };
                Ok(self.dump_syntax(&syntax))
            }
            "cut" => {
                let text = str_arg(request, "text")?;
                let clamp = |name: &str| -> Result<usize, Failure> {
                    let n = request
                        .get(name)
                        .and_then(Value::as_i64)
                        .ok_or("not an integer")?;
                    Ok(n.clamp(0, text.len() as i64) as usize)
                };
                let (start, end) = (clamp("start")?, clamp("end")?);
                if start >= end {
                    return Ok(Value::String(String::new()));
                }
                let cut = text.get(start..end).ok_or("not a char boundary")?;
                Ok(Value::String(cut.to_string()))
            }
            "load" => self.load(request),
            "graph" => {
                let g = self.graph_of(str_arg(request, "graph")?)?;
                Ok(self.graph_dump(&g))
            }
            "render" => self.render(request),
            "diff" => self.diff(request),
            "read" => self.read(request),
            "print" => self.print(request),
            "format" => self.format(request),
            "quote" => Ok(Value::String(
                written::quote(str_arg(request, "text")?)
                    .as_str()
                    .to_string(),
            )),
            "edit" => self.edit(request),
            "save" => self.save(request),
            other => Err(Failure::Fault(format!("unknown op {other}"))),
        }
    }

    fn find(&self, id: &str) -> Result<Obj, Failure> {
        let at: usize = id
            .parse()
            .map_err(|_| Failure::Fault(format!("not an id: {id}")))?;
        self.objects
            .get(at)
            .cloned()
            .ok_or_else(|| Failure::Fault(format!("no object {id}")))
    }

    fn graph_of(&self, id: &str) -> Result<DocumentGraph, Failure> {
        match self.find(id)? {
            Obj::Graph(g) => Ok(g),
            _ => Err(Failure::Fault(format!("object {id} is not a graph"))),
        }
    }

    fn rendered_of(&self, id: &str) -> Result<Rendered, Failure> {
        match self.find(id)? {
            Obj::Rendered(r) => Ok(r),
            _ => Err(Failure::Fault(format!("object {id} is not a render"))),
        }
    }

    fn keep(&mut self, obj: Obj) -> String {
        self.objects.push(obj);
        (self.objects.len() - 1).to_string()
    }

    pub(crate) fn dump_syntax(&mut self, syntax: &Syntax) -> Value {
        let tokens: Vec<Value> = syntax
            .tokens()
            .iter()
            .map(|t| {
                let text = if t.bytes() == t.text().as_bytes() {
                    Value::String(t.text().to_string())
                } else {
                    self.raw_out.push(t.bytes().to_vec());
                    Value::String(raw_placeholder(self.raw_out.len() - 1))
                };
                json!([
                    t.kind().as_str(),
                    text,
                    pos(t.span().start()),
                    pos(t.span().end())
                ])
            })
            .collect();
        let diagnostics: Vec<Value> = syntax
            .diagnostics()
            .iter()
            .map(|d| self.dump_syntax_diagnostic(d))
            .collect();
        json!({"tokens": tokens, "root": node(syntax.root()), "diagnostics": diagnostics})
    }

    fn dump_syntax_diagnostic(&mut self, d: &Diagnostic) -> Value {
        let id = self.keep(Obj::Diagnostic(d.clone()));
        let mut m = Map::new();
        m.insert("id".into(), id.into());
        m.insert("code".into(), d.code().as_str().into());
        m.insert("severity".into(), d.severity().as_str().into());
        m.insert("message".into(), d.message().into());
        m.insert("start".into(), pos(d.span().start()));
        m.insert("end".into(), pos(d.span().end()));
        Value::Object(m)
    }
}

pub fn pos(p: SourcePosition) -> Value {
    json!([p.line(), p.column(), p.offset()])
}

fn node(n: &syntax::Node) -> Value {
    let children: Vec<Value> = n.children().iter().map(node).collect();
    json!([n.kind().as_str(), n.start(), n.end(), children])
}

pub fn str_arg<'a>(request: &'a Value, name: &str) -> Result<&'a str, Failure> {
    request
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::Fault(format!("no {name}")))
}

fn thrown(e: &Error, a: &mut Adapter) -> Failure {
    let mut body = Map::new();
    body.insert("group".into(), e.group().into());
    match e {
        Error::Diagnostic(d) => {
            body.insert("code".into(), code_text(d.diagnostic().code()).into());
        }
        Error::BadText(b) => {
            let ds: Vec<Value> = b
                .diagnostics()
                .iter()
                .map(|d| a.dump_syntax_diagnostic(d))
                .collect();
            body.insert("diagnostics".into(), ds.into());
        }
        Error::Read(r) => {
            body.insert("paths".into(), json!(r.paths()));
        }
        Error::Save(e) => {
            body.insert("paths".into(), json!(e.paths()));
        }
        _ => {}
    }
    Failure::Thrown(Value::Object(body))
}

fn code_text(code: &Code) -> String {
    match code {
        Code::Knobly(c) => c.as_str().to_string(),
        Code::Program(p) => p.as_str().to_string(),
    }
}

/// The test source of spec/conformance.md 4.5: the memory source, but a read of a path named fails.
struct FailingReads {
    inner: Arc<dyn DocumentSource>,
    failing: Vec<String>,
}

impl DocumentSource for FailingReads {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        self.inner.resolve(spec, context)
    }
    fn read(&self, path: &str) -> Result<String, PortError> {
        if self.failing.iter().any(|p| p == path) {
            return Err(PortError(format!("failReads: {path}")));
        }
        self.inner.read(path)
    }
}

/// The test extension `throws` of spec/conformance.md 4.5.
struct Throws;

impl Extension for Throws {
    fn directive(&self) -> String {
        "throws".into()
    }
    fn specs(&self, use_: &ExtensionUse) -> Result<Vec<String>, ExtensionFailure> {
        let values = use_.values();
        let Some(first) = values.first().filter(|v| v.kind() == ValueKind::Word) else {
            return Err(ExtensionFailure::Other("the throws extension".into()));
        };
        let text = first.text().to_string();
        let code = DiagnosticCode::from_code(&text)
            .ok_or_else(|| ExtensionFailure::Other(format!("no code {text}")))?;
        let origin = use_.origin();
        Err(DiagnosticError::new(LocatedDiagnostic::new(
            Code::Knobly(code),
            format!("the throws extension: {text}"),
            origin.place().clone(),
            origin.via().to_vec(),
        ))
        .into())
    }
}

/// The value of a result that cannot fail (the corpus's key rules are data, and never fail).
fn infallible<T>(r: Result<T, std::convert::Infallible>) -> T {
    match r {
        Ok(v) => v,
        Err(never) => match never {},
    }
}

struct KeyRuleData {
    directive: String,
    parent: Option<String>,
    join: Option<String>,
    index: usize,
}

fn key_rules(rules: Option<&Value>) -> Result<Option<Vec<KeyRuleData>>, Failure> {
    let Some(rules) = rules else { return Ok(None) };
    let mut out = Vec::new();
    for each in rules.as_array().ok_or("key is not an array")? {
        let directive = str_arg(each, "directive")?.to_string();
        let parent = each
            .get("parent")
            .and_then(Value::as_str)
            .map(str::to_string);
        let key = each
            .get("key")
            .and_then(Value::as_array)
            .ok_or("a key rule's key")?;
        if key.len() != 2 {
            return Err("a key rule's key is [how, argument]".into());
        }
        let (join, index) = match key[0].as_str() {
            Some("join") => (
                Some(key[1].as_str().ok_or("a join separator")?.to_string()),
                0,
            ),
            Some("value") => (None, key[1].as_u64().ok_or("a value key's index")? as usize),
            _ => return Err("unknown key rule".into()),
        };
        out.push(KeyRuleData {
            directive,
            parent,
            join,
            index,
        });
    }
    Ok(Some(out))
}

fn apply_rules(rules: &[KeyRuleData], d: &Directive) -> Option<String> {
    for r in rules {
        if r.directive != d.name() {
            continue;
        }
        if let Some(p) = &r.parent {
            if d.parent().is_none_or(|parent| parent.name() != p) {
                continue;
            }
        }
        let values = d.values();
        return match &r.join {
            None => values.get(r.index).map(|v| v.text().to_string()),
            Some(sep) => Some(
                values
                    .iter()
                    .map(|v| v.text())
                    .collect::<Vec<_>>()
                    .join(sep),
            ),
        };
    }
    None
}

impl Adapter {
    fn load(&mut self, request: &Value) -> Answer {
        let mut files = BTreeMap::new();
        for (path, text) in request
            .get("files")
            .and_then(Value::as_object)
            .ok_or("no files")?
        {
            files.insert(
                path.clone(),
                text.as_str().ok_or("a file's text")?.to_string(),
            );
        }
        let files: Files = Arc::new(RwLock::new(files));
        let mut source = memory_source(files);
        if let Some(fail) = request.get("failReads") {
            let failing = fail
                .as_array()
                .ok_or("failReads")?
                .iter()
                .map(|p| p.as_str().map(str::to_string).ok_or("a path"))
                .collect::<Result<Vec<_>, _>>()?;
            source = Arc::new(FailingReads {
                inner: source,
                failing,
            });
        }
        let mut extensions: Vec<Arc<dyn Extension>> = Vec::new();
        for e in request
            .get("extensions")
            .and_then(Value::as_array)
            .ok_or("no extensions")?
        {
            match e.as_str() {
                Some("include") => extensions.push(knobly::extensions::include()),
                Some("throws") => extensions.push(Arc::new(Throws)),
                other => return Err(Failure::Fault(format!("no extension {other:?}"))),
            }
        }
        let mut overrides = Vec::new();
        if let Some(o) = request.get("overrides") {
            for (name, text) in o.as_object().ok_or("overrides")? {
                overrides.push((
                    name.clone(),
                    written::text(text.as_str().ok_or("an override's text")?),
                ));
            }
        }
        let processor = Processor::new(source, extensions);
        match processor.load_with(str_arg(request, "root")?, &overrides) {
            Ok(g) => {
                let id = self.keep(Obj::Graph(g));
                Ok(json!({"graph": id}))
            }
            Err(e) => Err(thrown(&e, self)),
        }
    }

    fn place(&mut self, p: &Place) -> Value {
        let id = self.keep(Obj::Place(p.clone()));
        json!({"id": id, "path": p.resolved_path(), "start": pos(p.span().start()), "end": pos(p.span().end())})
    }

    fn steps(&mut self, via: &[Step]) -> Value {
        let mut out = Vec::new();
        for s in via {
            let id = self.keep(Obj::Step(s.clone()));
            let place = self.place(s.place());
            out.push(
                json!({"id": id, "kind": s.kind().as_str(), "name": s.name(), "place": place}),
            );
        }
        Value::Array(out)
    }

    fn origin(&mut self, o: &Origin) -> Value {
        let place = match o.place() {
            PlaceOrOverride::Place(p) => self.place(p),
            PlaceOrOverride::Override(ov) => {
                let id = self.keep(Obj::Override(ov.clone()));
                json!({"id": id, "override": ov.variable()})
            }
        };
        let via = self.steps(o.via());
        json!({"place": place, "via": via})
    }

    fn directive_origin(&mut self, o: &DirectiveOrigin) -> Value {
        let place = self.place(o.place());
        let via = self.steps(o.via());
        json!({"place": place, "via": via})
    }

    fn located(&mut self, d: &LocatedDiagnostic) -> Value {
        let id = self.keep(Obj::Located(d.clone()));
        let place = self.place(d.place());
        let via = self.steps(d.via());
        json!({"id": id, "code": code_text(d.code()), "severity": d.severity().as_str(), "message": d.message(),
               "place": place, "via": via})
    }

    fn variable_place(&mut self, v: &Variable) -> Value {
        match v.view() {
            VariableView::Set(set) => self.place(&set.place()),
            VariableView::Parameter(p) => self.place(&p.place()),
            VariableView::Override(_) => Value::Null,
        }
    }

    fn variable(&mut self, v: Option<&Variable>) -> Value {
        let Some(v) = v else { return Value::Null };
        let id = self.keep(Obj::Variable(v.clone()));
        let place = self.variable_place(v);
        json!({"id": id, "name": v.name(), "kind": v.kind().as_str(), "place": place})
    }

    fn resolution(&mut self, r: &Resolution) -> Value {
        let reference = r.reference().expect("a reference resolution");
        let rid = self.keep(Obj::Value(reference.clone()));
        let rplace = self.place(&reference.place());
        let via = self.steps(r.copy().via());
        let winner = match r.winner() {
            Some(Resolved::Variable(v)) => self.variable(Some(&v)),
            _ => Value::Null,
        };
        let mut shadowed = Vec::new();
        for s in r.shadowed() {
            if let Resolved::Variable(v) = s {
                shadowed.push(self.variable(Some(&v)));
            }
        }
        json!({"reference": {"id": rid, "place": rplace}, "via": via, "winner": winner, "shadowed": shadowed})
    }

    fn written_value(&mut self, v: &WrittenValue) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), self.keep(Obj::Value(v.clone())).into());
        m.insert("kind".into(), v.kind().as_str().into());
        m.insert("place".into(), self.place(&v.place()));
        m.insert("text".into(), v.text().into());
        let opt = |a: &mut Adapter, x: Option<WrittenValue>| {
            x.map_or(Value::Null, |x| a.written_value(&x))
        };
        match v.kind() {
            ValueKind::List => {
                let items: Vec<Value> = v.items().iter().map(|i| self.written_value(i)).collect();
                m.insert("items".into(), items.into());
            }
            ValueKind::Slice => {
                m.insert("name".into(), opt(self, v.name_value()));
                m.insert("start".into(), opt(self, v.start()));
                m.insert("end".into(), opt(self, v.end()));
            }
            ValueKind::Index => {
                m.insert("name".into(), opt(self, v.name_value()));
                m.insert("index".into(), opt(self, v.index()));
            }
            ValueKind::Reference => {
                let decl = v.declaration();
                m.insert("declaration".into(), self.variable(decl.as_ref()));
                let rs: Vec<Value> = v.resolutions().iter().map(|r| self.resolution(r)).collect();
                m.insert("resolutions".into(), rs.into());
            }
            _ => {}
        }
        Value::Object(m)
    }

    fn written_values(&mut self, vs: &[WrittenValue]) -> Value {
        Value::Array(vs.iter().map(|v| self.written_value(v)).collect())
    }

    fn statement(&mut self, s: &Statement) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), self.keep(Obj::Statement(s.clone())).into());
        m.insert("kind".into(), s.kind().as_str().into());
        m.insert("place".into(), self.place(&s.place()));
        m.insert("text".into(), s.text().into());
        let (values, block) = match s.view() {
            StatementView::Directive(d) => (Some(d.values()), Some(d.block())),
            StatementView::Extension(e) => (Some(e.values()), Some(e.block())),
            StatementView::Set(l) => (Some(l.values()), None),
            StatementView::Use(u) => (Some(u.values()), None),
            StatementView::Snippet(l) => (None, Some(Some(l.block()))),
            StatementView::Unreadable(_) => (None, None),
        };
        if let Some(values) = values {
            let values = self.written_values(&values);
            m.insert("values".into(), values);
        }
        if let Some(block) = block {
            let b = block.map_or(Value::Null, |b| self.block(&b));
            m.insert("block".into(), b);
        }
        Value::Object(m)
    }

    fn block(&mut self, b: &WrittenBlock) -> Value {
        let id = self.keep(Obj::Block(b.clone()));
        let statements: Vec<Value> = b.statements().iter().map(|s| self.statement(s)).collect();
        json!({"id": id, "statements": statements})
    }

    fn copy(&mut self, c: &written::Copy) -> Value {
        let place = self.place(&c.statement().place());
        let via = self.steps(c.via());
        json!({"place": place, "via": via})
    }

    fn graph_dump(&mut self, g: &DocumentGraph) -> Value {
        let mut documents = Vec::new();
        for d in g.documents() {
            let id = self.keep(Obj::Document(d.clone()));
            let syntax = self.dump_syntax(&d.syntax());
            let block = self.block(&d.block());
            let included_by: Vec<Value> = d
                .included_by()
                .iter()
                .map(|e| self.copy(&e.copy()))
                .collect();
            documents.push(json!({"id": id, "path": d.resolved_path(), "text": d.text(), "savedText": d.saved_text(),
                                  "syntax": syntax, "block": block, "includedBy": included_by}));
        }
        let mut edges = Vec::new();
        for e in g.edges() {
            let copy = self.copy(&e.copy());
            edges.push(json!({"copy": copy, "specs": e.specs(), "targets": e.targets()}));
        }
        let mut variables = Vec::new();
        for v in g.variables() {
            let id = self.keep(Obj::Variable(v.clone()));
            let place = self.variable_place(&v);
            let wins: Vec<Value> = v.wins().iter().map(|r| self.resolution(r)).collect();
            let shadowed: Vec<Value> = v.shadowed_at().iter().map(|r| self.resolution(r)).collect();
            variables.push(
                json!({"id": id, "name": v.name(), "kind": v.kind().as_str(), "place": place,
                                  "wins": wins, "shadowedAt": shadowed}),
            );
        }
        let diagnostics: Vec<Value> = g.diagnostics().iter().map(|d| self.located(d)).collect();
        let id = self.keep(Obj::Graph(g.clone()));
        json!({"id": id, "documents": documents, "edges": edges, "variables": variables, "diagnostics": diagnostics})
    }

    fn unreadable(&mut self, list: &[UnreadableExpansion]) -> Value {
        let mut out = Vec::new();
        for u in list {
            let origin = self.directive_origin(u.origin());
            out.push(json!({"reason": u.reason().as_str(), "origin": origin}));
        }
        Value::Array(out)
    }

    fn expanded(&mut self, v: &ExpandedValue) -> Value {
        let id = self.keep(Obj::Expanded(v.clone()));
        let origin = self.origin(v.origin());
        let definition = v
            .definition()
            .map_or(Value::Null, |d| self.place(&d.place()));
        let chain: Vec<Value> = v.chain().iter().map(|r| self.resolution(r)).collect();
        json!({"id": id, "kind": v.kind().as_str(), "text": v.text(), "origin": origin, "definition": definition,
               "chain": chain})
    }

    fn directives(
        &mut self,
        b: &RenderedBlock,
        addresses: &std::collections::HashMap<Directive, rendered::Address>,
    ) -> Value {
        let mut out = Vec::new();
        for d in b.iter() {
            let id = self.keep(Obj::Directive(d.clone()));
            let a = &addresses[&d];
            let origin = self.directive_origin(d.origin());
            let values: Vec<Value> = d.values().iter().map(|v| self.expanded(v)).collect();
            let block = d
                .block()
                .map_or(Value::Null, |inner| self.directives(&inner, addresses));
            let unreadable = self.unreadable(d.unreadable());
            out.push(json!({"id": id, "name": d.name(), "address": {"text": a.text(), "people": a.to_string()},
                            "origin": origin, "values": values, "block": block, "unreadable": unreadable}));
        }
        Value::Array(out)
    }

    fn render(&mut self, request: &Value) -> Answer {
        let id = str_arg(request, "graph")?;
        let g = match self.find(id)? {
            Obj::Graph(g) => g,
            // Rust's render takes a graph by type: a call with anything else does not compile, reported as the
            // argument type error the case expects (as the C++ adapter does).
            _ => return Err(Failure::Thrown(json!({"group": "argument type error"}))),
        };
        let r = rendered::render(&g);
        let rules = key_rules(request.get("key"))?.unwrap_or_default();
        let addresses: std::collections::HashMap<Directive, rendered::Address> = infallible(
            r.addresses_by(|d| Ok::<_, std::convert::Infallible>(apply_rules(&rules, d))),
        )
        .into_iter()
        .collect();
        let rid = self.keep(Obj::Rendered(r.clone()));
        let block = self.directives(&r.block(), &addresses);
        let unreadable = self.unreadable(r.unreadable());
        let diagnostics: Vec<Value> = r.diagnostics().iter().map(|d| self.located(d)).collect();
        Ok(json!({"id": rid, "block": block, "unreadable": unreadable, "diagnostics": diagnostics}))
    }

    fn diff(&mut self, request: &Value) -> Answer {
        let before = self.rendered_of(str_arg(request, "before")?)?;
        let after = self.rendered_of(str_arg(request, "after")?)?;
        let rules = key_rules(request.get("key"))?.unwrap_or_default();
        let changes = infallible(before.diff_by(&after, |d| {
            Ok::<_, std::convert::Infallible>(apply_rules(&rules, d))
        }));
        let out: Vec<Value> = changes
            .iter()
            .map(|c| json!({"kind": c.kind().as_str(), "address": {"text": c.address().text(), "people": c.address().to_string()}}))
            .collect();
        Ok(Value::Array(out))
    }

    fn read(&mut self, request: &Value) -> Answer {
        let v = match self.find(str_arg(request, "value")?)? {
            Obj::Expanded(v) => v,
            _ => return Err("not an expanded value".into()),
        };
        let reader = str_arg(request, "reader")?;
        let result = match reader {
            "word" => v.word().map(|t| json!({"text": t})),
            "string" => v.string().map(|t| json!({"text": t})),
            "number" => v.number().map(|n| {
                if n == 0.0 && n.is_sign_negative() {
                    json!({"number": "-0"})
                } else if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
                    json!({"number": n as i64})
                } else {
                    json!({"number": n})
                }
            }),
            "integer" => v.integer().map(|n| json!({"number": n})),
            "boolean" => v.boolean().map(|b| json!({"boolean": b})),
            "list" => v.list().map(|items| json!({"list": items.iter().map(|i| json!({"value": i.text()})).collect::<Vec<_>>()})),
            "slice" => v.slice().map(|s| match s {
                SliceOrIndex::Index { name, index } => json!({"index": [name, index]}),
                SliceOrIndex::Slice { name, start, end } => json!({"slice": [name, start, end]}),
            }),
            other => return Err(Failure::Fault(format!("no reader '{other}'"))),
        };
        result.map_err(|e| thrown(&e, self))
    }

    fn print(&mut self, request: &Value) -> Answer {
        let text = match self.find(str_arg(request, "target")?)? {
            Obj::Diagnostic(d) => d.to_string(),
            Obj::Place(p) => p.to_string(),
            Obj::Override(o) => o.to_string(),
            Obj::Step(s) => s.to_string(),
            Obj::Located(d) => d.to_string(),
            _ => return Err("that object has no people form".into()),
        };
        Ok(Value::String(text))
    }

    fn format(&mut self, request: &Value) -> Answer {
        let d = match self.find(str_arg(request, "diagnostic")?)? {
            Obj::Located(d) => d,
            _ => return Err("not a located diagnostic".into()),
        };
        let graph = match request.get("graph") {
            Some(g) => Some(self.graph_of(g.as_str().ok_or("graph")?)?),
            None => None,
        };
        Ok(Value::String(written::format_diagnostic(
            &d,
            graph.as_ref(),
        )))
    }
}

/// A writer that records each batch it is handed (the protocol's save without disk).
#[derive(Default)]
struct RecordingWriter {
    batches: std::sync::Mutex<Vec<Value>>,
}

impl DocumentWriter for RecordingWriter {
    fn write(&self, files: &[FileWrite]) -> Result<(), WriteError> {
        let batch: Vec<Value> = files
            .iter()
            .map(|f| json!([f.resolved_path, f.text]))
            .collect();
        self.batches.lock().unwrap().push(Value::Array(batch));
        Ok(())
    }
}

/// Every text an edit takes is config text: the driver's texts go through the binding's own text() (spec 6.9).
fn config(args: &[Value], at: usize) -> Result<written::ConfigText, Failure> {
    let text = args
        .get(at)
        .ok_or_else(|| Failure::Fault(format!("missing argument {at}")))?
        .as_str()
        .ok_or("a text argument")?;
    Ok(written::text(text))
}

fn name_argument(args: &[Value], at: usize) -> Result<&str, Failure> {
    args.get(at)
        .ok_or_else(|| Failure::Fault(format!("missing argument {at}")))?
        .as_str()
        .ok_or_else(|| Failure::Fault("a name argument".into()))
}

fn no_member(name: &str) -> Failure {
    Failure::Fault(format!("no member '{name}' on that object"))
}

impl Adapter {
    /// The edit's result: the handles a member returned (their ids and texts).
    fn handles(&mut self, made: Vec<Obj>) -> Value {
        let mut out = Vec::new();
        for obj in made {
            let text = match &obj {
                Obj::Statement(s) => s.text(),
                Obj::Value(v) => v.text(),
                _ => String::new(),
            };
            let id = self.keep(obj);
            out.push(json!({"id": id, "text": text}));
        }
        json!({"handles": out})
    }

    /// A member by its spec name, in this binding's spelling, called on the object the id names.
    fn edit(&mut self, request: &Value) -> Answer {
        let target = self.find(str_arg(request, "target")?)?;
        let name = str_arg(request, "member")?.replace(' ', "_");
        let args: Vec<Value> = request
            .get("args")
            .and_then(Value::as_array)
            .ok_or("no args")?
            .clone();
        let done: Result<Option<Vec<Obj>>, Error> = match (&target, name.as_str()) {
            (Obj::Statement(s), "set") => match s.view() {
                StatementView::Directive(d) => d.set(&config(&args, 0)?),
                StatementView::Extension(e) => e.set(&config(&args, 0)?),
                StatementView::Set(l) => l.set(&config(&args, 0)?),
                StatementView::Use(u) => u.set(&config(&args, 0)?),
                _ => return Err(no_member(&name)),
            }
            .map(|()| None),
            (Obj::Statement(s), "replace_with_text") => s
                .replace_with_text(&config(&args, 0)?)
                .map(|made| Some(made.into_iter().map(Obj::Statement).collect())),
            (Obj::Statement(s), "remove") => s.remove().map(|()| None),
            (Obj::Statement(s), "rename") => match s.view() {
                StatementView::Directive(d) => d.rename(name_argument(&args, 0)?).map(|()| None),
                _ => return Err(no_member(&name)),
            },
            (Obj::Statement(s), "insert_before") => s
                .insert_before(&config(&args, 0)?)
                .map(|made| Some(made.into_iter().map(Obj::Statement).collect())),
            (Obj::Statement(s), "insert_after") => s
                .insert_after(&config(&args, 0)?)
                .map(|made| Some(made.into_iter().map(Obj::Statement).collect())),
            (Obj::Value(v), "set") => v.set(&config(&args, 0)?).map(|()| None),
            (Obj::Value(v), "replace_with_text") => v
                .replace_with_text(&config(&args, 0)?)
                .map(|made| Some(made.into_iter().map(Obj::Value).collect())),
            (Obj::Value(v), "remove") => v.remove().map(|()| None),
            (Obj::Variable(v), "set") => match v.view() {
                VariableView::Set(set) => set.set(&config(&args, 0)?).map(|()| None),
                _ => return Err(no_member(&name)),
            },
            (Obj::Variable(v), "rename") => match v.view() {
                VariableView::Set(set) => set.rename(name_argument(&args, 0)?),
                VariableView::Parameter(p) => p.rename(name_argument(&args, 0)?),
                VariableView::Override(_) => return Err(no_member(&name)),
            }
            .map(|()| None),
            (Obj::Block(b), "insert_statements") => {
                let index = args
                    .first()
                    .and_then(Value::as_i64)
                    .ok_or("insert statements: the index is not an integer")?;
                // A negative index is outside the block, as one past its end is.
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                b.insert_statements(index, &config(&args, 1)?)
                    .map(|made| Some(made.into_iter().map(Obj::Statement).collect()))
            }
            (Obj::Block(b), "add_statements") => b
                .add_statements(&config(&args, 0)?)
                .map(|made| Some(made.into_iter().map(Obj::Statement).collect())),
            (Obj::Document(d), "replace_with_text") => {
                d.replace_with_text(&config(&args, 0)?);
                Ok(None)
            }
            (Obj::Graph(g), "set_override") => {
                let absent = args.get(1).is_none_or(Value::is_null);
                let text = if absent {
                    None
                } else {
                    Some(config(&args, 1)?)
                };
                g.set_override(name_argument(&args, 0)?, text.as_ref())
                    .map(|()| None)
            }
            _ => return Err(no_member(&name)),
        };
        match done {
            Ok(Some(made)) => Ok(self.handles(made)),
            Ok(None) => Ok(json!({})),
            Err(e) => Err(thrown(&e, self)),
        }
    }

    /// Without `disk`: the batches a recording writer got during one save. With `disk`: a save through a memory
    /// writer over a new map holding `disk`, then the map, sorted by path.
    fn save(&mut self, request: &Value) -> Answer {
        let g = self.graph_of(str_arg(request, "graph")?)?;
        if let Some(disk) = request.get("disk") {
            let mut files = BTreeMap::new();
            for (path, text) in disk.as_object().ok_or("disk")? {
                files.insert(
                    path.clone(),
                    text.as_str().ok_or("a file's text")?.to_string(),
                );
            }
            let files: Files = Arc::new(RwLock::new(files));
            if let Err(e) = g.save(memory_writer(files.clone()).as_ref()) {
                return Err(thrown(&e, self));
            }
            let out: Vec<Value> = files
                .read()
                .unwrap()
                .iter()
                .map(|(path, text)| json!([path, text]))
                .collect();
            return Ok(json!({"files": out}));
        }
        let writer = RecordingWriter::default();
        if let Err(e) = g.save(&writer) {
            return Err(thrown(&e, self));
        }
        let batches = writer.batches.into_inner().unwrap();
        Ok(json!({"batches": batches}))
    }
}
