//! The shared layer's records (spec 2): places, overrides, steps, origins, located diagnostics and the diagnostics
//! collection. Their people forms are their `Display` (contract 2).

use std::cell::RefCell;
use std::fmt;

use crate::api::{DiagnosticCode, PlaceKind, Severity, StepKind};
use crate::error::{misuse, DiagnosticError, Error};
use crate::position::SourceSpan;

/// A place in a file: its resolved path and a span in its text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    resolved_path: String,
    span: SourceSpan,
}

impl Place {
    /// A place from its parts.
    pub fn new(resolved_path: impl Into<String>, span: SourceSpan) -> Self {
        Place {
            resolved_path: resolved_path.into(),
            span,
        }
    }
    /// Always `PlaceKind::File`.
    pub fn kind(&self) -> PlaceKind {
        PlaceKind::File
    }
    /// The file's resolved path.
    pub fn resolved_path(&self) -> &str {
        &self.resolved_path
    }
    /// The span in the file's text.
    pub fn span(&self) -> SourceSpan {
        self.span
    }
}

impl fmt::Display for Place {
    /// "sink.conf:4:5": the path, then line and column from 1 at the span's start.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.resolved_path, self.span.start())
    }
}

/// An override: a value the program passed in, by its variable's name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Override {
    variable: String,
}

impl Override {
    /// An override of a variable (named without its '$').
    pub fn new(variable: impl Into<String>) -> Self {
        Override {
            variable: variable.into(),
        }
    }
    /// Always `PlaceKind::Override`.
    pub fn kind(&self) -> PlaceKind {
        PlaceKind::Override
    }
    /// The variable's name, without its '$'.
    pub fn variable(&self) -> &str {
        &self.variable
    }
}

impl fmt::Display for Override {
    /// "override pixels".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "override {}", self.variable)
    }
}

/// One expansion step: a variable replaced, a snippet used, files spliced in by an extension line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Step {
    kind: StepKind,
    name: String,
    place: Place,
}

impl Step {
    /// A step from its parts.
    pub fn new(kind: StepKind, name: impl Into<String>, place: Place) -> Self {
        Step {
            kind,
            name: name.into(),
            place,
        }
    }
    /// What kind of step.
    pub fn kind(&self) -> StepKind {
        self.kind
    }
    /// The variable's, snippet's or extension's name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Where the step was taken: the $name, the use line, the extension line.
    pub fn place(&self) -> &Place {
        &self.place
    }
}

impl fmt::Display for Step {
    /// "variable pixels at main.conf:7:15".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} at {}", self.kind, self.name, self.place)
    }
}

/// Where a text came from: a place in a file or an override.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PlaceOrOverride {
    /// A place in a file.
    Place(Place),
    /// An override.
    Override(Override),
}

impl PlaceOrOverride {
    /// Which of the two.
    pub fn kind(&self) -> PlaceKind {
        match self {
            PlaceOrOverride::Place(_) => PlaceKind::File,
            PlaceOrOverride::Override(_) => PlaceKind::Override,
        }
    }
}

impl fmt::Display for PlaceOrOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlaceOrOverride::Place(p) => p.fmt(f),
            PlaceOrOverride::Override(o) => o.fmt(f),
        }
    }
}

/// Where an expanded value came from, and the steps that brought it there, innermost first.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    place: PlaceOrOverride,
    via: Vec<Step>,
}

impl Origin {
    /// An origin from its parts.
    pub fn new(place: PlaceOrOverride, via: Vec<Step>) -> Self {
        Origin { place, via }
    }
    /// The place or override its text is at.
    pub fn place(&self) -> &PlaceOrOverride {
        &self.place
    }
    /// The steps that brought it there, innermost first.
    pub fn via(&self) -> &[Step] {
        &self.via
    }
}

/// Where a directive came from: always a place in a file, and the steps that brought it there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DirectiveOrigin {
    place: Place,
    via: Vec<Step>,
}

impl DirectiveOrigin {
    /// An origin from its parts.
    pub fn new(place: Place, via: Vec<Step>) -> Self {
        DirectiveOrigin { place, via }
    }
    /// The place its text is at.
    pub fn place(&self) -> &Place {
        &self.place
    }
    /// The steps that brought it there, innermost first.
    pub fn via(&self) -> &[Step] {
        &self.via
    }
}

/// A program's own diagnostic code, '<namespace>/<name>' (rasl/unknown-node).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProgramCode(String);

impl ProgramCode {
    /// A program code.
    ///
    /// # Panics
    /// When the code does not match the program code pattern (a misuse error).
    pub fn new(code: impl Into<String>) -> Self {
        let code = code.into();
        if !is_program_code(&code) {
            misuse(format!("program code {code:?} is not '<namespace>/<name>'"));
        }
        ProgramCode(code)
    }
    /// The code's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a text is a program code (the program code pattern): '<namespace>/<name>', both parts non-empty, no
/// whitespace (Unicode White_Space), the namespace without '/'.
pub fn is_program_code(text: &str) -> bool {
    match text.split_once('/') {
        Some((ns, name)) => {
            !ns.is_empty() && !name.is_empty() && !text.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

impl fmt::Display for ProgramCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A located diagnostic's code: knobly's own, or the program's.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Code {
    /// One of knobly's codes.
    Knobly(DiagnosticCode),
    /// A program's own code.
    Program(ProgramCode),
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Code::Knobly(c) => c.fmt(f),
            Code::Program(c) => c.fmt(f),
        }
    }
}

/// One problem of a load, knobly's or a program's, always at a place in a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocatedDiagnostic {
    code: Code,
    message: String,
    place: Place,
    via: Vec<Step>,
}

impl LocatedDiagnostic {
    /// A located diagnostic from its parts.
    pub fn new(code: Code, message: impl Into<String>, place: Place, via: Vec<Step>) -> Self {
        LocatedDiagnostic {
            code,
            message: message.into(),
            place,
            via,
        }
    }
    /// A diagnostic code, or the program's own code.
    pub fn code(&self) -> &Code {
        &self.code
    }
    /// Error, or warning for a W code; a program's own code is always an error.
    pub fn severity(&self) -> Severity {
        match &self.code {
            Code::Knobly(c) => c.severity(),
            Code::Program(_) => Severity::Error,
        }
    }
    /// The problem in words, for people.
    pub fn message(&self) -> &str {
        &self.message
    }
    /// The file place it is reported at.
    pub fn place(&self) -> &Place {
        &self.place
    }
    /// The steps that brought the text there, innermost first.
    pub fn via(&self) -> &[Step] {
        &self.via
    }
}

impl fmt::Display for LocatedDiagnostic {
    /// "main.conf:7:15: E5001: unknown variable: $pixels".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.place, self.code, self.message)
    }
}

/// The one place problems collect: a program starts it with a render's diagnostics, reports its own problems into
/// it, and runs reads through `collect` so a reader's diagnostic error is recorded instead of ending the program.
#[derive(Debug, Default)]
pub struct Diagnostics {
    items: RefCell<Vec<LocatedDiagnostic>>,
}

impl Diagnostics {
    /// A collection holding `initial`, in order.
    pub fn new(initial: impl IntoIterator<Item = LocatedDiagnostic>) -> Self {
        Diagnostics {
            items: RefCell::new(initial.into_iter().collect()),
        }
    }
    /// Appends one located diagnostic.
    pub fn add(&self, diagnostic: LocatedDiagnostic) {
        self.items.borrow_mut().push(diagnostic);
    }
    /// Appends the diagnostic of a program's error at a locatable thing.
    pub fn report(&self, error: DiagnosticError) {
        self.add(*error.diagnostic);
    }
    /// How many it holds, warnings included.
    pub fn count(&self) -> usize {
        self.items.borrow().len()
    }
    /// The diagnostics whose severity is error, in the order added.
    pub fn errors(&self) -> Vec<LocatedDiagnostic> {
        self.items
            .borrow()
            .iter()
            .filter(|d| d.severity() == Severity::Error)
            .cloned()
            .collect()
    }
    /// Every diagnostic it holds, in the order added.
    pub fn to_vec(&self) -> Vec<LocatedDiagnostic> {
        self.items.borrow().clone()
    }
    /// Runs `read`; when it returns a diagnostic error, records that diagnostic and returns None. Any other error
    /// passes through.
    pub fn collect<T>(&self, read: impl FnOnce() -> Result<T, Error>) -> Result<Option<T>, Error> {
        match read() {
            Ok(v) => Ok(Some(v)),
            Err(Error::Diagnostic(e)) => {
                self.add(*e.diagnostic);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
