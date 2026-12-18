# knobly for Rust

A Rust crate with no dependencies by default: the syntax layer, the low level's read side (load, the document graph,
the expansion, the watch) and the rendered tree, with the include extension and a file source. The optional cargo
feature `watch` adds one dependency, [notify](https://crates.io/crates/notify) (with its types crate), for the file
system's change notices. It has the layers TypeScript, Python and C++ have, with the same names in snake_case. The user guide is
[https://mcurcio.github.io/knobly/](https://mcurcio.github.io/knobly/).

| Module | What it holds |
|---|---|
| `knobly::syntax` | `parse`, the lossless syntax tree |
| `knobly::written` | the low level: `Processor`, `load` and `watch`, the document graph, its variables and its expansion |
| `knobly::rendered` | `render(&graph)`: the tree after variables, snippets and includes; addresses and `diff` |
| `knobly::files` | `file_source()`: files on disk; `file_notices()` with the feature `watch` |
| `knobly::extensions` | `include()`: the include extension |
| `knobly::io` | the `DocumentSource` and `ChangeNotices` ports, and `memory_source` |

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
    for d in &graph.diagnostics() {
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

## Watching the files

`processor.watch(root, WatchOptions)` returns a `Watch`, an `Iterator<Item = WatchEvent>` that is `Send` (spec 6.11).
Its first event is the first load; each later `next` looks again through the document source and blocks until the
state differs from the last event sent. `WatchEvent` is `#[non_exhaustive]`: `Loaded(DocumentGraph)` or
`Unreadable(ReadError)`, and a `match` keeps a `_` arm. `watch.handle()` gives a `WatchHandle` (`Send + Sync +
Clone`) whose `check()` looks now and whose `close()` ends the watch, from any thread; dropping the `Watch` closes it.
Every graph has a `version()`: the SHA-256 of what the source answered its load.

```rust,no_run
use std::time::Duration;
use knobly::files::file_source;
use knobly::written::{Processor, WatchEvent, WatchOptions};

let processor = Processor::new(file_source(), vec![]);
let options = WatchOptions::new().check_seconds(Duration::from_secs(1));
for event in processor.watch("app.conf", options)? {
    match event {
        WatchEvent::Loaded(graph) => println!("loaded {}", graph.version()),
        WatchEvent::Unreadable(error) => eprintln!("{error}"),
        _ => {}
    }
}
# Ok::<(), knobly::Error>(())
```

`processor.watch_each(root, on_event, WatchOptions)` runs the same loop on one thread of knobly's (`knobly-watch`)
and calls `on_event` with each event. It returns a `Watcher` with `check()`, `close()` and `join() -> Result<(),
WatchError>`: a listener that panics ends the watcher, and `join` returns the caught panic as
`WatchError::Panicked`. `close()` or dropping the `Watcher` from inside the listener only asks; anywhere else, dropping
it closes the watch and waits for its thread. In this form the source and the notices are called from that thread.

Without notices the watch looks every `check_seconds` (0.5 s by default) and loads a change once two looks in a row
agree. `WatchOptions::notices` takes a `ChangeNotices` (`knobly::io`), which makes a look come at once;
`knobly::files::file_notices()`, behind the cargo feature `watch`, gives the file system's own (a write closed or a
rename into a watched name says the write finished; a create, a remove or a rename away only that something changed):

```toml
[dependencies]
knobly = { git = "https://github.com/mcurcio/knobly", rev = "<commit>", features = ["watch"] }
```

The feature pins notify 8.2.0 and its types crate notify-types 2.0.0 exactly (`=`), the newest whose `rust-version` is
at or below this crate's (1.83): their later releases need Rust 1.85 to 1.91. So a program that takes the crate from
git builds on 1.83 whatever its own resolution picks. The cost: a program cannot use a newer notify beside it.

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
| Watch options | A builder, `WatchOptions::new()` and one method per option, so an option added later breaks no program; `check_seconds` is a `Duration`, and a zero one is a misuse error. |
| Change notices | `ChangeNotices::start` returns `Result<Box<dyn NoticeHandle>, PortError>` (an `Err` is not reported: the watch keeps its clock); `NoticeHandle::close` takes `Box<Self>`, so it runs once; `Notify` is `Arc<dyn Fn(NoticeKind) + Send + Sync>`. A panicking source or notices adapter is not caught, as an extension's is not; in `watch_each` it ends the watcher like a listener's panic. |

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
cargo test                    # tests/api.rs, tests/layers.rs (layer direction), tests/rasl.rs, tests/watch.rs and this README
cargo test --features watch   # also tests/file_notices.rs: file_notices on real files
cargo clippy --all-targets --features watch -- -D warnings
cargo build --release --manifest-path conformance/Cargo.toml   # the adapter: its own workspace
python3 conformance/check.py  # every shared case, held to conformance/expected-failures.txt
```
