//! A graph's shared state behind its one lock (a monitor): every public call on a graph or one of its live handles
//! takes the lock once and holds it to the end, sources, writers and extensions included, so calls from several
//! threads take turns and no edit is lost. Every change builds its result aside and commits it as the call's last
//! step, so a refused edit or a panic leaves the old state whole, and a poisoned lock is used as it is. The lock notes
//! the thread holding it, so re-entry on the same thread (a source, writer or extension calling back into its graph)
//! panics with a misuse error instead of hanging. A call from another thread while a source, writer or extension
//! runs waits for it, so a port that waits on such a call deadlocks. Package-internal.

use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, ThreadId};

use crate::error::misuse;
use crate::shared::{Code, LocatedDiagnostic, Place};

use super::answers::Answer;
use super::bind::Binding;
use super::core::Core;
use super::{derive, fill, ExpansionData};

/// What the walk works out from a core: the binding (copies, edges, variables, resolutions), every diagnostic, and
/// the expansion. Immutable once made; snapshots (copies, edges, resolutions, the expansion, expanded values) keep the
/// one they came from.
pub(crate) struct Worked {
    pub binding: Binding,
    pub diagnostics: Vec<LocatedDiagnostic>,
    pub expansion: ExpansionData,
}

impl Worked {
    /// The worked-out state of a core whose walk gave `binding`.
    pub(crate) fn of(core: &Core, binding: Binding) -> Worked {
        let mut diagnostics = Vec::new();
        for doc in &core.documents {
            for d in doc.parsed.syntax.diagnostics() {
                diagnostics.push(LocatedDiagnostic::new(
                    Code::Knobly(d.code()),
                    d.message(),
                    Place::new(&*doc.path, d.span()),
                    Vec::new(),
                ));
            }
        }
        diagnostics.extend(binding.diagnostics.iter().cloned());
        let expansion = fill(core, &binding);
        Worked {
            binding,
            diagnostics,
            expansion,
        }
    }
}

/// The state the lock guards: the core, and the walk's cache of the core as it is now (none after a change).
pub(crate) struct State {
    pub core: Core,
    worked: Option<Arc<Worked>>,
}

impl State {
    pub(crate) fn new(core: Core, worked: Option<Arc<Worked>>) -> Self {
        State { core, worked }
    }

    /// The walk of the core as it is now: worked out on the first read after a change, then kept.
    pub(crate) fn worked(&mut self) -> Arc<Worked> {
        if let Some(worked) = &self.worked {
            return worked.clone();
        }
        let binding = derive(&self.core);
        let worked = Arc::new(Worked::of(&self.core, binding));
        self.worked = Some(worked.clone());
        worked
    }

    /// Commits a changed core (an edit, a read, an override) built aside: the last step of the call that made it.
    pub(crate) fn commit(&mut self, core: Core, worked: Option<Arc<Worked>>) {
        self.core = core;
        self.worked = worked;
    }
}

/// One graph's shared state: the lock and its holder, and what never changes after the load (the version and the
/// answers it was hashed from), read without the lock.
pub(crate) struct Shared {
    state: Mutex<State>,
    holder: Mutex<Option<ThreadId>>,
    version: String,
    answers: Vec<Answer>,
}

/// What a handle holds of its graph. A trait object, so a handle's type does not name the lock: clippy's
/// `mutable_key_type` looks through `Arc<T>` for interior mutability and would refuse every `HashMap<Statement, _>`
/// (and `HashMap<Directive, _>`) in a program, although a handle's `Hash` and `Eq` read only its graph's address and
/// its slot (errata F10).
pub(crate) trait Locked: Send + Sync {
    fn shared(&self) -> &Shared;
}

impl Locked for Shared {
    fn shared(&self) -> &Shared {
        self
    }
}

/// A share of one graph's state: cheap to clone, `Send` and `Sync`.
#[derive(Clone)]
pub(crate) struct GraphRef(Arc<dyn Locked>);

impl GraphRef {
    pub(crate) fn new(state: State, version: String, answers: Vec<Answer>) -> Self {
        GraphRef(Arc::new(Shared {
            state: Mutex::new(state),
            holder: Mutex::new(None),
            version,
            answers,
        }))
    }

    fn shared(&self) -> &Shared {
        self.0.shared()
    }

    /// Takes the graph's lock for one public call.
    ///
    /// # Panics
    /// When this thread already holds it (a misuse error): a public method of the graph called from inside another,
    /// or a source, writer or extension calling back into the graph it serves. Another thread's call waits instead,
    /// so a port that waits on another thread's call into its graph deadlocks.
    pub(crate) fn lock(&self) -> Guard<'_> {
        let shared = self.shared();
        let me = thread::current().id();
        if *shared.holder.lock().unwrap_or_else(|e| e.into_inner()) == Some(me) {
            misuse(
                "a call on a document graph or its handles from inside another call on the same graph (a source, \
                 writer or extension that calls back into its graph); it would wait for itself"
                    .to_string(),
            );
        }
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        *shared.holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(me);
        Guard {
            state,
            holder: &shared.holder,
        }
    }

    /// The version, hashed at load (spec 6.11).
    pub(crate) fn version(&self) -> &str {
        &self.shared().version
    }

    /// The answers the load got, in order.
    pub(crate) fn answers(&self) -> &[Answer] {
        &self.shared().answers
    }

    /// Whether two shares are of one graph.
    pub(crate) fn same(&self, other: &GraphRef) -> bool {
        self.address() == other.address()
    }

    /// The graph's address, for hashing.
    pub(crate) fn address(&self) -> usize {
        Arc::as_ptr(&self.0) as *const () as usize
    }
}

/// The lock held for one call: the state, and the note of which thread holds it, cleared before the lock is released.
pub(crate) struct Guard<'a> {
    state: MutexGuard<'a, State>,
    holder: &'a Mutex<Option<ThreadId>>,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        *self.holder.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Deref for Guard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        &self.state
    }
}

impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.state
    }
}
