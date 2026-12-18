# Watching files

This page is for a program that keeps running and wants each new version of its config as soon as someone saves it:
a server that applies new settings without a restart, an editor that shows what is on disk. A **watch** loads the
files and loads them again each time they change, and hands the program one event per change.

The samples are in TypeScript, Python and C++. Rust has the same watch, spelled as its
[README](https://github.com/mcurcio/knobly/blob/main/rust/README.md#watching-the-files) shows.

## A first watch

`processor.watch(root)` returns a watch. Nothing is read until the program asks for the first event, and the first
event is always the first load, so the program needs no `load` of its own and misses nothing between the two. The
program pulls events in a loop; each later step waits until the files differ from what the last event showed.

The sample watches a file held in memory, so it can change it without a disk: after each event it changes the
files and calls `check()`, which looks at once instead of waiting for the clock. It saves a new port, deletes the
file, puts it back as it was, then closes the watch:

=== "TypeScript"

    ```ts
    --8<-- "ts/examples/watch.ts:main"
    ```

=== "Python"

    ```python
    --8<-- "py/examples/watch.py:main"
    ```

=== "C++"

    ```cpp
    --8<-- "cpp/examples/watch.cpp:main"
    ```

It prints:

```text
--8<-- "examples/expected/watch.txt"
```

An event is one of two kinds:

- **loaded**: the files loaded, with the new `graph`. Problems in the files are the graph's diagnostics, as with
  `load`: a file saved with a syntax error is a loaded event whose graph reports it.
- **unreadable**: the root could not be found as exactly one file, or could not be read. Its `error` is a read error
  whose `paths` name the root.

More kinds may be added later, so a program handles a kind it does not know (the `default`, `case _` and `else`
arms above). An event says "here is the state now", never "this happened": a program that missed a state loses
nothing, because the next event holds the files as they are.

Each language spells the watch's members its own way:

<!-- generated: members: watch (tools/gen-api.py docs) -->
|  | TypeScript | Python | C++ |
|---|---|---|---|
| start a watch | `processor.watch(root, { overrides?, checkSeconds?, signal?, notices? })` | `processor.watch(root, overrides=None, check_seconds=None, notices=None)` | `processor.watch(root, {.overrides, .check_seconds, .notices})` |
| look now | `watch.check()` | `watch.check()` | `watch.check()` |
| end it | `watch.close()` | `watch.close()` | `watch.close()` |
| the callback form | `processor.watchEach(root, onEvent, { overrides?, checkSeconds?, signal?, notices? })` | `processor.watch_each(root, on_event, overrides=None, check_seconds=None, notices=None)` | `processor.watch_each(root, on_event, {.overrides, .check_seconds, .notices})` |
| wait for the callback form to end | `done`, a `Promise` that rejects with the listener's error | `join(timeout=None)`, re-raising the listener's exception | `wait()`, rethrowing the listener's exception |
| a load's fingerprint | `graph.version` | `graph.version` | `graph.version()` |
| the file system's notices | `fileNotices()` from `knobly/node` | `file_notices()` from `knobly.files` | `file_notices()` from `knobly::files` |
<!-- end generated -->

### The version

Every loaded graph has a `version`: the SHA-256, in lowercase hex, of everything the source answered its load (which
files each path named, and each file's text). Two loads that got the same answers have the same version, so the file
put back as it was has the version it had before the delete. It is the same text in every language, so a program can
log it, compare it with another process's, or use it as a cache key. It is fixed when the graph is loaded: editing
the graph leaves it alone. A `load` outside a watch has one too.


## When events go out

| What happens | Events |
|---|---|
| the watch starts | `loaded` (or `unreadable`) |
| a file is saved with new text | `loaded`, with a new version |
| a file is saved with the same text, or touched | none: the answers are the same |
| an include or a glob starts matching a new file, or stops | `loaded`: the answer to "which files?" changed |
| the root file is deleted, then put back as it was | `unreadable`, then `loaded` with the version from before the delete |
| the root stays unreadable for an hour, for whatever reasons | one `unreadable`, not one per look |
| a file is saved with a syntax error | `loaded`: the error is in the graph's diagnostics |
| the program spends a minute on one event while three saves land | one `loaded`, for the files as they are when it asks again |

Nothing queues: the watch looks only while the program is waiting for an event, so a slow program never falls
behind. To learn what changed between two loads, a program renders both and compares them
([What changed between two loads](walking.md#what-changed-between-two-loads)); the watch keeps no change list.

## How the watch notices a change

To **look**, the watch asks the document source again every question the last load asked (which files each path
named, and each file's text) and compares the answers with that load's. Only the source is asked, so every source
can be watched as it is: the file source, a memory source, the fetch source, or one of the program's own
([Sources and extensions](sources.md)).

The watch looks every `checkSeconds` (Python and C++: `check_seconds`; default half a second), and at once when:

- the program calls `check()`: after it saved a file itself, or in a test;
- a **file notice** comes (below);
- the program starts waiting for the next event.

## File notices

A watch on its own finds a change at its next look. With **notices** it looks as soon as the file system says
something changed. Notices are optional, and never the judge of a change: the look is. They cannot see everything
(a network share never shows another machine's writes), so the watch keeps looking every `checkSeconds` whatever
the notices do. A notice for a file the watch does not care about costs one look.

Each language's `file notices` uses one library:

| Language | Library | How to get it | Says a write finished? |
|---|---|---|---|
| TypeScript | Node's own `fs.watch`, one watcher per directory | built in: `fileNotices()` from `knobly/node` | no: Node cannot tell |
| Python | [`watchdog`](https://pypi.org/project/watchdog/) 7.1.1 | `pip install 'knobly[watch]'`, then `file_notices()` from `knobly.files`; without the extra, `file_notices()` raises `ImportError` naming it | yes: a file closed after writing, or moved into a watched name |
| C++ | Linux `inotify` (a system header, no library) | built in: `file_notices()` from `knobly::files`; on other systems it returns notices that never come, and the clock does the work | yes: closed after writing, or moved into a watched name; a plain modify is ignored |
| Rust | the [`notify`](https://crates.io/crates/notify) crate | the cargo feature `watch`: `knobly::files::file_notices()` | yes: closed after writing, or renamed into a watched name (on Linux; macOS's notices cannot tell, so there a rename is `changed`) |

The sample watches a file on disk with notices, and saves it from the same program:

=== "TypeScript"

    ```ts
    --8<-- "ts/examples/watch_files.ts:main"
    ```

=== "Python"

    ```python
    --8<-- "py/examples/watch_files.py:main"
    ```

=== "C++"

    ```cpp
    --8<-- "cpp/examples/watch_files.cpp:main"
    ```

It prints:

```text
--8<-- "examples/expected/watch_files.txt"
```

The notices watch the directory of every file the last load read and of every path an include names (not its
subdirectories), and start again after each load, for what that load read.

A program can bring notices of its own (a message from another process, a webhook) by implementing the change
notices port: `start(targets, notify)` is called after each load with what it read, and `notify` takes `finished` or
`changed` (below). A notices adapter that fails is not reported: the watch keeps looking on its clock.

## Saves caught half done

A save is rarely one step: an editor may empty a file and then write it, and a program may write three files one
after another. A look in the middle sees a state nobody meant. The watch guards against it in two ways:

- A notice that says **a write finished** (`finished`: the file was closed after writing, or renamed into a watched
  name) loads a changed answer at once. So does `check()`.
- Otherwise (the clock, or a notice that only says **something changed**, `changed`), the watch loads only when two
  looks in a row agree: it sees the change, waits for the next reason to look, and loads if nothing moved since. A
  file created, deleted or renamed away is only `changed`: an editor that moves the old file aside and then writes a
  new one would otherwise be caught with the file missing.

On the clock alone, a save caught half done is handed over only if its writer pauses longer than `checkSeconds` in
the middle of it, and then the next event, once the save ends, holds the whole file. With notices the guard is
weaker: two `changed` notices can bring two looks that agree within moments, and a `finished` notice for any one
file loads them all, so a save that writes several files can show its first file before the rest (the next event
brings them). A program that writes its config should still
write each file to a temporary file and rename it into place (knobly's own file writer does): a rename is one step
for every reader.

The C++ notices ignore a plain modify, so a half-written file shows only through the clock; TypeScript's notices are
all `changed`, so there every load that `check()` did not ask for waits for two looks.

## Closing

`close()` ends the watch. It is safe at any time and more than once:

- a step waiting for the next event ends at once, and the loop ends (TypeScript's iteration is done, Python's loop
  stops, C++'s `next()` returns an empty `std::optional`);
- a load in progress finishes first, and its result is not handed over: no event comes after `close()`;
- leaving the loop early closes it too: a `break` in TypeScript and Python, Python's `with watch:`, and in C++
  destroying the watch.

In TypeScript the `signal` option takes an `AbortSignal`: aborting it ends the watch the way Node's
`fs.promises.watch` ends, by rejecting the waiting step (or the next one) with an `AbortError`.

`watch` raises only at once, for a bad option (a `checkSeconds` that is not a number of seconds above 0, a bad
override). Once running, a watch never fails: a source that cannot answer counts as a failed answer, a root that
cannot be read is an `unreadable` event, and problems in the text are the graph's diagnostics.

Each load takes the watch's own `overrides`, checked when the watch is made. An override the program sets on a graph
the watch handed over belongs to that graph alone: the next load does not carry it.

## The callback form

`processor.watchEach(root, onEvent, options)` (Python and C++: `watch_each`) runs the same loop for the program and
calls `onEvent` with each event, one at a time. It returns a watcher with `check()`, `close()` and a way to wait for
the end: TypeScript's `done` promise, Python's `join()`, C++'s `wait()`.

The sample's listener changes the file after the first event without calling `check()`: the watch's clock finds the
change (with `checkSeconds` short, so the sample is quick). The program waits for the second event, then closes
the watcher:

=== "TypeScript"

    ```ts
    --8<-- "ts/examples/watch_each.ts:main"
    ```

=== "Python"

    ```python
    --8<-- "py/examples/watch_each.py:main"
    ```

=== "C++"

    ```cpp
    --8<-- "cpp/examples/watch_each.cpp:main"
    ```

It prints:

```text
--8<-- "examples/expected/watch_each.txt"
```

- A listener that raises ends the watcher, and the wait raises that error: `done` rejects, `join()` and `wait()`
  re-raise it.
- `close()` from inside the listener only asks: the listener's call returns, then the watcher ends. Waiting for the
  end from inside the listener would wait for itself, so Python's `join()` raises `RuntimeError` there and C++'s
  `wait()` a misuse error.
- Python's `join(timeout=None)` takes a timeout in seconds, and raises `TimeoutError` when the watcher has not ended
  within it.
- In TypeScript a listener may be `async`: the watch awaits it before it looks again.

## Threads

TypeScript runs the watch, and the callback form's listener, on the event loop.

In Python and C++:

- `check()` and `close()` are safe from any thread, also while another thread waits for the next event. A program
  that waits in the loop on one thread ends it with `close()` from another.
- The callback form runs on one thread of knobly's (in Python, a daemon thread, so a watcher never closed does not
  keep the program alive). The source and the notices are then called from that thread, so they must be safe to call
  there. A memory source is not, in C++, while another thread edits its map: edit it from the listener, as the
  sample does, or use a source of your own that locks.
- In C++, do not destroy a watch while another thread is inside its `next()`, as with `std::thread`: close it, and
  destroy it once that thread has returned.

## What it costs

- **Latency.** Without notices, a change shows half a second to a second after it lands (`checkSeconds` and the
  two looks); a program that saved a file itself calls `check()`. After a `finished` notice it shows at once.
- **Reads.** Each look reads every file the last load read again: a config of 20 files costs about 40 source calls
  each half second. That is cheap on a disk; against a source that fetches over HTTP, raise `checkSeconds`.
- **Network shares.** On NFS, a new file name may take as long as the mount's directory cache (60 seconds by default,
  see nfs(5)) to show, and notices never see another machine's writes: only the clock finds those.
- **Not offered.** Python has no asyncio form yet. The watch hands over states, not a list of changes: a program that
  wants one compares two renders with `diff`.
