//! The watch (spec 6.11): graph.version against the shared cases, every row of the events table, the two-looks rule,
//! notices, check, close, the watch's own errors and the callback form. Driven by `check()` and a fake notices adapter
//! over a memory source, waiting on the source's own calls. A "no event" can only be seen over time: those few
//! assertions wait a short quiet period (they can pass wrongly, never fail wrongly), and each is followed by a later
//! observation that tells the outcomes apart where one exists.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use knobly::extensions::include;
use knobly::io::{
    memory_source, ChangeNotices, DocumentSource, Files, LoadContext, NoticeHandle, NoticeTargets,
    Notify, PortError, WatchedSpec,
};
use knobly::written::{
    quote, text, DocumentGraph, Processor, Watch, WatchError, WatchEvent, WatchHandle,
    WatchOptions, Watcher,
};
use knobly::{Error, MisuseError, NoticeKind, WatchEventKind};

#[path = "support/json.rs"]
mod json;

/// How long a test waits for something that must happen before it calls it a failure (never reached when green).
const DEADLINE: Duration = Duration::from_secs(10);
/// How long a test watches for an event that must not come.
const QUIET: Duration = Duration::from_millis(100);
/// A clock the tests never reach: every look is a check or a notice.
const NEVER: Duration = Duration::from_secs(3600);

fn files(entries: &[(&str, &str)]) -> Files {
    Arc::new(RwLock::new(
        entries
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect::<BTreeMap<_, _>>(),
    ))
}

fn set(files: &Files, path: &str, text: &str) {
    files
        .write()
        .unwrap()
        .insert(path.to_string(), text.to_string());
}

fn remove(files: &Files, path: &str) {
    files.write().unwrap().remove(path);
}

/// Waits on `cv` until `done` holds, or fails the test at the deadline.
fn wait_until<T>(lock: &Mutex<T>, cv: &Condvar, what: &str, done: impl Fn(&T) -> bool) {
    let deadline = Instant::now() + DEADLINE;
    let mut state = lock.lock().unwrap();
    while !done(&state) {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {what}");
        state = cv.wait_timeout(state, deadline - now).unwrap().0;
    }
}

#[derive(Default)]
struct Calls {
    entered: usize,
    done: usize,
    /// Calls past this many entered block until released.
    hold_after: Option<usize>,
}

/// A source over a memory source that counts its calls (each counted done once it has its answer), can hold calls,
/// and can answer reads from a script first.
struct Probe {
    inner: Arc<dyn DocumentSource>,
    calls: Mutex<Calls>,
    cv: Condvar,
    script: Mutex<VecDeque<String>>,
}

impl Probe {
    fn new(files: &Files) -> Arc<Probe> {
        Arc::new(Probe {
            inner: memory_source(files.clone()),
            calls: Mutex::default(),
            cv: Condvar::new(),
            script: Mutex::default(),
        })
    }
    fn enter(&self) {
        let mut calls = self.calls.lock().unwrap();
        calls.entered += 1;
        let me = calls.entered;
        self.cv.notify_all();
        while calls.hold_after.is_some_and(|n| me > n) {
            calls = self.cv.wait(calls).unwrap();
        }
    }
    fn leave(&self) {
        self.calls.lock().unwrap().done += 1;
        self.cv.notify_all();
    }
    fn done(&self) -> usize {
        self.calls.lock().unwrap().done
    }
    fn wait_done(&self, n: usize) {
        wait_until(&self.calls, &self.cv, &format!("{n} source calls"), |c| {
            c.done >= n
        });
    }
    fn wait_entered(&self, n: usize) {
        wait_until(&self.calls, &self.cv, &format!("call {n}"), |c| {
            c.entered >= n
        });
    }
    fn hold_after(&self, n: usize) {
        self.calls.lock().unwrap().hold_after = Some(n);
    }
    fn release(&self) {
        self.calls.lock().unwrap().hold_after = None;
        self.cv.notify_all();
    }
}

impl DocumentSource for Probe {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        self.enter();
        let answer = self.inner.resolve(spec, context);
        self.leave();
        answer
    }
    fn read(&self, path: &str) -> Result<String, PortError> {
        self.enter();
        let scripted = self.script.lock().unwrap().pop_front();
        let answer = scripted.map_or_else(|| self.inner.read(path), Ok);
        self.leave();
        answer
    }
}

/// One start of the fake notices.
#[derive(Clone)]
struct Start {
    targets: NoticeTargets,
    notify: Notify,
    closed: Arc<AtomicBool>,
    previous_closed_at_start: Option<bool>,
}

/// A change notices adapter the test drives: each start is recorded.
#[derive(Default)]
struct FakeNotices {
    starts: Mutex<Vec<Start>>,
    cv: Condvar,
    failing: bool,
}

struct FakeHandle(Arc<AtomicBool>);

impl NoticeHandle for FakeHandle {
    fn close(self: Box<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl ChangeNotices for FakeNotices {
    fn start(
        &self,
        targets: &NoticeTargets,
        notify: Notify,
    ) -> Result<Box<dyn NoticeHandle>, PortError> {
        if self.failing {
            return Err(PortError::from("no notices here"));
        }
        let closed = Arc::new(AtomicBool::new(false));
        let mut starts = self.starts.lock().unwrap();
        let previous_closed_at_start = starts.last().map(|s| s.closed.load(Ordering::SeqCst));
        starts.push(Start {
            targets: targets.clone(),
            notify,
            closed: closed.clone(),
            previous_closed_at_start,
        });
        self.cv.notify_all();
        Ok(Box::new(FakeHandle(closed)))
    }
}

impl FakeNotices {
    fn starts(&self) -> Vec<Start> {
        self.starts.lock().unwrap().clone()
    }
    fn wait_starts(&self, n: usize) {
        wait_until(&self.starts, &self.cv, &format!("{n} notice starts"), |s| {
            s.len() >= n
        });
    }
    /// Notifies through the newest start.
    fn notify(&self, kind: NoticeKind) {
        let notify = self
            .starts()
            .last()
            .expect("notices started")
            .notify
            .clone();
        notify(kind);
    }
}

struct Setup {
    files: Files,
    probe: Arc<Probe>,
    notices: Arc<FakeNotices>,
}

impl Setup {
    fn new(entries: &[(&str, &str)]) -> Setup {
        let files = files(entries);
        let probe = Probe::new(&files);
        Setup {
            files,
            probe,
            notices: Arc::default(),
        }
    }
    fn processor(&self) -> Processor {
        Processor::new(self.probe.clone(), vec![include()])
    }
    fn options(&self) -> WatchOptions {
        WatchOptions::new()
            .check_seconds(NEVER)
            .notices(self.notices.clone())
    }
    fn watch_root(&self, root: &str) -> Watch {
        self.processor().watch(root, self.options()).unwrap()
    }
    fn watch(&self) -> Watch {
        self.watch_root("main.conf")
    }
    fn set(&self, path: &str, text: &str) {
        set(&self.files, path, text);
    }
}

/// A thread that pulls every event of a watch into a channel.
struct Pump {
    rx: Receiver<WatchEvent>,
    handle: WatchHandle,
    thread: Option<JoinHandle<()>>,
}

fn pump(watch: Watch) -> Pump {
    let (tx, rx) = channel();
    let handle = watch.handle();
    let thread = thread::spawn(move || {
        for event in watch {
            if tx.send(event).is_err() {
                break;
            }
        }
    });
    Pump {
        rx,
        handle,
        thread: Some(thread),
    }
}

impl Pump {
    fn recv(&self) -> WatchEvent {
        self.rx.recv_timeout(DEADLINE).expect("an event")
    }
    fn quiet(&self) {
        assert!(
            self.rx.recv_timeout(QUIET).is_err(),
            "an event that must not come"
        );
    }
    /// Closes the watch, waits for its thread, and returns the events it sent that were not taken.
    fn end(mut self) -> Vec<WatchEvent> {
        self.handle.close();
        self.thread.take().unwrap().join().unwrap();
        self.rx.try_iter().collect()
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn loaded(event: WatchEvent) -> DocumentGraph {
    match event {
        WatchEvent::Loaded(graph) => graph,
        other => panic!("expected loaded, got {other:?}"),
    }
}

fn root_text(event: WatchEvent) -> String {
    loaded(event).root().saved_text().to_string()
}

fn paths(graph: &DocumentGraph) -> Vec<String> {
    graph
        .documents()
        .iter()
        .map(|d| d.resolved_path().to_string())
        .collect()
}

fn misuse_of(f: impl FnOnce()) -> String {
    let payload = catch_unwind(AssertUnwindSafe(f)).expect_err("a misuse panic");
    payload
        .downcast_ref::<MisuseError>()
        .expect("a MisuseError payload")
        .message()
        .to_string()
}

// --- graph.version: the shared cases (conformance/watch/version.json) ----------------------------------------------

#[test]
fn version_matches_the_shared_load_cases() {
    let fixture = json::read_fixture("conformance/watch/version.json");
    for case in fixture.get("loads").as_array() {
        let entries: Vec<(String, String)> = case
            .get("files")
            .as_object()
            .iter()
            .map(|(p, t)| (p.clone(), t.as_str().to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = entries
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let extensions = case
            .get("extensions")
            .as_array()
            .iter()
            .map(|name| {
                assert_eq!(name.as_str(), "include", "an extension the test knows");
                include()
            })
            .collect();
        let graph = Processor::new(memory_source(files(&refs)), extensions)
            .load(case.get("root").as_str())
            .unwrap();
        assert_eq!(
            graph.version(),
            case.get("version").as_str(),
            "{}",
            case.get("name").as_str()
        );
    }
}

#[test]
fn version_is_the_same_for_the_same_answers_whatever_the_overrides() {
    let f = files(&[("main.conf", "x $p;\n")]);
    let processor = Processor::new(memory_source(f.clone()), vec![]);
    let first = processor.load("main.conf").unwrap();
    assert_eq!(first.version().len(), 64);
    assert_eq!(
        processor.load("main.conf").unwrap().version(),
        first.version()
    );
    let overridden = processor
        .load_with("main.conf", &[("p".to_string(), quote("1"))])
        .unwrap();
    assert_eq!(overridden.version(), first.version());
    set(&f, "main.conf", "x 2;\n");
    assert_ne!(
        processor.load("main.conf").unwrap().version(),
        first.version()
    );
}

// --- the events table (spec 6.11) ----------------------------------------------------------------------------------

#[test]
fn starts_with_the_first_load_and_reads_nothing_before() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let mut watch = s.watch();
    assert_eq!(s.probe.done(), 0);
    let event = watch.next().unwrap();
    assert_eq!(event.kind(), WatchEventKind::Loaded);
    assert_eq!(root_text(event), "x 1;\n");
    assert_eq!(s.probe.done(), 2); // resolve and read the root
}

#[test]
fn starts_unreadable_on_a_root_it_cannot_read() {
    let s = Setup::new(&[]);
    match s.watch().next().unwrap() {
        WatchEvent::Unreadable(error) => assert_eq!(error.paths(), ["main.conf"]),
        other => panic!("expected unreadable, got {other:?}"),
    }
}

#[test]
fn a_file_saved_with_new_text_is_loaded_with_a_new_version() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    let v1 = loaded(p.recv()).version().to_string();
    s.set("main.conf", "x 2;\n");
    p.handle.check();
    let graph = loaded(p.recv());
    assert_eq!(graph.root().saved_text(), "x 2;\n");
    assert_ne!(graph.version(), v1);
}

#[test]
fn a_file_saved_with_the_same_text_sends_nothing() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4); // the look on entering the next step
    s.set("main.conf", "x 1;\n");
    p.handle.check();
    s.probe.wait_done(6); // that check's look
    p.quiet();
    s.set("main.conf", "x 2;\n");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x 2;\n");
    assert_eq!(s.notices.starts().len(), 2); // no load for the same text: the first, then x 2
}

#[test]
fn an_include_glob_that_starts_or_stops_matching_loads_each_time() {
    let s = Setup::new(&[("main.conf", "@include \"parts/*.conf\";\n")]);
    let p = pump(s.watch());
    let v1 = loaded(p.recv()).version().to_string();
    s.set("parts/a.conf", "a;\n");
    p.handle.check();
    let v2 = loaded(p.recv());
    assert_eq!(paths(&v2), ["main.conf", "parts/a.conf"]);
    remove(&s.files, "parts/a.conf");
    p.handle.check();
    let v3 = loaded(p.recv());
    assert_eq!(paths(&v3), ["main.conf"]);
    assert_eq!(v3.version(), v1);
}

#[test]
fn the_root_deleted_then_put_back_is_unreadable_then_loaded_as_before() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    let v1 = loaded(p.recv()).version().to_string();
    remove(&s.files, "main.conf");
    p.handle.check();
    assert_eq!(p.recv().kind(), WatchEventKind::Unreadable);
    s.set("main.conf", "x 1;\n");
    p.handle.check();
    assert_eq!(loaded(p.recv()).version(), v1);
}

#[test]
fn a_root_unreadable_for_a_long_time_is_one_unreadable() {
    let s = Setup::new(&[]);
    let p = pump(s.watch());
    assert_eq!(p.recv().kind(), WatchEventKind::Unreadable);
    s.probe.wait_done(2); // the failed load's one resolve, then the look on entering the step
    for i in 0..5 {
        p.handle.check();
        s.probe.wait_done(3 + i);
    }
    p.quiet();
    assert_eq!(s.notices.starts().len(), 1); // the same answers: no load
    s.set("main.conf", "x;\n");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x;\n");
}

#[test]
fn a_root_unreadable_for_a_new_reason_is_still_one_unreadable() {
    let s = Setup::new(&[("a.conf", "a;\n"), ("b.conf", "b;\n")]);
    let p = pump(s.watch_root("*.conf"));
    assert_eq!(p.recv().kind(), WatchEventKind::Unreadable); // the root names two files
    s.set("c.conf", "c;\n"); // three now: the answers differ, the load is still unreadable
    p.handle.check();
    s.notices.wait_starts(2); // it loaded again
    p.quiet();
    remove(&s.files, "b.conf");
    remove(&s.files, "c.conf");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "a;\n");
}

#[test]
fn a_change_undone_between_the_look_and_the_load_sends_nothing() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4);
    s.probe
        .script
        .lock()
        .unwrap()
        .push_back("x 2;\n".to_string()); // the look reads it; the load does not
    p.handle.check();
    s.notices.wait_starts(2); // it loaded: the same answers as the last event
    s.set("main.conf", "x 3;\n");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x 3;\n"); // never x 2
}

#[test]
fn a_file_saved_with_a_syntax_error_is_loaded_with_the_error() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.set("main.conf", "x 1\n");
    p.handle.check();
    assert!(!loaded(p.recv()).diagnostics().is_empty());
}

#[test]
fn a_program_busy_while_three_saves_land_gets_one_event_for_the_files_as_they_are() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let mut watch = s.watch();
    watch.next().unwrap();
    for n in 2..=4 {
        s.set("main.conf", &format!("x {n};\n"));
        s.notices.notify(NoticeKind::Finished);
    }
    assert_eq!(root_text(watch.next().unwrap()), "x 4;\n");
    let p = pump(watch);
    p.quiet();
    assert_eq!(s.notices.starts().len(), 2);
}

// --- when the watch loads -------------------------------------------------------------------------------------------

#[test]
fn a_changed_notice_loads_only_when_two_looks_agree_so_a_half_done_save_is_not_handed_over() {
    let s = Setup::new(&[("main.conf", "x 1;\ny 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4); // the look on entering the step, before the save
    s.set("main.conf", ""); // emptied before it is written
    s.notices.notify(NoticeKind::Changed);
    s.probe.wait_done(6); // one look saw it: it waits for a second to agree
    s.set("main.conf", "x 2;\ny 2;\n");
    s.notices.notify(NoticeKind::Changed);
    s.probe.wait_done(8); // the second look differs from the first: still no load
    s.notices.notify(NoticeKind::Changed);
    assert_eq!(root_text(p.recv()), "x 2;\ny 2;\n"); // never the emptied file
    assert_eq!(s.notices.starts().len(), 2);
}

#[test]
fn a_finished_notice_loads_at_once() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4);
    s.set("main.conf", "x 2;\n");
    s.notices.notify(NoticeKind::Finished); // one notice, one look: a changed notice would wait for a second
    assert_eq!(root_text(p.recv()), "x 2;\n");
}

#[test]
fn check_loads_at_once() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4);
    s.set("main.conf", "x 2;\n");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x 2;\n");
}

#[test]
fn the_clock_looks_every_check_and_two_looks_that_agree_load() {
    let f = files(&[("main.conf", "x 1;\n")]);
    let watch = Processor::new(memory_source(f.clone()), vec![])
        .watch(
            "main.conf",
            WatchOptions::new().check_seconds(Duration::from_millis(10)),
        )
        .unwrap();
    let p = pump(watch);
    p.recv();
    set(&f, "main.conf", "x 2;\n");
    assert_eq!(root_text(p.recv()), "x 2;\n"); // no check, no notices
}

// --- notices --------------------------------------------------------------------------------------------------------

#[test]
fn notices_start_with_what_the_last_load_asked_the_new_before_the_old_is_closed() {
    let s = Setup::new(&[
        (
            "main.conf",
            "@include \"a.conf\";\n@include \"parts/*.conf\";\n",
        ),
        ("a.conf", "a;\n"),
    ]);
    let p = pump(s.watch());
    p.recv();
    let starts = s.notices.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].targets.reads(), ["main.conf", "a.conf"]);
    assert_eq!(
        starts[0].targets.specs(),
        [
            WatchedSpec::new("main.conf", ""),
            WatchedSpec::new("a.conf", "main.conf"),
            WatchedSpec::new("parts/*.conf", "main.conf"),
        ]
    );
    s.set("a.conf", "a 2;\n");
    p.handle.check();
    p.recv();
    let starts = s.notices.starts();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1].previous_closed_at_start, Some(false));
    assert!(starts[0].closed.load(Ordering::SeqCst));
    assert!(!starts[1].closed.load(Ordering::SeqCst));
    p.handle.close();
    assert!(starts[1].closed.load(Ordering::SeqCst));
}

#[test]
fn a_notify_from_closed_notices_is_ignored() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4);
    s.set("main.conf", "x 2;\n");
    p.handle.check();
    p.recv();
    s.probe.wait_done(10); // load, look, check's look, load, the look on entering the step
    s.set("main.conf", "x 3;\n");
    (s.notices.starts()[0].notify)(NoticeKind::Finished);
    p.quiet();
    assert_eq!(s.probe.done(), 10); // not even a look
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x 3;\n");
}

#[test]
fn notices_that_fail_to_start_leave_the_watch_looking() {
    let f = files(&[("main.conf", "x 1;\n")]);
    let failing = Arc::new(FakeNotices {
        failing: true,
        ..FakeNotices::default()
    });
    let watch = Processor::new(memory_source(f.clone()), vec![])
        .watch(
            "main.conf",
            WatchOptions::new().check_seconds(NEVER).notices(failing),
        )
        .unwrap();
    let p = pump(watch);
    p.recv();
    set(&f, "main.conf", "x 2;\n");
    p.handle.check();
    assert_eq!(root_text(p.recv()), "x 2;\n");
}

// --- closing --------------------------------------------------------------------------------------------------------

#[test]
fn close_from_another_thread_ends_a_waiting_next_at_once() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4); // waiting now
    p.handle.close();
    p.handle.close();
    assert!(p.end().is_empty());
    assert!(s.notices.starts()[0].closed.load(Ordering::SeqCst));
}

#[test]
fn a_closed_watch_ends_and_stays_ended() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let mut watch = s.watch();
    watch.handle().close();
    assert!(watch.next().is_none());
    assert!(watch.next().is_none());
    assert_eq!(s.probe.done(), 0);
}

#[test]
fn a_load_in_progress_at_close_finishes_and_sends_nothing() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let p = pump(s.watch());
    p.recv();
    s.probe.wait_done(4);
    s.set("main.conf", "x 2;\n");
    s.probe.hold_after(6); // the check's look passes; the load's first call waits
    p.handle.check();
    s.probe.wait_entered(7);
    p.handle.close();
    s.probe.release();
    assert!(p.end().is_empty());
    s.probe.wait_done(8); // the load finished
}

#[test]
fn dropping_the_watch_closes_it_and_its_notices() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let mut watch = s.watch();
    let handle = watch.handle();
    watch.next().unwrap();
    drop(watch);
    assert!(s.notices.starts()[0].closed.load(Ordering::SeqCst));
    handle.check(); // a handle outlives its watch harmlessly
    handle.close();
}

// --- the watch's own errors and overrides ---------------------------------------------------------------------------

#[test]
fn a_zero_check_seconds_is_a_misuse_error() {
    let processor = Processor::new(memory_source(files(&[])), vec![]);
    let message = misuse_of(|| {
        let _ = processor.watch(
            "main.conf",
            WatchOptions::new().check_seconds(Duration::ZERO),
        );
    });
    assert!(message.contains("check_seconds"), "{message}");
    misuse_of(|| {
        let _ = processor.watch_each(
            "main.conf",
            |_| {},
            WatchOptions::new().check_seconds(Duration::ZERO),
        );
    });
}

#[test]
fn watch_raises_at_once_what_load_raises_for_the_overrides() {
    let probe = Probe::new(&files(&[("main.conf", "x $p;\n")]));
    let processor = Processor::new(probe.clone(), vec![]);
    misuse_of(|| {
        let _ = processor.watch(
            "main.conf",
            WatchOptions::new().overrides(vec![("a-b".to_string(), text("1"))]),
        );
    });
    let bad = WatchOptions::new().overrides(vec![("p".to_string(), text("1;"))]);
    assert!(matches!(
        processor.watch("main.conf", bad.clone()),
        Err(Error::BadText(_))
    ));
    assert!(matches!(
        processor.watch_each("main.conf", |_| {}, bad),
        Err(Error::BadText(_))
    ));
    assert_eq!(probe.done(), 0); // before anything is read
}

#[test]
fn every_load_takes_the_watchs_own_overrides() {
    let f = files(&[("main.conf", "x $p;\n")]);
    let watch = Processor::new(memory_source(f.clone()), vec![])
        .watch(
            "main.conf",
            WatchOptions::new()
                .check_seconds(NEVER)
                .overrides(vec![("p".to_string(), text("1"))]),
        )
        .unwrap();
    let p = pump(watch);
    let one = [("p".to_string(), "1".to_string())];
    assert_eq!(loaded(p.recv()).overrides(), one);
    set(&f, "main.conf", "x $p;\ny;\n");
    p.handle.check();
    assert_eq!(loaded(p.recv()).overrides(), one);
}

// --- watch each: the callback form ----------------------------------------------------------------------------------

#[test]
fn watch_each_calls_the_listener_with_each_event_on_one_thread() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let (tx, rx) = channel();
    let watcher = s
        .processor()
        .watch_each(
            "main.conf",
            move |event| {
                tx.send((
                    root_text(event),
                    thread::current().name().map(str::to_string),
                ))
                .unwrap();
            },
            s.options(),
        )
        .unwrap();
    let (first, name) = rx.recv_timeout(DEADLINE).unwrap();
    assert_eq!(first, "x 1;\n");
    assert_eq!(name.as_deref(), Some("knobly-watch"));
    s.probe.wait_done(4);
    s.set("main.conf", "x 2;\n");
    watcher.check();
    assert_eq!(rx.recv_timeout(DEADLINE).unwrap().0, "x 2;\n");
    watcher.close();
    watcher.join().unwrap();
}

#[test]
fn a_listener_that_panics_ends_the_watcher_and_join_returns_the_panic() {
    let s = Setup::new(&[("main.conf", "x;\n")]);
    let watcher = s
        .processor()
        .watch_each("main.conf", |_| panic!("boom"), s.options())
        .unwrap();
    let error: WatchError = watcher.join().expect_err("the panic");
    assert_eq!(error.message(), Some("boom"));
    assert!(error.to_string().contains("boom"));
    assert!(matches!(error, WatchError::Panicked(_)));
    assert!(s.notices.starts()[0].closed.load(Ordering::SeqCst));
}

#[test]
fn close_from_inside_the_listener_ends_the_watcher_after_it_returns() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let calls = Arc::new(Mutex::new(0));
    let (tx, rx) = channel::<WatchHandle>();
    let counted = calls.clone();
    let watcher = s
        .processor()
        .watch_each(
            "main.conf",
            move |_| {
                *counted.lock().unwrap() += 1;
                rx.recv().unwrap().close();
            },
            s.options(),
        )
        .unwrap();
    tx.send(watcher.handle()).unwrap();
    watcher.join().unwrap();
    assert_eq!(*calls.lock().unwrap(), 1);
}

#[test]
fn dropping_the_watcher_from_inside_the_listener_never_waits_for_itself() {
    let s = Setup::new(&[("main.conf", "x 1;\n")]);
    let (give, take) = channel::<Watcher>();
    let (dropped, was_dropped) = channel();
    let watcher = s
        .processor()
        .watch_each(
            "main.conf",
            move |_| {
                drop(take.recv().unwrap());
                dropped.send(()).unwrap();
            },
            s.options(),
        )
        .unwrap();
    give.send(watcher).unwrap();
    was_dropped
        .recv_timeout(DEADLINE)
        .expect("the drop returned");
    s.notices.wait_starts(1);
    let start = s.notices.starts()[0].clone();
    assert!(start.closed.load(Ordering::SeqCst));
}

// --- the types ------------------------------------------------------------------------------------------------------

#[test]
fn the_watch_types_cross_threads() {
    fn send<T: Send>() {}
    fn send_sync_clone<T: Send + Sync + Clone>() {}
    fn send_sync<T: Send + Sync>() {}
    send::<Watch>();
    send_sync_clone::<WatchHandle>();
    send_sync::<Watcher>();
    send_sync_clone::<WatchEvent>();
    send_sync_clone::<WatchOptions>();
    send::<WatchError>();
    send_sync::<Arc<dyn ChangeNotices>>();
    send::<Box<dyn NoticeHandle>>();
    send_sync_clone::<Notify>();
}
