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

**Not built yet:** the low level's edits and `save` (spec 6.4 to 6.8, the `written` conformance corpus's edit
cases), and a `file_writer`. A graph is read-only after `load`.

## The first-hour program

rasl's task (binding guide rule 7), on `fixtures/rasl/split/`: list the files and the include line that pulled each
in, list every variable with where it is used and overridden, then render and read a value. This block is the crate's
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
| Errors | An expected outcome is a `Result<_, knobly::Error>` (`Diagnostic`, `Read`, `BadText`). A program bug (misuse, index out of range, a detached handle, a wrong argument type) panics, and the panic message starts with the error group's spec name (`misuse error: ...`). |
| Positions | Byte offsets into the UTF-8 text (the adapter's `"unit": "byte"`, as C++); lines and columns count from 0, `Display` shows them from 1. |
| Lone surrogates | A Rust `String` cannot hold one, so the three `syntax/surrogate-*` cases cannot run (kno-pol). |
| Handles | Every handle is an `Arc` of the loaded graph (or render) and an index: cheap to clone, `Send` and `Sync`, equal when they name the same object of the same graph. |
| A value given to an extension | Its subtree is copied out of the expansion being built: kind, text, origin and the readers work; `written()`, `definition()` and `chain()` panic as misuse. |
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

From `rust/`:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                 # the unit tests, rasl's fixtures (tests/rasl.rs) and this README
cargo build --release --workspace
python3 ../conformance/driver/run.py -- target/release/knobly-adapter   # the shared cases
```
