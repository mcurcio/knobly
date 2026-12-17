# knobly for Rust

A Rust crate with no dependencies: the syntax layer, the low level's read side (load, the document graph, the
expansion) and the rendered tree, with the include extension and a file source. It has the layers TypeScript, Python
and C++ have, with the same names in snake_case. The user guide is
[https://mcurcio.github.io/knobly/](https://mcurcio.github.io/knobly/).

| Module | What it holds |
|---|---|
| `knobly::syntax` | `parse`, the lossless syntax tree |
| `knobly::written` | the low level: `Processor`, `load`, the document graph, its variables and its expansion |
| `knobly::rendered` | `render(&graph)`: the tree after variables, snippets and includes; addresses and `diff` |
| `knobly::files` | `file_source()`: files on disk |
| `knobly::extensions` | `include()`: the include extension |
| `knobly::io` | the `DocumentSource` port and `memory_source` |

**Not built yet:** the low level's edits and `save` (spec 6.4 to 6.8; kno-6ae), and a `file_writer`. A graph is
read-only after `load`.

**Conformance: L0 (syntax) holds.** The adapter claims L3 so the driver runs every case, and 346 of 430 pass. The 84
that fail are the written cases that edit or save (kno-6ae), listed in `conformance/expected-failures.txt`. CI runs
every case and fails on any other failure, or on a listed case that starts to pass.

## The first-hour program

rasl's task (binding guide rule 7), on `fixtures/rasl/split/`: list the files and the include line that pulled each
in, list every variable with where it is used and overridden, then render and read a value. Rule 7's second half
(change `$pixels`, edit lines, save) waits for the edits (kno-6ae). This block is the crate's
doc test, so it compiles and runs with `cargo test`.

```rust
use knobly::extensions::include;
use knobly::files::file_source;
use knobly::rendered::render;
use knobly::written::{format_diagnostic, quote, Processor};

fn main() -> Result<(), knobly::Error> {
    let config = Processor::new(file_source(), vec![include()]);
    let overrides = [("leds_host".to_string(), quote("10.0.0.9"))];
    let graph = config.load_with("../fixtures/rasl/split/main.conf", &overrides)?;
    for d in graph.diagnostics() {
        eprintln!("{}", format_diagnostic(d, Some(&graph))); // the line, a caret under the span, and the steps
    }

    // Every file, and the include lines that pulled it in.
    for document in graph.documents() {
        println!("{}", document.resolved_path());
        for edge in document.included_by() {
            println!("  included at {}", edge.copy().statement().place());
        }
    }

    // Every variable: where it is set (an override has no place), and each $name it wins.
    for variable in graph.variables() {
        match variable.place() {
            Some(place) => println!("${} ({}) at {place}", variable.name(), variable.kind()),
            None => println!("${} (override)", variable.name()),
        }
        for resolution in variable.wins() {
            if let Some(reference) = resolution.reference() {
                println!("  used at {}", reference.place());
            }
        }
    }

    // The rendered tree: a reader returns Err(knobly::Error::Diagnostic) for a wrong kind, placed on the value.
    let tree = render(&graph);
    for directive in tree.block().walk() {
        if directive.name() == "max_count" {
            let value = &directive.values()[0];
            println!("max_count {} (from {})", value.integer()?, value.origin().place());
        }
    }
    Ok(())
}
```

## Rust-specific choices (proposed, pending the owner)

The spec leaves these open for a binding with UTF-8 strings and error values (binding guide section 3; spec 2.1,
2.8):

| Question | Choice here |
|---|---|
| Errors | An expected outcome is a `Result<_, knobly::Error>`, an enum of the groups (`Diagnostic`, `Read`, `BadText`), `#[non_exhaustive]` so the save errors can join it. A program bug panics with a typed payload (`std::panic::panic_any`): `MisuseError` or `IndexOutOfRangeError`, told apart by downcasting. Every misuse check has a public predicate to call first (`written::is_variable_name`, `written::is_directive_name`, `shared::is_program_code`). |
| Key rules | `addresses()` and `diff(after)` take no rule and cannot fail; `addresses_by(key)` and `diff_by(after, key)` take `Fn(&Directive) -> Result<Option<String>, E>` and return the rule's first failure unchanged (spec 7.3). |
| Positions | Byte offsets into the UTF-8 text (the adapter's `"unit": "byte"`, contract 1); lines and columns count from 0, `Display` shows them from 1. |
| Text that is not UTF-8 | A Rust `String` cannot hold a lone surrogate or a stray byte, so `syntax::parse_bytes(&[u8])` parses any bytes (spec 2.1, kno-pol): a lone surrogate's WTF-8 form is one BAD_CHAR, as in a UTF-16 binding, and every other byte that is not UTF-8 is a BAD_CHAR of its own, each with E1003. Such a token's `text()` shows U+FFFD; `bytes()` is exact. The adapter passes the `surrogate-*` cases through it. |
| Handles | Every handle is an `Arc` of the loaded graph (or render) and an index: cheap to clone, `Send` and `Sync`, equal when they name the same object of the same graph. The edits (kno-6ae) will revisit this: spec 6.1's handles follow their tokens across edits. |
| A value given to an extension | Its subtree is copied out of the expansion being built: kind, text, origin and the readers work; `written()`, `definition()` and `chain()` panic with a `MisuseError`. Spec 5 allows this (owner, 2026-12-17, kno-x4m). |
| An extension that panics | Not caught: the panic leaves `load` (spec 5 leaves it to the binding). |
| Factories | Free functions returning `Arc<dyn Port>`: `files::file_source()`, `io::memory_source(files)`, `extensions::include()` (binding guide rule 3 says `Type::new`; these mirror the other bindings' factory functions). |
| Iteration | Blocks return `Vec`s; `RenderedBlock::walk()` and `walk_with(descend)` are iterators. |

## Building

The crate builds from a checkout of the whole repository: `build.rs` runs `python3 tools/parser/gen.py rust` (the
parser, from `grammar/Knobly.g4`) and `python3 tools/api/emit_rust.py` (the kind lists, codes and limits, from
`spec/schema/`) into `OUT_DIR`; `KNOBLY_PYTHON` names another Python 3. Nothing generated is committed. Depend on it
by git revision:

```toml
[dependencies]
knobly = { git = "https://github.com/mcurcio/knobly", rev = "<commit>" }
```

Python 3 is therefore a build dependency of every crate that depends on this one (kno-9c2 tracks shipping a
packaged crate with the generated files in it). From `rust/`:

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test                    # tests/api.rs, tests/layers.rs (layer direction), tests/rasl.rs and this README
cargo build --release --manifest-path conformance/Cargo.toml   # the adapter: its own workspace
python3 conformance/check.py  # every shared case, held to conformance/expected-failures.txt
```
