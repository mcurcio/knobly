//! Generates the parser and the fixed lists into OUT_DIR from grammar/Knobly.g4 and spec/schema/ (never committed:
//! owner, 2026-10-23, "Don't commit the generated code, just the source"). Needs python3 (3.9 or later) on PATH, or
//! the interpreter named by KNOBLY_PYTHON.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn run(python: &str, args: &[&str]) {
    let status = Command::new(python)
        .args(args)
        .status()
        .unwrap_or_else(|e| {
            panic!("knobly build: cannot run {python}: {e} (set KNOBLY_PYTHON to a Python 3.9+)")
        });
    assert!(
        status.success(),
        "knobly build: {python} {} failed",
        args.join(" ")
    );
}

fn main() {
    let repo = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let python = env::var("KNOBLY_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let parser = out.join("parser.rs");
    let api = out.join("api.rs");
    run(
        &python,
        &[
            repo.join("tools/parser/gen.py").to_str().unwrap(),
            "rust",
            parser.to_str().unwrap(),
        ],
    );
    run(
        &python,
        &[
            repo.join("tools/api/emit_rust.py").to_str().unwrap(),
            api.to_str().unwrap(),
        ],
    );
    for input in [
        "grammar/Knobly.g4",
        "grammar/highlight.json",
        "spec/schema/api.json",
        "spec/schema/diagnostics.json",
        "tools/parser",
        "tools/api/emit_rust.py",
    ] {
        println!("cargo:rerun-if-changed={}", repo.join(input).display());
    }
    println!("cargo:rerun-if-env-changed=KNOBLY_PYTHON");
}
