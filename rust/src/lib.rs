#![doc = include_str!("../README.md")]
//!
//! knobly, a configuration language: parse a text, load a config's files and render the tree a program reads.
//!
//! The layers (spec/README.md): [`syntax`] parses one text into tokens and a lossless tree; [`written`] loads the
//! config as written, with every file, variable and include; [`rendered`] is the tree after expansion, with origins,
//! addresses, value readers and change lists.

pub mod api;
mod diagnostic;
pub mod error;
pub mod extensions;
pub mod files;
pub mod io;
mod position;
pub mod rendered;
mod rules;
pub mod shared;
pub mod syntax;
pub mod written;

pub use api::*;
pub use diagnostic::Diagnostic;
pub use error::{
    BadTextError, DetachedError, DiagnosticError, Error, IndexOutOfRangeError, LostUpdateError,
    MisuseError, ReadError, SaveError,
};
pub use position::{SourcePosition, SourceSpan};
