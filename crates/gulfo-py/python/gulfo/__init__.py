"""gulfo: the Gulfo grid data format, through its Rust implementation.

``open`` and ``create`` return a ``File`` whose arrays read into ``Selection`` objects and take catalog rows as
polars DataFrames. Decoding, encoding, overviews and compaction run in Rust without the GIL.

Irregular grids are built with ``IrregularGrid.from_geometries`` and written with ``create`` or
``write_grid``. A file can also embed or reference the grid of an existing file
(``create(path, grid=<file>)`` or ``create(path, grid_file=<file>)``). Files that reference
their grid find it through ``grids=``, best given as one ``Grids`` shared between opens.

Crosswalks between grids are written with ``write_crosswalk`` and read with
``open_crosswalk``; libraries with ``write_library`` and ``open_library``. The ``gulfo``
command (``python -m gulfo``) writes and checks libraries. Building irregular grids, cell
geometries and crosswalk writing need shapely (the ``geo`` extra, which also brings pyproj).
"""

from __future__ import annotations

import builtins
import glob
import importlib
import json
import math
import os
import types
import warnings
from dataclasses import dataclass, field

import numpy as np

from . import _gulfo


class _Lazy(types.ModuleType):
    """A module imported on first use, so that ``import gulfo`` needs only numpy: polars and
    pyarrow are needed only for catalogs, tables and selections as data frames."""

    def __init__(self, name):
        super().__init__(name)
        self._lazy_name = name

    def __getattr__(self, attr):
        mod = importlib.import_module(self._lazy_name, __name__)
        self.__dict__.update(mod.__dict__)
        return getattr(mod, attr)


pl = _Lazy("polars")
_table = _Lazy("._table")
from ._gulfo import AnalysisError, CollectionError, FormatError, GridNotFound, __version__

__all__ = [
    "Analysis",
    "AnalysisError",
    "AnalysisOutput",
    "Array",
    "Axis",
    "Collection",
    "CollectionError",
    "Crosswalk",
    "Dataset",
    "DatasetArray",
    "File",
    "FormatError",
    "Grid",
    "GridNotFound",
    "Grids",
    "IrregularGrid",
    "Library",
    "RegularGrid",
    "Selection",
    "__version__",
    "allow_outside_paths",
    "build_library",
    "chunk_cache_stats",
    "clean_coverage",
    "compact",
    "create",
    "detect_quantum",
    "open",
    "open_analysis",
    "open_collection",
    "open_crosswalk",
    "open_file",
    "open_library",
    "set_chunk_cache",
    "set_limits",
    "set_lock_wait",
    "snap",
    "write_collection_index",
    "write_crosswalk",
    "write_grid",
    "write_library",
]

_GEO = ("IrregularGrid", "clean_coverage", "detect_quantum", "snap")


def __getattr__(name):
    # grid building needs shapely: import it on first use
    if name in _GEO:
        try:
            from . import _irregular
        except ModuleNotFoundError as e:
            raise ModuleNotFoundError(f"gulfo.{name} needs shapely: install gulfo[geo]") from e

        return getattr(_irregular, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


def _fill(v):
    if isinstance(v, str):  # non-finite floats, and int64/uint64 values written as digits (§2.4)
        special = {"NaN": math.nan, "Infinity": math.inf, "-Infinity": -math.inf}
        return special[v] if v in special else int(v)
    return v


def _is_nan(v):
    return isinstance(v, float) and math.isnan(v)


# --------------------------------------------------------------------------------------
# grids
# --------------------------------------------------------------------------------------


class RegularGrid:
    """A new regular grid for ``create``: ``shape`` (rows, cols) cells with an affine
    ``transform`` [a, b, c, d, e, f] (x = a·col + b·row + c, y = d·col + e·row + f), an
    optional ``mask`` of valid cells, and ``levels``, the default overview depth of new
    arrays (not stored; default: until the largest side is at most 256 cells). ``crs`` is
    ``AUTHORITY:CODE`` or a PROJJSON dict; ``crs_epoch`` a decimal year for dynamic CRSs."""

    type = "regular"
    spatial_dims = ("y", "x")

    def __init__(self, crs, transform, shape, mask=None, levels: int | None = None, crs_epoch: float | None = None):
        self.crs = crs
        self.crs_epoch = crs_epoch
        self.transform = [float(v) for v in transform]
        self.shape = (int(shape[0]), int(shape[1]))
        self._mask = None if mask is None else np.asarray(mask, bool)
        if self._mask is not None and self._mask.shape != self.shape:
            raise ValueError("mask shape does not match grid shape")
        self.levels = levels

    def mask(self, level=0):
        if level:
            raise ValueError("a new grid has only its level-0 mask")
        return self._mask

    def __repr__(self):
        return f"RegularGrid({self.crs!r}, shape={self.shape})"


def _window(transform, shape, bbox):
    a, b, c, d, e, f = transform
    if b or d:
        raise NotImplementedError("rotated transforms")
    h, w = shape
    xmin, ymin, xmax, ymax = bbox
    cols = sorted([(xmin - c) / a, (xmax - c) / a])
    rows = sorted([(ymax - f) / e, (ymin - f) / e])
    c0, c1 = max(0, math.floor(cols[0])), min(w, math.ceil(cols[1]))
    r0, r1 = max(0, math.floor(rows[0])), min(h, math.ceil(rows[1]))
    return (r0, max(r0, r1), c0, max(c0, c1))


class Grid:
    """The grid of an open file: regular, irregular, or a subset of an irregular grid's
    level-0 cells."""

    def __init__(self, native, info: dict, path):
        self._native = native
        self._info = info
        self.path = path
        self.type = info["type"]
        self.crs = info["crs"]
        self.crs_epoch = info.get("crs_epoch")
        #: whether the CRS is geographic, so that areas are square degrees (SPEC §3)
        self.is_geographic = bool(info.get("geographic"))
        self.fingerprint = info["fingerprint"]
        self.levels = info["levels"]
        self.spatial_dims = tuple(info["spatial_dims"])
        self._cells: dict[int, pl.DataFrame] = {}
        self._cols: dict[int, dict[str, np.ndarray]] = {}  # single columns, without the geometry

    def __repr__(self):
        return f"Grid({self.type}, shape={self.spatial_shape(0)}, levels={self.levels})"

    def spatial_shape(self, level=0) -> tuple:
        if not 0 <= level <= self.levels:
            raise ValueError(f"the grid has {self.levels} overview levels")
        return tuple(self._info["shapes"][level])

    # regular -------------------------------------------------------------------------------
    @property
    def shape(self):
        return self.spatial_shape(0)

    @property
    def transform(self):
        return self._info.get("transform")

    def level_transform(self, level=0):
        a, b, c, d, e, f = self.transform
        k = 2**level
        return [a * k, b * k, c, d * k, e * k, f]

    def mask(self, level=0):
        """Valid cells at ``level`` (None: all of them)."""
        return self._native.grid_mask(level)

    def window(self, bbox, level=0):
        """(row0, row1, col0, col1) covering bbox=(xmin, ymin, xmax, ymax). Axis-aligned only."""
        return _window(self.level_transform(level), self.spatial_shape(level), bbox)

    # irregular -----------------------------------------------------------------------------
    @property
    def count(self):
        return self.spatial_shape(0)[0]

    def cells(self, level=0) -> pl.DataFrame:
        """The cells table at ``level`` (for a subset, its cells' rows)."""
        if level not in self._cells:
            self._cells[level] = _table.to_polars(self._native.grid_cells(level))
        return self._cells[level]

    def column(self, name, level=0) -> np.ndarray:
        return self._columns([name], level)[name]

    def _columns(self, names, level=0) -> dict[str, np.ndarray]:
        """Columns of the cells table, decoding only those (not the geometry) unless the
        whole table is loaded already."""
        if level in self._cells:
            return {n: self._cells[level][n].to_numpy() for n in names}
        have = self._cols.setdefault(level, {})
        missing = [n for n in names if n not in have]
        if missing:
            t = _table.to_polars(self._native.grid_cells(level, missing))
            for n in missing:
                have[n] = t[n].to_numpy()
        return {n: have[n] for n in names}

    def ids(self, level=0) -> np.ndarray:
        return self.column("id", level)

    def index_of(self, ids, level=0) -> np.ndarray:
        """Storage indexes for cell ids (level 0) or overview cell indexes (levels > 0)."""
        ids = np.atleast_1d(np.asarray(ids, np.int64))
        if level > 0:
            return ids
        all_ids = self.ids(0)
        order = np.argsort(all_ids)
        pos = np.clip(np.searchsorted(all_ids, ids, sorter=order), 0, max(len(all_ids) - 1, 0))
        idx = order[pos] if len(all_ids) else pos
        if not len(all_ids) or not np.array_equal(all_ids[idx], ids):
            bad = ids if not len(all_ids) else ids[all_ids[idx] != ids]
            raise KeyError(f"unknown cell ids: {bad[:10].tolist()}")
        return idx.astype(np.int64)

    def cells_in_bbox(self, bbox, level=0) -> np.ndarray:
        """Storage indexes of the cells whose bounding boxes intersect ``bbox``."""
        xmin, ymin, xmax, ymax = bbox
        b = list(self._columns(["xmin", "ymin", "xmax", "ymax"], level).values())
        return np.flatnonzero((b[0] <= xmax) & (b[2] >= xmin) & (b[1] <= ymax) & (b[3] >= ymin))

    def geometries(self, level=0) -> np.ndarray:
        """Each cell's geometry as a shapely Polygon or MultiPolygon (None: no geometry).
        Needs shapely."""
        import shapely
        return shapely.from_wkb(np.array(self._native.grid_geometries(level), dtype=object))

    def parent(self, level) -> np.ndarray:
        """For each cell of level ``level - 1``, the index of the level-``level`` cell it
        belongs to (irregular grids, ``level >= 1``)."""
        if level < 1:
            raise ValueError("level 0 has no parent")
        return self._native.grid_parent(level)

    def cell_at(self, x, y, level=0) -> int | None:
        """Storage index of the cell containing the point (x, y), or None. Needs shapely."""
        import shapely
        cand = self.cells_in_bbox((x, y, x, y), level)
        if len(cand) == 0:
            return None
        wkb = self._native.grid_geometries(level)
        hit = shapely.contains_xy(shapely.from_wkb(np.array([wkb[i] for i in cand], dtype=object)), x, y)
        return int(cand[np.argmax(hit)]) if hit.any() else None


class Grids:
    """Where to find the grids that files reference by fingerprint (SPEC §1.5, §3.7). Each
    source is tried in order:

    - an open ``File`` or ``Collection``, or a ``Grid`` (its grid; a cell subset's full grid);
    - a path of a file that embeds a grid (skipped if its fingerprint differs);
    - a directory: its ``*.gulfo`` files are scanned for embedded grids (grid-only files
      first), once per ``Grids`` object;
    - a library ``.json`` or ``Library``, whose grid records (and children's) are searched;
    - a mapping from fingerprint to a path, ``File``, ``Collection`` or ``Grid``;
    - a callable taking a fingerprint and returning one of those, or None.

    A grid found through a directory, library, mapping or callable that has another
    fingerprint is an error. A ``Grids`` keeps every grid it finds, so passing the same one
    to many ``open``, ``open_collection`` and ``compact`` calls reads each grid once (and
    keeps it in memory while the ``Grids`` lives). Those functions take a ``Grids`` or
    anything its constructor takes (one source or a list of them).

    Sources may be URLs, read with ``reader_options`` as in ``open``."""

    def __init__(self, *sources, reader_options=None):
        self.sources = list(sources)
        self._native = _gulfo.Grids([_native_source(s) for s in self.sources], reader_options)

    @classmethod
    def of(cls, grids) -> Grids:
        if isinstance(grids, Grids):
            return grids
        if grids is None:
            return cls()
        return cls(*grids) if isinstance(grids, (list, tuple)) else cls(grids)

    def resolve(self, fingerprint) -> Grid:
        """The grid with ``fingerprint``; raises ``GridNotFound``. It can be given to
        ``create(..., grid=)`` or ``grid_file=``."""
        n = self._native.resolve(str(fingerprint))
        return Grid(n, json.loads(n.grid_info()), None)

    def add(self, grid):
        """Remember the grid of an open ``File`` or ``Collection``, or a ``Grid``, for files
        that reference its fingerprint."""
        n = _native_target(grid)
        if isinstance(n, str):
            raise TypeError("add takes an open File, Collection or Grid")
        self._native.add(n)

    @property
    def cached(self) -> list[str]:
        """Fingerprints of the grids found or added so far."""
        return self._native.cached()

    def __repr__(self):
        return f"Grids({', '.join(map(repr, self.sources))})"


def _native_target(t):
    """What the native module takes for a grid: the open native object of a ``File``,
    ``Collection`` or ``Grid``, else a path (a ``Library``: its location)."""
    if isinstance(t, Library):
        return os.fspath(t.location)
    if isinstance(t, (File, Collection, Grid)):
        if not getattr(t._native, "closed", False):
            return t._native
        if t.path is None:
            raise ValueError("the file is closed")
        return os.fspath(t.path)
    if isinstance(t, (str, os.PathLike)):
        return os.fspath(t)
    raise TypeError(f"not a grid source: {t!r}")


def _native_source(s):
    if isinstance(s, dict):
        return {str(k): _native_target(v) for k, v in s.items()}
    if callable(s) and not isinstance(s, (File, Collection, Grid)):
        return lambda fp: None if (t := s(fp)) is None else _native_target(t)
    return _native_target(s)


def _resolver(grids):
    return None if grids is None else Grids.of(grids)._native


def _spatial_selection(g: Grid, level, cells, bbox, window):
    """Spatial index lists for a read: (rows, cols) for regular grids, (cells,) otherwise."""
    if g.type == "regular":
        if cells is not None:
            raise ValueError("use window= or bbox= for regular grids")
        h, w = g.spatial_shape(level)
        win = g.window(bbox, level) if bbox is not None else (window or (0, h, 0, w))
        if not (0 <= win[0] <= win[1] <= h and 0 <= win[2] <= win[3] <= w):
            raise ValueError(f"window {win} is outside the level-{level} grid ({h}, {w})")
        return [np.arange(win[0], win[1]), np.arange(win[2], win[3])], tuple(win), None
    if window is not None:
        raise ValueError("use cells= or bbox= for irregular grids")
    if cells is not None:
        s = g.index_of(cells, level)
    elif bbox is not None:
        s = g.cells_in_bbox(bbox, level)
    else:
        s = np.arange(g.spatial_shape(level)[0])
    return [s], None, (g.ids(0)[s] if level == 0 else s)


# --------------------------------------------------------------------------------------
# results and axes
# --------------------------------------------------------------------------------------


@dataclass
class Axis:
    """Axis definition for ``create_array``: ``axes={"year": Axis(years)}``. Passing the values
    alone is the same as ``Axis(values)``. ``sorted=None`` detects a strictly increasing axis;
    ``sorted=False`` makes a categorical axis (unique values, looked up by value, appended in
    any order). ``bounds=(start, end)`` gives the interval each value stands for (a water year
    from October to September, say), of the values' type; ``attrs`` are the axis's attributes."""

    values: object
    sorted: bool | None = None
    bounds: tuple | None = None
    attrs: dict | None = None


@dataclass
class Selection:
    """Result of Array.read: data with dims (entry, *axes, *spatial) plus coordinates."""

    data: np.ndarray
    catalog: pl.DataFrame
    axes: dict  # axis name -> selected values, in dimension order
    level: int
    cells: np.ndarray | None = None  # irregular: cell ids (level 0) or overview cell indexes
    window: tuple | None = None  # regular: (row0, row1, col0, col1) at this level
    fill_value: float | int | None = None
    entries: np.ndarray = field(default=None)

    def to_polars(self, drop_fill=True) -> pl.DataFrame:
        """Long format: catalog columns + one column per axis + grid_cell (or row/col) + value."""
        k = len(self.axes)
        e = self.data.shape[0]
        lens = self.data.shape[1 : 1 + k]
        n_s = int(np.prod(self.data.shape[1 + k :]))
        n_ax = int(np.prod(lens))
        cols = {}
        rep_e = np.repeat(np.arange(e), n_ax * n_s)
        for name in self.catalog.columns:
            cols[name] = self.catalog[name].to_numpy()[rep_e] if e else []
        for j, (name, vals) in enumerate(self.axes.items()):
            inner = int(np.prod(lens[j + 1 :])) * n_s
            outer = e * int(np.prod(lens[:j]))
            cols[name] = np.tile(np.repeat(vals, inner), outer)
        if self.cells is not None:
            cols["grid_cell"] = np.tile(self.cells, e * n_ax)
        else:
            r0, r1, c0, c1 = self.window
            rr, cc = np.meshgrid(np.arange(r0, r1), np.arange(c0, c1), indexing="ij")
            cols["row"] = np.tile(rr.ravel(), e * n_ax)
            cols["col"] = np.tile(cc.ravel(), e * n_ax)
        cols["value"] = self.data.reshape(-1)
        df = pl.DataFrame(cols)
        if drop_fill:
            if self.data.dtype.kind == "f":
                df = df.filter(pl.col("value").is_not_nan())
            if self.fill_value is not None and not _is_nan(self.fill_value):
                df = df.filter(pl.col("value") != self.fill_value)
        return df


class _AxisView:
    def __init__(self, name, values: np.ndarray, is_sorted: bool):
        self.name, self.values, self.sorted = name, values, is_sorted
        self._lookup = None

    def positions(self, sel) -> np.ndarray:
        """None (all), slice (positions), (lo, hi) inclusive range (sorted axes), or value(s)."""
        n = len(self.values)
        if sel is None:
            return np.arange(n)
        if isinstance(sel, slice):
            return np.arange(n)[sel]
        if self.sorted and isinstance(sel, tuple) and len(sel) == 2:
            lo, hi = (np.asarray(v).astype(self.values.dtype) for v in sel)
            return np.flatnonzero((self.values >= lo) & (self.values <= hi))
        vals = np.atleast_1d(np.asarray(sel if not isinstance(sel, (set, tuple)) else list(sel)))
        if self.values.dtype != object:
            vals = vals.astype(self.values.dtype)
        if self.sorted:
            pos = np.searchsorted(self.values, vals)
            ok = (pos < n) & (self.values[np.minimum(pos, n - 1)] == vals) if n else np.zeros(len(vals), bool)
        else:
            if self._lookup is None:
                self._lookup = {k: i for i, k in enumerate(self.values.tolist())}
            pos = np.array([self._lookup.get(k, -1) for k in vals.tolist()], np.int64)
            ok = pos >= 0
        if not ok.all():
            raise KeyError(f"{self.name} values not found: {vals[~ok][:5]}")
        return pos.astype(np.int64)


def _select(catalog: pl.DataFrame, n: int, entries, filters, what) -> np.ndarray:
    """Entry indexes matching a selection: ints/slices, a polars expression, or column=value(s)."""
    cat = catalog.with_row_index("__entry")
    if entries is None:
        idx = np.arange(n)
    elif isinstance(entries, (int, np.integer)):
        idx = np.array([entries])
    elif isinstance(entries, slice):
        idx = np.arange(n)[entries]
    elif isinstance(entries, pl.Expr):
        idx = cat.filter(entries)["__entry"].to_numpy()
    else:
        idx = np.asarray(entries, dtype=np.int64)
    if filters:
        sub = cat[idx] if len(idx) != n else cat
        for k, v in filters.items():
            if k not in cat.columns:
                raise KeyError(f"{k!r} is neither a catalog column nor an axis of {what!r}")
            vals = v if isinstance(v, (list, tuple, set, np.ndarray)) else [v]
            sub = sub.filter(pl.col(k).is_in(list(vals)))
        idx = sub["__entry"].to_numpy()
    if len(idx) and (idx.min() < 0 or idx.max() >= n):
        raise IndexError("entry index out of range")
    return np.asarray(idx, dtype=np.int64)


class _Reads:
    """Reading shared by file arrays and collection arrays: subclasses give ``_native``,
    ``name``, ``grid``, ``catalog``, ``n_entries``, ``_axes``, ``dtype`` and ``fill_value``."""

    @property
    def axis_names(self) -> tuple:
        return tuple(a.name for a in self._axes())

    def axis(self, name) -> np.ndarray:
        """Values of an axis."""
        for a in self._axes():
            if a.name == name:
                return a.values
        raise KeyError(f"array {self.name!r} has no axis {name!r}")

    def shape(self, level=0) -> tuple:
        return (self.n_entries, *(len(a.values) for a in self._axes()), *self.grid.spatial_shape(level))

    @property
    def dims(self) -> tuple:
        return ("entry", *self.axis_names, *self.grid.spatial_dims)

    def select(self, entries=None, **filters) -> np.ndarray:
        """Entry indexes matching a selection: ints/slices, a polars expression, or column=value(s)."""
        return _select(self.catalog, self.n_entries, entries, filters, self.name)

    def read(self, entries=None, *, cells=None, bbox=None, window=None, level=0, out=None, _extra=(), **sel) -> Selection:
        """Read a selection. Keyword ``sel`` names an axis (value(s), an inclusive (lo, hi) range
        on sorted axes, or a slice of positions) or a catalog column (value(s)). Spatial
        selection: ``cells`` (ids, irregular), ``bbox`` (both), ``window`` (row0, row1, col0,
        col1; regular). Overview ``level`` 0..levels. ``out``, if given, is filled and returned
        as the selection's data."""
        if level > self.levels:
            raise ValueError(f"array {self.name!r} has {self.levels} overview levels")
        axes = self._axes()
        names = self.axis_names
        e_idx = self.select(entries, **{k: v for k, v in sel.items() if k not in names})
        a_idx = [a.positions(sel.get(a.name)) for a in axes]
        s_idx, win, cell_ids = _spatial_selection(self.grid, level, cells, bbox, window)
        idx = [np.ascontiguousarray(i, np.int64) for i in (e_idx, *a_idx, *s_idx)]
        if out is not None:
            shape = tuple(len(i) for i in idx)
            if out.shape != shape or out.dtype != self.dtype:
                raise ValueError(f"out must have shape {shape} and dtype {self.dtype}, not {out.shape} {out.dtype}")
            # into out's own memory when it is a C-contiguous array (no copy of the result)
            if not (isinstance(out, np.ndarray) and hasattr(self._native, "read_into")
                    and self._native.read_into(self.name, idx, level, out)):
                out[...] = self._native.read(self.name, idx, level, *_extra)
            data = out
        else:
            data = self._native.read(self.name, idx, level, *_extra)
        cat = self.catalog
        return Selection(data, cat[e_idx] if len(cat) else cat, {a.name: a.values[i] for a, i in zip(axes, a_idx)}, level,
                         cells=cell_ids, window=win, fill_value=self.fill_value, entries=e_idx)


# --------------------------------------------------------------------------------------
# files
# --------------------------------------------------------------------------------------


class Array(_Reads):
    """An array of a file, with dims (entry, *axes, *spatial)."""

    def __init__(self, file: File, name: str):
        self.file = file
        self.name = name
        self._meta = None
        self._axes_cache = None
        self._catalog = None

    @property
    def _native(self):
        return self.file._native

    def _changed(self, catalog=True, axes=False):
        self._meta = None
        if catalog:
            self._catalog = None
        if axes:
            self._axes_cache = None

    @property
    def meta(self) -> dict:
        if self._meta is None:
            self._meta = json.loads(self._native.array_meta(self.name))
        return self._meta

    @property
    def grid(self) -> Grid:
        return self.file.grid

    @property
    def dtype(self) -> np.dtype:
        return np.dtype(self.meta["dtype"])

    @property
    def fill_value(self):
        return _fill(self.meta["fill_value"])

    @property
    def chunks(self) -> tuple:
        return tuple(self.meta["chunks"])

    @property
    def levels(self) -> int:
        return self.meta["levels"]

    @property
    def overview(self) -> dict:
        return self.meta["overview"]

    @property
    def n_entries(self) -> int:
        return self.meta["n_entries"]

    @property
    def attrs(self) -> dict:
        """The array's attributes (SPEC §2.7). Assign a new dict to change them; they are
        written at the next flush. Changing the returned dict in place has no effect."""
        return self.meta["attrs"]

    @attrs.setter
    def attrs(self, value: dict):
        self._native.set_array_attrs(self.name, json.dumps(value))
        self._changed(catalog=False)

    @property
    def pipelines(self):
        return self.meta["pipelines"]

    def _axes(self):
        if self._axes_cache is None:
            self._axes_cache = [_AxisView(a["name"], _table.values_from_native(self._native.axis(self.name, a["name"])), a["sorted"])
                                for a in self.meta["axes"]]
        return self._axes_cache

    def n_chunks(self, level=0) -> tuple:
        return tuple(math.ceil(s / c) for s, c in zip(self.shape(level), self.chunks))

    @property
    def catalog(self) -> pl.DataFrame:
        if self._catalog is None:
            self._catalog = _table.to_polars(self._native.catalog(self.name))
        return self._catalog

    def __repr__(self):
        return (f"Array({self.name!r}, {self.dtype}, shape={self.shape()}, chunks={self.chunks}, "
                f"dims={self.dims}, overview levels={self.levels})")

    def coverage_rows(self) -> np.ndarray:
        """Coverage (SPEC §2.4) as stored: rows ``[e0, e1, a0, a1, ...]``, one per box."""
        return self._native.coverage(self.name)

    def coverage(self, expand=False) -> pl.DataFrame:
        """Which axis positions of each entry hold data (SPEC §2.4), exactly: one row per box
        with the catalog columns and, per axis, ``<axis>_first`` and ``<axis>_last``; with
        ``expand``, one row per position with one column per axis. Arrays without axes get one
        row per entry with data either way."""
        cat, axes = self.catalog, self._axes()
        k = len(axes)
        ents, los, his = [], [], []
        for r in self.coverage_rows().tolist():
            for e in range(r[0], r[1]):
                ents.append(e)
                los.append(r[2::2])
                his.append(r[3::2])
        order = np.argsort(np.array(ents, np.int64), kind="stable")
        ents = np.array(ents, np.int64)[order]
        los = np.array(los, np.int64).reshape(len(ents), k)[order]
        his = np.array(his, np.int64).reshape(len(ents), k)[order]
        base = cat[ents] if len(cat.columns) else pl.DataFrame({"entry": ents})
        if not expand or not k:
            return base.with_columns([pl.Series(f"{a.name}_{suffix}", a.values[pos])
                                      for j, a in enumerate(axes) for suffix, pos in (("first", los[:, j]), ("last", his[:, j] - 1))])
        parts_e, parts_p = [], []
        for e, lo, hi in zip(ents, los, his):
            g = np.stack(np.meshgrid(*[np.arange(a, b) for a, b in zip(lo, hi)], indexing="ij"), -1).reshape(-1, k)
            parts_e.append(np.full(len(g), e))
            parts_p.append(g)
        e_idx = np.concatenate(parts_e) if parts_e else np.zeros(0, np.int64)
        p_idx = np.concatenate(parts_p) if parts_p else np.zeros((0, k), np.int64)
        base = cat[e_idx] if len(cat.columns) else pl.DataFrame({"entry": e_idx})
        return base.with_columns([pl.Series(a.name, a.values[p_idx[:, j]]) for j, a in enumerate(axes)])

    def read_chunk(self, coords, level=0) -> np.ndarray:
        return self._native.read_chunk(self.name, [int(c) for c in coords], level)

    # writing ------------------------------------------------------------------------------
    def _data(self, data) -> np.ndarray:
        return np.ascontiguousarray(data, dtype=self.dtype)

    def append(self, catalog, data=None) -> np.ndarray:
        """Append entries: ``catalog`` rows (DataFrame or dict) and optionally their data
        with shape (n, *axes, *spatial). Without data, write regions later with ``write``.
        Returns the new entries' indexes."""
        cols, n = _table.frame_to_native(catalog)
        start = self._native.append(self.name, cols, n, None if data is None else self._data(data))
        self._changed()
        return np.arange(start, start + n)

    def write(self, data, entry=0, window_origin=(0, 0), **axis_starts):
        """Write a region at level 0. ``axis_starts`` gives the first position along each axis
        (default 0). Spatial region: a window starting at ``window_origin``: (row, col) of a
        regular grid, or (cell, 0) of an irregular one."""
        unknown = set(axis_starts) - set(self.axis_names)
        if unknown:
            raise ValueError(f"unknown axes {sorted(unknown)}; {self.name!r} has {self.axis_names}")
        self._native.write(self.name, self._data(data), int(entry), [(k, int(v)) for k, v in axis_starts.items()],
                           (int(window_origin[0]), int(window_origin[1])))
        self._changed(catalog=False)

    def axis_bounds(self, name):
        """``(start, end)`` arrays of the interval each value of an axis stands for, or None."""
        b = self._native.axis_bounds(self.name, name)
        return None if b is None else tuple(_table.values_from_native(x) for x in b)

    def axis_attrs(self, name) -> dict:
        """Attributes of an axis."""
        for a in self.meta["axes"]:
            if a["name"] == name:
                return a["attrs"]
        raise KeyError(f"array {self.name!r} has no axis {name!r}")

    def extend_axis(self, name, values, bounds=None):
        """Add values to the end of an axis (in order, for a sorted one); an axis with bounds
        takes ``bounds=(start, end)`` for the new values too."""
        old = self.axis(name)
        vals = np.atleast_1d(np.asarray(values))
        conv = (lambda v: v) if old.dtype == object else (lambda v: v.astype(old.dtype))
        vals = conv(vals)
        nb = None
        if bounds is not None:
            b0, b1 = (conv(np.atleast_1d(np.asarray(b))) for b in bounds)
            nb = (_table.values_to_native("start", b0), _table.values_to_native("end", b1))
        self._native.extend_axis(self.name, name, _table.values_to_native(name, vals), nb)
        self._changed(catalog=False, axes=True)


class File:
    """An open Gulfo file: ``f["name"]`` is an array."""

    def __init__(self, native):
        self._native = native
        self._arrays: dict[str, Array] = {}
        self.grid = Grid(native, json.loads(native.grid_info()), native.path)
        self._attrs_json = native.attrs()
        self.attrs = json.loads(self._attrs_json)

    @property
    def path(self) -> str:
        return os.fspath(self._native.path)

    @property
    def identity(self) -> dict:
        """``uuid``, ``generation`` (commits so far), ``created_by`` and ``written_by`` (SPEC §2.4)."""
        return json.loads(self._native.identity())

    @property
    def workers(self) -> int:
        """Threads that decode and encode chunks (see ``open``)."""
        return self._native.workers

    @workers.setter
    def workers(self, n):
        self._native.workers = int(n)

    @property
    def max_memory(self) -> int | None:
        """Bytes of working memory for chunk work to aim for (None: no limit; see ``open``)."""
        return self._native.max_memory

    @max_memory.setter
    def max_memory(self, n):
        self._native.max_memory = None if n is None else int(n)

    @property
    def arrays(self) -> dict[str, Array]:
        for n in self._native.array_names():
            if n not in self._arrays:
                self._arrays[n] = Array(self, n)
        return self._arrays

    def __getitem__(self, name) -> Array:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def __repr__(self):
        return f"gulfo.File({self.path!r}, grid={self.grid!r}, arrays={list(self.arrays)})"

    @property
    def closed(self) -> bool:
        return self._native.closed

    @property
    def io_stats(self) -> dict:
        """The file's reads so far, for benchmarking: ``reads`` (ranges asked for),
        ``requests`` (reads issued after caching and merging: HTTP requests, or reads of a
        local file) and ``bytes`` (bytes those returned). Empty once closed."""
        st = self._native.io_stats()
        return {} if st is None else dict(zip(("reads", "requests", "bytes"), st, strict=True))

    def create_array(self, name, dtype, *, axes=None, chunks, fill_value=None, overview=None, overview_levels=None,
                     overview_decimals="auto", pipelines=None, codec_selection="ranked", attrs=None) -> Array:
        """Define a new array with dims (entry, *axes, *spatial).

        ``axes`` maps each axis's name to its values (or an ``Axis``), in dimension order.
        ``chunks`` is the chunk size along each dimension, entries first. ``fill_value`` marks
        missing values (default: NaN for floats, none otherwise).

        ``overview`` is how cells are combined for the overview levels: "mean", "sum", "min",
        "max", "mode", "nearest" or None (no overviews). ``overview_levels`` is how many levels
        (default: the grid's). ``overview_decimals`` is the decimal places that float means and
        sums are rounded to ("auto": those of the first data written; None: not rounded).

        ``pipelines`` lists the codec pipelines to choose from (SPEC §5; default: a list that
        suits the dtype). ``codec_selection`` is "ranked" (estimate their sizes for
        each chunk and try only the best), "smallest" (try them all) or "first" (always use the
        first). ``attrs`` are the array's attributes (SPEC §2.7)."""
        ax = []
        for aname, spec in dict(axes or {}).items():
            spec = spec if isinstance(spec, Axis) else Axis(spec)
            values = np.asarray(spec.values)
            if values.ndim != 1:
                raise ValueError(f"axis {aname!r} values must be 1-D")
            bounds = None
            if spec.bounds is not None:
                b0, b1 = (np.asarray(b) for b in spec.bounds)
                if values.dtype != object:
                    b0, b1 = b0.astype(values.dtype), b1.astype(values.dtype)
                bounds = (_table.values_to_native("start", b0), _table.values_to_native("end", b1))
            ax.append((aname, _table.values_to_native(aname, values), spec.sorted, bounds,
                       None if spec.attrs is None else json.dumps(spec.attrs)))
        if overview in ("mean", "sum", "mode") and self.grid.type != "regular" and self.grid.is_geographic:
            _warn_geographic(f"{overview} overviews of {name!r}")
        self._native.create_array(name, np.dtype(dtype).name, [int(c) for c in chunks], ax, fill_value, overview, overview_levels,
                                  overview_decimals, None if pipelines is None else json.dumps(pipelines), codec_selection,
                                  json.dumps(attrs or {}))
        return self.arrays[name]

    def _push_attrs(self):
        s = json.dumps(self.attrs)
        if s != self._attrs_json:
            self._native.set_attrs(s)
            self._attrs_json = s

    def set_core_only(self, core_only=True):
        """Use core codec steps only (never pcodec) for what this session writes from now
        on, so that readers without pcodec can read it (SPEC §5)."""
        self._native.set_core_only(bool(core_only))

    def flush(self):
        """Build overviews and commit a footer (the file stays open for writing)."""
        self._push_attrs()
        self._native.flush()

    def space(self) -> dict:
        """Bytes in the file and bytes the committed manifest references."""
        size, live, dead = self._native.space()
        return {"size": size, "live": live, "dead": dead}

    def close(self):
        if not self._native.closed:
            self._push_attrs()
        self._native.close()


def _workers(f: File, workers, max_memory=None) -> File:
    if workers is not None:
        f._native.workers = int(workers)
    if max_memory is not None:
        f._native.max_memory = int(max_memory)
    return f


def _remote_options(path, max_memory, reader_options):
    """``reader_options`` for ``path``: for a URL with ``max_memory``, a smaller cache and
    requests unless given (leaving half of the budget for chunk work)."""
    if max_memory and isinstance(path, str) and path.startswith(("http://", "https://")):
        m = int(max_memory)
        return {"cache": min(128 << 20, m // 4), "max_request": min(8 << 20, max(1 << 20, m // 16)), **(reader_options or {})}
    return reader_options


def open(path, mode="r", *, grids=None, compact_threshold=None, merge_full=False, workers=None,
         max_memory=None, reader_options=None) -> File:
    """Open a file for reading ("r") or appending ("a"). A file that references its grid by
    fingerprint needs ``grids``: a ``Grids``, or what its constructor takes (a grid file, a
    directory of them, a library ``.json``, a mapping, a callable, or a list of those). An append session compacts in
    place on close (merging full chunks only) with ``compact_threshold`` (when the file
    exceeds that multiple of its live bytes) or ``merge_full`` (when a chunk it wrote slices
    into is now full). ``workers`` is the number of threads that decode and encode chunks
    (default: the number of cores, at most 8); files are the same whatever the number.

    ``max_memory`` (bytes) trades speed for a lower peak: fewer threads and items in flight,
    smaller read batches and, for URLs, a smaller cache and requests (unless set in
    ``reader_options``). It covers the work on chunks, estimated from the chunk size; the
    arrays passed to ``write`` and returned by ``read`` come on top (write in windows, read
    into ``out=``), as do the catalog and index pages. One chunk's work is the floor.

    ``path`` may be an http(s) URL, read with range requests (read-only). ``reader_options``
    tunes that reader: ``tail`` (bytes read from the end on open, default 1 MiB), ``gap``
    (ranges closer than this are merged, 64 KiB), ``max_request`` (8 MiB), ``workers``
    (parallel requests, 8), ``cache`` (bytes of ranges kept, 128 MiB), ``timeout``
    (seconds, 30) and ``proxy`` (a URL such as ``http://host:3128`` or ``socks5://host``,
    ``""`` for none, or None, the default, for the one in ``ALL_PROXY``, ``HTTPS_PROXY`` or
    ``HTTP_PROXY``). Grid sources, collection indexes and libraries may be URLs too; grid
    sources take their own ``reader_options`` (``Grids(..., reader_options=)``).

    ``fetch`` hands the requests to another HTTP client (such as a host application's, for
    its proxies, authentication and certificates); ``workers``, ``timeout`` and ``proxy``
    then don't apply. It is called, from any thread, with a list of ``(url, range)`` pairs,
    ``range`` being a ``Range`` header value such as ``"bytes=0-99"`` or ``"bytes=-4096"``, or
    None for the whole resource, and returns a list in the same order with, for each, a
    ``(status, content_range, body)`` tuple (``content_range`` is the ``Content-Range``
    header or None, ``body`` bytes) or an exception. Gulfo checks the statuses and ranges,
    so it can return whatever the server sent. Make the requests of one call concurrently:
    a read sends all the ranges it needs in one call."""
    path = os.fspath(path)
    native = _gulfo.open(path, mode, _resolver(grids), compact_threshold, merge_full,
                         _remote_options(path, max_memory, reader_options))
    return _workers(File(native), workers, max_memory)


open_file = open


def _grid_source(g):
    """The open native object of a ``File``, ``Collection`` or ``Grid``, whose grid is
    resolved already (also when the file references it), else a path; None for anything else."""
    return _native_target(g) if isinstance(g, (File, Collection, Grid, str, os.PathLike)) else None


def create(path, grid=None, *, grid_file=None, cells=None, attrs=None, stream=False, workers=None,
           max_memory=None, uuid=None, core_only=False) -> File:
    """Create a file. ``grid`` is embedded: a ``RegularGrid`` (or any object with ``crs``,
    ``transform``, ``shape``, ``levels`` and ``mask(0)``), an ``IrregularGrid``, or the grid
    of an existing file (a path, ``File`` or ``Grid``). ``grid_file`` instead references the grid of an existing
    file by fingerprint; with ``cells`` (level-0 cell ids of an irregular grid, in storage
    order) the file covers only those cells and has no overview levels. With ``stream``, the
    file is written as a stream (SPEC §7). ``workers`` and ``max_memory`` as in ``open``.
    ``uuid`` (lowercase hyphenated) replaces the file's random UUID, so that tests can write
    identical files. With ``core_only``, the file uses core codec steps only (never pcodec),
    so that readers without pcodec can read all of it (SPEC §5); an irregular grid must then
    use the polygons encoding, and can't be embedded from another file."""
    f = _workers(_create(path, grid, grid_file=grid_file, cells=cells, attrs=attrs, stream=stream, core_only=core_only),
                 workers, max_memory)
    if uuid is not None:
        f._native.set_uuid(str(uuid))
    return f


def _create(path, grid=None, *, grid_file=None, cells=None, attrs=None, stream=False, core_only=False) -> File:
    """The body of ``create``."""
    if (grid is None) == (grid_file is None):
        raise ValueError("give exactly one of grid= or grid_file=")
    if cells is not None and grid_file is None:
        raise ValueError("cells= needs grid_file=")
    a = json.dumps(attrs or {})
    path = os.fspath(path)
    if grid_file is not None:
        gp = _grid_source(grid_file)
        if gp is None:
            raise TypeError("grid_file must be a path, File, Collection or Grid")
        ids = None if cells is None else np.ascontiguousarray(np.atleast_1d(np.asarray(cells)), np.int64)
        return File(_gulfo.create_on_grid(path, gp, True, ids, a, stream, core_only))
    gp = _grid_source(grid)
    if gp is not None:
        return File(_gulfo.create_on_grid(path, gp, False, None, a, stream, core_only))
    if getattr(grid, "type", "regular") == "irregular" and hasattr(grid, "_create"):
        return File(grid._create(path, a, stream, core_only))
    if getattr(grid, "type", "regular") != "regular" or not hasattr(grid, "transform"):
        raise TypeError("grid must be a RegularGrid, an IrregularGrid, or the grid of an existing file")
    m = grid.mask(0) if callable(getattr(grid, "mask", None)) else getattr(grid, "mask", None)
    return File(_gulfo.create_regular(path, _crs_arg(grid.crs), [float(v) for v in grid.transform], tuple(int(s) for s in grid.shape),
                                     None if m is None else np.ascontiguousarray(m, bool), getattr(grid, "levels", None), a, stream,
                                     getattr(grid, "crs_epoch", None), core_only))


def _warn_geographic(what):
    """SPEC §3: areas on a geographic CRS are square degrees, biased toward high latitudes."""
    warnings.warn(f"{what} are weighted by planar areas in square degrees on a geographic CRS, which "
                  "overweights high latitudes; a projected (equal-area) CRS avoids this", stacklevel=3)


def _crs_arg(crs) -> str:
    """A CRS for the bindings: ``AUTHORITY:CODE`` as is, a PROJJSON dict as JSON text."""
    return json.dumps(crs) if isinstance(crs, dict) else str(crs)


def _pyproj_crs(crs):
    """A pyproj CRS from a grid's ``crs`` (a string or a PROJJSON dict)."""
    from pyproj import CRS
    return CRS.from_json_dict(crs) if isinstance(crs, dict) else CRS.from_user_input(crs)


def set_uuid_seed(seed=None):
    """Make the UUIDs of new files reproducible (SPEC §2.4): after ``set_uuid_seed(n)`` the
    files created get the same UUIDs in the same order, so tests write identical files.
    ``set_uuid_seed(None)`` returns to random UUIDs. Affects the calling thread only."""
    _gulfo.set_uuid_seed(None if seed is None else int(seed))


def write_grid(path, grid) -> File:
    """Write a grid-only file, for use as an external grid; returns it open for reading."""
    create(path, grid).close()
    return open(path)


def compact(src, dst=None, *, slack=0.01, merge=True, grids=None, workers=None, max_memory=None,
            spatial_major=False, share_chunks=False) -> dict:
    """Reclaim dead space and merge pending slices: ``merge=True`` merges every chunk with
    slices, ``merge="full"`` only full ones, ``merge=False`` none. In place, or into ``dst``.
    Merged chunks are rebuilt on ``workers`` threads, fewer at a time if needed to stay
    within ``max_memory`` (as in ``open``).

    Copies (with ``dst``) can also write each level's chunks ``spatial_major``, so a time
    series at one place across every entry reads adjacent records, and ``share_chunks``:
    identical chunks of an array level get one record (stream readers can't read the
    result)."""
    m = {True: "all", False: "none", "full": "full"}.get(merge)
    if m is None:
        raise ValueError(f"merge must be True, False or 'full', not {merge!r}")
    before, after, rewritten = _gulfo.compact(os.fspath(src), None if dst is None else os.fspath(dst), float(slack), m,
                                             _resolver(grids), None if workers is None else int(workers),
                                             None if max_memory is None else int(max_memory),
                                             bool(spatial_major), bool(share_chunks))
    return {"size_before": before, "size_after": after, "rewritten": rewritten}


# --------------------------------------------------------------------------------------
# collections
# --------------------------------------------------------------------------------------


class _CollectionArray(_Reads):
    def __init__(self, coll: Collection, name: str):
        self.collection = coll
        self.name = name
        self.meta = json.loads(coll._native.array_meta(name))
        self.dtype = np.dtype(self.meta["dtype"])
        self.fill_value = _fill(self.meta["fill_value"])
        self.levels = self.meta["levels"]
        self.n_entries = self.meta["n_entries"]
        self.member = np.asarray(self.meta["member"], np.int64)  # member index of each entry
        self.local = np.asarray(self.meta["local"], np.int64)  # entry index within that member
        self.catalog = _table.to_polars(coll._native.catalog(name))
        self._ax = [_AxisView(a["name"], _table.values_from_native(coll._native.axis(name, a["name"])), a["sorted"])
                    for a in self.meta["axes"]]

    @property
    def _native(self):
        return self.collection._native

    @property
    def grid(self) -> Grid:
        return self.collection.grid

    def _axes(self):
        return self._ax

    def __repr__(self):
        return f"CollectionArray({self.name!r}, {self.dtype}, shape={self.shape()}, dims={self.dims})"

    def members(self, entries=None, **filters) -> pl.DataFrame:
        """Which member file holds each selected entry: columns ``entry``, ``path`` and
        ``member_entry`` (the entry within that member)."""
        e = self.select(entries, **filters)
        paths = self.collection.members
        return pl.DataFrame({"entry": e, "path": [paths[i] for i in self.member[e]], "member_entry": self.local[e]})


class Collection:
    """Files that share a grid, read as one (SPEC §8): ``c["name"].read(...)``."""

    def __init__(self, native, path=None):
        self._native = native
        self.path = path
        self.grid = Grid(native, json.loads(native.grid_info()), None)
        self.arrays = {n: _CollectionArray(self, n) for n in native.array_names()}

    def __getitem__(self, name):
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        pass

    def close(self):
        pass

    @property
    def members(self) -> list[str]:
        return [os.fspath(p) for p in self._native.member_paths()]

    @property
    def io_stats(self) -> dict:
        """``File.io_stats`` summed over the members opened so far (``files_open``); reads of
        the collection index aren't counted."""
        return dict(zip(("files_open", "reads", "requests", "bytes"), self._native.io_stats(), strict=True))


def open_collection(source, *, grids=None, workers=None, max_memory=None, reader_options=None) -> Collection:
    """A collection from its index (written by ``write_collection_index``; a path or URL
    without glob characters), a glob pattern of member files, or a list of member paths or
    URLs. Its grid, and the grids its members reference, are resolved through ``grids`` (as in
    ``open``); a ``Grids`` given here keeps the collection's grid. ``workers``, ``max_memory``
    and ``reader_options`` apply to each member as in ``open`` (``reader_options`` to the
    index too)."""
    if isinstance(source, (str, os.PathLike)):
        s = os.fspath(source)
        if s.startswith(("http://", "https://")) or not glob.has_magic(s):
            opts = _remote_options(s, max_memory, reader_options)
            return Collection(_gulfo.open_collection(s, _resolver(grids), opts, workers, max_memory), s)
        paths = sorted(glob.glob(s))
    else:
        paths = [os.fspath(p) for p in source]
    if not paths:
        raise FileNotFoundError(f"no member files for {source!r}")
    url = next((p for p in paths if p.startswith(("http://", "https://"))), None)
    opts = _remote_options(url, max_memory, reader_options)
    return Collection(_gulfo.collection_of(paths, _resolver(grids), opts, workers, max_memory))


def write_collection_index(path, members, *, grids=None, attrs=None) -> dict:
    """Write a collection index: a small Gulfo file without arrays of its own. Its manifest
    lists the members (paths relative to the index, footer pointers, entry counts) and, per
    array, the signature, axes and overview levels; BLOBs hold the axis values and the union
    catalog (with ``__member`` and ``__entry`` columns). The grid is referenced by
    fingerprint; ``grids`` is needed if the members reference it too. ``attrs`` (a dict)
    become the index's manifest attrs, which describe the collection in a library; by
    default, the attrs that all members share. Returns the manifest."""
    paths = [os.fspath(p) for p in members]
    a = None if attrs is None else json.dumps(attrs)
    return json.loads(_gulfo.write_collection_index(os.fspath(path), paths, _resolver(grids), a))


# --------------------------------------------------------------------------------------
# analyses
# --------------------------------------------------------------------------------------


class AnalysisOutput(_Reads):
    """An output of an analysis, read like an array: values are computed on read."""

    def __init__(self, analysis: Analysis, name: str):
        self.analysis = analysis
        self.name = name
        native = analysis._native
        self.meta = json.loads(native.array_meta(name))
        self.dtype = np.dtype(self.meta["dtype"])
        self.fill_value = _fill(self.meta["fill_value"])
        self.levels = self.meta["levels"]
        self.n_entries = self.meta["n_entries"]
        self.chunks = tuple(self.meta["chunks"])
        #: The overview method: declared, else inferred (ANALYSIS.md §10).
        self.overview = self.meta["overview"]
        #: Whether reads at the inputs' overview levels are exact without materializing.
        self.exact_from_inputs = self.meta["exact_from_inputs"]
        self.attrs = self.meta["attrs"]
        self.catalog = _table.to_polars(native.catalog(name))
        self.grid = _grid_of(native.grid(name))
        self._ax = [_AxisView(a["name"], _table.values_from_native(native.axis(name, a["name"])), a["sorted"])
                    for a in self.meta["axes"]]

    @property
    def _native(self):
        return self.analysis._native

    def _axes(self):
        return self._ax

    def _check_names(self, names):
        for k in names:
            if k not in self.catalog.columns and k not in self.axis_names:
                step = self._native.removed_by(self.name, k)
                if step:
                    raise KeyError(f"{k!r} is not in the catalog or axes of {self.name!r}: {step} removed it")

    def select(self, entries=None, **filters) -> np.ndarray:
        self._check_names(filters)
        return super().select(entries, **filters)

    def read(self, entries=None, *, prefer="exact", **kw) -> Selection:
        """As ``Array.read``. At overview levels, ``prefer="exact"`` gives the values a
        materialized result's overviews would hold, computing them from level 0 when the
        analysis doesn't keep the overview method and no fresh materialized result exists;
        ``prefer="speed"`` evaluates the analysis on the inputs' overview values, which
        ``is_exact`` tells whether is exact (ANALYSIS.md §10)."""
        self._check_names(k for k in kw if k not in ("cells", "bbox", "window", "level", "out"))
        return super().read(entries, _extra=(prefer,), **kw)

    def is_exact(self, level=0, prefer="exact") -> bool:
        """Whether a read at ``level`` with ``prefer`` gives exact values."""
        return self._native.is_exact(self.name, level, prefer)

    def __repr__(self):
        return f"AnalysisOutput({self.name!r}, {self.dtype}, shape={self.shape()}, dims={self.dims})"


class Analysis:
    """A built analysis (ANALYSIS.md): ``a["output"].read(...)`` computes the selection."""

    def __init__(self, native, path=None):
        self._native = native
        self.path = path
        info = json.loads(native.info())
        #: ``id``, ``description`` and ``attrs``, with templates expanded (ANALYSIS.md §8.2).
        self.id = info["id"]
        self.description = info["description"]
        self.attrs = info["attrs"]
        #: Parameter values, with defaults (dataset parameters as ids).
        self.params = info["params"]
        #: Each input's ``name``, and the ``dataset`` id or ``href`` it was read from.
        self.inputs = info["inputs"]
        self.outputs = {n: AnalysisOutput(self, n) for n in native.output_names()}

    @property
    def hash(self) -> str:
        """The pipeline hash: ``sha256:`` and the SHA-256 of the canonical form. It doesn't
        depend on parameter values."""
        return self._native.hash

    @property
    def title(self) -> str | None:
        return self._native.title

    def __getitem__(self, name):
        return self.outputs[name]

    def __contains__(self, name):
        return name in self.outputs

    def materialize(self, path=None) -> str:
        """Evaluate every output and write them to a Gulfo file at ``path`` (by default the
        library's ``.gulfo-cache/``), whose overviews are built with each output's method;
        exact reads then use it while it is fresh (ANALYSIS.md §11.2). Returns the path."""
        return self._native.materialize(None if path is None else os.fspath(path))

    @property
    def materialized(self) -> bool:
        """Whether a fresh materialized result serves exact reads."""
        return self._native.materialized

    def use_materialized(self, path) -> bool:
        """Use the result materialized at ``path`` for exact reads if it is fresh; returns
        whether it is."""
        return self._native.use_materialized(os.fspath(path))

    def __repr__(self):
        return f"Analysis({list(self.outputs)!r})"


def open_analysis(source=None, *, text=None, params=None, grids=None, library=None, base=None) -> Analysis:
    """Build an analysis from a YAML or JSON document: a path (``source``), a dict, or the
    document ``text`` (YAML or JSON). Inputs' ``href`` paths are relative to the document's
    directory (``base`` for a dict or text, by default the working directory); ``dataset``
    ids are looked up in ``library`` (a ``Library`` or its location). ``params`` (a dict)
    set the analysis parameters. Grids are found through ``grids``, by default the library.
    Invalid analyses raise ``AnalysisError``."""
    if isinstance(library, (str, os.PathLike)):
        library = open_library(library)
    path = None
    if text is not None:
        if source is not None:
            raise TypeError("give source or text, not both")
        is_json = text.lstrip().startswith("{")
    elif isinstance(source, dict):
        text, is_json = json.dumps(source), True
    elif source is not None:
        path = os.fspath(source)
        with builtins.open(path, encoding="utf-8") as f:
            text = f.read()
        is_json = path.endswith(".json")
        if base is None:
            base = os.path.dirname(os.path.abspath(path))
    else:
        raise TypeError("open_analysis needs a source or text")
    if grids is None and library is not None:
        grids = library
    native = _gulfo.open_analysis(text, is_json, os.fspath(base or os.getcwd()),
                                  None if params is None else json.dumps(params), _resolver(grids),
                                  None if library is None else library._native)
    return Analysis(native, path)


# --------------------------------------------------------------------------------------
# crosswalks
# --------------------------------------------------------------------------------------

METHODS = ("mean", "sum", "min", "max", "count", "mode")


def _grid_of(native) -> Grid:
    return Grid(native, json.loads(native.grid_info()), None)


def _check_same_crs(a, b):
    """Raise ValueError unless CRS strings ``a`` and ``b`` are equal or, by pyproj, the same CRS."""
    if a == b:
        return
    try:
        import pyproj  # noqa: F401
    except ImportError:
        raise ValueError(f"grids have different CRS strings ({a}, {b}); install pyproj to compare them") from None
    if _pyproj_crs(a) != _pyproj_crs(b):
        raise ValueError(f"grids are in different CRSs ({a}, {b})")


class Crosswalk:
    """Pairs of overlapping cells of a ``source`` and a ``target`` grid (SPEC §1.7, §3.8):
    ``overlay`` (irregular → irregular) and ``zones`` (regular → irregular) are opened from
    crosswalk files with ``open_crosswalk``; ``resample`` (regular → regular) is derived with
    ``Crosswalk.resample``. Each serves both directions. Crosswalk files are written with
    ``write_crosswalk``."""

    def __init__(self, native):
        self._native = native
        self.kind = native.kind
        self.source = _grid_of(native.source)
        self.target = _grid_of(native.target)

    @classmethod
    def resample(cls, source, target) -> Crosswalk:
        """The crosswalk between two regular grids (of open ``File`` or ``Collection``
        objects, or ``Grid`` objects) in the same CRS: pixel pairs whose rectangles overlap."""
        s, t = _native_target(source), _native_target(target)
        if isinstance(s, str) or isinstance(t, str):
            raise TypeError("resample takes open Files, Collections or Grids")
        _check_same_crs(json.loads(s.grid_info())["crs"], json.loads(t.grid_info())["crs"])
        return cls(_gulfo.resample(s, t, False))

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        pass

    def __repr__(self):
        return f"Crosswalk({self.kind}, {self.source!r} -> {self.target!r})"

    @property
    def pixels(self) -> np.ndarray | None:
        """zones: the number of source pixels in each target cell."""
        return self._native.pixels()

    def table(self) -> pl.DataFrame:
        """overlay: the pairs as cell ids with their intersection area and the fraction of the
        source cell (``source_fraction``) and of the target cell (``target_fraction``) it is."""
        return pl.DataFrame(self._native.table())

    def project(self, values, method="mean", *, fill=None, reverse=False) -> np.ndarray:
        """Project ``values`` from the source grid to the target grid (SPEC §3.9), or from the
        target to the source with ``reverse``. ``values`` has the source's level-0 spatial dims
        last, after any leading dims, or is a ``Selection`` of all cells at level 0. ``fill``
        marks missing data (default: the Selection's fill value; NaN is always missing).

        Methods: ``mean`` (weighted by overlap area), ``sum`` (each value allocated by the
        fraction of its cell that overlaps the target), ``min``, ``max``, ``count`` and
        ``mode`` (the value with the largest overlap area). ``mean`` and ``sum`` return
        float64 with NaN where nothing valid overlaps; ``count`` returns int64; ``min``,
        ``max`` and ``mode`` keep the dtype and use ``fill`` (float64 and NaN for integers
        without a fill value)."""
        if method not in METHODS:
            raise ValueError(f"unknown method {method!r}; use one of {METHODS}")
        if isinstance(values, Selection):
            if values.level != 0 or (values.window is not None and tuple(values.window[0::2]) != (0, 0)):
                raise ValueError("project a selection of all level-0 cells")
            fill = values.fill_value if fill is None else fill
            values = values.data
        values = np.ascontiguousarray(values)
        return self._native.project(values, str(values.dtype), method, fill, reverse)


def open_crosswalk(path, *, grids=None) -> Crosswalk:
    """Open a crosswalk file. ``grids`` (as in ``open``) finds the target grid, and the
    source grid when the file references it."""
    return Crosswalk(_gulfo.open_crosswalk(os.fspath(path), _resolver(grids)))


def _input_grid(x, grids):
    """(grid, file to close or None) for a ``Grid``, an open ``File`` or ``Collection``, or the
    path of a file that embeds or references one."""
    if isinstance(x, Grid):
        return x, None
    if isinstance(x, (File, Collection)):
        return x.grid, None
    f = open(x, grids=grids)
    return f.grid, f


def _overlay_pairs(source: Grid, target: Grid):
    import shapely
    sg, tg = source.geometries(0), target.geometries(0)
    tree = shapely.STRtree(sg)  # cells without geometry aren't indexed
    ti, si = tree.query(tg, predicate="intersects")
    area = np.zeros(len(si))
    step = 1 << 16
    for i in range(0, len(si), step):
        area[i : i + step] = shapely.area(shapely.intersection(sg[si[i : i + step]], tg[ti[i : i + step]]))
    keep = area > 0  # boundary-only touches have no area
    s, t, area = si[keep], ti[keep], area[keep]
    order = np.lexsort((t, s))
    return s[order].astype(np.int32), t[order].astype(np.int32), area[order].astype(np.float64)


def _zones(f: File, source: Grid, target: Grid, chunks, overviews) -> np.ndarray:
    """Write the zone array of a regular → irregular crosswalk into ``f``; return pixels per cell."""
    import shapely
    a, _, c, _, e, ff = source.transform
    h, w = source.shape
    ch, cw = chunks
    arr = f.create_array("zone", "int32", chunks=(1, ch, cw), fill_value=-1, overview="nearest" if overviews else None)
    arr.append({"target": [target.fingerprint]})
    geoms = target.geometries(0)
    xs = c + a * (np.arange(w) + 0.5)
    box = list(target._columns(["xmin", "ymin", "xmax", "ymax"]).values())
    pixels = np.zeros(target.count, np.int64)
    mask = source.mask(0)
    for r0 in range(0, h, ch):
        r1 = min(h, r0 + ch)
        ys = ff + e * (np.arange(r0, r1) + 0.5)
        band = np.full((r1 - r0, w), -1, np.int32)
        cand = target.cells_in_bbox((xs.min(), ys.min(), xs.max(), ys.max()))
        for t in np.sort(cand)[::-1]:  # lowest storage index last, so it wins ties on shared boundaries
            if geoms[t] is None:
                continue
            cols = np.flatnonzero((xs >= box[0][t]) & (xs <= box[2][t]))
            rws = np.flatnonzero((ys >= box[1][t]) & (ys <= box[3][t]))
            if not len(cols) or not len(rws):
                continue
            hit = shapely.intersects_xy(geoms[t], xs[cols][None, :], ys[rws][:, None])
            rr, cc = np.nonzero(hit)
            band[rws[rr], cols[cc]] = t
        if mask is not None:
            band[~mask[r0:r1]] = -1
        pixels += np.bincount(band[band >= 0], minlength=len(pixels))
        arr.write(band[None], entry=0, window_origin=(r0, 0))
    return pixels


def write_crosswalk(path, source, target, *, chunks=(512, 512), overviews=True, attrs=None, grids=None) -> str:
    """Compute the crosswalk from ``source`` to ``target`` and write it as a crosswalk file
    (SPEC §3.8). Each is a ``Grid``, an open ``File`` or ``Collection``, or the path of a file
    that embeds or references a grid (found through ``grids``, as in ``open``).

    - irregular → irregular: an ``overlay`` (pairs of cells and their intersection area);
    - regular → irregular: ``zones`` (the target cell containing each pixel's centre), in
      chunks of ``chunks`` (rows, cols); match the data it will be used with. With
      ``overviews`` (the default), the zone array has ``nearest`` overviews at the source
      grid's default levels, which projections onto zoomed-out pixels read instead of
      sampling level 0.

    The file references the source grid. Each file serves both directions. Regular →
    regular crosswalks aren't stored (``Crosswalk.resample``). Needs shapely (and pyproj
    when the CRS strings differ)."""
    (src, sf), (tgt, tf) = _input_grid(source, grids), _input_grid(target, grids)
    try:
        for g in (src, tgt):
            if g.type == "subset" or not g.fingerprint:
                raise ValueError("crosswalks are between whole grids as written to files")
        _check_same_crs(src.crs, tgt.crs)
        if getattr(src, "is_geographic", False):
            _warn_geographic("the crosswalk's overlap areas")
        if tgt.type == "regular":
            raise TypeError("resample crosswalks aren't stored (use Crosswalk.resample); for irregular → regular, "
                            "write the regular → irregular crosswalk and project with reverse=True")
        if src.type == "regular":
            t = src.transform
            if t[1] or t[3]:
                raise NotImplementedError("crosswalks need north-up (unrotated) regular grids")
        path = os.fspath(path)
        with _create(path, grid_file=src, attrs=attrs) as f:
            if src.type == "irregular":
                s, t, area = _overlay_pairs(src, tgt)
                f._native.set_overlay_crosswalk(tgt.fingerprint, s, t, area)
            else:
                pixels = _zones(f, src, tgt, chunks, overviews)
                f._native.set_zones_crosswalk(tgt.fingerprint, "zone", pixels)
    finally:
        for x in (sf, tf):
            if x is not None:
                x.close()
    return path


# --------------------------------------------------------------------------------------
# libraries
# --------------------------------------------------------------------------------------


def allow_outside_paths(allow: bool = True) -> None:
    """Let collection paths and library hrefs be absolute, have a scheme or host, or lead
    outside the directory of the file that holds them (SPEC §6.3). Off by default; only
    allow it for indexes and libraries you trust."""
    _gulfo.allow_outside_paths(bool(allow))


def set_limits(*, json_bytes: int | None = None, table_bytes: int | None = None,
               chunk_bytes: int | None = None) -> dict:
    """Set the process-wide caps on what a reader decodes from one object of a file (SPEC
    §6.3), so that a hostile file fails instead of exhausting memory: decoded bytes of the
    manifest, a table header or other JSON (``json_bytes``, default 256 MiB), of one table at
    8 bytes per value (``table_bytes``, default 2 GiB), and of one chunk (``chunk_bytes``,
    default 1 GiB). Files over them raise FormatError. None keeps a limit as it is.

    Returns the previous limits as a dict, so ``set_limits(**old)`` restores them."""
    old = _gulfo.set_limits(json_bytes, table_bytes, chunk_bytes)
    return dict(zip(("json_bytes", "table_bytes", "chunk_bytes"), old, strict=True))


def set_chunk_cache(nbytes: int) -> int:
    """Keep up to ``nbytes`` of decoded chunks in memory, shared by every file the process
    reads, so that reads touching the same chunks again (the next cell's series, a map
    panned back) skip fetching and decoding them; 0 (the default) turns the cache off and
    empties it. With the cache on, reads decode whole chunks rather than only the part they
    need, so it suits interactive use more than reads that touch each chunk once. Files open
    for writing don't use it. Returns the previous budget."""
    return _gulfo.set_chunk_cache(int(nbytes))


def chunk_cache_stats() -> dict:
    """The decoded-chunk cache's ``capacity`` and the ``bytes`` and ``chunks`` it holds, with
    the ``hits`` and ``misses`` of its lookups since the process started."""
    return dict(zip(("capacity", "bytes", "chunks", "hits", "misses"), _gulfo.chunk_cache_stats(), strict=True))


def set_lock_wait(wait: bool = True) -> None:
    """Make writers wait for another writer's lock on a file instead of failing at once
    (SPEC §6.2). Off by default."""
    _gulfo.set_lock_wait(bool(wait))


def _bbox_wgs84(crs, bbox):
    """The WGS84 box of ``bbox`` in ``crs`` with pyproj, or None."""
    try:
        from pyproj import CRS, Transformer
        t = Transformer.from_crs(_pyproj_crs(crs), CRS.from_epsg(4326), always_xy=True)
        out = t.transform_bounds(*bbox, densify_pts=21)
    except Exception:  # noqa: BLE001 (no pyproj, or an unknown or local CRS: no WGS84 box)
        return None
    if not all(math.isfinite(v) for v in out):
        return None
    return [round(v, 7) for v in out]


def _json_or_none(v):
    return None if v is None else json.dumps(v)


def build_library(root, *, title=None, description=None, attrs=None, max_distinct=64, facets=None) -> dict:
    """The library record for ``root`` (see ``write_library``), without writing it."""
    return json.loads(_gulfo.build_library(os.fspath(root), title, description, _json_or_none(attrs),
                                          max_distinct, _bbox_wgs84, _json_or_none(facets)))


def write_library(root, *, title=None, description=None, attrs=None, max_distinct=64, facets=None) -> str:
    """Scan ``root`` and write ``root/gulfo-library.json`` (SPEC §8.3). Returns its path.

    Every ``.gulfo`` and ``.gulfoc`` file below ``root`` is listed as a dataset, grid file or
    crosswalk file, with hrefs relative to ``root``. Members of a listed collection index
    appear under it, not separately. A subdirectory that already has a library is linked as
    a child instead of being scanned. Files that aren't readable Gulfo files are listed under
    ``skipped``. Grid records get a WGS84 box when pyproj is installed.

    ``facets`` declares how clients browse the datasets (SPEC §8.3): a list of
    ``{"name", "long_name", "labels", ...}`` dicts. Without it the declarations of the library
    being replaced are kept. Facet names the datasets use but no declaration lists are
    appended by name."""
    return os.fspath(_gulfo.write_library(os.fspath(root), title, description, _json_or_none(attrs),
                                         max_distinct, _bbox_wgs84, _json_or_none(facets)))


class DatasetArray(_Reads):
    """An array of a dataset from ``Library.dataset``, read like a file's array."""

    def __init__(self, dataset: Dataset, name: str):
        self.dataset = dataset
        self.name = name
        native = dataset._native
        self.meta = json.loads(native.array_meta(name))
        self.dtype = np.dtype(self.meta["dtype"])
        self.fill_value = _fill(self.meta["fill_value"])
        self.levels = self.meta["levels"]
        self.n_entries = self.meta["n_entries"]
        self.chunks = tuple(self.meta["chunks"])
        self.overview = self.meta["overview"]
        self.attrs = self.meta["attrs"]
        self.catalog = _table.to_polars(native.catalog(name))
        self.grid = _grid_of(native.grid(name))
        self._ax = [_AxisView(a["name"], _table.values_from_native(native.axis(name, a["name"])), a["sorted"])
                    for a in self.meta["axes"]]

    @property
    def _native(self):
        return self.dataset._native

    def _axes(self):
        return self._ax

    def read(self, entries=None, *, prefer="exact", **kw) -> Selection:
        """As ``Array.read``; ``prefer`` applies to analyses, as in ``AnalysisOutput.read``."""
        return super().read(entries, _extra=(prefer,), **kw)

    def is_exact(self, level=0, prefer="exact") -> bool:
        """Whether a read at ``level`` with ``prefer`` gives exact values (always, but for analyses)."""
        return self._native.is_exact(self.name, level, prefer)

    def __repr__(self):
        return f"DatasetArray({self.name!r}, {self.dtype}, shape={self.shape()}, dims={self.dims})"


class Dataset:
    """A library dataset opened for reading (``Library.dataset``): a file, collection or
    analysis, read from its file or through the library's server. ``ds["array"].read(...)``
    selects as ``Array.read`` does; arrays open on first use."""

    def __init__(self, native):
        self._native = native
        info = json.loads(native.info())
        self.id = info["id"]
        self.title = info["title"]
        #: ``"file"``, ``"collection"`` or ``"analysis"``.
        self.kind = info["kind"]
        self.location = info["location"]
        self.attrs = info["attrs"]
        #: Whether reads go to a Gulfo server.
        self.remote = info["remote"]
        self.array_names = tuple(native.array_names())
        self._arrays: dict[str, DatasetArray] = {}

    def __getitem__(self, name) -> DatasetArray:
        if name not in self._arrays:
            if name not in self.array_names:
                raise KeyError(f"dataset {self.id!r} has no array {name!r}")
            self._arrays[name] = DatasetArray(self, name)
        return self._arrays[name]

    def __contains__(self, name):
        return name in self.array_names

    def __repr__(self):
        where = "server" if self.remote else "file"
        return f"Dataset({self.id!r}, {self.kind}, {where}: {list(self.array_names)!r})"


class Library:
    """A library read from a ``gulfo-library.json`` file or URL. ``datasets``, ``grids``,
    ``crosswalks`` and ``children`` are its records, as in the file; ``href`` makes a
    record's href absolute. A ``Library`` is also a grid source (``grids=library``)."""

    def __init__(self, native, reader_options=None):
        self._native = native
        self._reader_options = reader_options
        self._opened: dict[str, Dataset] = {}
        self.location = os.fspath(native.location)
        self.data = json.loads(native.data())
        self.title = self.data.get("title")
        self.description = self.data.get("description")
        self.datasets = self.data.get("datasets", [])
        self.grids = self.data.get("grids", [])
        self.crosswalks = self.data.get("crosswalks", [])
        self.children = self.data.get("children", [])
        self._kids: dict[str, Library] = {}
        self._resolver = None

    def __repr__(self):
        return (f"Library({self.location!r}: {len(self.datasets)} datasets, {len(self.grids)} grids, "
                f"{len(self.crosswalks)} crosswalks, {len(self.children)} children)")

    @staticmethod
    def _h(rec_or_href) -> str:
        return rec_or_href["href"] if isinstance(rec_or_href, dict) else rec_or_href

    def href(self, rec_or_href) -> str:
        return os.fspath(self._native.href(self._h(rec_or_href)))

    def child(self, rec_or_href) -> Library:
        h = self._h(rec_or_href)
        if h not in self._kids:
            self._kids[h] = Library(self._native.child(h), self._reader_options)
        return self._kids[h]

    def walk(self):
        """This library and every descendant, depth first (fetching children as needed)."""
        yield self
        for c in self.children:
            yield from self.child(c).walk()

    def record(self, href) -> dict:
        """The dataset record with ``href``."""
        for d in self.datasets:
            if d["href"] == href:
                return d
        raise KeyError(href)

    def dataset(self, id) -> Dataset:
        """The dataset with ``id``, here or in a child library, opened once for reading.
        When a Gulfo server serves the library (SERVER.md) reads go through it, which sends
        only the values selected; otherwise they read the file. Use ``open`` for the file
        itself. Analyses with parameters lacking defaults need ``open_analysis``."""
        if id not in self._opened:
            self._opened[id] = Dataset(_gulfo.open_library_dataset(self._native, id, self._grids()._native))
        return self._opened[id]

    def find(self, id) -> tuple[Library, dict] | None:
        """The library holding the dataset record with ``id``, and the record: this library's
        datasets first, then its children in order (SPEC §8.3)."""
        for d in self.datasets:
            if d.get("id") == id:
                return self, d
        for c in self.children:
            if (r := self.child(c).find(id)) is not None:
                return r
        return None

    def grid_href(self, fingerprint) -> str | None:
        """Absolute href of a file holding the grid with ``fingerprint``: this library's grid
        records first, then the children that list it."""
        h = self._native.grid_href(str(fingerprint))
        return None if h is None else os.fspath(h)

    def crosswalks_for(self, fingerprint) -> list[dict]:
        """Crosswalk records with ``fingerprint`` as source or target; each serves both directions."""
        return [x for x in self.crosswalks if fingerprint in (x["source"], x["target"])]

    def _grids(self) -> Grids:
        if self._resolver is None:
            self._resolver = Grids(self, reader_options=self._reader_options)
        return self._resolver

    def open(self, rec_or_href, mode="r", **kw) -> File:
        """Open a dataset, grid or crosswalk file of this library, finding grids through it.
        An analysis record opens as an ``Analysis`` (see ``open_analysis``)."""
        if isinstance(rec_or_href, dict) and rec_or_href.get("kind") == "analysis":
            return self.open_analysis(rec_or_href, **kw)
        kw.setdefault("grids", self._grids())
        return open(self.href(rec_or_href), mode, **kw)

    def open_analysis(self, rec_or_id, params=None, grids=None) -> Analysis:
        """Build the analysis with this id (or record), found here or in a child library:
        a ``for_each`` instance with its matches, and ``params`` for the rest (ANALYSIS.md §8)."""
        id = rec_or_id["id"] if isinstance(rec_or_id, dict) else rec_or_id
        native = _gulfo.open_library_analysis(self._native, id, None if params is None else json.dumps(params),
                                              _resolver(grids if grids is not None else self._grids()))
        found = self.find(id)
        return Analysis(native, None if found is None else found[0].href(found[1]))

    def open_collection(self, rec_or_href, **kw) -> Collection:
        kw.setdefault("grids", self._grids())
        return open_collection(self.href(rec_or_href), **kw)

    def open_crosswalk(self, rec_or_href, **kw) -> Crosswalk:
        kw.setdefault("grids", self._grids())
        return open_crosswalk(self.href(rec_or_href), **kw)

    def stale(self) -> list[dict]:
        """Records (datasets, grids, crosswalks) whose file is gone or has another committed
        footer than recorded: appended to or compacted since the library was written."""
        return json.loads(self._native.stale())


def open_library(location, *, reader_options=None) -> Library:
    """Read a library: a ``gulfo-library.json`` path or URL, or a directory or URL prefix
    (ending in ``/``) that holds one. ``reader_options`` are as in ``open``, for the library,
    its children and ``Library.dataset``; ``{"direct": True}`` reads a server's files
    directly instead of through its API."""
    return Library(_gulfo.open_library(os.fspath(location), reader_options), reader_options)
