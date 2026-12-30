//! Selection logic for interfaces that browse Gulfo data: which datasets, arrays, catalog
//! values and axis positions can be chosen (SPEC §2.8, §8.3), the default symbology and units,
//! which overview level to draw at a map scale, and the URLs of a server's maps.
//!
//! The pure parts (`attribution`, `cascade`, `facets`, `level`, `ranges`, `selection`, `style`, `units`,
//! `urls`) work on JSON values and tables and do no I/O, so browser (WASM) and desktop
//! clients share them. `Browser` opens data with `gulfo` and ties them together.

pub mod attribution;
pub mod browser;
pub mod cascade;
pub mod facets;
pub mod level;
pub mod ranges;
pub mod selection;
pub mod style;
pub mod tools;
pub mod units;
pub mod urls;

pub use attribution::Attribution;
pub use browser::{Browser, Target, grid_info, open_dataset};
pub use selection::{Selection, Several};
pub use units::Display;
