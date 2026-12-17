//! Positions and spans (spec 2.1, contract 1): offsets and columns count bytes of the UTF-8 text, lines count line
//! feeds, all from 0.

use std::fmt;

/// A point in a text: its byte offset, its line and its column (bytes since the line's start), all from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct SourcePosition {
    offset: usize,
    line: usize,
    column: usize,
}

impl SourcePosition {
    /// A position from its parts.
    pub const fn new(offset: usize, line: usize, column: usize) -> Self {
        SourcePosition {
            offset,
            line,
            column,
        }
    }
    /// The byte offset from the start of the text.
    pub const fn offset(&self) -> usize {
        self.offset
    }
    /// The line, from 0.
    pub const fn line(&self) -> usize {
        self.line
    }
    /// The column in bytes, from 0.
    pub const fn column(&self) -> usize {
        self.column
    }
}

/// A half-open range of a text, from `start` to `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct SourceSpan {
    start: SourcePosition,
    end: SourcePosition,
}

impl SourceSpan {
    /// A span from its two ends.
    pub const fn new(start: SourcePosition, end: SourcePosition) -> Self {
        SourceSpan { start, end }
    }
    /// Where it starts.
    pub const fn start(&self) -> SourcePosition {
        self.start
    }
    /// Where it ends (exclusive).
    pub const fn end(&self) -> SourcePosition {
        self.end
    }
}

impl fmt::Display for SourcePosition {
    /// "line:column", both from 1.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line + 1, self.column + 1)
    }
}
