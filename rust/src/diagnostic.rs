//! A diagnostic in one text (spec 2.3).

use std::fmt;

use crate::api::{DiagnosticCode, Severity};
use crate::position::SourceSpan;

/// One problem in one text: its code, its severity, its message and where it is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    code: DiagnosticCode,
    message: String,
    span: SourceSpan,
}

impl Diagnostic {
    /// A diagnostic from its parts; its severity is its code's.
    pub fn new(code: DiagnosticCode, message: impl Into<String>, span: SourceSpan) -> Self {
        Diagnostic {
            code,
            message: message.into(),
            span,
        }
    }
    /// Its code.
    pub fn code(&self) -> DiagnosticCode {
        self.code
    }
    /// Its severity: its code's.
    pub fn severity(&self) -> Severity {
        self.code.severity()
    }
    /// Its message.
    pub fn message(&self) -> &str {
        &self.message
    }
    /// Where it is in its text.
    pub fn span(&self) -> SourceSpan {
        self.span
    }
}

impl fmt::Display for Diagnostic {
    /// "1:3: E2004: unmatched bracket": line and column from 1, at the span's start.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.span.start(), self.code, self.message)
    }
}

/// A code's message with a detail: "unexpected token: \"}\"".
pub(crate) fn describe(code: DiagnosticCode, detail: Option<&str>) -> String {
    match detail {
        Some(d) => format!("{}: {}", code.message(), d),
        None => code.message().to_string(),
    }
}
