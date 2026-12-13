"""Files and arrays: create, append, read, overviews, compaction (SPEC §1.2-1.7, §2.4, §4)."""

from __future__ import annotations

import collections
import itertools
import json
import math
import os
import threading
import struct
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field

import numpy as np
import polars as pl
import pyarrow as pa
import zstandard

from . import codecs
from . import container as C
from . import table
from .grid import IrregularGrid, RegularGrid, aggregate_regular, read_grid

DEFAULT_WORKERS = min(8, os.cpu_count() or 1)  # encoding scales ~2.5-3x on threads, flat past 8
_pools: dict[int, ThreadPoolExecutor] = {}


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


def _pmap(fn, items, workers):
    """``map(fn, items)`` on a thread pool, in order, with at most 4 x workers items in flight.
    ``items`` is consumed lazily in the calling thread (so it may do the I/O). Called from a
    pool thread (e.g. a read inside an overview tile), it runs serially: waiting on the same
    pool from inside it could deadlock."""
    if not workers or workers <= 1 or threading.current_thread().name.startswith("weft-pool"):
        yield from map(fn, items)
        return
    pool = _pools.get(workers) or _pools.setdefault(workers, ThreadPoolExecutor(workers, "weft-pool"))
    pending = collections.deque()
    for it in items:
        pending.append(pool.submit(fn, it))
        if len(pending) >= 4 * workers:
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
    cell_ids = g.ids(level)[s] if level == 0 else s
    return [s], None, cell_ids


class Array:
    def __init__(self, file: "File", name: str, meta: dict):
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
        self._index: dict[int, np.ndarray] = {}
        self._index_refs = meta.get("chunk_index", [])
        # pending slices per level: chunk coords -> [(offset, length, box_start, box_shape)], write order
        self._slices: dict[int, dict[tuple, list]] = {}
        self._slice_refs = meta.get("slices") or []
        self._schema_written = bool(meta.get("_schema_written", False))
        # chunk key (entry and axis chunk coords) -> hull [[lo, hi), ...] of positions written this session
        self._dirty: dict[tuple, list] = {}
        self.axes: list[_AxisState] = []
        for a in meta.get("axes", []):
            vals = a["array"] if "array" in a else \
                _axis_values(file._reader.record(a["values"]))
            self.axes.append(_AxisState(a["name"], vals, a["sorted"], a.get("values")))
        k = len(self.axes)
        shape = meta.get("shape", [0])
        self.n_entries = shape[0]
        # axis lengths when the chunk index was committed (the index blob has no shape of its own)
        self._index_axes = shape[1 : 1 + k] if len(shape) > 1 else None
        ke = max(k, 1)  # an array without axes keeps one (0, 1) "written" extent per entry
        if meta.get("extent"):
            raw = zstandard.ZstdDecompressor().decompress(file._reader.record(meta["extent"]))
            self._extent = np.frombuffer(raw, "<i8").reshape(-1, ke, 2).copy()
        else:
            self._extent = np.zeros((self.n_entries, ke, 2), np.int64)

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
    def index(self, level) -> np.ndarray:
        grow = range(1 + self._k)  # the entry axis and every named axis can grow
        if level not in self._index:
            nch = list(self.n_chunks(level))
            if level < len(self._index_refs) and self._index_refs[level]:
                if self._index_axes is not None:
                    for j, n in enumerate(self._index_axes):
                        nch[1 + j] = math.ceil(n / self.chunks[1 + j])
                raw = zstandard.ZstdDecompressor().decompress(self.file._reader.record(self._index_refs[level]))
                idx = np.frombuffer(raw, "<u8").reshape(-1, 2)
                old_e = idx.shape[0] // max(1, int(np.prod(nch[1:])))
                idx = idx.reshape(old_e, *nch[1:], 2).copy()
            else:
                idx = np.zeros((0, *nch[1:], 2), np.uint64)
            self._index[level] = idx
        idx = self._index[level]
        need = self.n_chunks(level)
        for axis in grow:
            if idx.shape[axis] < need[axis]:
                pad_shape = list(idx.shape)
                pad_shape[axis] = need[axis] - idx.shape[axis]
                idx = self._index[level] = np.concatenate([idx, np.zeros(pad_shape, np.uint64)], axis=axis)
        return idx

    def chunk_bounds(self, coords, level):
        """Chunk extent. Spatial edge chunks are trimmed to the grid; the entry axis and the
        named axes can grow, so their chunks always have the full chunk size (SPEC §2.3, §4.1)."""
        shp = self.shape(level)
        b = [(c * s, min((c + 1) * s, n)) for c, s, n in zip(coords, self.chunks, shp)]
        for axis in range(1 + self._k):
            b[axis] = (coords[axis] * self.chunks[axis], (coords[axis] + 1) * self.chunks[axis])
        return tuple(b)

    def slices(self, level) -> dict:
        """Pending slices of level ``level``: chunk coords -> [(offset, length, box_start,
        box_shape)] in write order (SPEC §4.2). Empty once every chunk is merged."""
        if level not in self._slices:
            d = {}
            ref = self._slice_refs[level] if level < len(self._slice_refs) else None
            if ref:
                nd = len(self.chunks)
                raw = zstandard.ZstdDecompressor().decompress(self.file._reader.record(ref))
                for r in np.frombuffer(raw, "<i8").reshape(-1, 3 * nd + 2).tolist():
                    d.setdefault(tuple(r[:nd]), []).append((r[3 * nd], r[3 * nd + 1], tuple(r[nd : 2 * nd]),
                                                            tuple(r[2 * nd : 3 * nd])))
            self._slices[level] = d
        return self._slices[level]

    def _slice_rows(self, level) -> np.ndarray:
        rows = [(*c, *bs, *bn, o, n) for c, items in self.slices(level).items() for o, n, bs, bn in items]
        return np.asarray(rows, np.int64).reshape(-1, 3 * len(self.chunks) + 2)

    def _chunk_shape(self, coords, level):
        return tuple(b - a for a, b in self.chunk_bounds(coords, level))

    def read_chunk(self, coords, level=0) -> np.ndarray:
        coords = tuple(coords)
        off, ln = self.index(level)[coords]
        base = self.file._read_record(int(off), int(ln)) if ln else None
        pend = [self.file._read_record(int(o), int(n)) for o, n, _, _ in self.slices(level).get(coords, ())]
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

    def _decode_chunk(self, payload, coords, level) -> np.ndarray:
        shape = self._chunk_shape(coords, level)
        aid, lv, cc, pidx, data = C.parse_chunk_payload(payload)
        if aid != self.id or lv != level or tuple(cc) != tuple(coords):
            raise C.FormatError(f"chunk key mismatch at {coords}")
        return codecs.decode(data, self.pipelines[pidx], self.dtype, shape)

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

    def read(self, entries=None, *, cells=None, bbox=None, window=None, level=0, **sel) -> Selection:
        """Read a selection. Keyword ``sel`` names an axis (value(s), an inclusive (lo, hi) range
        on sorted axes, or a slice of positions) or a catalog column (value(s)). Spatial
        selection: ``cells`` (ids, irregular), ``bbox`` (both), ``window`` (row0, row1, col0,
        col1; regular). Overview ``level`` 0..levels."""
        if level > self.levels:
            raise ValueError(f"array {self.name!r} has {self.levels} overview levels")
        names = self.axis_names
        e_idx = self.select(entries, **{k: v for k, v in sel.items() if k not in names})
        a_idx = [a.positions(sel.get(a.name)) for a in self.axes]
        s_idx, win, cell_ids = _spatial_selection(self.grid, level, cells, bbox, window)
        out = self._gather([e_idx, *a_idx, *s_idx], level)
        return Selection(out, self.catalog[e_idx] if len(self.catalog) else self.catalog,
                         {a.name: a.values[i] for a, i in zip(self.axes, a_idx)}, level, cells=cell_ids,
                         window=win, fill_value=self.fill_value, entries=e_idx)

    def _gather(self, idx_lists, level) -> np.ndarray:
        fill = self.fill_value if self.fill_value is not None else 0
        out = np.full(tuple(len(i) for i in idx_lists), fill, dtype=self.dtype)
        if out.size == 0:
            return out
        per_axis = []
        for ax, idx in enumerate(idx_lists):
            # group positions by chunk, vectorised: (chunk id, (positions in out, positions in chunk))
            idx = np.asarray(idx, dtype=np.int64)
            cid = idx // self.chunks[ax]
            order = np.argsort(cid, kind="stable")
            ids, starts = np.unique(cid[order], return_index=True)
            per_axis.append([(int(c), (p, idx[p] - int(c) * self.chunks[ax]))
                             for c, p in zip(ids, np.split(order, starts[1:]))])
        idx = self.index(level)
        sl = self.slices(level)
        todo = []
        for combo in itertools.product(*per_axis):
            coords = tuple(c for c, _ in combo)
            off, ln = idx[coords]
            recs = [(int(off), int(ln))] if ln else []
            pend = sl.get(coords)
            if pend:  # only the slices that overlap what is asked for
                span = [(int(l.min()), int(l.max()) + 1) for _, (_, l) in combo]
                recs += [(int(o), int(n)) for o, n, bs, bn in pend
                         if all(s < hi and s + k > lo for s, k, (lo, hi) in zip(bs, bn, span))]
            if recs:
                todo.append((combo, coords, bool(ln), recs))
        src = self.file._writer if self.file._writer is not None else self.file._reader
        for start in range(0, len(todo), 256):  # bounded batches keep memory flat on big reads
            batch = todo[start : start + 256]
            blobs = iter(src.read_many([r for *_, recs in batch for r in recs]))
            items = [(combo, coords, has_base, [next(blobs) for _ in recs]) for combo, coords, has_base, recs in batch]
            for _ in _pmap(lambda it: self._place(out, level, *it), items, self.file.workers):
                pass
        return out

    def _place(self, out, level, combo, coords, has_base, records):
        """Decode one chunk's records and copy the part asked for into ``out``; chunks write
        disjoint parts, so this runs on the pool. The chunk itself is never built: ``out``
        starts as fill, the base (if any) is copied in, then each slice's overlap with the
        request, in write order."""
        payloads = [C.unpack_record(r)[1] for r in records]
        pos = [np.asarray(p) for _, (p, _) in combo]  # positions in out, per axis
        loc = [np.asarray(l) for _, (_, l) in combo]  # positions in the chunk, per axis
        if has_base:
            out[_ix(pos)] = self._decode_chunk(payloads.pop(0), coords, level)[_ix(loc)]
        for p in payloads:
            aid, lv, cc, bs, bn, pidx, data = C.parse_slice_payload(p)
            if aid != self.id or lv != level or tuple(cc) != tuple(coords):
                raise C.FormatError(f"slice key mismatch at {coords}")
            inside = [(l >= b) & (l < b + n) for l, b, n in zip(loc, bs, bn)]
            if not all(m.any() for m in inside):
                continue
            box = codecs.decode(data, self.pipelines[pidx], self.dtype, tuple(bn))
            out[_ix([q[m] for q, m in zip(pos, inside)])] = \
                box[_ix([l[m] - b for l, m, b in zip(loc, inside, bs)])]

    # writing ------------------------------------------------------------------------------
    def _require_writable(self):
        if self.file._writer is None:
            raise IOError("file is not open for writing")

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
        self._extent = np.concatenate([self._extent, np.zeros((n, *self._extent.shape[1:]), np.int64)])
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
        ext = self._extent[entry : entry + data.shape[0]]
        spans = [(s, s + n) for s, n in zip(a0, data.shape[1 : 1 + self._k])] or [(0, 1)]
        for j, (lo, hi) in enumerate(spans):
            e = ext[:, j]
            empty = e[:, 1] == 0
            e[:, 0] = np.where(empty, lo, np.minimum(e[:, 0], lo))
            e[:, 1] = np.maximum(e[:, 1], hi)
        self._mark_dirty(start[: 1 + self._k], data.shape[: 1 + self._k])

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
        for level in range(self.levels + 1):  # load committed indexes before the shape changes
            self.index(level)
        self.axes[self.axis_names.index(name)].extend(values)
        self._schema_written = False  # stream readers see a new SCHM with the longer axis
        self._ensure_schema(None)

    def extent(self) -> pl.DataFrame:
        """Catalog plus, per axis, the first and last value written for each entry (null if
        none). A hull: positions inside it may still be unwritten. Arrays without axes get a
        boolean ``written`` column."""
        ext = self._extent[: self.n_entries]
        has = ext[:, 0, 1] > 0
        cat = self.catalog if len(self.catalog) else pl.DataFrame({"entry": np.arange(self.n_entries)})
        if not self.axes:
            return cat.with_columns(pl.Series("written", has))
        cols = [pl.Series(f"{a.name}_{suffix}", a.values[np.where(has, pos, 0)])
                for j, a in enumerate(self.axes)
                for suffix, pos in (("first", ext[:, j, 0]), ("last", ext[:, j, 1] - 1))]
        return cat.with_columns(cols).with_columns(
            [pl.when(pl.Series(has)).then(pl.col(c.name)).otherwise(None) for c in cols])

    def _delta_axis(self):
        """Dimension for delta/xor candidates: the sorted axis with the longest chunk."""
        best = None
        for j, a in enumerate(self.axes):
            c = self.chunks[1 + j]
            if a.sorted and c > 1 and (best is None or c > self.chunks[best]):
                best = 1 + j
        return best

    def _ensure_schema(self, sample):
        if self._schema_written:
            return
        if self.pipelines is None:
            s = None
            if sample is not None and sample.dtype.kind == "f":
                flat = np.asarray(sample).ravel()
                s = flat[:: max(1, flat.size // 200_000)]
            self.pipelines = codecs.default_pipelines(self.dtype, axis=self._delta_axis(), sample=s)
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
        self._store(level, _pmap(self._encode_block, self._blocks(data, start, level), self.file.workers))

    def _blocks(self, data, start, level):
        """The region's part of each chunk it touches: (coords, chunk bounds, box or None if whole, data)."""
        ranges = [range(s // c, (s + n - 1) // c + 1) for s, n, c in zip(start, data.shape, self.chunks)]

        for coords in itertools.product(*ranges):
            bounds = self.chunk_bounds(coords, level)
            # intersection of region and chunk, in chunk-local and data-local coordinates
            src, dst, full = [], [], True
            for (a, b), s, n in zip(bounds, start, data.shape):
                lo, hi = max(a, s), min(b, s + n)
                src.append(slice(lo - s, hi - s))
                dst.append(slice(lo - a, hi - a))
                full &= lo == a and hi == b
            box = None if full else tuple(d.start for d in dst)
            yield coords, level, bounds, box, data[tuple(src)]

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
        idx = self.index(level)
        sl = self.slices(level)
        for coords, box, shape, fill, enc in encoded:
            if box is None:  # whole chunk: replaces the chunk and its slices
                sl.pop(coords, None)
                if fill:
                    idx[coords] = (0, 0)
                else:
                    r = w.write_record(b"CHNK", C.chunk_payload(self.id, level, coords, *enc))
                    idx[coords] = (r["offset"], r["length"])
                continue
            if fill and not idx[coords][1] and coords not in sl:
                continue  # nothing stored there yet, and nothing to store
            r = w.write_record(b"SLCE", C.slice_payload(self.id, level, coords, box, shape, *enc))
            sl.setdefault(coords, []).append((r["offset"], r["length"], box, shape))

    def build_overviews(self):
        """Recompute overview levels for the positions written in each (entry, *axes) chunk:
        overview slices for part of a chunk, overview chunks for a whole one (§1.7, §4.2)."""
        method = self.overview.get("method")
        if not method or not self.levels or not self._dirty:
            self._dirty.clear()
            return
        ns = len(self.grid.spatial_dims)
        regular = isinstance(self.grid, RegularGrid)
        for key in sorted(self._dirty):
            rngs = [np.arange(lo, hi) for lo, hi in self._dirty[key]]
            starts = tuple(int(r[0]) for r in rngs)
            if regular:
                self._build_overviews_tiled(rngs, starts, method)
                continue
            for level in range(1, self.levels + 1):
                prev = self._gather([*rngs, *[np.arange(n) for n in self.grid.spatial_shape(level - 1)]], level - 1)
                valid = self._valid_mask(prev, (*starts, *[0] * ns), level - 1)
                agg = self._aggregate_rows(prev, valid, level - 1, method)
                self._write_region(agg, (*starts, *[0] * ns), level)
        self._dirty.clear()

    def _aggregate_rows(self, prev, valid, level_from, method):
        """Irregular grids: aggregate each (entry, *axes) row on its own, in fixed blocks of
        rows on the pool. Rows are independent, so the result does not depend on the thread
        count, and the block size depends only on the data shape."""
        lead, n = prev.shape[:-1], prev.shape[-1]
        p2, v2 = prev.reshape(-1, n), valid.reshape(-1, n)
        step = max(1, (1 << 22) // max(n, 1))
        parts = _pmap(lambda r: self.grid.aggregate(p2[r : r + step], v2[r : r + step], level_from,
                                                   method, self.fill_value)[0],
                      range(0, len(p2), step), self.file.workers)
        agg = np.concatenate(list(parts), axis=0)
        return agg.reshape(*lead, agg.shape[-1])

    def _build_overviews_tiled(self, rngs, starts, method):
        """Regular grids: build each overview chunk from the 2x2 block of parent chunks under
        it, so memory stays at a few chunks however large the raster is."""
        ch, cw = self.chunks[-2:]
        for level in range(1, self.levels + 1):
            H, W = self.grid.spatial_shape(level)
            ph, pw = self.grid.spatial_shape(level - 1)

            def tile(rc, level=level, H=H, W=W, ph=ph, pw=pw):
                # reads only level - 1, which is complete; tiles run on the worker threads
                r0, c0 = rc
                r1, c1 = min(r0 + ch, H), min(c0 + cw, W)
                rows = np.arange(2 * r0, min(2 * r1, ph))
                cols = np.arange(2 * c0, min(2 * c1, pw))
                prev = self._gather([*rngs, rows, cols], level - 1)
                valid = self._valid_mask(prev, (*starts, 2 * r0, 2 * c0), level - 1)
                agg, _ = aggregate_regular(prev, valid, method, self.fill_value, (r1 - r0, c1 - c0))
                return [self._encode_block(b) for b in self._blocks(agg, (*starts, r0, c0), level)]

            tiles = itertools.product(range(0, H, ch), range(0, W, cw))
            for encoded in _pmap(tile, tiles, self.file.workers):
                self._store(level, encoded)

    # manifest -----------------------------------------------------------------------------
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

    def _slice_index_refs(self, w: C.Writer) -> list:
        """One slice index BLOB (or null) per level; an empty list if nothing is pending."""
        refs = []
        for lv in range(self.levels + 1):
            rows = self._slice_rows(lv)
            refs.append(w.write_record(b"BLOB", _zstd_i8(rows)) if len(rows) else None)
        return refs if any(refs) else []

    def _commit_meta(self, w: C.Writer) -> dict:
        # Everything an open needs is written together just before the footer, so a reader
        # can get it with one read of the file's tail (SPEC §2.4). That includes fresh copies
        # of the axis values; earlier SCHM records keep pointing at the earlier copies.
        for a in self.axes:
            a.ref = w.write_record(b"BLOB", _axis_bytes(a.name, a.values))
        m = self._meta()
        m["catalog"] = w.write_record(b"BLOB", table.encode(self.catalog)) if len(self.catalog) else None
        m["chunk_index"] = [w.write_record(b"BLOB", _zstd_i8(self.index(lv).astype("<u8").view("<i8")))
                            for lv in range(self.levels + 1)]
        m["extent"] = w.write_record(b"BLOB", _zstd_i8(self._extent[: self.n_entries]))
        m["slices"] = self._slice_index_refs(w)
        if not m["slices"]:
            del m["slices"]
        self._catalog_ref, self._index_refs = m["catalog"], m["chunk_index"]
        self._slice_refs = m.get("slices", [])
        self._index_axes = [len(a.values) for a in self.axes]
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
        self.workers = DEFAULT_WORKERS  # threads that encode chunks and slices (1: none)
        self._manifest = self._footer = None

    def __getitem__(self, name) -> Array:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def __repr__(self):
        return f"weft.File({self.path!r}, grid={self.grid!r}, arrays={list(self.arrays)})"

    def _read_record(self, off, ln) -> bytes:
        src = self._writer if self._writer is not None else self._reader
        return C.unpack_record(src.read_at(off, ln))[1]

    @property
    def io_stats(self):
        r = self._reader
        return {"reads": r.reads, "requests": r.requests, "bytes": r.bytes_read} if r else {}

    # creation -----------------------------------------------------------------------------
    def create_array(self, name, dtype, *, axes=None, chunks, fill_value=None, overview=None,
                     overview_levels=None, pipelines=None, codec_selection="ranked", attrs=None) -> Array:
        """Define a new array with dims (entry, *axes, *spatial). ``axes`` maps axis names to
        values (or ``Axis``), in dimension order; omit it for one map per entry. ``overview``
        is an aggregation method (mean, sum, min, max, mode, nearest) or None.

        ``pipelines`` overrides the candidate codec pipelines (default: chosen from the dtype
        and the first data written); slices use the first that applies. ``codec_selection``
        is how each chunk picks one: "ranked" (default), "smallest" or "first". A single
        pipeline, or "first", makes compaction faster at some cost in size."""
        if self._writer is None:
            raise IOError("file is not open for writing")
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
        meta = {"id": len(self.arrays), "dtype": np.dtype(dtype).name, "fill_value": fill_value, "chunks": list(chunks),
                "axes": ax_meta, "pipelines": pipelines, "codec_selection": codec_selection,
                "overview": {"method": overview, "levels": levels}, "attrs": attrs or {}, "shape": [0]}
        a = Array(self, name, meta)
        self.arrays[name] = a
        return a

    def flush(self):
        """Build overviews and commit a footer (the file stays open for writing)."""
        w = self._writer
        for a in self.arrays.values():
            a.build_overviews()
        manifest = {
            "format": "weft",
            "version": list(C.VERSION),
            "grid": self.grid_def,
            "arrays": {n: a._commit_meta(w) for n, a in self.arrays.items()},
            "attrs": self.attrs,
        }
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
            _, info = C.read_manifest(self._reader)
            man, foot = info["manifest"], info["footer"]
        live = C.HEADER_SIZE + foot["length"] + C.TRAILER.size + _sum_refs(man.get("grid")) * ("href" not in man["grid"])
        for name, a in self.arrays.items():
            m = man["arrays"][name]
            live += _sum_refs({k: v for k, v in m.items() if k != "chunk_index"}) + _sum_refs(m["chunk_index"])
            live += int(sum(a.index(lv)[..., 1].sum() for lv in range(a.levels + 1)))
            live += sum(n for lv in range(a.levels + 1) for items in a.slices(lv).values() for _, n, _, _ in items)
        return {"size": size, "live": live, "dead": size - live}

    def close(self):
        if self._writer is not None:
            self.flush()
            sp = self.space() if self.compact_threshold else None
            self._writer.close()
            self._writer = None
            if sp and sp["size"] > self.compact_threshold * sp["live"]:
                if self._reader is not None:
                    self._reader.close()
                    self._reader = None
                compact(self.path, merge=False, workers=self.workers)  # mid-run: keep slices of unfilled chunks
        if self._reader is not None:
            self._reader.close()
            self._reader = None
        if self._grid_reader is not None:
            self._grid_reader.close()
            self._grid_reader = None


def _resolve_grid(f: File, gdef: dict, base: str):
    if "href" in gdef:
        path = C.join(base, gdef["href"])
        gr = C.open_reader(path)
        _, info = C.read_manifest(gr)
        inner = info["manifest"]["grid"]
        if inner.get("fingerprint") != gdef["fingerprint"]:
            raise C.FormatError(f"grid file {path} fingerprint does not match")
        f._grid_reader = gr
        return read_grid(inner, gr)
    return read_grid(gdef, f._reader)


def create(path, grid: RegularGrid | IrregularGrid | None = None, *, grid_file=None, attrs=None,
           workers=None) -> File:
    """Create a file with an embedded ``grid`` or a reference to an external ``grid_file``.
    ``workers`` is the number of threads that encode chunks (default ``DEFAULT_WORKERS``)."""
    if (grid is None) == (grid_file is None):
        raise ValueError("give exactly one of grid= or grid_file=")
    f = File()
    f.path = os.fspath(path)
    f.workers = workers or DEFAULT_WORKERS
    if os.path.exists(C.journal_path(path)):
        os.remove(C.journal_path(path))  # a journal for a file we are replacing
    f._writer = C.Writer(path, "w")
    f.attrs = attrs or {}
    if grid is not None:
        f.grid_def = _embed_grid(grid, f._writer)
        f.grid = grid
    else:
        gf = open_file(grid_file)
        rel = os.path.relpath(os.path.abspath(grid_file), os.path.dirname(os.path.abspath(path)))
        f.grid_def = {"href": rel, "fingerprint": gf.grid.fingerprint}
        f.grid = gf.grid
        f._grid_reader = gf._reader
        gf._reader = None
    f._writer.write_record(b"GRID", C.dumps(f.grid_def))
    return f


def _embed_grid(grid, w: C.Writer) -> dict:
    if isinstance(grid, IrregularGrid) and grid._reader is not None:
        # a grid read from another file: copy its blobs
        d = _copy_refs(grid._def, grid._reader, w)
        return d
    return grid.write(w)


def write_grid(path, grid) -> File:
    """Write a grid-only file, for use as an external grid (SPEC §1.6)."""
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


def open_file(path, mode="r", *, compact_threshold=None, reader_options=None, workers=None) -> File:
    """Open a path or an http(s) URL (read-only) for reading ("r") or appending ("a").
    ``reader_options`` go to the HTTP reader (tail, gap, workers). With ``compact_threshold`` set, an append
    session compacts the file on close when its size exceeds that multiple of the live bytes;
    by default compaction is explicit (``weft.compact``), e.g. once a run is complete.
    ``workers`` is the number of threads that encode chunks (default ``DEFAULT_WORKERS``)."""
    remote = C.is_url(path)
    if remote and mode != "r":
        raise ValueError("remote files are read-only")
    if not remote:
        C.replay_journal(path)  # finish an interrupted in-place compaction
    f = File()
    f.path = path if remote else os.fspath(path)
    f.workers = workers or DEFAULT_WORKERS
    f._reader = C.open_reader(f.path, **(reader_options or {}))
    _, info = C.read_manifest(f._reader)
    man = info["manifest"]
    f.grid_def = man["grid"]
    f.attrs = man.get("attrs", {})
    f.grid = _resolve_grid(f, man["grid"], f.path)
    for name, meta in man["arrays"].items():
        # pipelines are chosen from the first data written; until then the schema is pending
        a = Array(f, name, {**meta, "_schema_written": meta.get("pipelines") is not None})
        f.arrays[name] = a
    if mode == "a":
        # load everything that lives in the file before the writer starts appending
        for a in f.arrays.values():
            _ = a.catalog
            for level in range(a.levels + 1):
                a.index(level)
                a.slices(level)
        f._writer = C.Writer(path, "a")
        f.compact_threshold = compact_threshold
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


def _plan(s: File, merge: bool) -> dict:
    """Classify records as live or dead. Live: BLOBs the manifest references (except chunk and
    slice indexes, which are always rewritten), chunks the indexes reference, pending slices,
    and the stream-order GRID/SCHM/CATL records. With ``merge``, a chunk that has slices is
    rebuilt, so its old CHNK and its SLCEs count as dead."""
    _, info = C.read_manifest(s._reader)
    man, foot = info["manifest"], info["footer"]
    end = foot["offset"] + foot["length"] + C.TRAILER.size
    blobs = set()
    if "href" not in man["grid"]:
        blobs |= {r["offset"] for r in _iter_refs(man["grid"])}
    chunks, slices = set(), set()
    for name, a in s.arrays.items():
        m = man["arrays"][name]
        blobs |= {r["offset"] for r in _iter_refs({k: v for k, v in m.items() if k not in ("chunk_index", "slices")})}
        for lv in range(a.levels + 1):
            idx = a.index(lv)
            sl = a.slices(lv)
            if not merge:
                slices |= {o for items in sl.values() for o, *_ in items}
            flat = idx.reshape(-1, 2)
            live_chunks = set(flat[flat[:, 1] > 0, 0].tolist())
            if merge:
                live_chunks -= {int(idx[c][0]) for c in sl if idx[c][1]}
            chunks |= live_chunks
    recs = _records(s._reader, end)
    live = [(t in (b"GRID", b"SCHM", b"CATL")) or (t == b"BLOB" and o in blobs) or (t == b"CHNK" and o in chunks)
            or (t == b"SLCE" and o in slices) for o, _, t in recs]
    return {"manifest": man, "recs": recs, "live": live, "end": end, "merge": merge}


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
        if off < cut or not live or t == b"CHNK":
            continue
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
    # chunks of every level, then the metadata an open needs, then the footer (SPEC §2.4)
    # With merge, chunks that have slices are rebuilt (base + slices, every pipeline) after the
    # copied chunks of their level; without, their slices are copied after them (§4.2).
    indexes, slice_rows = {}, {}
    for name, a in s.arrays.items():
        indexes[name], slice_rows[name] = [], []
        for lv in range(a.levels + 1):
            idx = a.index(lv).copy()
            sl = a.slices(lv)
            flat = idx.reshape(-1, 2)
            rebuilt = {int(np.ravel_multi_index(c, idx.shape[:-1])) for c in sl} if plan["merge"] else set()
            for i in np.flatnonzero((flat[:, 1] > 0) & (flat[:, 0] >= cut)):
                if int(i) in rebuilt:
                    continue
                off = int(flat[i, 0])
                r = copy(off, by_off[off])
                flat[i] = (r["offset"], r["length"])
            rows = []
            if plan["merge"]:
                def reads(a=a, lv=lv, idx=idx, sl=sl):  # in this thread, in file order per chunk
                    for coords in sorted(sl):
                        off, ln = idx[coords]
                        yield (coords, s._read_record(int(off), int(ln)) if ln else None,
                               [s._read_record(int(o), int(n)) for o, n, _, _ in sl[coords]])

                def merge(item, a=a, lv=lv):
                    coords, base, parts = item
                    block = a._assemble(coords, lv, base, parts)
                    if a._is_all_fill(block):
                        return coords, None
                    return coords, codecs.encode_best(block, a.pipelines, a.codec_selection)

                for coords, enc in _pmap(merge, reads(), s.workers):
                    if enc is None:
                        idx[coords] = (0, 0)
                        continue
                    r = w.write_record(b"CHNK", C.chunk_payload(a.id, lv, coords, *enc))
                    idx[coords] = (r["offset"], r["length"])
            else:
                for coords in sorted(sl):
                    for o, n, bs, bn in sl[coords]:
                        r = copy(o, n) if o >= cut else {"offset": o, "length": n}
                        rows.append((*coords, *bs, *bn, r["offset"], r["length"]))
            indexes[name].append(idx)
            slice_rows[name].append(rows)
    arrays = {}
    for name, a in s.arrays.items():
        src_meta = man["arrays"][name]

        def fresh(r):  # a new copy at the tail, whatever its position before
            return w.write_raw(s._reader.read_at(r["offset"], r["length"]))

        m = dict(src_meta)
        m["axes"] = [{**ax, "values": fresh(ax["values"])} for ax in src_meta["axes"]]
        for key in ("catalog", "extent"):
            if src_meta.get(key):
                m[key] = fresh(src_meta[key])
        m["chunk_index"] = [w.write_record(b"BLOB", _zstd_i8(idx.astype("<u8").view("<i8")))
                            for idx in indexes[name]]
        m.pop("slices", None)
        if any(slice_rows[name]):
            m["slices"] = [w.write_record(b"BLOB", _zstd_i8(np.asarray(rows, np.int64))) if rows else None
                           for rows in slice_rows[name]]
        arrays[name] = m
    w.commit({**man, "grid": _map_refs(man["grid"], remap) if "href" not in man["grid"] else man["grid"],
              "arrays": arrays})


def compact(src, dst=None, *, slack=0.01, merge=True, workers=None) -> dict:
    """Reclaim dead space (SPEC §4.3) and, with ``merge`` (the default), merge every chunk's
    pending slices into a single chunk record (§4.2). Pass ``merge=False`` to compact in the
    middle of a run, so chunks that are still filling keep their slices.

    ``compact(path)`` works in place and rewrites only the tail of the file: everything from
    the first dead record past ``slack`` (a fraction of the live bytes that may stay dead)
    onward. Live records before that point keep their offsets. The new tail goes to a journal
    first, so an interrupted compaction is finished by the next open. Readers must not have
    the file open meanwhile.

    ``compact(src, dst)`` writes a fully compacted copy to ``dst`` and leaves ``src`` alone;
    use it (then ``os.replace``) when readers may be active.

    Merged chunks are encoded on ``workers`` threads (default ``DEFAULT_WORKERS``).

    Returns {"size_before", "size_after", "rewritten"} in bytes."""
    C.replay_journal(src)
    s = open_file(src, workers=workers)
    try:
        plan = _plan(s, merge)
        pending = merge and any(a.slices(lv) for a in s.arrays.values() for lv in range(a.levels + 1))
        size = s._reader.size
        if dst is not None:
            w = C.Writer(dst, "w")
            cut = C.HEADER_SIZE
        else:
            live_bytes = sum(ln for (_, ln, _), live in zip(plan["recs"], plan["live"]) if live)
            budget, dead, cut = slack * live_bytes, 0, None
            for (off, ln, _), live in zip(plan["recs"], plan["live"]):
                if not live:
                    dead += ln
                    if dead > budget:
                        cut = off
                        break
            if cut is None and pending:
                cut = plan["end"]  # nothing worth moving, but merged chunks go at the end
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
        C.replay_journal(src)
    return {"size_before": size, "size_after": after, "rewritten": after - cut}
