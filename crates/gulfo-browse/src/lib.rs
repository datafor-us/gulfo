//! Selection logic for interfaces that browse Gulfo data: which datasets, arrays, catalog
//! values and axis positions can be chosen (SPEC §2.8, §8.3), the default symbology, and
//! which overview level to draw at a map scale.
//!
//! The pure parts (`cascade`, `facets`, `style`, `level`) work on JSON values and tables
//! and do no I/O, so browser (WASM) and desktop clients share them. `Browser` opens data
//! with `gulfo` and ties them together.

pub mod browser;
pub mod cascade;
pub mod facets;
pub mod level;
pub mod style;
pub mod tools;

pub use browser::{Browser, Target, grid_info, open_dataset};
