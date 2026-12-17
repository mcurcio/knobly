//! rasl acceptance: rasl's real configs (fixtures/rasl/) load through the file source and the include extension, with
//! the "rasl" key rule and an override, and a reload diffs as expected (py/tests/test_rasl.py's port).

use std::path::{Path, PathBuf};

use knobly::extensions::include;
use knobly::files::file_source;
use knobly::rendered::{render, Directive, Rendered};
use knobly::shared::{Override, PlaceOrOverride};
use knobly::written::{quote, Processor};
use knobly::StepKind;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures/rasl")
        .canonicalize()
        .unwrap()
}

/// The "rasl" key rule of conformance/keys.json.
fn rasl_key(d: &Directive) -> Option<String> {
    let values = d.values();
    match d.name() {
        "node" if d.parent().is_some_and(|p| p.name() == "graph") => {
            values.get(1).map(|v| v.text().to_string())
        }
        "connect" => Some(
            values
                .iter()
                .map(|v| v.text())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        "fill" => values.first().map(|v| v.text().to_string()),
        _ => None,
    }
}

fn node_ids(r: &Rendered) -> Vec<String> {
    let graph = r
        .block()
        .iter()
        .find(|d| d.name() == "graph")
        .expect("a graph directive");
    graph.block().map_or(Vec::new(), |b| {
        b.directives(Some("node"))
            .iter()
            .map(|d| d.values()[1].text().to_string())
            .collect()
    })
}

/// Expected strings out of expected.json without a JSON dependency: the fixture's object, verbatim.
fn expected_entry(name: &str) -> String {
    let text = std::fs::read_to_string(fixtures().join("expected.json")).unwrap();
    let start = text.find(&format!("\"{name}\": ")).unwrap() + name.len() + 4;
    let line_end = text[start..].find('\n').unwrap() + start;
    text[start..line_end].trim_end_matches(',').to_string()
}

fn json_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("{:?}", s).replace("\\'", "'"))
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn check(name: &str, override_host: bool) {
    let dir = std::env::temp_dir().join(format!(
        "knobly-rasl-{}-{}-{}",
        std::process::id(),
        name.replace('/', "_"),
        override_host
    ));
    let _ = std::fs::remove_dir_all(&dir);
    copy_dir(&fixtures(), &dir);
    let root = dir.join(name);
    let root_text = root.to_str().unwrap().to_string();
    let processor = Processor::new(file_source(), vec![include()]);
    let overrides = if override_host {
        vec![("leds_host".to_string(), quote("10.0.0.9"))]
    } else {
        Vec::new()
    };
    let first = render(&processor.load_with(&root_text, &overrides).unwrap());
    assert!(first.diagnostics().is_empty(), "{:?}", first.diagnostics());
    let expected = expected_entry(name);
    let nodes = json_list(&node_ids(&first));
    assert!(
        expected.contains(&format!("\"nodes\": {nodes}")),
        "{name}: nodes {nodes}\nexpected {expected}"
    );

    let text = std::fs::read_to_string(&root).unwrap();
    assert_eq!(text.matches("@set $pixels 2284;").count(), 1);
    std::fs::write(
        &root,
        text.replace("@set $pixels 2284;", "@set $pixels 2400;"),
    )
    .unwrap();
    let second = render(&processor.load_with(&root_text, &overrides).unwrap());
    let changes: Vec<String> = first
        .diff_by(&second, |d| Ok::<_, std::convert::Infallible>(rasl_key(d)))
        .unwrap()
        .iter()
        .map(|c| format!("[\"{}\", {:?}]", c.kind(), c.address().to_string()))
        .collect();
    let changes = format!("[{}]", changes.join(", "));
    assert!(
        expected.ends_with(&format!("\"changes\": {changes}}}")),
        "{name}: changes {changes}\nexpected {expected}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_rasl_fixture_loads_and_reloads_as_expected() {
    for name in ["family_room.conf", "hyperhdr.conf", "split/main.conf"] {
        check(name, false);
        check(name, true);
    }
}

#[test]
fn the_split_fixtures_sinks_take_their_include_blocks_values_and_the_override_host_wins() {
    let processor = Processor::new(file_source(), vec![include()]);
    let root = fixtures()
        .join("split/main.conf")
        .to_str()
        .unwrap()
        .to_string();
    let targets = |r: &Rendered| -> Vec<(String, String)> {
        let addresses = r
            .addresses_by(|d| Ok::<_, std::convert::Infallible>(rasl_key(d)))
            .unwrap();
        addresses
            .iter()
            .filter(|(d, _)| d.name() == "target")
            .map(|(d, a)| {
                (
                    a.steps()[1].key().unwrap_or("").to_string(),
                    d.values()[0].text().to_string(),
                )
            })
            .collect()
    };
    let plain = render(&processor.load(&root).unwrap());
    assert_eq!(
        targets(&plain),
        vec![
            ("leds".into(), "\"10.0.60.30\"".into()),
            ("porch".into(), "\"10.0.60.31\"".into())
        ]
    );
    let overridden = render(
        &processor
            .load_with(&root, &[("leds_host".into(), quote("10.0.0.9"))])
            .unwrap(),
    );
    assert_eq!(
        targets(&overridden),
        vec![
            ("leds".into(), "\"10.0.0.9\"".into()),
            ("porch".into(), "\"10.0.60.31\"".into())
        ]
    );
    let paths: Vec<String> = overridden
        .graph()
        .documents()
        .iter()
        .map(|d| d.resolved_path().to_string())
        .collect();
    assert_eq!(
        paths,
        vec![
            root.clone(),
            fixtures()
                .join("split/sink.conf")
                .to_str()
                .unwrap()
                .to_string()
        ]
    );
    assert_eq!(overridden.graph().edges().len(), 2);
    let leds_target = overridden
        .block()
        .walk()
        .find(|d| d.name() == "target")
        .unwrap();
    let origin = leds_target.values()[0].origin();
    assert_eq!(
        origin.place(),
        &PlaceOrOverride::Override(Override::new("leds_host"))
    );
    let steps: Vec<(StepKind, String)> = origin
        .via()
        .iter()
        .map(|s| (s.kind(), s.name().to_string()))
        .collect();
    assert_eq!(
        steps,
        vec![
            (StepKind::Variable, "leds_host".into()),
            (StepKind::Variable, "host".into()),
            (StepKind::Extension, "include".into()),
        ]
    );
}
