//! The Rust binding's conformance adapter (spec/conformance.md section 6): answers the shared driver's requests, one
//! JSON line in and one out, through knobly's public API only. It finds and compares nothing: it dumps what the
//! binding holds, with an id on each object, and applies what the driver names by id.

mod adapter;
mod wtf8;

use std::io::{self, BufRead, Write};

fn main() {
    // A program-bug panic is a response (`thrown`), not noise on standard error.
    std::panic::set_hook(Box::new(|_| {}));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut adapter = adapter::Adapter::default();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = adapter.answer(&line);
        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}
