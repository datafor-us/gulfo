"""weft: a single-file format for many attribute sets on one regular or irregular grid."""

from .collection import Collection, CollectionError, open_collection, write_collection_index
from .container import FormatError
from .file import Array, Axis, File, Selection, compact, create, open_file, write_grid
from .grid import IrregularGrid, RegularGrid

open = open_file  # noqa: A001  (weft.open(path))

__all__ = ["Array", "Axis", "Collection", "CollectionError", "open_collection", "write_collection_index", "File", "FormatError", "IrregularGrid", "RegularGrid", "Selection", "compact", "create",
           "open", "open_file", "write_grid"]
