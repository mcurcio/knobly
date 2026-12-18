//! The crate's own behaviour, beside the shared corpus: the sources, the key rule's failure, the program-bug
//! payloads and the name predicates.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, RwLock};

use knobly::extensions::include;
use knobly::files::file_source;
use knobly::io::{memory_source, Files, LoadContext};
use knobly::rendered::render;
use knobly::written::{
    format_diagnostic, is_directive_name, is_variable_name, quote, text, Processor,
};
use knobly::{Error, MisuseError};

fn files(entries: &[(&str, &str)]) -> Files {
    Arc::new(RwLock::new(
        entries
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect::<BTreeMap<_, _>>(),
    ))
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("knobly-api-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn memory_source_resolves_from_the_parents_directory_and_globs_one_directory() {
    let source = memory_source(files(&[
        ("/c/a.conf", ""),
        ("/c/sub/x.conf", ""),
        ("/c/sub/y.txt", ""),
        ("/c/b.conf", ""),
    ]));
    let from_a = LoadContext::new("/c/a.conf");
    assert_eq!(
        source.resolve("sub/../b.conf", &from_a).unwrap(),
        vec!["/c/b.conf"]
    );
    assert_eq!(
        source.resolve("missing.conf", &from_a).unwrap(),
        Vec::<String>::new()
    );
    let mut globbed = source.resolve("sub/*.conf", &from_a).unwrap();
    globbed.sort();
    assert_eq!(globbed, vec!["/c/sub/x.conf"]);
    assert!(source.read("/c/nope.conf").is_err());
}

#[test]
fn file_source_globs_regular_files_and_refuses_text_that_is_not_utf8() {
    let dir = temp_dir("files");
    std::fs::write(dir.join("a.conf"), "x 1;\n").unwrap();
    std::fs::write(dir.join("b.conf"), "y 2;\n").unwrap();
    std::fs::create_dir(dir.join("c.conf")).unwrap(); // a directory, not a file: no match
    std::fs::write(dir.join("bad.conf"), [0x66, 0xff, 0x3b]).unwrap();
    let root = dir.join("main.conf");
    std::fs::write(&root, "@include \"?.conf\";\n").unwrap();
    let source = file_source();
    let context = LoadContext::new(root.to_str().unwrap());
    let mut found = source.resolve("?.conf", &context).unwrap();
    found.sort();
    let expect: Vec<String> = ["a.conf", "b.conf"]
        .iter()
        .map(|n| dir.join(n).to_str().unwrap().to_string())
        .collect();
    assert_eq!(found, expect);
    assert!(source.read(dir.join("bad.conf").to_str().unwrap()).is_err());

    let graph = Processor::new(file_source(), vec![include()])
        .load(root.to_str().unwrap())
        .unwrap();
    let names: Vec<String> = render(&graph)
        .block()
        .iter()
        .map(|d| d.name().to_string())
        .collect();
    assert_eq!(names, vec!["x", "y"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_root_that_names_nothing_is_a_read_error() {
    let processor = Processor::new(memory_source(files(&[])), Vec::new());
    assert!(matches!(
        processor.load("/nothing.conf"),
        Err(Error::Read(_))
    ));
}

#[test]
fn quote_and_text_make_config_text() {
    assert_eq!(quote("my \"host\"\n").as_str(), "\"my \\\"host\\\"\\n\"");
    assert_eq!(text("a b").as_str(), "a b");
}

#[test]
fn a_key_rule_that_fails_fails_addresses_and_diff_with_its_failure_unchanged() {
    let processor = Processor::new(
        memory_source(files(&[("/m.conf", "a 1;\nb 2;\n")])),
        Vec::new(),
    );
    let r = render(&processor.load("/m.conf").unwrap());
    let failing = |d: &knobly::rendered::Directive| -> Result<Option<String>, String> {
        if d.name() == "b" {
            Err("no key for b".to_string())
        } else {
            Ok(None)
        }
    };
    assert_eq!(r.addresses_by(failing).unwrap_err(), "no key for b");
    assert_eq!(r.diff_by(&r, failing).unwrap_err(), "no key for b");
    assert_eq!(r.addresses().len(), 2);
    assert!(r.diff(&r).is_empty());
}

#[test]
fn a_bad_override_name_panics_with_a_misuse_error_payload_and_the_predicate_checks_it_first() {
    assert!(is_variable_name("leds_host"));
    assert!(!is_variable_name("leds-host"));
    assert!(!is_variable_name(""));
    assert!(is_directive_name("include"));
    assert!(!is_directive_name("two words"));
    let processor = Processor::new(memory_source(files(&[("/m.conf", "a 1;\n")])), Vec::new());
    let caught = catch_unwind(AssertUnwindSafe(|| {
        processor.load_with("/m.conf", &[("leds-host".to_string(), text("1"))])
    }));
    let payload = caught.expect_err("a bad override name is a program bug");
    let misuse = payload
        .downcast_ref::<MisuseError>()
        .expect("a MisuseError payload");
    assert!(misuse.message().contains("leds-host"), "{}", misuse);
}

#[test]
fn format_diagnostic_shows_the_line_and_a_caret_when_the_graph_holds_the_file() {
    let processor = Processor::new(
        memory_source(files(&[("/m.conf", "a $missing;\n")])),
        Vec::new(),
    );
    let graph = processor.load("/m.conf").unwrap();
    let diagnostics = graph.diagnostics();
    let d = diagnostics.first().expect("an unknown variable");
    let with = format_diagnostic(d, Some(&graph));
    let without = format_diagnostic(d, None);
    assert!(
        with.starts_with(&without.lines().next().unwrap().to_string()),
        "{with}"
    );
    assert!(with.contains("a $missing;") && with.contains('^'), "{with}");
    assert!(!without.contains('^'), "{without}");
}

#[test]
fn parse_bytes_reads_a_lone_surrogate_as_one_bad_char_and_each_stray_byte_as_its_own() {
    use knobly::syntax::{parse, parse_bytes};
    use knobly::{DiagnosticCode, TokenKind};
    // `x \ud800 y` in WTF-8, then a stray 0xFF and a truncated sequence, inside a comment and bare.
    let syntax = parse_bytes(b"x \xED\xA0\x80 y; # a\xFFb\nz \xE2\x82;\n");
    let kinds: Vec<(TokenKind, &[u8])> = syntax
        .tokens()
        .iter()
        .map(|t| (t.kind(), t.bytes()))
        .collect();
    assert_eq!(kinds[2], (TokenKind::BadChar, &b"\xED\xA0\x80"[..]));
    assert_eq!(syntax.tokens()[2].text(), "\u{FFFD}");
    assert!(
        kinds.contains(&(TokenKind::Comment, &b"# a"[..])),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(TokenKind::BadChar, &b"\xFF"[..])),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(TokenKind::BadChar, &b"\xE2"[..])),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(TokenKind::BadChar, &b"\x82"[..])),
        "{kinds:?}"
    );
    let joined: Vec<u8> = syntax
        .tokens()
        .iter()
        .flat_map(|t| t.bytes().iter().copied())
        .collect();
    assert_eq!(
        joined, b"x \xED\xA0\x80 y; # a\xFFb\nz \xE2\x82;\n",
        "the tokens cover every byte"
    );
    assert!(
        syntax
            .diagnostics()
            .iter()
            .all(|d| d.code() == DiagnosticCode::UnexpectedCharacter),
        "{:?}",
        syntax.diagnostics()
    );
    // Valid UTF-8 parses exactly as `parse` does.
    let text = "a \"é\" [1~2];\n";
    assert_eq!(parse_bytes(text.as_bytes()), parse(text));
}
