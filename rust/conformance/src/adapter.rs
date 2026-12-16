//! The requests and the dumps (spec/conformance.md sections 3 and 4).

use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::{json, Map, Value};

use knobly::syntax::{self, Syntax};
use knobly::{Diagnostic, SourcePosition};

/// What the adapter has dumped, by id (an index into `objects`).
#[allow(dead_code)]
pub enum Obj {
    Diagnostic(Diagnostic),
}

#[derive(Default)]
pub struct Adapter {
    objects: Vec<Obj>,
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

/// A program-bug panic's group: its message starts with the group's spec name and a colon.
fn panic_group(message: &str) -> Option<&'static str> {
    for group in ["detached error", "misuse error", "index out of range", "argument type error"] {
        if message.starts_with(&format!("{group}:")) {
            return Some(group);
        }
    }
    None
}

impl Adapter {
    pub fn answer(&mut self, line: &str) -> String {
        let request: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return json!({"id": null, "fault": format!("bad request: {e}")}).to_string(),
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
                match panic_group(&message) {
                    Some(group) => json!({"id": id, "thrown": {"group": group}}),
                    None => json!({"id": id, "fault": format!("panic: {message}")}),
                }
            }
        };
        response.to_string()
    }

    fn dispatch(&mut self, request: &Value) -> Answer {
        let op = request.get("op").and_then(Value::as_str).ok_or("no op")?;
        match op {
            "hello" => Ok(json!({"protocol": 1, "binding": "rust", "unit": "byte", "level": 0})),
            "parse" => {
                let text = str_arg(request, "text")?;
                let syntax = syntax::parse(text);
                Ok(self.dump_syntax(&syntax))
            }
            "cut" => {
                let text = str_arg(request, "text")?;
                let start = request.get("start").and_then(Value::as_u64).ok_or("no start")? as usize;
                let end = request.get("end").and_then(Value::as_u64).ok_or("no end")? as usize;
                let cut = text.get(start..end).ok_or("not a char boundary")?;
                Ok(Value::String(cut.to_string()))
            }
            other => Err(Failure::Fault(format!("unknown op {other}"))),
        }
    }

    fn keep(&mut self, obj: Obj) -> String {
        self.objects.push(obj);
        (self.objects.len() - 1).to_string()
    }

    fn dump_syntax(&mut self, syntax: &Syntax) -> Value {
        let tokens: Vec<Value> = syntax
            .tokens()
            .iter()
            .map(|t| json!([t.kind().as_str(), t.text(), pos(t.span().start()), pos(t.span().end())]))
            .collect();
        let diagnostics: Vec<Value> =
            syntax.diagnostics().iter().map(|d| self.dump_syntax_diagnostic(d)).collect();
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
    request.get(name).and_then(Value::as_str).ok_or_else(|| Failure::Fault(format!("no {name}")))
}
