# knobly for Rust

A Rust crate with no dependencies by default: the syntax layer, the low level (load, the document graph, its edits
and save, the expansion, the watch) and the rendered tree, with the include extension, a file source and a file
writer. The optional cargo
feature `watch` adds one dependency, [notify](https://crates.io/crates/notify) (with its types crate), for the file
system's change notices. It has the layers TypeScript, Python and C++ have, with the same names in snake_case. The user guide is
[https://mcurcio.github.io/knobly/](https://mcurcio.github.io/knobly/).

| Module | What it holds |
|---|---|
| `knobly::syntax` | `parse`, the lossless syntax tree |
| `knobly::written` | the low level: `Processor`, `load` and `watch`, the document graph, its edits and `save`, its variables and its expansion |
| `knobly::rendered` | `render(&graph)`: the tree after variables, snippets and includes; addresses and `diff` |
| `knobly::files` | `file_source()` and `file_writer()`: files on disk; `file_notices()` with the feature `watch` |
| `knobly::extensions` | `include()`: the include extension |
| `knobly::io` | the `DocumentSource`, `DocumentWriter` and `ChangeNotices` ports, `memory_source`, `memory_writer` and `check_lost_updates` |

**Conformance: L3 (extensions) holds: 430 of 430 cases pass**, and `conformance/expected-failures.txt` lists none.
CI runs every case and fails on any failure, or on a listed case that starts to pass.

## The first-hour program

rasl's task (binding guide rule 7), on `fixtures/rasl/split/`: list the files and the include line that pulled each
in, list every variable with where it is used and overridden, then render and read a value; then change `$pixels`,
edit lines and save. This block is the crate's doc test, so it compiles and runs with `cargo test`: it saves through
a `memory_writer` over a copy of what the load read, so the fixture stays as it is. A program saves with
`files::file_writer()` the same way.

```rust
use std::sync::{Arc, RwLock};

use knobly::extensions::include;
use knobly::files::file_source;
use knobly::io::{memory_writer, Files};
use knobly::rendered::render;
use knobly::written::{format_diagnostic, quote, text, Processor, StatementView, VariableView};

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

    // Change $pixels: set and rename exist only on the kinds that have them, through view().
    for variable in graph.variables_named("pixels") {
        if let VariableView::Set(pixels) = variable.view() {
            pixels.set(&text("2400"))?; // Err(knobly::Error::BadText) for a text that is not values
        }
    }

    // Edit lines in the sink: its fps, and a new line after max_count. A handle follows its tokens across edits.
    let sink = graph.document("../fixtures/rasl/split/sink.conf").expect("read by the load");
    for node in sink.block().directives(Some("node")) {
        let block = node.block().expect("a node has a block");
        for fps in block.directives(Some("fps")) {
            if let StatementView::Directive(fps) = fps.view() {
                fps.set(&text("30hz"))?;
            }
        }
        for max_count in block.directives(Some("max_count")) {
            max_count.insert_after(&text("gamma 2.2;"))?;
        }
    }

    // Save: the writer gets every changed file in one batch, and refuses it if a file changed since the load read it.
    let copy: Files = Arc::new(RwLock::new(
        graph.documents().iter().map(|d| (d.resolved_path().to_string(), d.saved_text())).collect(),
    ));
    let saved = graph.save(&*memory_writer(copy.clone()))?; // Err(knobly::Error::Save) on a lost update
    println!("saved {saved:?}");
    let files = copy.read().unwrap();
    assert!(files[sink.resolved_path()].contains("    fps 30hz;\n") && files[sink.resolved_path()].contains("    gamma 2.2;\n"));
    assert!(files[graph.root().resolved_path()].contains("@set $pixels 2400;\n"));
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

## Rust-specific choices (proposed, pending the owner, unless a row quotes his answer)

The spec leaves these open for a binding with UTF-8 strings and error values (binding guide section 3; spec 2.1,
2.8):

| Question | Choice here |
|---|---|
| Errors | An expected outcome is a `Result<_, knobly::Error>`, an enum of the groups (`Diagnostic`, `Read`, `BadText`, `Save`), `#[non_exhaustive]`; `Save` holds a `SaveError`: `LostUpdate(LostUpdateError)` or `Failed { paths, cause }`. `Error` stays `Clone` and `Eq` (two `Failed` are equal when their paths match and the cause is the same `Arc`). A failed save's cause is an `Arc<dyn std::error::Error + Send + Sync>`, so `Error` is not `UnwindSafe` or `RefUnwindSafe`: a program that moves one into `catch_unwind` wraps it in `AssertUnwindSafe` (the cause is kept unbounded, so a writer may fail with any error type). A program bug panics with a typed payload (`std::panic::panic_any`): `MisuseError`, `IndexOutOfRangeError` or `DetachedError`, told apart by downcasting. Every misuse check has a public predicate to call first (`written::is_variable_name`, `written::is_directive_name`, `shared::is_program_code`). |
| Key rules | `addresses()` and `diff(after)` take no rule and cannot fail; `addresses_by(key)` and `diff_by(after, key)` take `Fn(&Directive) -> Result<Option<String>, E>` and return the rule's first failure unchanged (spec 7.3). |
| Positions | Byte offsets into the UTF-8 text (the adapter's `"unit": "byte"`, contract 1); lines and columns count from 0, `Display` shows them from 1. |
| Text that is not UTF-8 | A Rust `String` cannot hold a lone surrogate or a stray byte, so `syntax::parse_bytes(&[u8])` parses any bytes (spec 2.1, kno-pol): a lone surrogate's WTF-8 form is one BAD_CHAR, as in a UTF-16 binding, and every other byte that is not UTF-8 is a BAD_CHAR of its own, each with E1003. Such a token's `text()` shows U+FFFD; `bytes()` is exact. The adapter passes the `surrogate-*` cases through it. |
| Handles | A live handle (document, block, statement, value, variable, and each typed view) is its graph's shared state and a slot that is never reused: cheap to clone, `Send` and `Sync`, equal and hashed by graph and slot. An edit keeps the slot of everything whose tokens it leaves (spec 6.1); a value's `set` keeps its handle, which then reads as the new kind. A snapshot (a copy, an edge, a resolution, the expansion and its items, an expanded value, a render) keeps the worked-out state it came from, so its getters borrow; the handles it hands out are live. |
| One lock per graph | Edits go through the handles (owner, 2026-12-18, general guidance: Q1 "A"). Each graph has one lock, held for each whole public call: every read, edit, `read`, `save` and `expand`, with the sources, writers and extensions it calls. Re-entry on the same thread (a source, writer or extension that calls back into its graph) panics with a `MisuseError` that says so, instead of hanging; a call from another thread while a source, writer or extension runs waits for it, so a port that waits on such a call deadlocks. Every change is built aside and committed as the call's last step, so a refused edit or a panic leaves the old state whole and a poisoned lock stays usable. The walk (binding, diagnostics, expansion) is worked out on the first read after an edit, so a batch of edits walks once. |
| Threads | The graph and every handle are `Send + Sync`; calls on one graph from several threads take turns, and no edit is lost. Another thread's edit can detach a handle you hold, so a program that shares a graph orders its own edits. `render(&graph)` reads only the `expand()` snapshot, names included, so a render beside another thread's edit shows the graph as it was when the snapshot was made and never panics; the handles it hands out (`Directive::written()`) are live. A `read` or `save` holds the lock while the source or writer does its I/O. |
| Detached handles | Every member but `kind` and `is_detached` panics with a `DetachedError` once an edit detached the handle, edits included (owner, 2026-12-18, general guidance: Q3 "A"); `is_detached()` asks first, on every handle an edit can detach: a statement, block, value, variable and each typed view (a `Document` is never detached and has none). `is_detached` is this binding's addition to spec 6.1. |
| Typed views | `Statement::view()` returns a `StatementView` (`Directive(WrittenDirective)`, `Extension(ExtensionLine)`, `Set(SetLine)`, `Snippet(SnippetLine)`, `Use(UseLine)`, `Unreadable(UnreadableLine)`) and `Variable::view()` a `VariableView` (`Set(SetVariable)`, `Parameter(Parameter)`, `Override(OverrideVariable)`): each has its kind's reads and edits, so `rename` and `set` exist only where they can succeed and a wrong kind does not compile (owner, 2026-12-18, general guidance: Q2 "A"). Each view has `kind()` (spec 2.10), which works on a detached view as its handle's does; `as_statement()` and `as_variable()` give the handle back. Today's reads stay on `Statement` and `Variable`, so a name can be read two ways. Values have no views: every value has the same edits, and `set` may change its kind. |
| Owned getters | A borrow cannot outlive the lock, so `Document::text`, `saved_text`, `syntax` and `DocumentGraph::diagnostics` return owned values (`String`, `Syntax`, `Vec`) (owner, 2026-12-18: Q1b "Ok"). `resolved_path` and `version` never change and still return `&str`. |
| Edit cost | Every edit, `read` and `set_override` runs on a clone of the graph's core (each document's statements, values and syntax), so an edit costs time in proportion to the whole graph, beside the re-parse of its document. Fine for configs of a few files; a graph of many large files would want a per-document store. |
| File writer | `files::file_writer()` first resolves each file to the file it replaces (a symbolic link is followed to the end and written through: the file it names is replaced and the link stays), and refuses a batch in which two files are one file on disk with a failure naming both paths, writing nothing (one of the two edits would be lost). It then checks for a lost update against the text on disk of each file it replaces, and writes nothing on one. Otherwise it stages each text in a new file beside its target (`<name>.<random>.tmp`, created exclusively and with the target's permissions from the start), syncs it to disk, and only when every one is staged renames each over its target, then syncs each target's directory (best effort). A failure while staging removes what was staged and replaces nothing; a rename that fails can leave earlier files of the batch replaced (spec 4.2's stated cost). |
| A value given to an extension | Its subtree is copied out of the expansion being built: kind, text, origin and the readers work; `written()`, `definition()` and `chain()` panic with a `MisuseError`. Spec 5 allows this (owner, 2026-12-17, kno-x4m). |
| An extension that panics | Not caught: the panic leaves `load` (spec 5 leaves it to the binding). |
| Factories | Free functions returning `Arc<dyn Port>`: `files::file_source()`, `files::file_writer()`, `io::memory_source(files)`, `io::memory_writer(files)`, `extensions::include()` (binding guide rule 3 says `Type::new`; these mirror the other bindings' factory functions). |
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
cargo test                    # tests/api.rs, edits.rs, views.rs, layers.rs (layer direction), rasl.rs, watch.rs and this README
cargo test --features watch   # also tests/file_notices.rs: file_notices on real files
cargo clippy --all-targets --features watch -- -D warnings
cargo build --release --manifest-path conformance/Cargo.toml   # the adapter: its own workspace
python3 conformance/check.py  # every shared case, held to conformance/expected-failures.txt
```
