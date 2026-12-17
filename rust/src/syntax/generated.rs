//! The generated lexer tables and parser rules (tools/parser/gen.py rust, run by build.rs).
#![allow(dead_code, clippy::all, unused_parens)]

use crate::api::{NodeKind, TokenKind};

include!(concat!(env!("OUT_DIR"), "/parser.rs"));
