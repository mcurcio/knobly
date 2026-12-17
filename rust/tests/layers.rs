//! Layer direction (binding guide rule 8): below the rendered layer nothing names it, and the syntax layer names no
//! upper layer. Checked on the source text, so a wrong `use` fails the tests.

use std::path::Path;

fn sources(dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.display().to_string(),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

fn check(layer: &str, forbidden: &[&str]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let dir = root.join(layer);
    if dir.is_dir() {
        sources(&dir, &mut files);
    }
    let file = root.join(format!("{layer}.rs"));
    if file.is_file() {
        files.push((
            file.display().to_string(),
            std::fs::read_to_string(&file).unwrap(),
        ));
    }
    assert!(!files.is_empty(), "no source for layer {layer}");
    for (path, text) in files {
        for name in forbidden {
            for needle in [
                format!("crate::{name}"),
                format!("super::{name}"),
                format!("knobly::{name}"),
            ] {
                assert!(
                    !text.contains(&needle),
                    "{path} names the {name} layer ({needle})"
                );
            }
        }
    }
}

#[test]
fn every_layer_names_only_the_layers_below_it() {
    check("syntax", &["written", "rendered", "extensions", "files"]);
    check("written", &["rendered", "extensions", "files"]);
    check("io", &["written", "rendered", "syntax"]);
    check("shared", &["written", "rendered", "syntax"]);
    check("extensions", &["rendered"]);
    check("files", &["written", "rendered"]);
}
