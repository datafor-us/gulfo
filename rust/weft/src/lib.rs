//! weft: a lossless, filesystem-first format for gridded geospatial arrays.

pub mod array;
pub mod codecs;
pub mod collection;
pub mod container;
pub mod data;
pub mod error;
pub mod file;
pub mod grid;
pub mod jcs;
pub mod library;
pub mod table;
pub mod topology;

pub use array::Array;
pub use collection::Collection;
pub use error::{Error, Result};
pub use file::{File, GridSource, Grids};
pub use grid::Grid;
pub use library::Library;
