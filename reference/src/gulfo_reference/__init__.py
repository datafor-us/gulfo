"""gulfo_reference: the Python reference implementation of GULFo (Geospatial Unified Lattice
Format), a single-file format for many attribute sets on one regular or irregular grid."""

from .collection import Collection, CollectionError, open_collection, write_collection_index
from .container import FormatError
from .crosswalk import Crosswalk, open_crosswalk, write_crosswalk
from .file import Array, Axis, File, GridNotFound, Grids, Selection, compact, create, open_file, write_grid
from .grid import IrregularGrid, RegularGrid, SubsetGrid
from .library import Library, LibraryError, build_library, open_library, write_library

open = open_file  # gulfo_reference.open(path), shadowing the builtin on purpose

__all__ = ["Array", "Axis", "Collection", "CollectionError", "Crosswalk", "File", "FormatError", "GridNotFound", "Grids", "IrregularGrid",
           "Library", "LibraryError", "RegularGrid", "Selection", "SubsetGrid",
           "build_library", "compact", "create", "open", "open_collection", "open_crosswalk", "open_file", "open_library", "write_collection_index", "write_crosswalk", "write_grid", "write_library"]
