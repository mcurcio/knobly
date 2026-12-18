//! The watch (spec 6.11): a loop, run on the thread that iterates it, that hands over a new load each time the files
//! change. It looks again through the document source (the questions the last load asked, `answers.rs`), loads again
//! only when an answer differs (at once after `check ()` or a finished notice, else once two looks in a row agree, so
//! a save caught half done is not handed over), and sends an event only when the state differs from the last event
//! sent. Nothing queues: each event holds the files as they are when it is asked for. [`Processor::watch_each`] runs
//! the same loop on one thread of knobly's and calls the program's listener.

use std::any::Any;
use std::fmt;
use std::iter::FusedIterator;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::api::{NoticeKind, WatchEventKind};
use crate::error::{misuse, Error, ReadError};
use crate::io::{ChangeNotices, NoticeHandle, NoticeTargets, Notify, WatchedSpec};

use super::answers::{look_again, Answer};
use super::{ConfigText, DocumentGraph, Processor, Recorded};

/// The default time between looks (spec 6.2: `check seconds`, 0.5).
const DEFAULT_CHECK: Duration = Duration::from_millis(500);

/// A watch's options (spec 6.2), built from [`WatchOptions::new`] (the defaults) with one method per option, so an
/// option added later breaks no program.
#[derive(Clone)]
#[must_use]
pub struct WatchOptions {
    overrides: Vec<(String, ConfigText)>,
    check_seconds: Duration,
    notices: Option<Arc<dyn ChangeNotices>>,
}

impl Default for WatchOptions {
    fn default() -> Self {
        WatchOptions {
            overrides: Vec::new(),
            check_seconds: DEFAULT_CHECK,
            notices: None,
        }
    }
}

impl fmt::Debug for WatchOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchOptions")
            .field("overrides", &self.overrides)
            .field("check_seconds", &self.check_seconds)
            .field("notices", &self.notices.is_some())
            .finish()
    }
}

impl WatchOptions {
    /// The defaults: no overrides, a look every 0.5 s, no notices.
    pub fn new() -> Self {
        Self::default()
    }
    /// The overrides every load of the watch takes (name without '$', config text), in order, as
    /// [`Processor::load_with`]'s; checked when the watch is made.
    pub fn overrides(mut self, overrides: Vec<(String, ConfigText)>) -> Self {
        self.overrides = overrides;
        self
    }
    /// How long the watch waits between looks: above zero (a zero is a misuse error at `watch`).
    pub fn check_seconds(mut self, every: Duration) -> Self {
        self.check_seconds = every;
        self
    }
    /// Change notices that make a look come sooner (spec 4.4); without them the watch looks every check.
    pub fn notices(mut self, notices: Arc<dyn ChangeNotices>) -> Self {
        self.notices = Some(notices);
        self
    }
}

/// What a watch hands over (spec 6.11): the state the source shows now, never "this happened". More kinds may be
/// added, so a `match` keeps a `_` arm.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum WatchEvent {
    /// The files loaded. Problems in them are the graph's diagnostics, as with `load`.
    Loaded(DocumentGraph),
    /// The root could not be resolved to exactly one file, or read: the read error, whose paths name the root.
    Unreadable(ReadError),
}

impl WatchEvent {
    /// Which event it is.
    pub fn kind(&self) -> WatchEventKind {
        match self {
            WatchEvent::Loaded(_) => WatchEventKind::Loaded,
            WatchEvent::Unreadable(_) => WatchEventKind::Unreadable,
        }
    }
}

/// Why the watch looks. `check ()` and a finished notice load a changed answer at once (urgent); a changed notice
/// and the clock wait for two looks to agree. Ordered weakest first, so the strongest reason that came while the
/// watch was busy is the one kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Timer,
    Changed,
    Urgent,
}

/// The notices one start began: whether they are still listened to, and their handle (none when the start failed).
struct Started {
    active: Arc<AtomicBool>,
    handle: Option<Box<dyn NoticeHandle>>,
}

impl Started {
    fn stop(self) {
        self.active.store(false, Ordering::SeqCst);
        if let Some(handle) = self.handle {
            handle.close();
        }
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    reason: Option<Reason>,
    notices: Option<Started>,
}

/// What the watch and its handles share. No program code runs while the lock is held, so a notify from an adapter's
/// thread never waits on a close that waits on that thread.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_closed(&self) -> bool {
        self.lock().closed
    }

    fn poke(&self, reason: Reason) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        state.reason = Some(state.reason.map_or(reason, |kept| kept.max(reason)));
        self.wake.notify_all();
    }

    fn close(&self) {
        let notices = {
            let mut state = self.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            self.wake.notify_all();
            state.notices.take()
        };
        if let Some(notices) = notices {
            notices.stop();
        }
    }

    /// The reason that came while the watch was busy (a check, a notice), or the clock's.
    fn take_reason(&self) -> Reason {
        self.lock().reason.take().unwrap_or(Reason::Timer)
    }

    /// Waits for a check, a notice, close, or `every` since now (the last look); returns why.
    fn next_reason(&self, every: Duration) -> Reason {
        let deadline = Instant::now().checked_add(every);
        let mut state = self.lock();
        while state.reason.is_none() && !state.closed {
            state = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    self.wake
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        }
        state.reason.take().unwrap_or(Reason::Timer)
    }
}

/// The last event sent: what a new load is compared with.
enum Sent {
    Loaded(DocumentGraph),
    Unreadable,
}

enum Progress {
    First,
    Running { sent: Sent, last: Vec<Answer> },
    Ended,
}

/// A running watch (spec 6.11): an iterator of [`WatchEvent`]s, the first being the first load. Each `next` looks
/// again through the document source and blocks until the state differs from the last event sent; it returns `None`
/// once the watch is closed. Nothing is read until the first `next`. Dropping it closes it; [`Watch::handle`] gives a
/// [`WatchHandle`] to check or close it from another thread.
pub struct Watch {
    shared: Arc<Shared>,
    processor: Processor,
    root: String,
    overrides: Vec<(String, ConfigText)>,
    every: Duration,
    notices: Option<Arc<dyn ChangeNotices>>,
    progress: Progress,
}

impl fmt::Debug for Watch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watch")
            .field("root", &self.root)
            .field("check_seconds", &self.every)
            .field("closed", &self.shared.is_closed())
            .finish()
    }
}

/// A handle on a [`Watch`] (or a [`Watcher`]'s watch): `check` and `close` from any thread, also while another
/// thread waits in `next`.
#[derive(Clone)]
pub struct WatchHandle {
    shared: Arc<Shared>,
}

impl fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHandle")
            .field("closed", &self.shared.is_closed())
            .finish()
    }
}

impl WatchHandle {
    /// Looks now, without waiting for the clock; a changed answer loads at once (a program that just saved, a test).
    pub fn check(&self) {
        self.shared.poke(Reason::Urgent);
    }
    /// Ends the watch: a `next` waiting for an event returns `None` at once; a load in progress finishes and is not
    /// handed over. Safe at any time, more than once. Never waits for the watch's thread.
    pub fn close(&self) {
        self.shared.close();
    }
}

impl Watch {
    /// A handle to check or close this watch from any thread.
    pub fn handle(&self) -> WatchHandle {
        WatchHandle {
            shared: self.shared.clone(),
        }
    }

    fn load(&self) -> Recorded {
        match self.processor.load_recorded(&self.root, &self.overrides) {
            Ok(recorded) => recorded,
            Err(error) => {
                unreachable!("the watch's overrides were checked when it was made: {error}")
            }
        }
    }

    fn step(&mut self) -> Option<WatchEvent> {
        if self.shared.is_closed() {
            return None;
        }
        let (sent, mut last) = match std::mem::replace(&mut self.progress, Progress::Ended) {
            Progress::Ended => return None,
            Progress::First => {
                let first = self.load();
                if self.shared.is_closed() {
                    return None;
                }
                let event = event_of(&first);
                self.start_notices(first.answers());
                self.progress = Progress::Running {
                    sent: sent_of(&event),
                    last: first.answers().to_vec(),
                };
                return Some(event);
            }
            Progress::Running { sent, last } => (sent, last),
        };
        // Look at once on entering the step, then on each reason to look, until an event goes out.
        let mut reason = self.shared.take_reason();
        let mut previous_look: Option<Vec<Answer>> = None;
        loop {
            if self.shared.is_closed() {
                return None;
            }
            let look = look_again(&*self.processor.source, &last);
            if self.shared.is_closed() {
                return None;
            }
            if look == last {
                previous_look = None;
            } else if reason == Reason::Urgent || previous_look.as_ref() == Some(&look) {
                previous_look = None;
                let result = self.load();
                if self.shared.is_closed() {
                    return None;
                }
                last = result.answers().to_vec();
                self.start_notices(&last);
                if let Some(event) = changed(&sent, &result) {
                    self.progress = Progress::Running {
                        sent: sent_of(&event),
                        last,
                    };
                    return Some(event);
                }
            } else {
                previous_look = Some(look);
            }
            reason = self.shared.next_reason(self.every);
        }
    }

    /// Starts the notices for what the last load asked, then closes the old ones; a failure only leaves the clock.
    fn start_notices(&self, answers: &[Answer]) {
        let Some(notices) = &self.notices else {
            return;
        };
        if self.shared.is_closed() {
            return;
        }
        let active = Arc::new(AtomicBool::new(true));
        let notify: Notify = {
            let shared = Arc::downgrade(&self.shared);
            let active = active.clone();
            Arc::new(move |kind: NoticeKind| {
                if !active.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(shared) = shared.upgrade() {
                    shared.poke(match kind {
                        NoticeKind::Finished => Reason::Urgent,
                        NoticeKind::Changed => Reason::Changed,
                    });
                }
            })
        };
        // Notices only make a look come sooner: a start that fails leaves the clock (spec 4.4).
        let started = Started {
            active,
            handle: notices.start(&targets_of(answers), notify).ok(),
        };
        let swapped = {
            let mut state = self.shared.lock();
            if state.closed {
                Err(started)
            } else {
                Ok(state.notices.replace(started))
            }
        };
        match swapped {
            Ok(Some(old)) => old.stop(),
            Ok(None) => {}
            // Closed while they started: nothing is left to listen to them.
            Err(new) => new.stop(),
        }
    }
}

impl Iterator for Watch {
    type Item = WatchEvent;

    fn next(&mut self) -> Option<WatchEvent> {
        let event = self.step();
        if event.is_none() {
            self.progress = Progress::Ended;
            self.shared.close();
        }
        event
    }
}

impl FusedIterator for Watch {}

impl Drop for Watch {
    fn drop(&mut self) {
        self.shared.close();
    }
}

/// The event a load's result is: loaded, or unreadable when the load failed with a read error.
fn event_of(result: &Recorded) -> WatchEvent {
    match result {
        Recorded::Loaded(graph) => WatchEvent::Loaded(graph.clone()),
        Recorded::Unreadable(error, _) => WatchEvent::Unreadable(error.clone()),
    }
}

fn sent_of(event: &WatchEvent) -> Sent {
    match event {
        WatchEvent::Loaded(graph) => Sent::Loaded(graph.clone()),
        WatchEvent::Unreadable(_) => Sent::Unreadable,
    }
}

/// The event to send after a load, or `None` when the state is the last event's: loaded after loaded only when the
/// answers differ (compared exactly, not by version); unreadable never twice in a row; loaded after unreadable always.
fn changed(sent: &Sent, result: &Recorded) -> Option<WatchEvent> {
    match (sent, result) {
        (Sent::Loaded(before), Recorded::Loaded(now)) if before.0.answers() == now.0.answers() => {
            None
        }
        (Sent::Unreadable, Recorded::Unreadable(..)) => None,
        _ => Some(event_of(result)),
    }
}

/// What a change notices adapter watches: every path the load read and every spec it resolved.
fn targets_of(answers: &[Answer]) -> NoticeTargets {
    let mut reads = Vec::new();
    let mut specs = Vec::new();
    for answer in answers {
        match answer {
            Answer::Read { path, .. } => reads.push(path.clone()),
            Answer::Resolve {
                spec, parent_path, ..
            } => specs.push(WatchedSpec::new(spec.clone(), parent_path.clone())),
        }
    }
    NoticeTargets::new(reads, specs)
}

/// How a [`Watcher`] ended badly: its listener panicked (the panic is caught, and ends the watcher).
#[non_exhaustive]
pub enum WatchError {
    /// The listener panicked: the panic's payload, as `std::thread::Result` carries it.
    Panicked(Box<dyn Any + Send + 'static>),
}

impl WatchError {
    /// The panic's message, when its payload is a `&str` or a `String` (as `panic!` with a message makes it).
    pub fn message(&self) -> Option<&str> {
        match self {
            WatchError::Panicked(payload) => payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str)),
        }
    }
}

impl fmt::Debug for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WatchError::Panicked(_) => f
                .debug_tuple("Panicked")
                .field(&self.message().unwrap_or("<non-text payload>"))
                .finish(),
        }
    }
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.message() {
            Some(message) => write!(f, "the watch listener panicked: {message}"),
            None => f.write_str("the watch listener panicked"),
        }
    }
}

impl std::error::Error for WatchError {}

/// A watch run for the program (spec 6.11, `watch each`): one thread of knobly's pulls the events and calls the
/// listener with each, one at a time. Dropping it closes the watch and waits for that thread, except from inside the
/// listener, where it only asks (the thread never waits for itself).
pub struct Watcher {
    handle: WatchHandle,
    thread: Option<JoinHandle<thread::Result<()>>>,
}

impl fmt::Debug for Watcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watcher")
            .field("handle", &self.handle)
            .finish()
    }
}

impl Watcher {
    /// Looks now, as [`WatchHandle::check`] does.
    pub fn check(&self) {
        self.handle.check();
    }
    /// Ends the watcher, as [`WatchHandle::close`] does. From inside the listener it only asks: the listener's call
    /// returns, then the watcher ends.
    pub fn close(&self) {
        self.handle.close();
    }
    /// A handle to check or close the watcher from anywhere, the listener included.
    pub fn handle(&self) -> WatchHandle {
        self.handle.clone()
    }
    /// Waits for the watcher to end, and says how: `Ok` once closed, or the listener's panic.
    ///
    /// # Panics
    /// When called from inside the listener, which would wait for itself (a misuse error).
    pub fn join(mut self) -> Result<(), WatchError> {
        let thread = self
            .thread
            .take()
            .expect("a watcher's thread is joined once");
        if thread.thread().id() == thread::current().id() {
            misuse("join from inside the watch listener would wait for itself".to_string());
        }
        match thread.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(payload)) | Err(payload) => Err(WatchError::Panicked(payload)),
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl Processor {
    /// A watch on the root file (spec 6.11): an iterator whose first event is the first load, and then one each
    /// time the state the source shows differs from the last event sent. Nothing is read until the first `next`.
    ///
    /// # Errors
    /// At once, before anything is read: a bad text error for an override's text, as [`Processor::load_with`].
    ///
    /// # Panics
    /// For an override name that is not a variable name, or a zero `check_seconds` (misuse errors).
    pub fn watch(&self, root: &str, options: WatchOptions) -> Result<Watch, Error> {
        self.core_with(&options.overrides)?;
        if options.check_seconds.is_zero() {
            misuse("watch: check_seconds must be above zero".to_string());
        }
        Ok(Watch {
            shared: Arc::default(),
            processor: self.clone(),
            root: root.to_string(),
            overrides: options.overrides,
            every: options.check_seconds,
            notices: options.notices,
            progress: Progress::First,
        })
    }

    /// The callback form (spec 6.11, `watch each`): runs [`Processor::watch`]'s loop on one thread of knobly's and
    /// calls `on_event` with each event, one at a time. A listener that panics ends the watcher, and
    /// [`Watcher::join`] returns the panic. The source and the notices are called from that thread.
    ///
    /// # Errors
    /// As [`Processor::watch`].
    ///
    /// # Panics
    /// As [`Processor::watch`]; and when the platform cannot start a thread.
    pub fn watch_each<F>(
        &self,
        root: &str,
        mut on_event: F,
        options: WatchOptions,
    ) -> Result<Watcher, Error>
    where
        F: FnMut(WatchEvent) + Send + 'static,
    {
        let watch = self.watch(root, options)?;
        let handle = watch.handle();
        let thread = thread::Builder::new()
            .name("knobly-watch".to_string())
            .spawn(move || {
                catch_unwind(AssertUnwindSafe(move || {
                    for event in watch {
                        on_event(event);
                    }
                }))
            })
            .expect("knobly: cannot start the watch's thread");
        Ok(Watcher {
            handle,
            thread: Some(thread),
        })
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn send<T: Send>() {}
    fn send_sync<T: Send + Sync>() {}
    send::<Watch>();
    send_sync::<WatchHandle>();
    send_sync::<Watcher>();
    send_sync::<WatchEvent>();
    send_sync::<WatchOptions>();
    send::<WatchError>();
}
