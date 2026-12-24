//! The analysis engine (ANALYSIS.md): documents, expressions, planning and evaluation.

pub mod doc;
pub mod eval;
pub mod exec;
pub mod expr;
pub mod levels;
pub mod materialize;
pub mod plan;
pub mod project;
pub mod reduce;
pub mod remote;
mod tile;
pub mod value;
pub mod yaml;

use crate::error::Error;

/// An analysis error.
pub(crate) fn err(msg: impl std::fmt::Display) -> Error {
    Error::Analysis(msg.to_string())
}

/// A message with a 1-based line and column.
pub(crate) fn at(line: usize, col: usize, msg: impl std::fmt::Display) -> String {
    format!("line {line}, column {col}: {msg}")
}
