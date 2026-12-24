//! Gulfo: a lossless, filesystem-first format for gridded geospatial arrays.

#[cfg(feature = "analysis")]
pub mod analysis;
pub mod array;
pub mod cache;
pub mod codecs;
pub mod collection;
pub mod compact;
pub mod compat;
pub mod container;
pub mod coverage;
pub mod crosswalk;
pub mod data;
pub mod error;
pub mod file;
pub mod grid;
pub mod jcs;
pub mod library;
pub mod overview;
pub mod pool;
pub mod protocol;
pub mod remote;
pub mod stream;
pub mod table;
pub mod topology;

pub use array::{Array, ArraySpec, AxisSpec, Decimals};
pub use collection::{Collection, ReadOptions, write_index as write_collection_index};
pub use compact::{CompactOptions, CompactStats, Merge, compact, compact_journal_only, compact_opts, compact_with};
pub use container::{IoStats, Limits, set_limits};
pub use crosswalk::{Crosswalk, Kind as CrosswalkKind, Method as ProjectMethod, open_crosswalk};
pub use error::{Error, Result};
pub use file::{CreateOptions, File, GridLookup, GridSource, GridTarget, Grids, Identity, NewGrid, SOFTWARE, Space, set_uuid_seed};
pub use grid::{Grid, NewCells, NewIrregular, NewLevel, RegularGrid};
pub use library::{BboxFn, Library, LibraryOptions, build_library, write_library};
pub use pool::default_workers;
pub use remote::{HttpOptions, HttpSource, Request, Response, Transport, is_url, transport_for};
pub use stream::{Event as StreamEvent, StreamReader};
