"""Files and arrays: create, append, read, overviews, compaction (SPEC §1.2-1.7, §2.4, §4)."""

from __future__ import annotations

import collections
import functools
import itertools
import json
import math
import os
import struct
import threading
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field

import numpy as np
import polars as pl
import pyarrow as pa
import zstandard

from . import codecs, table
from . import container as C
from . import coverage as cov
from .grid import IrregularGrid, RegularGrid, SubsetGrid, aggregate_irregular, aggregate_regular, read_grid

DEFAULT_WORKERS = min(8, os.cpu_count() or 1)  # encoding scales ~2.5-3x on threads, flat past 8
# Peak memory of one item of work, in multiples of the array's raw chunk bytes (measured on
# 15 MB chunks; see ``File._lanes``): decoding a chunk and copying out the part asked for;
# encoding one ("ranked" selection holds several candidates); assembling a chunk from its
# slices then encoding it; one overview tile (four chunks of the level below and their
# validity, freed before the encode).
MEM_DECODE, MEM_ENCODE, MEM_MERGE, MEM_TILE = 3, 8, 8, 8
READ_BATCH = 256  # chunks whose records are fetched together on reads
_pools: dict[int, ThreadPoolExecutor] = {}


def _output(out, idx_lists, dtype, fill_value) -> np.ndarray:
    """The array a read fills: ``out`` checked and set to fill, or a new one."""
    shape = tuple(len(i) for i in idx_lists)
    fill = fill_value if fill_value is not None else 0
    if out is None:
        return np.full(shape, fill, dtype=dtype)
    if out.shape != shape or out.dtype != dtype:
        raise ValueError(f"out must have shape {shape} and dtype {np.dtype(dtype)}, not {out.shape} {out.dtype}")
    out[...] = fill
    return out


def _batches(items, count, cap, size):
    """Consecutive runs of ``items``, each at most ``count`` long and, past its first item,
    at most ``cap`` in total ``size``."""
    batch, total = [], 0
    for it in items:
        n = size(it)
        if batch and (len(batch) == count or total + n > cap):
            yield batch
            batch, total = [], 0
        batch.append(it)
        total += n
    if batch:
        yield batch


def _ix(idx):
    """Index for the cross product of per-axis positions: slices where every axis is a run of
    consecutive positions (a cheap view), else ``np.ix_`` (a gather)."""
    sl = []
    for i in idx:
        if len(i) and i[-1] - i[0] == len(i) - 1 and (len(i) < 3 or np.all(np.diff(i) == 1)):
            sl.append(slice(int(i[0]), int(i[-1]) + 1))
        else:
            return np.ix_(*idx)
    return tuple(sl)


def _pmap(fn, items, workers, ahead=None):
    """``map(fn, items)`` on a thread pool, in order, with at most ``ahead`` (default 4 x
    workers) items in flight: running, queued, or done and not yet consumed. ``items`` is
    consumed lazily in the calling thread (so it may do the I/O). Called from a pool thread
    (e.g. a read inside an overview tile), it runs serially: waiting on the same pool from
    inside it could deadlock."""
    if not workers or workers <= 1 or threading.current_thread().name.startswith("gulfo-pool"):
        yield from map(fn, items)
        return
    pool = _pools.get(workers) or _pools.setdefault(workers, ThreadPoolExecutor(workers, "gulfo-pool"))
    ahead = max(ahead or 4 * workers, workers)
    pending = collections.deque()
    for it in items:
        pending.append(pool.submit(fn, it))
        if len(pending) >= ahead:
            yield pending.popleft().result()
    while pending:
        yield pending.popleft().result()

# --------------------------------------------------------------------------------------
# small helpers
# --------------------------------------------------------------------------------------


def _axis_bytes(name: str, values) -> bytes:
    return table.encode(pa.table({name: pa.array(values)}))


def _axis_values(b: bytes) -> np.ndarray:
    return table.decode(b).column(0).to_numpy(zero_copy_only=False)


def _is_nan(v):
    return isinstance(v, float) and math.isnan(v)


def _copy_refs(obj, reader: C.Reader, writer: C.Writer):
    """Deep-copy a JSON definition, re-writing every referenced BLOB into ``writer``."""
    if isinstance(obj, dict):
        if set(obj) == {"offset", "length"}:
            return writer.write_record(b"BLOB", reader.record(obj))
        return {k: _copy_refs(v, reader, writer) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_copy_refs(v, reader, writer) for v in obj]
    return obj



def _zstd_i8(a: np.ndarray) -> bytes:
    return zstandard.ZstdCompressor(level=9).compress(np.ascontiguousarray(a, "<i8").tobytes())


def _keys(values: np.ndarray) -> list:
    return values.tolist()


# --------------------------------------------------------------------------------------
# axes
# --------------------------------------------------------------------------------------


@dataclass
class Axis:
    """Axis definition for ``create_array``: ``axes={"year": Axis(years)}``. Passing the values
    alone is the same as ``Axis(values)``. ``sorted=None`` detects a strictly increasing axis;
    ``sorted=False`` makes a categorical axis (unique values, looked up by value, appended in
    any order)."""

    values: object
    sorted: bool | None = None


class _AxisState:
    def __init__(self, name, values: np.ndarray, is_sorted: bool, ref=None):
        self.name = name
        self.values = values
        self.sorted = is_sorted
        self.ref = ref
        self._lookup = None

    @staticmethod
    def check(name, values, is_sorted):
        values = np.asarray(values)
        if values.ndim != 1:
            raise ValueError(f"axis {name!r} values must be 1-D")
        increasing = len(values) < 2 or bool((values[1:] > values[:-1]).all())
        if is_sorted is None:
            is_sorted = increasing
        if is_sorted and not increasing:
            raise ValueError(f"sorted axis {name!r} must be strictly increasing")
        if len(set(_keys(values))) != len(values):
            raise ValueError(f"axis {name!r} values must be unique")
        return values, is_sorted

    @property
    def dtype(self):
        return table.type_name(pa.array(self.values).type)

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
            ok = (pos < n) & (self.values[np.minimum(pos, n - 1)] == vals)
        else:
            if self._lookup is None:
                self._lookup = {k: i for i, k in enumerate(_keys(self.values))}
            pos = np.array([self._lookup.get(k, -1) for k in _keys(vals)], np.int64)
            ok = pos >= 0
        if not ok.all():
            raise KeyError(f"{self.name} values not found: {vals[~ok][:5]}")
        return pos.astype(np.int64)

    def extend(self, values):
        values = np.atleast_1d(np.asarray(values))
        if self.values.dtype != object:
            values = values.astype(self.values.dtype)
        new = np.concatenate([self.values, values])
        if self.sorted and not (new[1:] > new[:-1]).all():
            raise ValueError(f"sorted axis {self.name!r} can only be extended with later values")
        if len(set(_keys(new))) != len(new):
            raise ValueError(f"axis {self.name!r} values must stay unique")
        self.values, self.ref, self._lookup = new, None, None


# --------------------------------------------------------------------------------------
# results
# --------------------------------------------------------------------------------------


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


# --------------------------------------------------------------------------------------
# arrays
# --------------------------------------------------------------------------------------


def _spatial_selection(g, level, cells, bbox, window):
    """Spatial index lists for a read: (rows, cols) for regular grids, (cells,) otherwise."""
    win = cell_ids = None
    if isinstance(g, RegularGrid):
        if cells is not None:
            raise ValueError("use window= or bbox= for regular grids")
        h, w = g.spatial_shape(level)
        win = g.window(bbox, level) if bbox is not None else (window or (0, h, 0, w))
        if not (0 <= win[0] <= win[1] <= h and 0 <= win[2] <= win[3] <= w):
            raise ValueError(f"window {win} is outside the level-{level} grid ({h}, {w})")
        return [np.arange(win[0], win[1]), np.arange(win[2], win[3])], win, None
    if cells is not None:
        s = g.index_of(cells, level)
    elif bbox is not None:
        s = g.cells_in_bbox(bbox, level)
    else:
        s = np.arange(g.counts[level])
    cell_ids = g.column_at("id", s) if level == 0 else s
    return [s], None, cell_ids


def _keys_of(coords: np.ndarray, shape) -> np.ndarray:
    """Flat key of page-local chunk coordinates (rows of ``coords``) over ``shape``."""
    if not len(coords):
        return np.zeros(0, np.int64)
    return np.ravel_multi_index(tuple(coords.T.astype(np.intp)), shape).astype(np.int64)


class _Page:
    """Chunk and slice index of one entry chunk at one level (SPEC §4.6).

    ``c``: ``(offset, length)`` per chunk over the page shape (named-axis chunks, spatial
    chunks). ``rows``: slice rows (chunk coords, box start, box shape, offset, length), sorted
    by chunk and in write order within one, with ``keys`` their flat page-local chunk keys.
    Writes go to ``new`` and ``cuts`` (a whole-chunk write drops the chunk's earlier slices)
    and are folded into ``rows`` when the page is next read or committed."""

    def __init__(self, nd, c, rows):
        self.nd, self.c, self.rows = nd, c, rows
        self.keys = self._kshape = None
        self.new: list[tuple] = []
        self.cuts: dict[tuple, int] = {}  # coords -> len(new) at its last whole-chunk write
        self.last: dict[tuple, int] = {}  # coords -> position in new of its last slice
        self.dirty_c = self.dirty_s = False  # chunk / slice part changed since the last commit

    def fit(self, shape):
        """Pad ``c`` when a named axis has grown since the page was written."""
        if self.c.shape[:-1] != shape:
            pad = [(0, s - h) for s, h in zip(shape, self.c.shape[:-1])] + [(0, 0)]
            self.c = np.pad(self.c, pad)
        return self.c

    def _sort(self, shape):
        if self.keys is None or self._kshape != shape:
            k = _keys_of(self.rows[:, 1 : self.nd], shape)
            o = np.argsort(k, kind="stable")
            self.rows, self.keys, self._kshape = self.rows[o], k[o], shape

    def settle(self, shape):
        """Fold this session's slice writes into ``rows``."""
        self.fit(shape)
        if self.new or self.cuts:
            nd = self.nd
            new = np.asarray(self.new, np.int64).reshape(-1, 3 * nd + 2)
            keep_old = np.ones(len(self.rows), bool)
            keep_new = np.ones(len(new), bool)
            if self.cuts:
                cc = np.asarray(list(self.cuts), np.int64).reshape(-1, nd)
                ck = _keys_of(cc[:, 1:], shape)
                cn = np.asarray(list(self.cuts.values()), np.int64)
                o = np.argsort(ck)
                ck, cn = ck[o], cn[o]
                keep_old = ~np.isin(_keys_of(self.rows[:, 1:nd], shape), ck)
                nk = _keys_of(new[:, 1:nd], shape)
                pos = np.minimum(np.searchsorted(ck, nk), len(ck) - 1)
                keep_new = (ck[pos] != nk) | (np.arange(len(new)) >= cn[pos])
            self.rows = np.concatenate([self.rows[keep_old], new[keep_new]])
            self.new, self.cuts, self.last = [], {}, {}
            self.keys = None
        self._sort(shape)

    def get(self, coords, shape) -> np.ndarray:
        """Slice rows of chunk ``coords`` in write order (page must be settled)."""
        k = int(np.ravel_multi_index(coords[1:], shape))
        lo, hi = np.searchsorted(self.keys, [k, k + 1])
        return self.rows[lo:hi]

    def has(self, coords, shape) -> bool:
        n = self.last.get(coords)
        if n is not None and n >= self.cuts.get(coords, 0):
            return True
        if coords in self.cuts:
            return False
        self._sort(shape)  # the rows from before this session's writes
        k = int(np.ravel_multi_index(coords[1:], shape))
        lo, hi = np.searchsorted(self.keys, [k, k + 1])
        return hi > lo

    def set_chunk(self, coords, off, ln):
        self.c[coords[1:]] = (off, ln)
        self.dirty_c = True
        if len(self.rows) or self.new:  # it may drop slices
            self.cuts[coords] = len(self.new)
            self.dirty_s = True

    def add_slice(self, coords, box, shape, off, ln):
        self.last[coords] = len(self.new)
        self.new.append((*coords, *box, *shape, off, ln))
        self.dirty_s = True


class _LevelIndex:
    """One level's chunk and slice indexes: a directory BLOB with one row per entry chunk
    (chunk page ref, slice page ref, named-axis chunk counts) and the pages it points to,
    loaded on demand (SPEC §4.6)."""

    def __init__(self, arr: Array, level: int, ref):
        self.a, self.level, self.ref = arr, level, ref
        self._dir = None
        self.pages: dict[int, _Page] = {}
        self.lock = threading.RLock()  # overview tiles read pages from several threads

    def directory(self) -> np.ndarray:
        if self._dir is None:
            k = self.a._k
            if self.ref:
                raw = zstandard.ZstdDecompressor().decompress(self.a.file._reader.record(self.ref))
                self._dir = np.frombuffer(raw, "<i8").reshape(-1, 4 + k).copy()
            else:
                self._dir = np.zeros((0, 4 + k), np.int64)
        return self._dir

    def shape(self):
        return self.a.n_chunks(self.level)[1:]

    def view(self, es) -> dict[int, _Page]:
        """Pages of entry chunks ``es``, loaded (in one batch of reads) and settled."""
        shape = self.shape()
        with self.lock:
            missing = sorted({int(e) for e in es} - set(self.pages))
            if missing:
                self._load(missing, shape)
            out = {}
            for e in es:
                p = out[int(e)] = self.pages[int(e)]
                p.settle(shape)
            return out

    def page(self, e) -> _Page:
        """One page for writing (not settled)."""
        with self.lock:
            if e not in self.pages:
                self._load([e], self.shape())
            p = self.pages[e]
            p.fit(self.shape())
            return p

    def _load(self, es, shape):
        a, nd, k = self.a, len(self.a.chunks), self.a._k
        d = self.directory()
        want = []
        for e in es:
            row = d[e] if e < len(d) else None
            for j in (0, 2):
                if row is not None and row[j + 1]:
                    want.append((int(row[j]), int(row[j + 1])))
        src = a.file._writer if a.file._writer is not None else a.file._reader
        blobs = dict(zip(want, src.read_many(want))) if want else {}
        dz = zstandard.ZstdDecompressor()
        for e in es:
            row = d[e] if e < len(d) else None
            if row is not None and row[1]:
                raw = dz.decompress(C.unpack_record(blobs[int(row[0]), int(row[1])])[1])
                pshape = (*row[4:].tolist(), *shape[k:])
                c = np.frombuffer(raw, "<u8").reshape(*pshape, 2).copy()
            else:
                c = np.zeros((*shape, 2), np.uint64)
            if row is not None and row[3]:
                raw = dz.decompress(C.unpack_record(blobs[int(row[2]), int(row[3])])[1])
                rows = np.frombuffer(raw, "<i8").reshape(-1, 3 * nd + 2).copy()
            else:
                rows = np.zeros((0, 3 * nd + 2), np.int64)
            self.pages[e] = _Page(nd, c, rows)

    def all(self) -> dict[int, _Page]:
        return self.view(range(self.a.n_chunks(self.level)[0]))

    def commit(self, w: C.Writer, rows=None):
        """Write the dirty pages and a new directory; untouched pages keep their refs.
        Compaction passes the directory ``rows`` (e -> row) it has already written pages for."""
        k = self.a._k
        n_e = self.a.n_chunks(self.level)[0]
        d = np.zeros((n_e, 4 + k), np.int64)
        old = self.directory()[:n_e]
        d[: len(old)] = old
        if rows is None:
            rows = {}
            for e in sorted(e for e, p in self.pages.items() if p.dirty_c or p.dirty_s):
                p = self.pages[e]
                p.settle(self.shape())
                row = d[e] if e < len(old) else np.zeros(4, np.int64)
                keep = [None if dirty or not row[j + 1] else {"offset": int(row[j]), "length": int(row[j + 1])}
                        for j, dirty in ((0, p.dirty_c), (2, p.dirty_s))]
                rows[e] = _write_page(w, p.c, p.rows, k, keep, row[4:])
                p.dirty_c = p.dirty_s = False
        for e, row in rows.items():
            d[e] = row
        self._dir = d
        self.ref = w.write_record(b"BLOB", _zstd_i8(d))
        return self.ref


def _write_page(w: C.Writer, c, rows, k, keep=(None, None), counts=None) -> list:
    """Write a page's chunk index and slice index BLOBs (skipping empty ones, and reusing the
    refs in ``keep``); returns its directory row. A kept chunk index keeps the named-axis
    chunk ``counts`` it was written with."""
    cref, sref = keep
    if cref is not None:
        return [*_pair(cref), *_pair(sref or _write_slices(w, rows)), *counts]
    if cref is None and c[..., 1].any():
        cref = w.write_record(b"BLOB", _zstd_i8(c.astype("<u8").view("<i8")))
    if sref is None:
        sref = _write_slices(w, rows)
    return [*_pair(cref), *_pair(sref), *c.shape[:k]]


def _write_slices(w, rows):
    return w.write_record(b"BLOB", _zstd_i8(rows)) if len(rows) else None


def _pair(r) -> tuple:
    return (r["offset"], r["length"]) if r else (0, 0)


def _wants_decimals(dtype, overview) -> bool:
    """Whether an overview's ``decimals`` applies: float mean or sum overviews (SPEC §1.6)."""
    return np.dtype(dtype).kind == "f" and overview.get("method") in ("mean", "sum") and bool(overview.get("levels"))


class Array:
    def __init__(self, file: File, name: str, meta: dict):
        self.file = file
        self.name = name
        self.id = meta["id"]
        self.dtype = np.dtype(meta["dtype"])
        self.fill_value = C.parse_fill(meta["fill_value"])
        self.chunks = tuple(meta["chunks"])
        self.pipelines = meta.get("pipelines")
        self.codec_selection = meta.get("codec_selection", "ranked")
        self.overview = meta.get("overview") or {"method": None, "levels": 0}
        self.attrs = meta.get("attrs", {})
        self._catalog: pl.DataFrame | None = None
        self._catalog_ref = meta.get("catalog")
        self._index_refs = meta.get("index") or []  # one page directory per level
        self._levels: dict[int, _LevelIndex] = {}
        self._schema_written = bool(meta.get("_schema_written", False))
        self._provisional = False  # default pipelines chosen without a sample (see _ensure_schema)
        self._auto_decimals = False  # overview decimals still to be detected from the first data
        # chunk key (entry and axis chunk coords) -> hull [[lo, hi), ...] of positions written this session
        self._dirty: dict[tuple, list] = {}
        self._sliced: set[tuple] = set()  # (level, chunk coords) given slices this session
        self.axes: list[_AxisState] = []
        for a in meta.get("axes", []):
            vals = a["array"] if "array" in a else \
                _axis_values(file._reader.record(a["values"]))
            self.axes.append(_AxisState(a["name"], vals, a["sorted"], a.get("values")))
        shape = meta.get("shape", [0])
        self.n_entries = shape[0]
        # per entry, the boxes of axis positions holding data (SPEC §2.4, coverage.py)
        self._cov: list[list] = [[] for _ in range(self.n_entries)]
        if meta.get("coverage"):
            raw = zstandard.ZstdDecompressor().decompress(file._reader.record(meta["coverage"]))
            try:
                self._cov = cov.decode(np.frombuffer(raw, "<i8"), self.n_entries, [len(a.values) for a in self.axes])
            except ValueError as e:
                raise C.FormatError(f"array {name!r}: {e}") from None
        self._wrote = None  # whether any chunk or slice exists (lazy; see _has_data)

    # shape ------------------------------------------------------------------------------
    @property
    def grid(self):
        return self.file.grid

    @property
    def axis_names(self) -> tuple:
        return tuple(a.name for a in self.axes)

    def axis(self, name) -> np.ndarray:
        """Values of an axis."""
        return self.axes[self.axis_names.index(name)].values

    @property
    def _k(self):
        return len(self.axes)

    def shape(self, level=0):
        return (self.n_entries, *(len(a.values) for a in self.axes), *self.grid.spatial_shape(level))

    @property
    def dims(self):
        return ("entry", *self.axis_names, *self.grid.spatial_dims)

    @property
    def levels(self):
        return self.overview["levels"]

    def n_chunks(self, level=0):
        return tuple(math.ceil(s / c) for s, c in zip(self.shape(level), self.chunks))

    @property
    def catalog(self) -> pl.DataFrame:
        if self._catalog is None:
            if self._catalog_ref:
                self._catalog = pl.from_arrow(table.decode(self.file._reader.record(self._catalog_ref)))
            else:
                self._catalog = pl.DataFrame()
        return self._catalog

    def __repr__(self):
        return (f"Array({self.name!r}, {self.dtype}, shape={self.shape()}, chunks={self.chunks}, "
                f"dims={self.dims}, overview levels={self.levels})")

    # chunk index ------------------------------------------------------------------------
    def _level(self, level) -> _LevelIndex:
        if level not in self._levels:
            ref = self._index_refs[level] if level < len(self._index_refs) else None
            self._levels[level] = _LevelIndex(self, level, ref)
        return self._levels[level]

    def index(self, level) -> np.ndarray:
        """The whole chunk index of a level, ``(offset, length)`` over the chunk grid (a copy,
        assembled from every page; reads load only the pages they need)."""
        out = np.zeros((*self.n_chunks(level), 2), np.uint64)
        for e, p in self._level(level).all().items():
            out[e] = p.c
        return out

    def chunk_bounds(self, coords, level):
        """Chunk extent. Spatial edge chunks are trimmed to the grid; the entry axis and the
        named axes can grow, so their chunks always have the full chunk size (SPEC §2.3, §4.1)."""
        shp = self.shape(level)
        b = [(c * s, min((c + 1) * s, n)) for c, s, n in zip(coords, self.chunks, shp)]
        for axis in range(1 + self._k):
            b[axis] = (coords[axis] * self.chunks[axis], (coords[axis] + 1) * self.chunks[axis])
        return tuple(b)

    def slice_rows(self, level) -> np.ndarray:
        """Pending slices of a level as rows (chunk coords, box start, box shape, offset,
        length), by chunk and in write order within one (SPEC §4.2, §4.6). Empty once every
        chunk is merged."""
        pages = self._level(level).all().values()
        nd = len(self.chunks)
        return np.concatenate([p.rows for p in pages]) if pages else np.zeros((0, 3 * nd + 2), np.int64)

    def slices(self, level) -> dict:
        """``slice_rows`` as a dict: chunk coords -> [(offset, length, box_start, box_shape)]."""
        nd, d = len(self.chunks), {}
        for r in self.slice_rows(level).tolist():
            d.setdefault(tuple(r[:nd]), []).append((r[3 * nd], r[3 * nd + 1], tuple(r[nd : 2 * nd]),
                                                    tuple(r[2 * nd : 3 * nd])))
        return d

    def _chunk_shape(self, coords, level):
        return tuple(b - a for a, b in self.chunk_bounds(coords, level))

    def read_chunk(self, coords, level=0) -> np.ndarray:
        coords = tuple(int(c) for c in coords)
        lv = self._level(level)
        p = lv.view([coords[0]])[coords[0]]
        off, ln = p.c[coords[1:]]
        base = self.file._read_record(int(off), int(ln)) if ln else None
        pend = [self.file._read_record(int(o), int(n)) for o, n in p.get(coords, lv.shape())[:, -2:].tolist()]
        return self._assemble(coords, level, base, pend)

    def _assemble(self, coords, level, base, slices) -> np.ndarray:
        """A chunk from its CHNK payload (or fill if None) with SLCE payloads applied in order."""
        if base is not None:
            out = self._decode_chunk(base, coords, level)
            if not slices:
                return out
            out = np.array(out)
        else:
            fill = self.fill_value if self.fill_value is not None else 0
            out = np.full(self._chunk_shape(coords, level), fill, dtype=self.dtype)
        for p in slices:
            aid, lv, cc, bs, bn, pidx, data = C.parse_slice_payload(p)
            if aid != self.id or lv != level or tuple(cc) != tuple(coords):
                raise C.FormatError(f"slice key mismatch at {coords}")
            out[tuple(slice(s, s + n) for s, n in zip(bs, bn))] = \
                codecs.decode(data, self.pipelines[pidx], self.dtype, tuple(bn))
        return out

    def _decode_chunk(self, payload, coords, level, box=None) -> np.ndarray:
        shape = self._chunk_shape(coords, level)
        aid, lv, cc, pidx, data = C.parse_chunk_payload(payload)
        if aid != self.id or lv != level or tuple(cc) != tuple(coords):
            raise C.FormatError(f"chunk key mismatch at {coords}")
        return codecs.decode(data, self.pipelines[pidx], self.dtype, shape, box)

    # reading ------------------------------------------------------------------------------
    def select(self, entries=None, **filters) -> np.ndarray:
        """Entry indexes matching a selection: ints/slices, a polars expression, or column=value(s)."""
        cat = self.catalog.with_row_index("__entry")
        n = self.n_entries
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
                    raise KeyError(f"{k!r} is neither a catalog column nor an axis of {self.name!r}")
                vals = v if isinstance(v, (list, tuple, set, np.ndarray)) else [v]
                sub = sub.filter(pl.col(k).is_in(list(vals)))
            idx = sub["__entry"].to_numpy()
        if len(idx) and (idx.min() < 0 or idx.max() >= n):
            raise IndexError("entry index out of range")
        return np.asarray(idx, dtype=np.int64)

    def read(self, entries=None, *, cells=None, bbox=None, window=None, level=0, out=None, **sel) -> Selection:
        """Read a selection. Keyword ``sel`` names an axis (value(s), an inclusive (lo, hi) range
        on sorted axes, or a slice of positions) or a catalog column (value(s)). Spatial
        selection: ``cells`` (ids, irregular), ``bbox`` (both), ``window`` (row0, row1, col0,
        col1; regular). Overview ``level`` 0..levels.

        ``out`` is an array to read into instead of a new one, e.g. an ``np.memmap`` for a
        selection larger than memory. It must have the selection's shape and the array's dtype."""
        if level > self.levels:
            raise ValueError(f"array {self.name!r} has {self.levels} overview levels")
        names = self.axis_names
        e_idx = self.select(entries, **{k: v for k, v in sel.items() if k not in names})
        a_idx = [a.positions(sel.get(a.name)) for a in self.axes]
        s_idx, win, cell_ids = _spatial_selection(self.grid, level, cells, bbox, window)
        out = _output(out, (e_idx, *a_idx, *s_idx), self.dtype, self.fill_value)
        self._gather([e_idx, *a_idx, *s_idx], level, out)
        return Selection(out, self.catalog[e_idx] if len(self.catalog) else self.catalog,
                         {a.name: a.values[i] for a, i in zip(self.axes, a_idx)}, level, cells=cell_ids,
                         window=win, fill_value=self.fill_value, entries=e_idx)

    def _gather(self, idx_lists, level, out=None, dest=None) -> np.ndarray:
        """Read the cross product of per-axis positions into ``out`` (new, or given and
        already holding fill). ``dest`` optionally maps each axis's positions to positions in
        ``out`` (None per axis: 0, 1, ...)."""
        if out is None:
            out = _output(None, idx_lists, self.dtype, self.fill_value)
        if any(len(i) == 0 for i in idx_lists):
            return out
        dest = dest or [None] * len(idx_lists)
        per_axis = []
        for ax, (idx, to) in enumerate(zip(idx_lists, dest)):
            # group positions by chunk, vectorised: (chunk id, (positions in out, positions in chunk))
            idx = np.asarray(idx, dtype=np.int64)
            cid = idx // self.chunks[ax]
            order = np.argsort(cid, kind="stable")
            ids, starts = np.unique(cid[order], return_index=True)
            per_axis.append([(int(c), (p if to is None else np.asarray(to)[p], idx[p] - int(c) * self.chunks[ax]))
                             for c, p in zip(ids, np.split(order, starts[1:]))])
        lv = self._level(level)
        shape, nd = lv.shape(), len(self.chunks)
        pages = lv.view([c for c, _ in per_axis[0]])
        todo = []
        for combo in itertools.product(*per_axis):
            coords = tuple(c for c, _ in combo)
            p = pages[coords[0]]
            off, ln = p.c[coords[1:]]
            recs = [(int(off), int(ln))] if ln else []
            pend = p.get(coords, shape) if len(p.rows) else ()
            if len(pend):  # only the slices that overlap what is asked for
                lo = np.array([l.min() for _, (_, l) in combo])
                hi = np.array([l.max() + 1 for _, (_, l) in combo])
                bs, bn = pend[:, nd : 2 * nd], pend[:, 2 * nd : 3 * nd]
                hit = ((bs < hi) & (bs + bn > lo)).all(1)
                recs += [tuple(r) for r in pend[hit, -2:].tolist()]
            if recs:
                todo.append((combo, coords, bool(ln), recs))
        src = self.file._writer if self.file._writer is not None else self.file._reader
        f = self.file
        workers, ahead = f._lanes(MEM_DECODE * self._chunk_bytes(), share=1 / 2)
        cap = f.max_memory // 8 if f.max_memory else math.inf  # fetched bytes per batch
        for batch in _batches(todo, READ_BATCH, cap, lambda t: sum(n for _, n in t[3])):
            blobs = iter(src.read_many([r for *_, recs in batch for r in recs]))
            items = [(combo, coords, has_base, [next(blobs) for _ in recs]) for combo, coords, has_base, recs in batch]
            for _ in _pmap(lambda it: self._place(out, level, *it), items, workers, ahead):
                pass
        return out

    def _chunk_bytes(self) -> int:
        return math.prod(self.chunks) * self.dtype.itemsize

    def _place(self, out, level, combo, coords, has_base, records):
        """Decode one chunk's records and copy the part asked for into ``out``; chunks write
        disjoint parts, so this runs on the pool. The chunk itself is never built: ``out``
        starts as fill, the base (if any) is copied in, then each slice's overlap with the
        request, in write order."""
        payloads = [C.unpack_record(r)[1] for r in records]
        pos = [np.asarray(p) for _, (p, _) in combo]  # positions in out, per axis
        loc = [np.asarray(l) for _, (_, l) in combo]  # positions in the chunk, per axis
        if has_base:  # decode only the box around what is asked for
            lo = [int(l.min()) for l in loc]
            box = list(zip(lo, (int(l.max()) + 1 for l in loc)))
            part = self._decode_chunk(payloads.pop(0), coords, level, box)
            out[_ix(pos)] = part[_ix([l - o for l, o in zip(loc, lo)])]
        for p in payloads:
            aid, lv, cc, bs, bn, pidx, data = C.parse_slice_payload(p)
            if aid != self.id or lv != level or tuple(cc) != tuple(coords):
                raise C.FormatError(f"slice key mismatch at {coords}")
            inside = [(l >= b) & (l < b + n) for l, b, n in zip(loc, bs, bn)]
            if not all(m.any() for m in inside):
                continue
            sel = [l[m] - b for l, m, b in zip(loc, inside, bs)]
            lo = [int(q.min()) for q in sel]
            box = codecs.decode(data, self.pipelines[pidx], self.dtype, tuple(bn),
                                list(zip(lo, (int(q.max()) + 1 for q in sel))))
            out[_ix([q[m] for q, m in zip(pos, inside)])] = box[_ix([q - o for q, o in zip(sel, lo)])]

    # writing ------------------------------------------------------------------------------
    def _require_writable(self):
        if self.file._writer is None:
            raise OSError("file is not open for writing")

    def append(self, catalog, data: np.ndarray | None = None):
        """Append entries: ``catalog`` rows (DataFrame or dict) and optionally their data
        with shape (n, *axes, *spatial). Without data, write regions later with ``write``."""
        self._require_writable()
        rows = catalog if isinstance(catalog, pl.DataFrame) else pl.DataFrame(catalog)
        n = len(rows)
        if len(self.catalog) and rows.columns != self.catalog.columns:
            raise ValueError(f"catalog columns {rows.columns} != {self.catalog.columns}")
        clash = set(rows.columns) & set(self.axis_names)
        if clash:
            raise ValueError(f"catalog columns {sorted(clash)} are axes of {self.name!r}")
        if data is not None:
            data = np.asarray(data)
            exp = (n, *self.shape(0)[1:])
            if data.shape != exp:
                raise ValueError(f"data shape {data.shape} != expected {exp}")
        start = self.n_entries
        self._ensure_schema(data)
        self.file._writer.write_record(b"CATL", struct.pack("<HQ", self.id, start) + table.encode(rows))
        self._catalog = pl.concat([self.catalog, rows], how="vertical_relaxed") if len(self.catalog) else rows
        self.n_entries += n
        self._cov.extend([] for _ in range(n))
        if data is not None:
            self.write(data, entry=start)
        return np.arange(start, start + n)

    def write(self, data: np.ndarray, entry=0, window_origin=(0, 0), **axis_starts):
        """Write a region at level 0. ``axis_starts`` gives the first position along each axis
        (default 0), e.g. ``write(block, entry=3, calendar_year=10)``. Spatial region: full
        extent (irregular) or a window starting at ``window_origin`` (row, col) for regular grids."""
        self._require_writable()
        data = np.asarray(data)
        if data.ndim != len(self.dims):
            raise ValueError(f"data must have dims {self.dims}")
        unknown = set(axis_starts) - set(self.axis_names)
        if unknown:
            raise ValueError(f"unknown axes {sorted(unknown)}; {self.name!r} has {self.axis_names}")
        self._ensure_schema(data)
        a0 = [int(axis_starts.get(n, 0)) for n in self.axis_names]
        start = (entry, *a0, *(window_origin if isinstance(self.grid, RegularGrid) else (0,)))
        if any(s < 0 or s + n > m for s, n, m in zip(start, data.shape, self.shape(0))):
            raise ValueError("region exceeds array bounds (append catalog rows or extend the axis first)")
        if data.size == 0:
            return
        self._write_region(data, start, 0)
        any_data = self._update_coverage(data, start, a0)
        # blocks of fill alone aren't stored (_store), so chunks exist once data has been written
        self._wrote = self._has_data() or any_data
        self._mark_dirty(start[: 1 + self._k], data.shape[: 1 + self._k])

    def _update_coverage(self, data, start, a0):
        """A position (entry and axis positions) holds data if any of its cells has a value
        other than fill or NaN at an unmasked cell. A write of every cell replaces the
        coverage of the positions it wrote; a partial write can only add to it, since cells
        it didn't write may still hold data."""
        from .grid import _valid
        k = self._k
        sp = tuple(range(1 + k, data.ndim))
        has = _valid(data, self.fill_value, self._spatial_mask(data, start, 0)).any(axis=sp)
        whole = not any(start[1 + k :]) and data.shape[1 + k :] == tuple(self.shape(0)[1 + k :])
        region = tuple((s, s + n) for s, n in zip(a0, data.shape[1 : 1 + k]))
        for i in range(data.shape[0]):
            e = start[0] + i
            self._cov[e] = cov.update(self._cov[e], region if whole else None, cov.boxes_of(has[i], a0), k)
        return bool(has.any())

    def _has_data(self) -> bool:
        if self._wrote is None:
            self._wrote = bool(self._level(0).directory()[:, :4].any())
        return self._wrote

    def _mark_dirty(self, start, shape):
        """Record, per (entry, *axes) chunk key, the hull of positions written, so overviews are
        rebuilt for just those positions."""
        ranges = [range(s // c, (s + n - 1) // c + 1) for s, n, c in zip(start, shape, self.chunks)]
        for key in itertools.product(*ranges):
            box = [[max(s, k * c), min(s + n, (k + 1) * c)] for s, n, c, k in zip(start, shape, self.chunks, key)]
            hull = self._dirty.get(key)
            if hull is not None:
                box = [[min(a[0], b[0]), max(a[1], b[1])] for a, b in zip(hull, box)]
            self._dirty[key] = box

    def extend_axis(self, name, values):
        """Append values to an axis: later values for a sorted axis, new unique values for a
        categorical one. Existing chunks stay valid because axis chunks are full size; the new
        positions read as fill until written."""
        self._require_writable()
        if name not in self.axis_names:
            raise ValueError(f"array {self.name!r} has no axis {name!r}")
        self.axes[self.axis_names.index(name)].extend(values)
        self._schema_written = False  # stream readers see a new SCHM with the longer axis
        self._ensure_schema(None)

    def _catalog_or_index(self) -> pl.DataFrame:
        return self.catalog if len(self.catalog) else pl.DataFrame({"entry": np.arange(self.n_entries)})

    def extent(self) -> pl.DataFrame:
        """Catalog plus, per axis, the first and last value with data for each entry (null if
        none): the hull of ``coverage()``, so positions inside it may hold no data. Arrays
        without axes get a boolean ``written`` column."""
        cat = self._catalog_or_index()
        has = np.array([bool(c) for c in self._cov], bool)
        if not self.axes:
            return cat.with_columns(pl.Series("written", has))
        hulls = [cov.hull(c, self._k) or [(0, 1)] * self._k for c in self._cov]
        cols = [pl.Series(f"{a.name}_{suffix}", a.values[np.array([h[j][0] if first else h[j][1] - 1
                                                                    for h in hulls], np.int64)])
                for j, a in enumerate(self.axes) for suffix, first in (("first", True), ("last", False))]
        return cat.with_columns(cols).with_columns(
            [pl.when(pl.Series(has)).then(pl.col(c.name)).otherwise(None) for c in cols])

    def coverage(self, expand=False) -> pl.DataFrame:
        """Which axis positions of each entry hold data (SPEC §2.4), exactly.

        By default one row per box: the catalog columns plus, per axis, the first and last
        value of a run of positions that all hold data, ``<axis>_first`` and ``<axis>_last``.
        An entry has as many rows as boxes, and none if it has no data. With ``expand``, one
        row per position: the catalog columns plus one column per axis. Arrays without axes
        get one row per entry with data either way."""
        cat = self._catalog_or_index()
        k = self._k
        ents, los, his = [], [], []
        for e, boxes in enumerate(self._cov):
            for b in boxes:
                ents.append(e)
                los.append([lo for lo, _ in b])
                his.append([hi for _, hi in b])
        ents = np.array(ents, np.int64)
        los = np.array(los, np.int64).reshape(len(ents), k)
        his = np.array(his, np.int64).reshape(len(ents), k)
        if not expand or not k:
            return cat[ents].with_columns(
                [pl.Series(f"{a.name}_{suffix}", a.values[pos])
                 for j, a in enumerate(self.axes) for suffix, pos in (("first", los[:, j]), ("last", his[:, j] - 1))])
        parts_e, parts_p = [], []
        for e, lo, hi in zip(ents, los, his):
            grid = np.stack(np.meshgrid(*[np.arange(a, b) for a, b in zip(lo, hi)], indexing="ij"), -1).reshape(-1, k)
            parts_e.append(np.full(len(grid), e))
            parts_p.append(grid)
        e_idx = np.concatenate(parts_e) if parts_e else np.zeros(0, np.int64)
        p_idx = np.concatenate(parts_p) if parts_p else np.zeros((0, k), np.int64)
        return cat[e_idx].with_columns([pl.Series(a.name, a.values[p_idx[:, j]]) for j, a in enumerate(self.axes)])

    def _delta_axis(self):
        """Dimension for delta/xor candidates: the sorted axis with the longest chunk."""
        best = None
        for j, a in enumerate(self.axes):
            c = self.chunks[1 + j]
            if a.sorted and c > 1 and (best is None or c > self.chunks[best]):
                best = 1 + j
        return best

    def _ensure_schema(self, sample):
        # Default float pipelines and overview decimals depend on the data (its decimal
        # exponent). If they were chosen without a sample (catalog rows appended first), the
        # first data re-chooses them and a new SCHM replaces the old one, which SPEC §7 allows
        # until the array has chunks.
        fresh = sample is not None and sample.size > 0 and not self._has_data()
        repick = self._provisional and fresh
        redecimals = self._auto_decimals and fresh
        if self._schema_written and not (repick or redecimals):
            return
        s = None
        if sample is not None and sample.dtype.kind == "f":
            flat = np.asarray(sample).ravel()
            s = flat[:: max(1, flat.size // 200_000)]
        changed = not self._schema_written
        if self.pipelines is None or repick:
            chosen = codecs.default_pipelines(self.dtype, axis=self._delta_axis(), sample=s)
            self._provisional = s is None and self.dtype.kind == "f"
            changed |= chosen != self.pipelines
            self.pipelines = chosen
        if self._auto_decimals and s is not None and s.size:
            self._auto_decimals = False
            # null records that no exponent was found, so a reopened file doesn't detect again
            self.overview = {**self.overview, "decimals": codecs.detect_decimal_exponent(s)}
            changed = True
        if not changed:
            return
        for p in self.pipelines:
            codecs.validate(p)
        for a in self.axes:
            if a.ref is None:
                a.ref = self.file._writer.write_record(b"BLOB", _axis_bytes(a.name, a.values))
        self.file._writer.write_record(b"SCHM", C.dumps({"name": self.name, **self._meta(schema_only=True)}))
        self._schema_written = True

    def _spatial_mask(self, block, start, level):
        gm = self.grid.mask(level)
        if gm is None:
            return None
        r0, c0 = start[-2:]
        h, w = block.shape[-2:]
        return gm[r0 : r0 + h, c0 : c0 + w]

    def _valid_mask(self, block, start, level):
        """Validity per value (for overview aggregation)."""
        from .grid import _valid
        return _valid(block, self.fill_value, self._spatial_mask(block, start, level))

    def _apply_mask(self, block, start, level):
        m = self._spatial_mask(block, start, level)
        if m is None or self.fill_value is None or m.all():
            return block
        return np.where(m, block, np.asarray(self.fill_value, dtype=self.dtype))

    def _is_all_fill(self, block):
        fv = self.fill_value
        if fv is None:
            return False
        if _is_nan(fv):
            return block.dtype.kind == "f" and bool(np.isnan(block).all())
        return bool((block == fv).all())

    def _write_region(self, data, start, level):
        """Whole chunks are encoded with every pipeline and written as CHNK records. Parts of
        chunks are written as SLCE records with the first pipeline that applies, without
        reading the chunk; compaction merges them (§4.2). Blocks are encoded on the file's
        worker threads and written in chunk order."""
        workers, ahead = self.file._lanes(MEM_ENCODE * self._chunk_bytes())
        self._store(level, _pmap(self._encode_block, self._blocks(data, start, level), workers, ahead))

    def _blocks(self, data, start, level):
        """The region's part of each chunk it touches: (coords, chunk bounds, box or None if whole, data).

        A region that reaches the current end of the entry axis or a named axis covers the
        chunk there: positions past the end can only read as fill, so the block is padded with
        fill to the full chunk and written whole, as compaction would merge it."""
        ranges = [range(s // c, (s + n - 1) // c + 1) for s, n, c in zip(start, data.shape, self.chunks)]
        ends = self.shape(level)
        fill = self.fill_value if self.fill_value is not None else 0

        for coords in itertools.product(*ranges):
            bounds = self.chunk_bounds(coords, level)
            # intersection of region and chunk, in chunk-local and data-local coordinates
            src, dst, full, padded = [], [], True, False
            for i, ((a, b), s, n) in enumerate(zip(bounds, start, data.shape)):
                lo, hi = max(a, s), min(b, s + n)
                src.append(slice(lo - s, hi - s))
                dst.append(slice(lo - a, hi - a))
                end = min(b, ends[i]) if i <= self._k else b
                full &= lo == a and hi == end
                padded |= end < b
            block = data[tuple(src)]
            if full and padded:
                whole = np.full(tuple(b - a for a, b in bounds), fill, dtype=self.dtype)
                whole[tuple(dst)] = block
                block = whole
            box = None if full else tuple(d.start for d in dst)
            yield coords, level, bounds, box, block

    def _encode_block(self, item):
        """Mask and encode one block from ``_blocks`` (thread-safe)."""
        coords, level, bounds, box, block = item
        block = np.ascontiguousarray(block, dtype=self.dtype)
        origin = tuple(a + (box[i] if box else 0) for i, (a, _) in enumerate(bounds))
        block = self._apply_mask(block, origin, level)
        fill = self._is_all_fill(block)
        if fill and box is None:
            return coords, box, block.shape, fill, None
        return coords, box, block.shape, fill, codecs.encode_best(
            block, self.pipelines, "first" if box else self.codec_selection)

    def _store(self, level, encoded):
        """Write encoded blocks (in the order given) as CHNK or SLCE records."""
        w = self.file._writer
        lv = self._level(level)
        pshape = lv.shape()
        for coords, box, shape, fill, enc in encoded:
            p = lv.page(coords[0])
            if box is None:  # whole chunk: replaces the chunk and its slices
                if fill:
                    p.set_chunk(coords, 0, 0)
                else:
                    r = w.write_record(b"CHNK", C.chunk_payload(self.id, level, coords, *enc))
                    p.set_chunk(coords, r["offset"], r["length"])
                continue
            if fill and not p.c[coords[1:]][1] and not p.has(coords, pshape):
                continue  # nothing stored there yet, and nothing to store
            r = w.write_record(b"SLCE", C.slice_payload(self.id, level, coords, box, shape, *enc))
            p.add_slice(coords, box, shape, r["offset"], r["length"])
            self._sliced.add((level, coords))

    def _filled(self) -> bool:
        """Whether a chunk given slices this session is now full (``_merge_keys``)."""
        nd = len(self.chunks)
        for level, coords in sorted(self._sliced):
            lv = self._level(level)
            rows = lv.view([coords[0]])[coords[0]].get(coords, lv.shape())
            if len(rows) and _covers(rows[:, nd : 2 * nd], rows[:, 2 * nd : 3 * nd], self._chunk_shape(coords, level)):
                return True
        return False

    def build_overviews(self):
        """Recompute overview levels for the positions written in each (entry, *axes) chunk:
        overview slices for part of a chunk, overview chunks for a whole one (§1.6, §4.2).
        Each overview chunk is built from the cells under it at the level below, so memory
        stays at a few chunks however large the grid is."""
        method = self.overview.get("method")
        if not method or not self.levels or not self._dirty:
            self._dirty.clear()
            return
        workers, ahead = self.file._lanes(MEM_TILE * self._chunk_bytes())
        for key in sorted(self._dirty):
            rngs = [np.arange(lo, hi) for lo, hi in self._dirty[key]]
            starts = tuple(int(r[0]) for r in rngs)
            for level in range(1, self.levels + 1):
                tile = functools.partial(self._overview_tile, rngs, starts, level, method)
                for encoded in _pmap(tile, self._overview_tiles(level), workers, ahead):
                    self._store(level, encoded)
        self._dirty.clear()

    def _overview_tiles(self, level):
        """(origin, cells below per spatial dim, sizes) of each overview chunk at ``level``:
        for regular grids the 2x2 block of cells under each cell, for irregular grids the
        cells whose parent is in the chunk."""
        g = self.grid
        if isinstance(g, RegularGrid):
            ch, cw = self.chunks[-2:]
            (H, W), (ph, pw) = g.spatial_shape(level), g.spatial_shape(level - 1)
            for r0, c0 in itertools.product(range(0, H, ch), range(0, W, cw)):
                r1, c1 = min(r0 + ch, H), min(c0 + cw, W)
                yield (r0, c0), (np.arange(2 * r0, min(2 * r1, ph)), np.arange(2 * c0, min(2 * c1, pw))), (r1 - r0, c1 - c0)
            return
        (n,), cw = g.spatial_shape(level), self.chunks[-1]
        parent = g.parent(level)
        order = np.argsort(parent, kind="stable")
        bounds = np.searchsorted(parent[order], np.arange(0, n + cw, cw).clip(max=n))
        for i, c0 in enumerate(range(0, n, cw)):
            yield (c0,), (np.sort(order[bounds[i] : bounds[i + 1]]),), (min(c0 + cw, n) - c0,)

    def _overview_tile(self, rngs, starts, level, method, tile):
        """Aggregate one overview chunk from the level below and encode it (on the pool)."""
        origin, below, size = tile
        g = self.grid
        lead = tuple(map(len, rngs))
        if not all(map(len, below)):  # no cells below (cells with no data at all)
            fill = self.fill_value if self.fill_value is not None else 0
            agg = np.full((*lead, *size), fill, self.dtype)
            return [self._encode_block(b) for b in self._blocks(agg, (*starts, *origin), level)]
        prev = self._gather([*rngs, *below], level - 1)
        decimals = self.overview.get("decimals")
        if isinstance(g, RegularGrid):
            valid = self._valid_mask(prev, (*starts, *(2 * o for o in origin)), level - 1)

            def agg_of(p, v):
                return aggregate_regular(p, v, method, self.fill_value, size, decimals)[0]
        else:
            cells = below[0]
            valid = self._valid_mask(prev, (*starts, 0), level - 1)
            parent, area = g.parent(level)[cells] - origin[0], g.area(level - 1)[cells]

            def agg_of(p, v):
                return aggregate_irregular(p, v, parent, area, size[0], method, self.fill_value, decimals)[0]
        # each output value depends on its own leading position only: aggregating a slab of
        # positions at a time keeps the float64 temporaries small, with the same result
        p2, v2 = prev.reshape(-1, *prev.shape[len(lead):]), valid.reshape(-1, *prev.shape[len(lead):])
        step = max(1, (1 << 20) // math.prod(p2.shape[1:]))
        agg = np.concatenate([agg_of(p2[r : r + step], v2[r : r + step]) for r in range(0, len(p2), step)])
        agg = agg.reshape(*lead, *size)
        del prev, valid, p2, v2  # before the encode, which needs a few chunks of its own
        return [self._encode_block(b) for b in self._blocks(agg, (*starts, *origin), level)]

    def _meta(self, schema_only=False) -> dict:
        m = {
            "id": self.id,
            "dtype": self.dtype.name,
            "fill_value": self.fill_value,
            "dims": list(self.dims),
            "axes": [{"name": a.name, "dtype": a.dtype, "sorted": a.sorted, "values": a.ref} for a in self.axes],
            "chunks": list(self.chunks),
            "pipelines": self.pipelines,
            "codec_selection": self.codec_selection,
            "overview": self.overview,
            "attrs": self.attrs,
        }
        if not schema_only:
            m["shape"] = list(self.shape(0))
        return m

    def _commit_meta(self, w: C.Writer) -> dict:
        # Everything an open needs is written together just before the footer, so a reader
        # can get it with one read of the file's tail (SPEC §2.4). That includes fresh copies
        # of the axis values; earlier SCHM records keep pointing at the earlier copies.
        for a in self.axes:
            a.ref = w.write_record(b"BLOB", _axis_bytes(a.name, a.values))
        m = self._meta()
        m["catalog"] = w.write_record(b"BLOB", table.encode(self.catalog)) if len(self.catalog) else None
        m["coverage"] = w.write_record(b"BLOB", _zstd_i8(cov.encode(self._cov[: self.n_entries], self._k)))
        m["index"] = [self._level(lv).commit(w) for lv in range(self.levels + 1)]
        self._catalog_ref, self._index_refs = m["catalog"], m["index"]
        return m


# --------------------------------------------------------------------------------------
# files
# --------------------------------------------------------------------------------------


class File:
    def __init__(self):
        self.path = None
        self.grid = None
        self.grid_def = None
        self.arrays: dict[str, Array] = {}
        self.attrs = {}
        self._reader: C.Reader | None = None
        self._writer: C.Writer | None = None
        self._grid_reader = None
        self.compact_threshold = None
        self.merge_full = False
        self.workers = DEFAULT_WORKERS  # threads that encode chunks and slices (1: none)
        self.max_memory = None  # bytes of working memory to aim for (None: no limit)
        self._manifest = self._footer = None
        self.crosswalk_def = None  # crosswalk files (SPEC §3.8)

    def __getitem__(self, name) -> Array:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def __repr__(self):
        return f"gulfo_reference.File({self.path!r}, grid={self.grid!r}, arrays={list(self.arrays)})"

    def _read_record(self, off, ln) -> bytes:
        src = self._writer if self._writer is not None else self._reader
        return C.unpack_record(src.read_at(off, ln))[1]

    def _lanes(self, item_bytes, share=1.0) -> tuple[int, int]:
        """(threads, items in flight) for work that holds about ``item_bytes`` per item: the
        file's workers with 4 items each in flight, or, with ``max_memory``, as many items as
        fit in ``share`` of it, at least one (a chunk larger than the budget runs alone)."""
        if self.max_memory is None:
            return self.workers, 4 * self.workers
        n = max(1, min(self.workers, int(self.max_memory * share) // max(item_bytes, 1)))
        return n, n

    @property
    def io_stats(self):
        r = self._reader
        return {"reads": r.reads, "requests": r.requests, "bytes": r.bytes_read} if r else {}

    # creation -----------------------------------------------------------------------------
    def create_array(self, name, dtype, *, axes=None, chunks, fill_value=None, overview=None,
                     overview_levels=None, overview_decimals="auto", pipelines=None, codec_selection="ranked",
                     attrs=None) -> Array:
        """Define a new array with dims (entry, *axes, *spatial). ``axes`` maps axis names to
        values (or ``Axis``), in dimension order; omit it for one map per entry. ``overview``
        is an aggregation method (mean, sum, min, max, mode, nearest) or None.

        For float arrays, ``mean`` and ``sum`` overviews are rounded to ``overview_decimals``
        decimal places (SPEC §1.6). "auto" (the default) uses the decimal places of the first
        data written, if every value has at most 6; None keeps the unrounded results.

        ``pipelines`` overrides the candidate codec pipelines (default: chosen from the dtype
        and the first data written); slices use the first that applies. ``codec_selection``
        is how each chunk picks one: "ranked" (default), "smallest" or "first". A single
        pipeline, or "first", makes compaction faster at some cost in size."""
        if self._writer is None:
            raise OSError("file is not open for writing")
        if name in self.arrays:
            raise ValueError(f"array {name!r} exists")
        axes = dict(axes or {})
        nd = 1 + len(axes) + len(self.grid.spatial_dims)
        if len(chunks) != nd:
            dims = ", ".join(["entry", *axes, *self.grid.spatial_dims])
            raise ValueError(f"chunks must have {nd} values for dims ({dims})")
        if set(axes) & {"entry", *self.grid.spatial_dims}:
            raise ValueError("axis names must differ from 'entry' and the spatial dims")
        if fill_value is None and np.dtype(dtype).kind == "f":
            fill_value = math.nan
        levels = 0
        if overview:
            if overview not in ("mean", "sum", "min", "max", "mode", "nearest"):
                raise ValueError(f"unknown overview method {overview!r}")
            levels = self.grid.levels if overview_levels is None else min(overview_levels, self.grid.levels)
        ax_meta = []
        for aname, spec in axes.items():
            spec = spec if isinstance(spec, Axis) else Axis(spec)
            vals, is_sorted = _AxisState.check(aname, spec.values, spec.sorted)
            ax_meta.append({"name": aname, "sorted": is_sorted, "values": None, "array": vals})
        ov = {"method": overview, "levels": levels}
        auto = isinstance(overview_decimals, str)
        if auto and overview_decimals != "auto":
            raise ValueError(f"overview_decimals must be 'auto', None or an int, not {overview_decimals!r}")
        if not auto and _wants_decimals(dtype, ov):
            if overview_decimals is not None and (isinstance(overview_decimals, bool)
                                                  or not isinstance(overview_decimals, int) or overview_decimals < 0):
                raise ValueError("overview_decimals must be a non-negative int")
            ov["decimals"] = overview_decimals  # None is stored as null: exact results, not "still to detect"
        meta = {"id": len(self.arrays), "dtype": np.dtype(dtype).name, "fill_value": fill_value, "chunks": list(chunks),
                "axes": ax_meta, "pipelines": pipelines, "codec_selection": codec_selection,
                "overview": ov, "attrs": attrs or {}, "shape": [0]}
        a = Array(self, name, meta)
        a._auto_decimals = auto and _wants_decimals(dtype, ov)
        self.arrays[name] = a
        return a

    def flush(self):
        """Build overviews and commit a footer (the file stays open for writing)."""
        w = self._writer
        for a in self.arrays.values():
            a.build_overviews()
        manifest = {
            "format": "gulfo",
            "version": list(C.VERSION),
            "grid": self.grid_def,
            "arrays": {n: a._commit_meta(w) for n, a in self.arrays.items()},
            "attrs": self.attrs,
        }
        if self.crosswalk_def is not None:
            manifest["crosswalk"] = self.crosswalk_def
        self._footer = w.commit(manifest)
        self._manifest = manifest

    def space(self) -> dict:
        """Bytes in the file vs bytes referenced by the committed manifest. The difference is
        dead space left by rewritten chunks and superseded metadata (SPEC §4.2), plus the small
        stream-order GRID/SCHM/CATL records, which the manifest doesn't reference."""
        if self._writer is not None:
            size, man, foot = self._writer.pos, self._manifest, self._footer
        else:
            size = self._reader.size
            info = C.read_manifest(self._reader)
            man, foot = info["manifest"], info["footer"]
        live = C.HEADER_SIZE + foot["length"] + C.TRAILER.size + _sum_refs(man.get("grid")) + _sum_refs(man.get("crosswalk"))
        for name, a in self.arrays.items():
            m = man["arrays"][name]
            live += _sum_refs(m)
            for lv in range(a.levels + 1):
                d = a._level(lv).directory()
                live += int(d[:, 1].sum() + d[:, 3].sum())  # pages
                live += sum(int(p.c[..., 1].sum() + p.rows[:, -1].sum()) for p in a._level(lv).all().values())
        return {"size": size, "live": live, "dead": size - live}

    def close(self):
        if self._writer is not None:
            self.flush()
            sp = self.space() if self.compact_threshold else None
            go = bool(sp and sp["size"] > self.compact_threshold * sp["live"])
            go = go or (self.merge_full and any(a._filled() for a in self.arrays.values()))
            self._writer.close()
            self._writer = None
            if go:
                if self._reader is not None:
                    self._reader.close()
                    self._reader = None
                compact(self.path, merge="full", workers=self.workers, max_memory=self.max_memory,
                        grids=_full_grid(self.grid))  # mid-run: keep slices of unfilled chunks
        if self._reader is not None:
            self._reader.close()
            self._reader = None
        if self._grid_reader is not None:
            self._grid_reader.close()
            self._grid_reader = None


class GridNotFound(LookupError):
    """No grid source has the fingerprint a file references."""


def _full_grid(g):
    return g.grid if isinstance(g, SubsetGrid) else g


def _is_grid(x):
    return isinstance(x, (RegularGrid, IrregularGrid, SubsetGrid))


class Grids:
    """Where to find the grids that files reference by fingerprint (SPEC §1.5, §3.7). Each
    source is tried in order:

    - a grid object (``RegularGrid``/``IrregularGrid``, as read from a file);
    - a path or http(s) URL of a file that embeds a grid;
    - a local directory: its ``*.gulfo`` files are scanned for embedded grids (grid-only files
      first), once per ``Grids`` object;
    - a mapping from fingerprint to any of the above;
    - a callable taking a fingerprint and returning one of the above, or None;
    - a ``gulfo_reference.Library``, or the path or URL of a library (``*.json``), whose grid records
      (and children's) are searched (SPEC §8.3).

    A file found through a mapping or callable that has another fingerprint is an error; a
    path given directly that doesn't match is skipped. ``open_file(..., grids=)`` and
    ``open_collection(..., grids=)`` take a ``Grids`` or anything its constructor takes (one
    source or a list of them)."""

    def __init__(self, *sources):
        self.sources = list(sources)
        self._dirs: dict[str, dict[str, str]] = {}
        self._libs: dict = {}

    @classmethod
    def of(cls, grids) -> Grids:
        if isinstance(grids, Grids):
            return grids
        if grids is None:
            return cls()
        return cls(*grids) if isinstance(grids, (list, tuple)) else cls(grids)

    def resolve(self, fingerprint):
        """(grid, reader to close or None) for ``fingerprint``. Raises GridNotFound."""
        for src in self.sources:
            got = self._try(src, fingerprint)
            if got is not None:
                return got
        raise GridNotFound(f"no grid with fingerprint {fingerprint}: pass grids= (a grid file, a directory "
                           "of them, or a mapping from fingerprint to path or URL)")

    def _try(self, src, fp):
        if hasattr(src, "grid_href"):  # a gulfo_reference.Library (SPEC §8.3)
            target = src.grid_href(fp)
            return None if target is None else self._open(target, fp, strict=True)
        if isinstance(src, (str, os.PathLike)) and os.fspath(src).endswith(".json"):
            from .library import open_library
            key = os.fspath(src)
            if key not in self._libs:
                self._libs[key] = open_library(key)
            return self._try(self._libs[key], fp)
        if _is_grid(src):
            return (src, None) if src.fingerprint == fp else None
        if isinstance(src, dict):
            target = src.get(fp)
            return None if target is None else self._open(target, fp, strict=True)
        if callable(src):
            target = src(fp)
            return None if target is None else self._open(target, fp, strict=True)
        if not C.is_url(src) and os.path.isdir(src):
            target = self._scan(os.fspath(src)).get(fp)
            return None if target is None else self._open(target, fp, strict=True)
        return self._open(src, fp, strict=False)

    def _scan(self, d):
        if d not in self._dirs:
            found, data = {}, {}
            for name in sorted(os.listdir(d)):
                p = os.path.join(d, name)
                if not name.endswith(".gulfo") or not os.path.isfile(p):
                    continue
                try:
                    r = C.open_reader(p)
                except (C.FormatError, OSError):
                    continue
                try:
                    man = C.read_manifest(r)["manifest"]
                except (C.FormatError, OSError):
                    continue
                finally:
                    r.close()
                g = man.get("grid") or {}
                if "type" in g and g.get("fingerprint"):
                    (data if man.get("arrays") else found).setdefault(g["fingerprint"], p)
            self._dirs[d] = {**data, **found}
        return self._dirs[d]

    @staticmethod
    def _open(target, fp, strict):
        if _is_grid(target):
            if target.fingerprint != fp:
                raise C.FormatError(f"grid for {fp} has fingerprint {target.fingerprint}")
            return target, None
        r = C.open_reader(target if C.is_url(target) else os.fspath(target))
        g = C.read_manifest(r)["manifest"]["grid"]
        if "type" not in g or g.get("fingerprint") != fp:
            r.close()
            if strict:
                raise C.FormatError(f"grid file {target} does not have fingerprint {fp}")
            return None
        return read_grid(g, r), r


def _resolve_grid(gdef: dict, reader, grids):
    """The grid of a manifest's (or GRID record's) grid entry: embedded, or a reference
    resolved through ``grids`` (SPEC §1.5). Returns (grid, grid reader to close or None)."""
    if "type" in gdef:
        return read_grid(gdef, reader), None
    full, owned = Grids.of(grids).resolve(gdef["fingerprint"])
    if "cells" not in gdef:
        return full, owned
    idx = np.frombuffer(zstandard.ZstdDecompressor().decompress(reader.record(gdef["cells"])), "<i4")
    try:
        if len(idx) != gdef["count"]:
            raise ValueError(f"{len(idx)} subset cells, count says {gdef['count']}")
        return SubsetGrid(full, idx), owned
    except (ValueError, TypeError) as e:
        if owned is not None:
            owned.close()
        raise C.FormatError(f"bad grid reference: {e}") from None


def create(path, grid: RegularGrid | IrregularGrid | None = None, *, grid_file=None, cells=None, attrs=None,
           workers=None, max_memory=None, stream=False) -> File:
    """Create a file with an embedded ``grid``, or a reference to the grid of ``grid_file``
    (a path or URL of a file that embeds it, or a grid object read from one). A reference
    holds only the grid's fingerprint (SPEC §1.5): readers find the grid through
    ``open_file(..., grids=)``.

    With ``cells`` (level-0 cell ids of an irregular ``grid_file``, in storage order: sort
    them with ``grid.index_of``), the file's arrays cover only those cells and have no
    overview levels.

    ``workers`` is the number of threads that encode chunks (default ``DEFAULT_WORKERS``);
    ``max_memory`` limits them as in ``open_file``.

    With ``stream=True`` the file is written as a stream (SPEC §7): bytes are only ever
    appended, and the header's footer pointer stays zero, so the file can be sent (an HTTP
    response, say) while it is written. Each ``flush`` is a commit point that a reader of a
    cut-off copy can recover. Appending later with ``open_file(path, "a")`` commits
    normally."""
    if (grid is None) == (grid_file is None):
        raise ValueError("give exactly one of grid= or grid_file=")
    if cells is not None and grid_file is None:
        raise ValueError("cells= needs grid_file=")
    if isinstance(grid, SubsetGrid):
        raise TypeError("a cell subset is written with grid_file= and cells=")
    full, owned = None, None
    if grid_file is not None:
        if _is_grid(grid_file):
            full = grid_file
        else:
            gr = C.open_reader(grid_file if C.is_url(grid_file) else os.fspath(grid_file))
            g = C.read_manifest(gr)["manifest"]["grid"]
            if "type" not in g:
                gr.close()
                raise ValueError(f"{grid_file} does not embed a grid")
            full, owned = read_grid(g, gr), gr
        if isinstance(full, SubsetGrid) or not full.fingerprint:
            raise ValueError("grid_file must be a grid as written to a file")
        sub = None
        if cells is not None:
            try:
                if not isinstance(full, IrregularGrid):
                    raise TypeError("cells= needs an irregular grid")
                idx = full.index_of(cells)
                if (np.diff(idx) <= 0).any():
                    raise ValueError("cells must be unique and in the grid's storage order "
                                     "(sort them by grid.index_of(cells))")
                sub = SubsetGrid(full, idx)
            except (ValueError, KeyError, TypeError):
                if owned is not None:
                    owned.close()
                raise
    f = File()
    f.path = os.fspath(path)
    f.workers, f.max_memory = workers or DEFAULT_WORKERS, max_memory
    if os.path.exists(C.journal_path(path)):
        os.remove(C.journal_path(path))  # a journal for a file we are replacing
    f._writer = C.Writer(path, "w", stream=stream)
    f.attrs = attrs or {}
    if grid is not None:
        f.grid_def = _embed_grid(grid, f._writer)
        f.grid = grid
    else:
        f.grid_def = {"fingerprint": full.fingerprint}
        f.grid, f._grid_reader = full, owned
        if sub is not None:
            blob = zstandard.ZstdCompressor(level=9).compress(sub.indexes.astype("<i4").tobytes())
            f.grid_def.update(count=len(sub.indexes), cells=f._writer.write_record(b"BLOB", blob))
            f.grid = sub
    f._writer.write_record(b"GRID", C.dumps(f.grid_def))
    return f


def _embed_grid(grid, w: C.Writer) -> dict:
    if isinstance(grid, IrregularGrid) and grid._reader is not None:
        # a grid read from another file: copy its blobs
        d = _copy_refs(grid._def, grid._reader, w)
        return d
    return grid.write(w)


def write_grid(path, grid) -> File:
    """Write a grid-only file, for use as an external grid (SPEC §1.5)."""
    f = create(path, grid)
    f.close()
    return open_file(path)


def _sum_refs(obj) -> int:
    if isinstance(obj, dict):
        if set(obj) == {"offset", "length"}:
            return obj["length"]
        return sum(_sum_refs(v) for v in obj.values())
    if isinstance(obj, list):
        return sum(_sum_refs(v) for v in obj)
    return 0


def _iter_refs(obj):
    if isinstance(obj, dict):
        if set(obj) == {"offset", "length"}:
            yield obj
            return
        for v in obj.values():
            yield from _iter_refs(v)
    elif isinstance(obj, list):
        for v in obj:
            yield from _iter_refs(v)


def _map_refs(obj, fn):
    if isinstance(obj, dict):
        if set(obj) == {"offset", "length"}:
            return fn(obj)
        return {k: _map_refs(v, fn) for k, v in obj.items()}
    if isinstance(obj, list):
        return [_map_refs(v, fn) for v in obj]
    return obj


def open_file(path, mode="r", *, grids=None, compact_threshold=None, merge_full=False, reader_options=None,
              workers=None, max_memory=None) -> File:
    """Open a path or an http(s) URL (read-only) for reading ("r") or appending ("a").
    A file that references its grid by fingerprint (SPEC §1.5) needs ``grids``: a ``Grids``
    or the sources it takes (a grid file, a directory of them, a mapping from fingerprint
    to path or URL, ...).
    ``reader_options`` go to the HTTP reader (tail, gap, workers). By default compaction is
    explicit (``gulfo_reference.compact``), e.g. once a run is complete. An append session can instead
    compact the file in place on close, merging full chunks only (``merge="full"``): with
    ``merge_full``, when a chunk it wrote slices into is now full (for a run written one year
    per session, when a chunk has all its years); with ``compact_threshold``, when the file
    exceeds that multiple of its live bytes (slices count as live).
    ``workers`` is the number of threads that encode and decode chunks (default
    ``DEFAULT_WORKERS``).

    ``max_memory`` (bytes) trades speed for a lower peak: fewer threads and items in flight,
    smaller read batches and, for URLs, a smaller cache and requests (unless set in
    ``reader_options``). It covers the work on chunks, estimated from the chunk size; the
    arrays passed to ``write`` and returned by ``read`` come on top (write in windows, read
    into ``out=``), as do the catalog and index pages. One chunk's work is the floor."""
    remote = C.is_url(path)
    if remote and mode != "r":
        raise ValueError("remote files are read-only")
    if not remote:
        C.replay_journal(path)  # finish an interrupted in-place compaction
    f = File()
    f.path = path if remote else os.fspath(path)
    f.workers, f.max_memory = workers or DEFAULT_WORKERS, max_memory
    opts = {}
    if remote and max_memory:  # leave half for chunk work
        opts = {"cache": min(128 << 20, max_memory // 4), "max_request": min(8 << 20, max(1 << 20, max_memory // 16))}
    f._reader = C.open_reader(f.path, **{**opts, **(reader_options or {})})
    info = C.read_manifest(f._reader)
    man = info["manifest"]
    f.grid_def = man["grid"]
    f.attrs = man.get("attrs", {})
    f.crosswalk_def = man.get("crosswalk")
    try:
        f.grid, f._grid_reader = _resolve_grid(man["grid"], f._reader, grids)
    except Exception:
        f._reader.close()
        raise
    for name, meta in man["arrays"].items():
        # pipelines are chosen from the first data written; until then the schema is pending
        a = Array(f, name, {**meta, "_schema_written": meta.get("pipelines") is not None})
        if a.levels > f.grid.levels:
            f.close()
            raise C.FormatError(f"array {name!r} has {a.levels} overview levels; its grid has {f.grid.levels}")
        # default float pipelines committed before any data was written were chosen without a sample
        nothing = not a._has_data()
        a._provisional = (a.dtype.kind == "f" and nothing
                          and a.pipelines == codecs.default_pipelines(a.dtype, axis=a._delta_axis()))
        a._auto_decimals = nothing and _wants_decimals(a.dtype, a.overview) and "decimals" not in a.overview
        f.arrays[name] = a
    if mode == "a":
        for a in f.arrays.values():
            _ = a.catalog  # index pages load on demand, through the writer
        f._writer = C.Writer(path, "a")
        f.compact_threshold = compact_threshold
        f.merge_full = merge_full
    elif mode != "r":
        raise ValueError(mode)
    return f


# --------------------------------------------------------------------------------------
# compaction (SPEC §4.3)
# --------------------------------------------------------------------------------------


def _records(reader: C.Reader, end: int):
    """(offset, length, type) of every record up to ``end``; a FOOT's trailer is folded in."""
    pos, out = C.HEADER_SIZE, []
    while pos < end:
        rtype, n, _ = C.RECORD_HEADER.unpack(reader.read_at(pos, C.RECORD_HEADER.size))
        ln = C.RECORD_HEADER.size + n + (C.TRAILER.size if rtype == b"FOOT" else 0)
        out.append((pos, ln, rtype))
        pos += ln
    return out


def _covers(starts, shapes, ext, limit=1 << 20) -> bool:
    """Whether boxes (rows of ``starts`` and ``shapes``) together cover ``[0, ext)``. Each axis
    is cut at the box edges, and the cells between cuts are marked; past ``limit`` cells the
    answer is a conservative False."""
    ext = np.asarray(ext, np.int64)
    lo = np.minimum(starts, ext)
    hi = np.minimum(starts + shapes, ext)
    cuts = [np.unique(np.concatenate([[0, n], lo[:, j], hi[:, j]])) for j, n in enumerate(ext.tolist())]
    if math.prod(len(c) - 1 for c in cuts) > limit:
        return False
    cov = np.zeros([len(c) - 1 for c in cuts], bool)
    for a, b in zip(lo.tolist(), hi.tolist()):
        cov[tuple(slice(int(np.searchsorted(c, x)), int(np.searchsorted(c, y))) for c, x, y in zip(cuts, a, b))] = True
    return bool(cov.all())


def _merge_keys(a: Array, level, e, p: _Page, shape, merge) -> np.ndarray:
    """Page-local keys of the chunks in settled page ``p`` whose slices compaction merges: all
    of them (``merge=True``), none (``False``), or those whose slices cover the whole chunk
    (``"full"``), which normally get no more writes."""
    if not merge or not len(p.rows):
        return np.zeros(0, np.int64)
    keys = np.unique(p.keys)
    if merge is True:
        return keys
    nd = len(a.chunks)
    lo, hi = np.searchsorted(p.keys, keys), np.searchsorted(p.keys, keys, "right")
    full = [_covers(p.rows[i:j, nd : 2 * nd], p.rows[i:j, 2 * nd : 3 * nd],
                    a._chunk_shape((e, *map(int, np.unravel_index(k, shape))), level))
            for k, i, j in zip(keys.tolist(), lo.tolist(), hi.tolist())]
    return keys[np.asarray(full, bool)]


def _plan(s: File, merge) -> dict:
    """Classify records as live or dead. Live: BLOBs the manifest references (except the page
    directories, which are always rewritten), index pages, chunks the pages reference, pending
    slices, and the stream-order GRID/SCHM/CATL records. A chunk that ``merge`` selects
    (``_merge_keys``) is rebuilt, so its old CHNK and its SLCEs count as dead."""
    info = C.read_manifest(s._reader)
    man, foot = info["manifest"], info["footer"]
    end = foot["offset"] + foot["length"] + C.TRAILER.size
    blobs = set()
    blobs |= {r["offset"] for r in _iter_refs(man["grid"])}
    blobs |= {r["offset"] for r in _iter_refs(man.get("crosswalk"))}
    chunks, slices, pages, merge_keys = set(), set(), set(), {}
    for name, a in s.arrays.items():
        m = man["arrays"][name]
        blobs |= {r["offset"] for r in _iter_refs({k: v for k, v in m.items() if k != "index"})}
        for lv in range(a.levels + 1):
            lvi = a._level(lv)
            d = lvi.directory()
            pages |= set(d[d[:, 1] > 0, 0].tolist()) | set(d[d[:, 3] > 0, 2].tolist())
            for e, p in lvi.all().items():
                mk = merge_keys[name, lv, e] = _merge_keys(a, lv, e, p, lvi.shape(), merge)
                flat = p.c.reshape(-1, 2)
                live_chunks = set(flat[flat[:, 1] > 0, 0].tolist())
                if len(mk):
                    base = flat[mk]
                    live_chunks -= set(base[base[:, 1] > 0, 0].tolist())
                slices |= set(p.rows[~np.isin(p.keys, mk), -2].tolist())
                chunks |= live_chunks
    recs = _records(s._reader, end)
    live = [(t in (b"GRID", b"SCHM", b"CATL")) or (t == b"BLOB" and (o in blobs or o in pages))
            or (t == b"CHNK" and o in chunks) or (t == b"SLCE" and o in slices) for o, _, t in recs]
    return {"manifest": man, "recs": recs, "live": live, "end": end, "pages": pages,
            "merge_keys": merge_keys, "pending": any(len(k) for k in merge_keys.values())}


HINT_SLACK = 1.25  # a hinted pipeline is kept unless its bytes per value exceed the hint's by this factor


def _hint(s: File, a: Array, level, p: _Page, coords, merged, shape):
    """For a chunk merged with "ranked" selection: (pipeline index, bytes per value) of the
    chunk before it along the array's time-like axis (``_delta_axis``), if that one is stored
    and not being merged too. Neighbours along time are encoded best by the same pipeline
    almost always, so the merge can skip ranking. Only chunks from before this compaction
    are used, so the output doesn't depend on the order of the workers."""
    j = a._delta_axis()
    if j is None or coords[j] == 0:
        return None
    prev = list(coords[1:])
    prev[j - 1] -= 1
    if int(np.ravel_multi_index(prev, shape)) in merged:
        return None
    off, ln = (int(x) for x in p.c[tuple(prev)])
    if not ln:
        return None
    i = s._reader.read_at(off + C.RECORD_HEADER.size + C.CHUNK_KEY.size + 4 * len(coords), 1)[0]
    if i >= len(a.pipelines):
        return None
    n = math.prod(a._chunk_shape((coords[0], *prev), level))
    return i, ln / n


def _rewrite(s: File, plan: dict, cut: int, w: C.Writer):
    """Write every live record at or after ``cut`` to ``w`` and commit a new manifest. Records
    before ``cut`` stay where they are. Stream order is kept: GRID after its BLOBs, a current
    SCHM (after its axis BLOBs) before the array's chunks; chunks follow in index order."""
    man = plan["manifest"]
    moved: dict[int, dict] = {}

    def remap(r):
        return moved[r["offset"]] if r["offset"] >= cut else r

    def copy(off, ln):
        if off not in moved:
            moved[off] = w.write_raw(s._reader.read_at(off, ln))
        return moved[off]

    by_off = {o: ln for o, ln, _ in plan["recs"]}
    schm_done = set()
    for (off, ln, t), live in zip(plan["recs"], plan["live"]):
        if off < cut or not live or t == b"CHNK" or (t == b"BLOB" and off in plan["pages"]):
            continue  # chunks and index pages are written below
        if t == b"BLOB":
            copy(off, ln)
        elif t == b"CATL":
            w.write_raw(s._reader.read_at(off, ln))
        elif t == b"GRID":
            w.write_record(b"GRID", C.dumps(_map_refs(json.loads(s._reader.record({"offset": off, "length": ln})), remap)))
        elif t == b"SCHM":
            name = json.loads(s._reader.record({"offset": off, "length": ln}))["name"]
            if name in schm_done:
                continue  # superseded by the current schema written below / already
            schm_done.add(name)
            a = s.arrays[name]
            for ax in a.axes:  # the current axis BLOBs may come later in the file
                if ax.ref["offset"] >= cut:
                    copy(ax.ref["offset"], ax.ref["length"])
            meta = _map_refs(a._meta(schema_only=True), remap)
            w.write_record(b"SCHM", C.dumps({"name": name, **meta}))
    # chunks of every level, then the remaining slices, then the metadata an open needs, then
    # the footer (SPEC §2.4). Chunks selected for merging are rebuilt (base + slices, every
    # pipeline) after the copied chunks of their entry chunk (§4.2).
    pages = {}  # (name, level) -> {entry chunk: (chunk array, slice rows, keep chunk ref, keep slice ref)}
    for name, a in s.arrays.items():
        for lv in range(a.levels + 1):
            lvi = a._level(lv)
            out = pages[name, lv] = {}
            for e, p in lvi.all().items():
                c, rows = p.c.copy(), p.rows
                flat = c.reshape(-1, 2)
                merged = plan["merge_keys"][name, lv, e]
                todo = np.flatnonzero((flat[:, 1] > 0) & (flat[:, 0] >= cut))
                todo = todo[~np.isin(todo, merged)]
                for i in todo.tolist():
                    off = int(flat[i, 0])
                    r = copy(off, by_off[off])
                    flat[i] = (r["offset"], r["length"])
                if len(merged):
                    shape = lvi.shape()

                    def reads(e=e, p=p, c=c, merged=merged, shape=shape, lv=lv, a=a):  # this thread, file order per chunk
                        now = set(merged.tolist())
                        for k in merged.tolist():
                            loc = np.unravel_index(k, shape)
                            coords = (e, *map(int, loc))
                            off, ln = c[loc]
                            yield (coords, s._read_record(int(off), int(ln)) if ln else None,
                                   [s._read_record(o, n) for o, n in p.get(coords, shape)[:, -2:].tolist()],
                                   _hint(s, a, lv, p, coords, now, shape))

                    def merge(item, a=a, lv=lv):
                        coords, base, parts, hint = item
                        block = a._assemble(coords, lv, base, parts)
                        if a._is_all_fill(block):
                            return coords, None
                        if hint is not None and a.codec_selection == "ranked":
                            i, per_value = hint
                            try:
                                b = codecs.encode(block, a.pipelines[i])
                                if len(b) <= HINT_SLACK * per_value * block.size:
                                    return coords, (i, b)
                            except codecs.NotApplicable:
                                pass
                        return coords, codecs.encode_best(block, a.pipelines, a.codec_selection)

                    workers, ahead = s._lanes(MEM_MERGE * a._chunk_bytes())
                    for coords, enc in _pmap(merge, reads(), workers, ahead):
                        r = w.write_record(b"CHNK", C.chunk_payload(a.id, lv, coords, *enc)) if enc else None
                        c[coords[1:]] = _pair(r)
                    rows = rows[~np.isin(p.keys, merged)]
                out[e] = (c, rows)
    # then the remaining slices of every level: what is still filling goes last, so the next
    # compaction's tail can start after the chunks written now
    for (name, lv), out in pages.items():
        d = s.arrays[name]._level(lv).directory()
        for e, (c, rows) in out.items():
            p = s.arrays[name]._level(lv).pages[e]
            if len(rows):
                rows = rows.copy()
                for i in np.flatnonzero(rows[:, -2] >= cut).tolist():
                    r = copy(int(rows[i, -2]), int(rows[i, -1]))
                    rows[i, -2:] = _pair(r)
            # a page that is unchanged and before the cut stays where it is
            row = d[e] if e < len(d) else np.zeros(4, np.int64)
            keep_c = {"offset": int(row[0]), "length": int(row[1])} \
                if row[1] and row[0] < cut and np.array_equal(c, p.c) else None
            keep_s = {"offset": int(row[2]), "length": int(row[3])} \
                if row[3] and row[2] < cut and np.array_equal(rows, p.rows) else None
            out[e] = (c, rows, keep_c, keep_s)
    arrays = {}
    for name, a in s.arrays.items():
        src_meta = man["arrays"][name]

        def fresh(r):  # a new copy at the tail, whatever its position before
            return w.write_raw(s._reader.read_at(r["offset"], r["length"]))

        m = dict(src_meta)
        m["axes"] = [{**ax, "values": fresh(ax["values"])} for ax in src_meta["axes"]]
        for key in ("catalog", "coverage"):
            if src_meta.get(key):
                m[key] = fresh(src_meta[key])
        m["index"] = []
        for lv in range(a.levels + 1):
            d = a._level(lv).directory()
            rows = {e: _write_page(w, c, r, a._k, (kc, ks), d[e, 4:] if kc else None)
                    for e, (c, r, kc, ks) in sorted(pages[name, lv].items())}
            m["index"].append(a._level(lv).commit(w, rows))
        arrays[name] = m
    if "crosswalk" in man:
        man = {**man, "crosswalk": _map_refs(man["crosswalk"], remap)}
    w.commit({**man, "grid": _map_refs(man["grid"], remap),
              "arrays": arrays})


def compact(src, dst=None, *, slack=0.01, merge=True, workers=None, max_memory=None, grids=None) -> dict:
    """Reclaim dead space (SPEC §4.3) and merge pending slices into single chunk records
    (§4.2): ``merge=True`` (the default) merges every chunk that has slices, for when a run is
    complete; ``merge="full"`` only chunks whose slices cover the whole chunk, for compacting
    in the middle of a run (chunks still filling keep their slices, so each chunk is merged
    once); ``merge=False`` none.

    ``compact(path)`` works in place and rewrites only the tail of the file: everything from
    the first dead record past ``slack`` (a fraction of the live bytes that may stay dead)
    onward. Live records before that point keep their offsets. The new tail goes to a journal
    first, so an interrupted compaction is finished by the next open. Readers must not have
    the file open meanwhile.

    ``compact(src, dst)`` writes a fully compacted copy to ``dst`` and leaves ``src`` alone;
    use it (then ``os.replace``) when readers may be active.

    Merged chunks are encoded on ``workers`` threads (default ``DEFAULT_WORKERS``), fewer
    if needed to stay within ``max_memory`` (bytes; see ``open_file``). A file that references
    its grid needs ``grids``, as for ``open_file``.

    Returns {"size_before", "size_after", "rewritten"} in bytes."""
    if merge not in (True, False, "full"):
        raise ValueError(f"merge must be True, False or 'full', not {merge!r}")
    C.replay_journal(src)
    s = open_file(src, grids=grids, workers=workers, max_memory=max_memory)
    try:
        plan = _plan(s, merge)
        pending = plan["pending"]
        size = s._reader.size
        if dst is not None:
            w = C.Writer(dst, "w")
            cut = C.HEADER_SIZE
        else:
            live_bytes = sum(ln for (_, ln, _), live in zip(plan["recs"], plan["live"]) if live)
            budget, dead, cut, run = slack * live_bytes, 0, None, None
            for (off, ln, _), live in zip(plan["recs"], plan["live"]):
                if live:
                    run = None
                    continue
                run = off if run is None else run  # start of this unbroken run of dead records
                dead += ln
                if dead > budget:
                    cut = run  # dead records right before the cut cost nothing to reclaim
                    break
            if cut is None and pending:  # nothing worth moving, but merged chunks go at the end,
                cut = plan["end"] if run is None else run  # over any dead records ending the file
            if cut is None:
                if plan["end"] < size:
                    with open(src, "r+b") as f:
                        f.truncate(plan["end"])
                return {"size_before": size, "size_after": plan["end"], "rewritten": 0}
            w = C.TailWriter(src, cut)
        _rewrite(s, plan, cut, w)
        after = w.pos
        w.close()
    finally:
        s.close()
    if dst is None:
        C.replay_journal(src, verify=False)  # we have just written it
    return {"size_before": size, "size_after": after, "rewritten": after - cut}
