//! Ports (spec 4): where files come from, where saves go, and what tells a watch they changed. The core does no I/O:
//! a program supplies a [`DocumentSource`], a [`DocumentWriter`] to save (and, for a watch, optional
//! [`ChangeNotices`]); knobly ships [`memory_source`] and [`memory_writer`] and, in [`crate::files`], a source and a
//! writer over the file system and (with the cargo feature `watch`) its notices.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use crate::error::{misuse, LostUpdateError};

/// What a source is told when it resolves a spec: the resolved path of the file that names it (empty for the root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadContext {
    parent_path: String,
}

impl LoadContext {
    /// A context from the parent's resolved path.
    pub fn new(parent_path: impl Into<String>) -> Self {
        LoadContext {
            parent_path: parent_path.into(),
        }
    }
    /// The resolved path of the file whose line names the spec; empty for the root file.
    pub fn parent_path(&self) -> &str {
        &self.parent_path
    }
}

/// A failure of a source or an extension that is not one of knobly's errors: its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortError(pub String);

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortError {}

impl From<String> for PortError {
    fn from(s: String) -> Self {
        PortError(s)
    }
}

impl From<&str> for PortError {
    fn from(s: &str) -> Self {
        PortError(s.to_string())
    }
}

/// Where files come from (spec 4.1): `resolve` turns a spec (the root path, or an include's path or glob) into
/// resolved paths, `read` reads one.
pub trait DocumentSource: Send + Sync {
    /// The resolved paths a spec names, seen from the file that names it: none when nothing matches. A glob's paths
    /// in any order (knobly sorts them).
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError>;
    /// One resolved path's text.
    fn read(&self, resolved_path: &str) -> Result<String, PortError>;
}

/// One file of a save's batch (spec 4.2): where to write it, what to write, and its saved text (the document's
/// last-read or last-saved text), to compare with the medium and find a lost update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWrite {
    /// The resolved path of the file.
    pub resolved_path: String,
    /// What to write.
    pub text: String,
    /// The document's last-read or last-saved text.
    pub saved_text: String,
}

/// Why a writer failed: a lost update (from [`check_lost_updates`]), which `save` passes on unchanged, or any other
/// failure, which `save` reports as [`SaveError::Failed`](crate::SaveError::Failed) with it as the cause.
#[derive(Clone, Debug)]
pub enum WriteError {
    /// A file of the batch changed in the medium since it was read or last saved.
    LostUpdate(LostUpdateError),
    /// Any other failure.
    Failed(Arc<dyn std::error::Error + Send + Sync>),
}

impl From<LostUpdateError> for WriteError {
    fn from(e: LostUpdateError) -> Self {
        WriteError::LostUpdate(e)
    }
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::LostUpdate(e) => e.fmt(f),
            WriteError::Failed(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for WriteError {}

/// Where saves go (spec 4.2): `write` takes one batch and commits it together, refusing it whole, before it writes
/// anything, when [`check_lost_updates`] finds a lost update. `save` calls it with the graph's lock held, so a writer
/// that calls back into the graph it saves on the same thread panics (a misuse error); a call from another thread
/// waits for the save, so a writer that waits on another thread's call into its graph deadlocks.
pub trait DocumentWriter: Send + Sync {
    /// Writes one batch: all of it, or (on an error while staging) none of it.
    fn write(&self, files: &[FileWrite]) -> Result<(), WriteError>;
}

/// The one lost-update check every writer calls before it writes (spec 4.2): `current` holds each file's text in the
/// medium now, in the order of `files` (`None` when there is no file, read as empty text). Returns a lost update
/// error whose paths are exactly the files whose current text differs from their saved text, in batch order.
///
/// # Panics
/// When `current` is not as long as `files` (a misuse error), before any comparison.
pub fn check_lost_updates(
    files: &[FileWrite],
    current: &[Option<String>],
) -> Result<(), LostUpdateError> {
    if current.len() != files.len() {
        misuse(format!(
            "check_lost_updates: {} files but {} current texts",
            files.len(),
            current.len()
        ));
    }
    let lost: Vec<String> = files
        .iter()
        .zip(current)
        .filter(|(file, now)| now.as_deref().unwrap_or("") != file.saved_text)
        .map(|(file, _)| file.resolved_path.clone())
        .collect();
    if lost.is_empty() {
        Ok(())
    } else {
        Err(LostUpdateError::new(lost))
    }
}

/// One path spec a load resolved, with the parent path it was resolved against (spec 4.4): what change notices watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedSpec {
    spec: String,
    parent_path: String,
}

impl WatchedSpec {
    /// A spec and the parent path it was resolved against.
    pub fn new(spec: impl Into<String>, parent_path: impl Into<String>) -> Self {
        WatchedSpec {
            spec: spec.into(),
            parent_path: parent_path.into(),
        }
    }
    /// The path spec as the extension gave it, or the root path as the program gave it.
    pub fn spec(&self) -> &str {
        &self.spec
    }
    /// The resolved path of the file holding the extension line; empty for the root path.
    pub fn parent_path(&self) -> &str {
        &self.parent_path
    }
}

/// What the last load asked the document source (spec 4.4): what a [`ChangeNotices`] adapter watches. It may watch
/// more: a notice for a file of no interest costs the watch one look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticeTargets {
    reads: Vec<String>,
    specs: Vec<WatchedSpec>,
}

impl NoticeTargets {
    /// Targets from the paths read and the specs resolved.
    pub fn new(reads: Vec<String>, specs: Vec<WatchedSpec>) -> Self {
        NoticeTargets { reads, specs }
    }
    /// Every resolved path the last load read, failed reads included, in read order.
    pub fn reads(&self) -> &[String] {
        &self.reads
    }
    /// Every path spec the last load resolved, failed ones included, in resolve order.
    pub fn specs(&self) -> &[WatchedSpec] {
        &self.specs
    }
}

/// What a change notices adapter calls when something it watches changed, with what it can tell of the change
/// (spec 4.4): [`NoticeKind::Finished`](crate::NoticeKind::Finished) when a write finished,
/// [`NoticeKind::Changed`](crate::NoticeKind::Changed) when its writer may still be writing. Callable from any
/// thread, any number of times, also after its handle is closed (then it does nothing).
pub type Notify = Arc<dyn Fn(crate::NoticeKind) + Send + Sync>;

/// What [`ChangeNotices::start`] returns: the handle on the notices it began.
pub trait NoticeHandle: Send {
    /// Stops the notices this start began. Taking `self` by value, it is called at most once; a notify that comes
    /// after does nothing.
    fn close(self: Box<Self>);
}

/// Change notices (spec 4.4), an optional port of a watch: they tell it that something it watches may have changed,
/// so it looks at once instead of at its next check. Never the judge of a change: the look through the document
/// source is. In the callback form of a watch (`watch_each`) they are started and closed on knobly's thread.
pub trait ChangeNotices: Send + Sync {
    /// Begins watching what `targets` names, calling `notify` on a change. The watch calls it after each load, starts
    /// the new notices before it closes the old, and keeps looking every check whatever they do: an `Err` is not
    /// reported, it only leaves the watch on its clock.
    fn start(
        &self,
        targets: &NoticeTargets,
        notify: Notify,
    ) -> Result<Box<dyn NoticeHandle>, PortError>;
}

/// The files of a memory source or writer: path to text, shared and read live.
pub type Files = Arc<RwLock<BTreeMap<String, String>>>;

/// A source over files in memory, by path (spec 4.3): a spec resolves against its parent's directory, `..` and `.`
/// collapsed; a glob (`*`, `?`) matches the files of one directory. Reads the map live.
pub fn memory_source(files: Files) -> Arc<dyn DocumentSource> {
    Arc::new(MemorySource { files })
}

struct MemorySource {
    files: Files,
}

impl DocumentSource for MemorySource {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        let path = join(context.parent_path(), spec);
        let files = self.files.read().unwrap_or_else(|e| e.into_inner());
        if !has_glob(&path) {
            return Ok(if files.contains_key(&path) {
                vec![path]
            } else {
                Vec::new()
            });
        }
        let directory = directory_of(&path);
        let pattern = &path[directory.len()..];
        Ok(files
            .keys()
            .filter(|key| {
                directory_of(key) == directory && glob_match(pattern, &key[directory.len()..])
            })
            .cloned()
            .collect())
    }

    fn read(&self, resolved_path: &str) -> Result<String, PortError> {
        self.files
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(resolved_path)
            .cloned()
            .ok_or_else(|| PortError(format!("no such file: {resolved_path}")))
    }
}

/// A writer into the map it is given (spec 4.3), the one a [`memory_source`] reads, so a save is seen by the next
/// load. Each batch is all or nothing: [`check_lost_updates`] with each file's text in the map first.
pub fn memory_writer(files: Files) -> Arc<dyn DocumentWriter> {
    Arc::new(MemoryWriter { files })
}

struct MemoryWriter {
    files: Files,
}

impl DocumentWriter for MemoryWriter {
    fn write(&self, batch: &[FileWrite]) -> Result<(), WriteError> {
        let mut files = self.files.write().unwrap_or_else(|e| e.into_inner());
        let current: Vec<Option<String>> = batch
            .iter()
            .map(|file| files.get(&file.resolved_path).cloned())
            .collect();
        check_lost_updates(batch, &current)?;
        for file in batch {
            files.insert(file.resolved_path.clone(), file.text.clone());
        }
        Ok(())
    }
}

/// The directory part of a path, with its trailing '/'; empty when it has none.
pub(crate) fn directory_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "",
    }
}

/// A path with `.` and empty segments dropped and `..` collapsed where it can be.
pub(crate) fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment == ".." && out.last().is_some_and(|s| *s != "..") {
            out.pop();
        } else if !segment.is_empty() && segment != "." {
            out.push(segment);
        }
    }
    let lead = if path.starts_with('/') { "/" } else { "" };
    format!("{lead}{}", out.join("/"))
}

/// A spec seen from its parent: an absolute spec as it is, else beside the parent, normalized.
pub(crate) fn join(parent_path: &str, spec: &str) -> String {
    if spec.starts_with('/') {
        return normalize(spec);
    }
    normalize(&format!("{}{}", directory_of(parent_path), spec))
}

/// Whether a spec is a glob: it holds `*` or `?`.
pub(crate) fn has_glob(spec: &str) -> bool {
    spec.contains(['*', '?'])
}

/// Whether a name matches a glob of `*` (any run of characters) and `?` (one character).
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<usize> = None;
    let mut resume = 0;
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            pi += 1;
            star = Some(pi);
            resume = ni;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s;
            resume += 1;
            ni = resume;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
