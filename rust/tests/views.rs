//! Typed views (kno-6ae, slice 3): a statement or a variable as its kind's own type, with that kind's reads and its
//! edits, so an edit a kind does not have does not compile. A view is the same object as the handle it came from, and
//! a detached one panics in every member but `kind` and `is_detached`.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, RwLock};

use knobly::io::memory_source;
use knobly::written::{
    text, DocumentGraph, Processor, Statement, StatementView, Variable, VariableView,
};
use knobly::{DetachedError, DiagnosticCode, Error, MisuseError, StatementKind, VariableKind};

const MAIN: &str = "\
port 80;
@set $rate 9600;
@snippet blink $n {
    led $n;
}
@use blink 3;
x {
    y;
}
";

fn load(main: &str) -> DocumentGraph {
    let files = Arc::new(RwLock::new(BTreeMap::from([(
        "main.conf".to_string(),
        main.to_string(),
    )])));
    Processor::new(memory_source(files), vec![])
        .load("main.conf")
        .unwrap()
}

fn top(graph: &DocumentGraph, at: usize) -> Statement {
    graph.root().block().statements()[at].clone()
}

fn hash_of(value: &impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

fn panics_with<T: 'static>(call: impl FnOnce()) {
    let payload = catch_unwind(AssertUnwindSafe(call)).expect_err("the call panics");
    assert!(
        payload.is::<T>(),
        "a {} payload",
        std::any::type_name::<T>()
    );
}

fn bad_text_code(result: Result<(), Error>) -> DiagnosticCode {
    match result {
        Err(Error::BadText(e)) => e.diagnostics()[0].code(),
        other => panic!("a bad text error, got {other:?}"),
    }
}

#[test]
fn each_statement_kind_views_as_its_own_type_with_the_same_reads() {
    let graph = load(MAIN);
    let port = top(&graph, 0);
    let StatementView::Directive(d) = port.view() else {
        panic!("a directive")
    };
    assert_eq!(d.name(), port.name());
    assert_eq!(d.values(), port.values());
    assert_eq!(d.block(), None);
    assert_eq!(d.as_statement(), port);

    let StatementView::Set(set) = top(&graph, 1).view() else {
        panic!("a set line")
    };
    assert_eq!(set.values()[0].text(), "9600");
    let rate = set.variable();
    assert_eq!(rate.as_variable(), top(&graph, 1).variable().unwrap());
    assert_eq!(rate.line(), set);
    assert_eq!(rate.place().span().start().column(), 5);

    let StatementView::Snippet(snippet) = top(&graph, 2).view() else {
        panic!("a snippet line")
    };
    assert_eq!(snippet.name(), "blink");
    assert_eq!(snippet.block().statements()[0].name(), "led");
    let n = snippet.parameters()[0].clone();
    assert_eq!(n.as_variable().name(), "n");
    assert_eq!(n.line(), snippet);

    let StatementView::Use(use_line) = top(&graph, 3).view() else {
        panic!("a use line")
    };
    assert_eq!(use_line.snippet_name(), "blink");
    assert_eq!(use_line.values()[0].text(), "3");
    assert_eq!(use_line.snippets().len(), 1);

    let StatementView::Directive(x) = top(&graph, 4).view() else {
        panic!("a directive")
    };
    assert_eq!(x.block(), top(&graph, 4).block());

    let unreadable = load("@set;\n");
    assert!(matches!(
        top(&unreadable, 0).view(),
        StatementView::Unreadable(_)
    ));
}

#[test]
fn an_extension_line_views_as_its_own_type_and_sets_its_values() {
    let files = Arc::new(RwLock::new(BTreeMap::from([
        (
            "main.conf".to_string(),
            "@include \"a.conf\";\n".to_string(),
        ),
        ("a.conf".to_string(), "a;\n".to_string()),
    ])));
    let graph = Processor::new(memory_source(files), vec![knobly::extensions::include()])
        .load("main.conf")
        .unwrap();
    let StatementView::Extension(line) = top(&graph, 0).view() else {
        panic!("an extension line")
    };
    assert_eq!(line.name(), "include");
    assert_eq!(line.values()[0].text(), "\"a.conf\"");
    line.set(&text("\"b.conf\"")).unwrap();
    assert_eq!(graph.root().text(), "@include \"b.conf\";\n");
}

#[test]
fn a_view_is_the_same_object_as_its_handle_and_follows_it_across_edits() {
    let graph = load(MAIN);
    let StatementView::Directive(d) = top(&graph, 0).view() else {
        panic!("a directive")
    };
    let again = match top(&graph, 0).view() {
        StatementView::Directive(again) => again,
        _ => panic!("a directive"),
    };
    assert_eq!(d, again);
    assert_eq!(hash_of(&d), hash_of(&again));
    assert_eq!(format!("{d:?}"), format!("{again:?}"));

    graph
        .root()
        .block()
        .insert_statements(0, &text("first;"))
        .unwrap();
    d.rename("listen").unwrap();
    d.set(&text("443 ssl")).unwrap();
    assert_eq!(top(&graph, 1), d.as_statement());
    assert_eq!(top(&graph, 1).text(), "listen 443 ssl;");
}

#[test]
fn the_kind_only_edits_change_the_text() {
    let graph = load(MAIN);
    let StatementView::Set(set) = top(&graph, 1).view() else {
        panic!("a set line")
    };
    set.set(&text("115200")).unwrap();
    assert_eq!(bad_text_code(set.set(&text(""))), DiagnosticCode::BadSet);
    let rate = set.variable();
    rate.set(&text("300")).unwrap();
    rate.rename("baud").unwrap();
    assert_eq!(top(&graph, 1).text(), "@set $baud 300;");

    let StatementView::Use(use_line) = top(&graph, 3).view() else {
        panic!("a use line")
    };
    use_line.set(&text("4")).unwrap();
    let StatementView::Snippet(snippet) = top(&graph, 2).view() else {
        panic!("a snippet line")
    };
    snippet.parameters()[0].rename("count").unwrap();
    assert_eq!(
        graph.root().text(),
        "port 80;\n@set $baud 300;\n@snippet blink $count {\n    led $n;\n}\n@use blink 4;\nx {\n    y;\n}\n"
    );

    let twice = load("@set $a 1;\n@set $b 2;\n");
    let VariableView::Set(b) = twice.variables_named("b")[0].view() else {
        panic!("a set variable")
    };
    assert_eq!(
        bad_text_code(b.rename("a")),
        DiagnosticCode::VariableSetTwice
    );
    assert_eq!(twice.root().text(), "@set $a 1;\n@set $b 2;\n");
}

#[test]
fn a_bad_name_is_a_misuse_error() {
    let graph = load(MAIN);
    let StatementView::Directive(d) = top(&graph, 0).view() else {
        panic!("a directive")
    };
    panics_with::<MisuseError>(|| {
        let _ = d.rename("two words");
    });
    let VariableView::Set(rate) = graph.variables_named("rate")[0].view() else {
        panic!("a set variable")
    };
    panics_with::<MisuseError>(|| {
        let _ = rate.rename("not-a-name");
    });
    assert_eq!(graph.root().text(), MAIN);
}

#[test]
fn an_override_views_as_an_override_variable() {
    let graph = load(MAIN);
    graph.set_override("level", Some(&text("2"))).unwrap();
    let level: Variable = graph.variables_named("level")[0].clone();
    let VariableView::Override(o) = level.view() else {
        panic!("an override variable")
    };
    assert_eq!(o.as_variable(), level);
    assert!(!o.is_detached());
}

#[test]
fn a_detached_view_panics_in_every_member_but_kind_and_is_detached() {
    let graph = load(MAIN);
    let port = top(&graph, 0);
    let StatementView::Directive(d) = port.view() else {
        panic!("a directive")
    };
    let StatementView::Set(set) = top(&graph, 1).view() else {
        panic!("a set line")
    };
    let rate = set.variable();
    port.remove().unwrap();
    set.as_statement().remove().unwrap();

    assert!(d.is_detached() && set.is_detached() && rate.is_detached());
    assert_eq!(port.kind(), StatementKind::Directive);
    panics_with::<DetachedError>(|| {
        port.view();
    });
    panics_with::<DetachedError>(|| {
        d.as_statement();
    });
    panics_with::<DetachedError>(|| {
        d.name();
    });
    panics_with::<DetachedError>(|| {
        let _ = d.rename("p");
    });
    panics_with::<DetachedError>(|| {
        let _ = d.set(&text("1"));
    });
    panics_with::<DetachedError>(|| {
        let _ = rate.set(&text("1"));
    });
    panics_with::<DetachedError>(|| {
        rate.as_variable();
    });
    panics_with::<DetachedError>(|| {
        rate.place();
    });
}

#[test]
fn every_view_has_its_kind_also_when_detached() {
    let graph = load(MAIN);
    let views: Vec<_> = (0..5).map(|at| top(&graph, at).view()).collect();
    let kinds: Vec<StatementKind> = views
        .iter()
        .map(|view| match view {
            StatementView::Directive(v) => v.kind(),
            StatementView::Extension(v) => v.kind(),
            StatementView::Set(v) => v.kind(),
            StatementView::Snippet(v) => v.kind(),
            StatementView::Use(v) => v.kind(),
            StatementView::Unreadable(v) => v.kind(),
        })
        .collect();
    use StatementKind as K;
    assert_eq!(
        kinds,
        [K::Directive, K::Set, K::Snippet, K::Use, K::Directive]
    );
    let StatementView::Unreadable(unreadable) = top(&load("@set;\n"), 0).view() else {
        panic!("an unreadable line")
    };
    assert_eq!(unreadable.kind(), K::Unreadable);

    let StatementView::Set(set) = &views[1] else {
        panic!("a set line")
    };
    let rate = set.variable();
    let StatementView::Snippet(snippet) = &views[2] else {
        panic!("a snippet line")
    };
    let n = snippet.parameters()[0].clone();
    graph.set_override("level", Some(&text("2"))).unwrap();
    let VariableView::Override(level) = graph.variables_named("level")[0].view() else {
        panic!("an override variable")
    };
    assert_eq!(rate.kind(), VariableKind::Set);
    assert_eq!(n.kind(), VariableKind::Parameter);
    assert_eq!(level.kind(), VariableKind::Override);

    // A detached view still has its kind, as its handle does.
    set.as_statement().remove().unwrap();
    snippet.as_statement().remove().unwrap();
    assert!(set.is_detached() && rate.is_detached() && n.is_detached());
    assert_eq!(set.kind(), StatementKind::Set);
    assert_eq!(rate.kind(), VariableKind::Set);
    assert_eq!(n.kind(), VariableKind::Parameter);
}
