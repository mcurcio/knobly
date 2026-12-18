//! The edits through live handles and the graph's one lock (kno-6ae): handles follow their tokens, a value's set keeps
//! its handle, detached handles panic, calls from several threads take turns, a call back into a graph panics instead
//! of hanging, and save hands its writer what it had when it started.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;

use knobly::extensions::include;
use knobly::files::{file_source, file_writer};
use knobly::io::{
    check_lost_updates, memory_source, memory_writer, DocumentSource, DocumentWriter, FileWrite,
    Files, LoadContext, PortError, WriteError,
};
use knobly::rendered::render;
use knobly::written::{
    text, DocumentGraph, Extension, ExtensionFailure, ExtensionUse, Processor, WrittenValue,
};
use knobly::{DetachedError, Error, LostUpdateError, MisuseError, SaveError, ValueKind};

fn files(entries: &[(&str, &str)]) -> Files {
    Arc::new(RwLock::new(
        entries
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect::<BTreeMap<_, _>>(),
    ))
}

fn load(entries: &[(&str, &str)]) -> (DocumentGraph, Files) {
    let files = files(entries);
    let graph = Processor::new(memory_source(files.clone()), vec![include()])
        .load("main.conf")
        .unwrap();
    (graph, files)
}

fn first_value(graph: &DocumentGraph, statement: usize) -> WrittenValue {
    graph.root().block().statements()[statement].values()[0].clone()
}

/// The payload a call panicked with, as `T`.
fn panic_payload<T: 'static>(call: impl FnOnce()) -> Box<T> {
    let payload = catch_unwind(AssertUnwindSafe(call)).expect_err("the call panics");
    payload
        .downcast::<T>()
        .unwrap_or_else(|_| panic!("a {} payload", std::any::type_name::<T>()))
}

#[test]
fn a_statement_keeps_its_handle_when_statements_are_inserted_around_and_inside_it() {
    let (graph, _) = load(&[("main.conf", "a 1;\nb {\n    c 2;\n}\n")]);
    let block = graph.root().block();
    let b = block.statements()[1].clone();
    let c = b.block().unwrap().statements()[0].clone();
    let made = block.insert_statements(0, &text("z 0;")).unwrap();
    assert_eq!(made.len(), 1);
    b.block().unwrap().add_statements(&text("d 3;")).unwrap();
    let now = block.statements();
    assert_eq!(now[0], made[0]);
    assert_eq!(
        now[2], b,
        "the directive keeps its handle when its block grows"
    );
    assert_eq!(b.block().unwrap().statements()[0], c);
    assert_eq!(c.text(), "c 2;");
    assert_eq!(
        graph.root().text(),
        "z 0;\na 1;\nb {\n    c 2;\n    d 3;\n}\n"
    );
}

#[test]
fn a_values_set_keeps_its_handle_and_takes_the_new_kind() {
    let (graph, _) = load(&[("main.conf", "port 80;\n")]);
    let port = first_value(&graph, 0);
    assert_eq!(port.kind(), ValueKind::Word);
    port.set(&text("[1, 2]")).unwrap();
    assert_eq!(port.kind(), ValueKind::List);
    assert_eq!(port.items().len(), 2);
    assert_eq!(first_value(&graph, 0), port);
    port.set(&text("\"x\"")).unwrap();
    assert_eq!(port.kind(), ValueKind::String);
    assert!(port.items().is_empty());
    assert!(!port.is_detached());
    assert_eq!(graph.root().text(), "port \"x\";\n");
}

#[test]
fn a_detached_handle_panics_in_every_member_but_kind_and_is_detached() {
    let (graph, _) = load(&[("main.conf", "@set $a 1;\nx $a;\n")]);
    let statement = graph.root().block().statements()[1].clone();
    let value = statement.values()[0].clone();
    let variable = graph.variables()[0].clone();
    let made = value.replace_with_text(&text("2")).unwrap();
    assert_eq!(made.len(), 1);
    assert!(value.is_detached());
    assert_eq!(value.kind(), ValueKind::Reference);
    let payload = panic_payload::<DetachedError>(|| {
        value.text();
    });
    assert!(payload.to_string().starts_with("detached error: "));
    panic_payload::<DetachedError>(|| {
        let _ = value.set(&text("3"));
    });
    assert!(!statement.is_detached());
    graph.root().block().statements()[0].remove().unwrap();
    assert!(
        variable.is_detached(),
        "a set variable detaches with its line"
    );
    panic_payload::<DetachedError>(|| {
        variable.name();
    });
    // The graph and the live handles still work.
    assert_eq!(statement.text(), "x 2;");
    assert_eq!(graph.root().text(), "x 2;\n");
}

#[test]
fn a_document_replaced_whole_detaches_every_handle_in_it_and_keeps_its_saved_text() {
    let (graph, _) = load(&[("main.conf", "a { b; }\n")]);
    let a = graph.root().block().statements()[0].clone();
    let inner = a.block().unwrap();
    graph.root().replace_with_text(&text("c;\n"));
    assert!(a.is_detached() && inner.is_detached());
    panic_payload::<DetachedError>(|| {
        inner.len();
    });
    assert_eq!(graph.root().saved_text(), "a { b; }\n");
    assert_eq!(graph.root().block().statements()[0].name(), "c");
}

struct CallsBack {
    inner: Arc<dyn DocumentSource>,
    graph: Arc<OnceLock<DocumentGraph>>,
}

impl DocumentSource for CallsBack {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        self.inner.resolve(spec, context)
    }
    fn read(&self, resolved_path: &str) -> Result<String, PortError> {
        if let Some(graph) = self.graph.get() {
            graph.overrides();
        }
        self.inner.read(resolved_path)
    }
}

#[test]
fn a_source_that_calls_back_into_its_graph_panics_with_a_misuse_error_and_the_graph_stays_usable() {
    let cell = Arc::new(OnceLock::new());
    let source = Arc::new(CallsBack {
        inner: memory_source(files(&[("main.conf", "a;\n"), ("part.conf", "p 1;\n")])),
        graph: cell.clone(),
    });
    let graph = Processor::new(source, vec![include()])
        .load("main.conf")
        .unwrap();
    cell.set(graph.clone()).unwrap();
    graph
        .root()
        .block()
        .add_statements(&text("@include \"part.conf\";"))
        .unwrap();
    let payload = panic_payload::<MisuseError>(|| {
        graph.read();
    });
    assert!(payload.message().contains("calls back into its graph"));
    // Nothing was read, and the lock it left poisoned is used as it is.
    assert_eq!(graph.documents().len(), 1);
    assert_eq!(graph.unread().len(), 1);
}

#[test]
fn two_threads_editing_one_graph_lose_no_edit() {
    let (graph, _) = load(&[("main.conf", "a;\n")]);
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let block = graph.root().block();
            thread::spawn(move || {
                for i in 0..25 {
                    block
                        .add_statements(&text(&format!("t{t}_{i} 1;")))
                        .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let names: Vec<String> = graph
        .root()
        .block()
        .statements()
        .iter()
        .map(|s| s.name())
        .collect();
    assert_eq!(names.len(), 101);
    for t in 0..4 {
        for i in 0..25 {
            assert!(names.contains(&format!("t{t}_{i}")));
        }
    }
}

/// A writer that, while it writes, starts another thread's edit of the graph it saves.
struct EditsWhileWriting {
    value: WrittenValue,
    edit: Mutex<Option<thread::JoinHandle<()>>>,
    written: Mutex<Vec<FileWrite>>,
}

impl DocumentWriter for EditsWhileWriting {
    fn write(&self, files: &[FileWrite]) -> Result<(), WriteError> {
        let value = self.value.clone();
        // The edit waits for the graph's lock, which save holds until it returns.
        *self.edit.lock().unwrap() = Some(thread::spawn(move || value.set(&text("3")).unwrap()));
        self.written.lock().unwrap().extend_from_slice(files);
        Ok(())
    }
}

#[test]
fn an_edit_made_while_the_writer_runs_stays_unsaved() {
    let (graph, _) = load(&[("main.conf", "port 1;\n")]);
    let value = first_value(&graph, 0);
    value.set(&text("2")).unwrap();
    let writer = EditsWhileWriting {
        value: value.clone(),
        edit: Mutex::new(None),
        written: Mutex::new(Vec::new()),
    };
    assert_eq!(graph.save(&writer).unwrap(), vec!["main.conf".to_string()]);
    writer.edit.lock().unwrap().take().unwrap().join().unwrap();
    assert_eq!(writer.written.lock().unwrap()[0].text, "port 2;\n");
    assert_eq!(graph.root().saved_text(), "port 2;\n");
    assert_eq!(graph.root().text(), "port 3;\n");
}

#[test]
fn a_lost_update_through_the_memory_writer_writes_nothing_and_keeps_the_saved_text() {
    let (graph, files) = load(&[("main.conf", "port 80;\n")]);
    first_value(&graph, 0).set(&text("81")).unwrap();
    files
        .write()
        .unwrap()
        .insert("main.conf".to_string(), "port 90;\n".to_string());
    let writer = memory_writer(files.clone());
    let error = graph.save(writer.as_ref()).unwrap_err();
    assert_eq!(
        error,
        Error::Save(SaveError::LostUpdate(LostUpdateError::new(vec![
            "main.conf".to_string()
        ])))
    );
    assert_eq!(error.group(), "lost update error");
    assert_eq!(
        error.to_string(),
        "lost update: changed since read: main.conf"
    );
    assert_eq!(files.read().unwrap()["main.conf"], "port 90;\n");
    assert_eq!(graph.root().saved_text(), "port 80;\n");
    // Once the medium holds the saved text again, the save goes through, and a second save writes nothing.
    files
        .write()
        .unwrap()
        .insert("main.conf".to_string(), "port 80;\n".to_string());
    assert_eq!(graph.save(writer.as_ref()).unwrap(), vec!["main.conf"]);
    assert_eq!(files.read().unwrap()["main.conf"], "port 81;\n");
    assert!(graph.save(writer.as_ref()).unwrap().is_empty());
}

#[test]
fn check_lost_updates_names_only_the_conflicting_files_and_refuses_a_current_list_of_another_length(
) {
    let file = |path: &str, saved: &str| FileWrite {
        resolved_path: path.to_string(),
        text: "new".to_string(),
        saved_text: saved.to_string(),
    };
    let batch = [file("a", "x"), file("b", ""), file("c", "z")];
    let lost = check_lost_updates(&batch, &[Some("x".into()), None, Some("changed".into())]);
    assert_eq!(lost.unwrap_err().paths(), ["c"]);
    panic_payload::<MisuseError>(|| {
        let _ = check_lost_updates(&batch, &[]);
    });
}

/// An extension that panics while `fail` is set.
struct Panics {
    fail: Arc<AtomicBool>,
}

impl Extension for Panics {
    fn directive(&self) -> String {
        "boom".into()
    }
    fn specs(&self, _: &ExtensionUse) -> Result<Vec<String>, ExtensionFailure> {
        if self.fail.load(Ordering::SeqCst) {
            panic!("the extension failed");
        }
        Ok(Vec::new())
    }
}

#[test]
fn the_lock_an_extension_panic_poisoned_is_still_usable_and_the_graph_whole() {
    let fail = Arc::new(AtomicBool::new(false));
    let graph = Processor::new(
        memory_source(files(&[("main.conf", "@boom;\nport 1;\n")])),
        vec![Arc::new(Panics { fail: fail.clone() })],
    )
    .load("main.conf")
    .unwrap();
    let value = first_value(&graph, 1);
    value.set(&text("2")).unwrap();
    fail.store(true, Ordering::SeqCst);
    let payload = panic_payload::<&str>(|| {
        graph.diagnostics();
    });
    assert_eq!(*payload, "the extension failed");
    fail.store(false, Ordering::SeqCst);
    value.set(&text("3")).unwrap();
    assert_eq!(graph.root().text(), "@boom;\nport 3;\n");
    assert_eq!(graph.expand().block().items().len(), 1);
}

#[test]
fn errors_stay_clone_and_eq_and_a_failed_save_is_equal_by_its_paths_and_cause() {
    fn clone_eq<T: Clone + Eq>() {}
    clone_eq::<Error>();
    let cause: Arc<dyn std::error::Error + Send + Sync> = Arc::new(PortError("disk full".into()));
    let failed = |cause: &Arc<dyn std::error::Error + Send + Sync>| {
        Error::Save(SaveError::Failed {
            paths: vec!["a".into()],
            cause: cause.clone(),
        })
    };
    assert_eq!(failed(&cause), failed(&cause).clone());
    let other: Arc<dyn std::error::Error + Send + Sync> = Arc::new(PortError("disk full".into()));
    assert_ne!(failed(&cause), failed(&other));
    assert_eq!(failed(&cause).group(), "save error");
}

/// A writer that always fails.
struct Fails(Arc<dyn std::error::Error + Send + Sync>);

impl DocumentWriter for Fails {
    fn write(&self, _: &[FileWrite]) -> Result<(), WriteError> {
        Err(WriteError::Failed(self.0.clone()))
    }
}

#[test]
fn a_writer_that_fails_is_a_save_error_with_the_paths_handed_over_and_its_cause() {
    let (graph, _) = load(&[("main.conf", "port 1;\n")]);
    first_value(&graph, 0).set(&text("2")).unwrap();
    let cause: Arc<dyn std::error::Error + Send + Sync> = Arc::new(PortError("disk full".into()));
    let error = graph.save(&Fails(cause.clone())).unwrap_err();
    assert_eq!(
        error,
        Error::Save(SaveError::Failed {
            paths: vec!["main.conf".into()],
            cause
        })
    );
    assert_eq!(error.to_string(), "the writer rejected: disk full");
    assert_eq!(graph.root().saved_text(), "port 1;\n");
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("knobly-edits-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The names in a directory, sorted.
fn names(dir: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

#[test]
fn the_file_writer_saves_through_a_staged_file_and_refuses_a_lost_update() {
    let dir = temp_dir("file-writer");
    let main = dir.join("main.conf");
    let path = main.to_str().unwrap().to_string();
    std::fs::write(&main, "port 80;\n").unwrap();
    let graph = Processor::new(file_source(), vec![]).load(&path).unwrap();
    first_value(&graph, 0).set(&text("81")).unwrap();

    // Someone else changed the file: nothing is written, and no staged file is left.
    std::fs::write(&main, "port 90;\n").unwrap();
    let error = graph.save(file_writer().as_ref()).unwrap_err();
    assert_eq!(
        error,
        Error::Save(SaveError::LostUpdate(LostUpdateError::new(vec![
            path.clone()
        ])))
    );
    assert_eq!(std::fs::read_to_string(&main).unwrap(), "port 90;\n");
    assert_eq!(names(&dir), ["main.conf"]);

    // Back to the saved text: the save replaces the file, and leaves only it.
    std::fs::write(&main, "port 80;\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    assert_eq!(
        graph.save(file_writer().as_ref()).unwrap(),
        vec![path.clone()]
    );
    assert_eq!(std::fs::read_to_string(&main).unwrap(), "port 81;\n");
    assert_eq!(names(&dir), ["main.conf"]);
    assert_eq!(graph.root().saved_text(), "port 81;\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&main).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "the save keeps the file's permissions");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_file_writer_writes_a_new_file_and_through_a_symbolic_link() {
    let dir = temp_dir("file-writer-new");
    let new = dir.join("new.conf");
    let new_path = new.to_str().unwrap().to_string();
    let batch = [FileWrite {
        resolved_path: new_path.clone(),
        text: "a;\n".to_string(),
        saved_text: String::new(),
    }];
    file_writer().write(&batch).unwrap();
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "a;\n");
    #[cfg(unix)]
    {
        let link = dir.join("link.conf");
        std::os::unix::fs::symlink(&new, &link).unwrap();
        let batch = [FileWrite {
            resolved_path: link.to_str().unwrap().to_string(),
            text: "b;\n".to_string(),
            saved_text: "a;\n".to_string(),
        }];
        file_writer().write(&batch).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "b;\n");
        assert_eq!(names(&dir), ["link.conf", "new.conf"]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_render_beside_another_threads_edits_never_panics() {
    // Each edit replaces statement 1 whole, detaching its handle; a render that read a name through a live handle of
    // the expansion's snapshot panicked with a detached error when the edit came between the two. The editor makes a
    // fixed number of edits (the lock is not fair, so a render may wait out many of them) and the renders run until
    // it is done.
    let (graph, _) = load(&[("main.conf", "a 1;\nb 2;\nc 3;\n")]);
    let done = Arc::new(AtomicBool::new(false));
    let editor = {
        let (graph, done) = (graph.clone(), done.clone());
        thread::spawn(move || {
            for _ in 0..1_000 {
                let b = graph.root().block().statements()[1].clone();
                let _ = b.replace_with_text(&text("b 2;"));
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let (mut renders, mut panics) = (0, 0);
    while renders == 0 || !done.load(Ordering::Relaxed) {
        renders += 1;
        match catch_unwind(AssertUnwindSafe(|| render(&graph))) {
            Ok(rendered) => {
                let names: Vec<String> = rendered
                    .block()
                    .directives(None)
                    .iter()
                    .map(|d| d.name().to_string())
                    .collect();
                assert_eq!(names, ["a", "b", "c"]);
            }
            Err(_) => panics += 1,
        }
    }
    editor.join().unwrap();
    assert_eq!(panics, 0, "renders that panicked of {renders}");
}

/// A writer that reads the graph it saves, on the thread that runs it.
struct WriterCallsBack(OnceLock<DocumentGraph>);

impl DocumentWriter for WriterCallsBack {
    fn write(&self, _files: &[FileWrite]) -> Result<(), WriteError> {
        if let Some(graph) = self.0.get() {
            graph.root().text();
        }
        Ok(())
    }
}

#[test]
fn a_writer_that_calls_back_into_its_graph_panics_with_a_misuse_error_and_the_graph_stays_usable() {
    let (graph, _) = load(&[("main.conf", "a 1;\n")]);
    graph.root().block().statements()[0]
        .replace_with_text(&text("a 2;"))
        .unwrap();
    let writer = WriterCallsBack(OnceLock::new());
    writer.0.set(graph.clone()).unwrap();
    let payload = panic_payload::<MisuseError>(|| {
        let _ = graph.save(&writer);
    });
    assert!(payload.message().contains("calls back into its graph"));
    // Nothing was saved, and the graph is usable: the next save hands the edit over again.
    assert_eq!(graph.root().saved_text(), "a 1;\n");
    assert_eq!(graph.root().text(), "a 2;\n");
    let files = files(&[("main.conf", "a 1;\n")]);
    assert_eq!(
        graph.save(memory_writer(files.clone()).as_ref()).unwrap(),
        ["main.conf"]
    );
    assert_eq!(files.read().unwrap()["main.conf"], "a 2;\n");
}

#[cfg(unix)]
#[test]
fn the_file_writer_refuses_two_files_that_are_one_file_and_writes_nothing() {
    let dir = temp_dir("file-writer-alias");
    std::fs::write(dir.join("real.conf"), "x 1;\n").unwrap();
    std::os::unix::fs::symlink("real.conf", dir.join("link.conf")).unwrap();
    std::fs::write(
        dir.join("main.conf"),
        "@include \"real.conf\";\n@include \"link.conf\";\n",
    )
    .unwrap();
    let main = dir.join("main.conf").to_str().unwrap().to_string();
    let graph = Processor::new(file_source(), vec![include()])
        .load(&main)
        .unwrap();
    let documents = graph.documents();
    let (real, link) = (&documents[1], &documents[2]);
    real.replace_with_text(&text("x 2; # from real\n"));
    link.replace_with_text(&text("x 1;\ny 9; # from link\n"));

    let error = graph.save(file_writer().as_ref()).unwrap_err();
    let Error::Save(SaveError::Failed { paths, cause }) = &error else {
        panic!("a failed save, got {error:?}")
    };
    assert_eq!(paths, &[real.resolved_path(), link.resolved_path()]);
    let message = cause.to_string();
    assert!(
        message.contains(real.resolved_path()) && message.contains(link.resolved_path()),
        "the message names both paths: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("real.conf")).unwrap(),
        "x 1;\n"
    );
    assert_eq!(names(&dir), ["link.conf", "main.conf", "real.conf"]);
    assert_eq!(real.saved_text(), "x 1;\n");
    assert_eq!(link.saved_text(), "x 1;\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn the_file_writer_checks_a_lost_update_against_the_file_a_link_names() {
    let dir = temp_dir("file-writer-link-lost");
    let real = dir.join("real.conf");
    std::fs::write(&real, "x 1;\n").unwrap();
    let link = dir.join("link.conf");
    std::os::unix::fs::symlink("real.conf", &link).unwrap();
    let link_path = link.to_str().unwrap().to_string();
    let graph = Processor::new(file_source(), vec![])
        .load(&link_path)
        .unwrap();
    graph.root().replace_with_text(&text("x 2;\n"));
    std::fs::write(&real, "x 3;\n").unwrap();
    assert_eq!(
        graph.save(file_writer().as_ref()).unwrap_err(),
        Error::Save(SaveError::LostUpdate(LostUpdateError::new(vec![link_path])))
    );
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "x 3;\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn the_file_writers_staged_file_never_has_other_permissions_than_its_target() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("file-writer-mode");
    let target = dir.join("main.conf");
    std::fs::write(&target, "").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    // Looks at every staged file it can find until the saves end: any mode but 0600 is a window in which another user
    // could open it.
    let looker = {
        let (dir, stop) = (dir.clone(), stop.clone());
        thread::spawn(move || {
            let mut seen = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    if !entry.file_name().to_string_lossy().ends_with(".tmp") {
                        continue;
                    }
                    if let Ok(m) = entry.metadata() {
                        let mode = m.permissions().mode() & 0o777;
                        if mode != 0o600 {
                            seen.push(format!("{mode:o}"));
                        }
                    }
                }
            }
            seen
        })
    };
    let big = "a 1;\n".repeat(400_000);
    let mut saved = String::new();
    for i in 0..20 {
        let text = format!("{big}b {i};\n");
        let batch = [FileWrite {
            resolved_path: target.to_str().unwrap().to_string(),
            text: text.clone(),
            saved_text: saved,
        }];
        file_writer().write(&batch).unwrap();
        saved = text;
    }
    stop.store(true, Ordering::Relaxed);
    let seen = looker.join().unwrap();
    assert!(seen.is_empty(), "staged files seen with modes {seen:?}");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let _ = std::fs::remove_dir_all(&dir);
}
