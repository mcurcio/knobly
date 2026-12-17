//! The error groups (spec 2.8, contract 4). Expected outcomes, which the input or the outside world decides, are
//! returned as `Err(Error)`; program bugs (a detached handle, misuse, an index out of range, an argument of the wrong
//! type) panic, as indexing a slice out of range does. A program-bug panic's message starts with its group's spec
//! name and a colon: "misuse error: ...".

use std::fmt;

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
}

impl Error {
    /// The error group's spec name: "diagnostic error", "read error", "bad text error".
    pub fn group(&self) -> &'static str {
        match self {
            Error::Diagnostic(_) => "diagnostic error",
            Error::Read(_) => "read error",
            Error::BadText(_) => "bad text error",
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

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Diagnostic(e) => e.fmt(f),
            Error::Read(e) => e.fmt(f),
            Error::BadText(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for DiagnosticError {}
impl std::error::Error for ReadError {}
impl std::error::Error for BadTextError {}
impl std::error::Error for Error {}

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
