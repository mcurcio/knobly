//! The error groups (spec 2.8, contract 4). Expected outcomes, which the input or the outside world decides, are
//! returned as `Err(Error)`; program bugs (a detached handle, misuse, an index out of range, an argument of the wrong
//! type) panic, as indexing a slice out of range does. A program-bug panic's message starts with its group's spec
//! name and a colon: "misuse error: ...".

use std::fmt;
use std::sync::Arc;

use crate::diagnostic::Diagnostic;
use crate::shared::LocatedDiagnostic;

/// A reader was given a value of the wrong kind or spelling, or a program called `error(...)`: one located
/// diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticError {
    pub(crate) diagnostic: Box<LocatedDiagnostic>,
}

impl DiagnosticError {
    /// The error from its diagnostic.
    pub fn new(diagnostic: LocatedDiagnostic) -> Self {
        DiagnosticError {
            diagnostic: Box::new(diagnostic),
        }
    }
    /// What went wrong, and where.
    pub fn diagnostic(&self) -> &LocatedDiagnostic {
        &self.diagnostic
    }
}

/// Load could not resolve the root path to exactly one file, or could not read it. No diagnostic and no code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError {
    pub(crate) message: String,
    pub(crate) paths: Vec<String>,
}

impl ReadError {
    /// The error from its message and paths.
    pub fn new(message: impl Into<String>, paths: Vec<String>) -> Self {
        ReadError {
            message: message.into(),
            paths,
        }
    }
    /// The paths that could not be read.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }
}

/// The text given to an edit, or an override's text, is not what that place takes: its diagnostics are located in
/// that text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadTextError {
    pub(crate) diagnostics: Vec<Diagnostic>,
}

impl BadTextError {
    /// The diagnostics, located in the text that was given.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

/// A file a save would write changed since it was read or last saved (spec 4.2): its current text differs from its
/// saved text. Every writer refuses such a batch through [`crate::io::check_lost_updates`], and `save` passes it on
/// unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostUpdateError {
    pub(crate) paths: Vec<String>,
}

impl LostUpdateError {
    /// The error from the conflicting files' resolved paths, in batch order.
    pub fn new(paths: Vec<String>) -> Self {
        LostUpdateError { paths }
    }
    /// Only the conflicting files, in batch order.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }
}

/// The writer failed (spec 2.8, 6.8): a lost update, passed on as the writer raised it, or any other failure of the
/// writer, with the paths handed over and the writer's failure as its cause.
#[derive(Clone, Debug)]
pub enum SaveError {
    /// A file changed since it was read or last saved; its paths are only the conflicting files.
    LostUpdate(LostUpdateError),
    /// Any other failure of the writer.
    Failed {
        /// The resolved paths handed to the writer, in batch order.
        paths: Vec<String>,
        /// What the writer failed with.
        cause: Arc<dyn std::error::Error + Send + Sync>,
    },
}

impl SaveError {
    /// The paths: the conflicting files of a lost update, else every path handed over.
    pub fn paths(&self) -> &[String] {
        match self {
            SaveError::LostUpdate(e) => e.paths(),
            SaveError::Failed { paths, .. } => paths,
        }
    }
}

/// Equal when the variants are: a lost update by its paths; any other failure by its paths and the same cause (the
/// same `Arc`, since a cause has no equality of its own).
impl PartialEq for SaveError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (SaveError::LostUpdate(a), SaveError::LostUpdate(b)) => a == b,
            (
                SaveError::Failed { paths, cause },
                SaveError::Failed {
                    paths: other_paths,
                    cause: other_cause,
                },
            ) => paths == other_paths && Arc::ptr_eq(cause, other_cause),
            _ => false,
        }
    }
}

impl Eq for SaveError {}

/// The expected outcomes: every error a call can return. Program bugs panic instead.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// A diagnostic error.
    Diagnostic(DiagnosticError),
    /// A read error.
    Read(ReadError),
    /// A bad text error.
    BadText(BadTextError),
    /// A save error: the writer failed (a lost update among them).
    Save(SaveError),
}

impl Error {
    /// The error group's spec name, the most specific one: "diagnostic error", "read error", "bad text error",
    /// "save error", "lost update error".
    pub fn group(&self) -> &'static str {
        match self {
            Error::Diagnostic(_) => "diagnostic error",
            Error::Read(_) => "read error",
            Error::BadText(_) => "bad text error",
            Error::Save(SaveError::LostUpdate(_)) => "lost update error",
            Error::Save(SaveError::Failed { .. }) => "save error",
        }
    }
}

impl fmt::Display for DiagnosticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.diagnostic.message())
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Display for BadTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("bad text: ")?;
        for (i, d) in self.diagnostics.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{d}")?;
        }
        Ok(())
    }
}

impl fmt::Display for LostUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "lost update: changed since read: {}",
            self.paths.join(", ")
        )
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::LostUpdate(e) => e.fmt(f),
            SaveError::Failed { cause, .. } => write!(f, "the writer rejected: {cause}"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Diagnostic(e) => e.fmt(f),
            Error::Read(e) => e.fmt(f),
            Error::BadText(e) => e.fmt(f),
            Error::Save(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for DiagnosticError {}
impl std::error::Error for ReadError {}
impl std::error::Error for BadTextError {}
impl std::error::Error for LostUpdateError {}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SaveError::LostUpdate(_) => None,
            SaveError::Failed { cause, .. } => Some(cause.as_ref()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Save(e) => e.source(),
            _ => None,
        }
    }
}

impl From<DiagnosticError> for Error {
    fn from(e: DiagnosticError) -> Self {
        Error::Diagnostic(e)
    }
}
impl From<ReadError> for Error {
    fn from(e: ReadError) -> Self {
        Error::Read(e)
    }
}
impl From<BadTextError> for Error {
    fn from(e: BadTextError) -> Self {
        Error::BadText(e)
    }
}
impl From<SaveError> for Error {
    fn from(e: SaveError) -> Self {
        Error::Save(e)
    }
}
impl From<LostUpdateError> for Error {
    fn from(e: LostUpdateError) -> Self {
        Error::Save(SaveError::LostUpdate(e))
    }
}

/// A program bug (spec 2.8): a bad argument value a program could have checked. knobly panics with it as the payload
/// (`std::panic::panic_any`), so a caller that catches the unwind tells the group apart by downcasting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MisuseError {
    message: String,
}

/// A program bug (spec 2.8): an index or a span outside what it indexes. The panic payload, as [`MisuseError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOutOfRangeError {
    message: String,
}

/// A program bug (spec 2.8): any member but `kind` (and `is_detached`) of a handle an edit detached. The panic
/// payload, as [`MisuseError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedError {
    message: String,
}

impl DetachedError {
    /// What was detached.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for DetachedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "detached error: {}", self.message)
    }
}

impl std::error::Error for DetachedError {}

/// Panics with a detached-handle program bug, for a statement, value, parameter or block.
#[track_caller]
pub(crate) fn detached(what: &str) -> ! {
    std::panic::panic_any(DetachedError {
        message: format!("this {what} was removed by an edit or its document's text was replaced"),
    })
}

impl MisuseError {
    /// What was wrong.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl IndexOutOfRangeError {
    /// What was out of range.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for MisuseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "misuse error: {}", self.message)
    }
}

impl fmt::Display for IndexOutOfRangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "index out of range: {}", self.message)
    }
}

impl std::error::Error for MisuseError {}
impl std::error::Error for IndexOutOfRangeError {}

/// Panics with an index-out-of-range program bug.
#[track_caller]
pub(crate) fn index_out_of_range(message: String) -> ! {
    std::panic::panic_any(IndexOutOfRangeError { message })
}

/// Panics with a misuse program bug.
#[track_caller]
pub(crate) fn misuse(message: String) -> ! {
    std::panic::panic_any(MisuseError { message })
}
