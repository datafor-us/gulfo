//! Draws Gulfo data as map images. It does no I/O of its own beyond decoding grids, so a
//! server and browser (WASM) clients can share it:
//!
//! - `style`: values to colors, from a style resolved by `gulfo-browse`;
//! - `crs`: coordinate reference systems and transforms between them;
//! - `frame`: an image's extent and size, and the transform of its pixels;
//! - `regular`: which cells of a regular grid an image's pixels show;
//! - `cells`: the same for an irregular grid;
//! - `vector`: an irregular grid's cells as a vector tile;
//! - `image`: PNG encoding.
//!
//! A pixel always shows the one cell its centre falls in: values are never blended, so
//! categories and missing values stay exact.

pub mod cells;
mod clip;
pub mod crs;
pub mod frame;
pub mod image;
pub mod regular;
pub mod style;
pub mod vector;

pub use cells::Cells;
pub use crs::{Crs, Transform};
pub use frame::Frame;
pub use style::Painter;

/// The index of a pixel that shows no cell.
pub const NONE: u32 = u32::MAX;
