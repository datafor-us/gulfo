"""Reading Gulfo files (SPEC §2, §4): the manifest, arrays, their indexes and their chunks."""

from __future__ import annotations

import math
import os
import unicodedata
from dataclasses import dataclass

import numpy as np

from . import codecs, table
from .container import FormatError, Source, Unsupported, check_requires, is_ref, parse_chunk, parse_slice, read_manifest, read_record
from .grid import RegularGrid, SubsetGrid, read_grid

MAX_CHUNK_BYTES = 1 << 30  # a reader limit (§6.3): no chunk decodes to more than this
MAX_PAGE_CHUNKS = 1 << 24  # chunks per entry chunk of one level, which a page holds
RESERVED_AXES = ("entry", "y", "x", "cell")
OVERVIEW_METHODS = ("mean", "sum", "min", "max", "mode", "nearest")
FILL_STRINGS = {"NaN": math.nan, "Infinity": math.inf, "-Infinity": -math.inf}


class GridNotFound(FormatError):
    pass


def check_name(kind: str, name) -> str:
    """Names (§1.2): non-empty NFC UTF-8 without control characters."""
    if not isinstance(name, str) or not name:
        raise FormatError(f"bad {kind} name {name!r}")
    if any(ord(c) < 0x20 or 0x7F <= ord(c) <= 0x9F for c in name):
        raise FormatError(f"{kind} name {name!r} has control characters")
    if unicodedata.normalize("NFC", name) != name:
        raise FormatError(f"{kind} name {name!r} isn't in Normalization Form C")
    return name


def parse_scalar(v, dtype: str, what="fill_value"):
    """A ``fill_value``-form JSON value (§2.4) as a numpy scalar of ``dtype``, or None for null."""
    if v is None:
        return None
    dt = codecs.np_dtype(dtype)
    if dtype == "bool":
        if not isinstance(v, bool):
            raise FormatError(f"{what} {v!r} isn't a bool")
        return np.bool_(v)
    if isinstance(v, bool):
        raise FormatError(f"{what} {v!r} isn't a number")
    if dt.kind == "f":
        if isinstance(v, str):
            if v not in FILL_STRINGS:
                raise Unsupported(f"unknown {what} string {v!r}")
            v = FILL_STRINGS[v]
        if not isinstance(v, (int, float)):
            raise FormatError(f"bad {what} {v!r}")
        with np.errstate(over="ignore"):
            x = dt.type(v)
        if math.isfinite(v) and not np.isfinite(x):
            raise FormatError(f"{what} {v!r} isn't representable in {dtype}")
        return x
    if isinstance(v, str):
        if dtype not in ("int64", "uint64"):
            raise Unsupported(f"unknown {what} string {v!r}")
        s = v.removeprefix("-")
        if not s.isascii() or not s.isdigit():
            raise FormatError(f"bad {what} {v!r}")
        v = int(v)
    if isinstance(v, float):
        if not v.is_integer():
            raise FormatError(f"{what} {v!r} isn't an integer")
        v = int(v)
    if not isinstance(v, int):
        raise FormatError(f"bad {what} {v!r}")
    info = np.iinfo(dt)
    if not info.min <= v <= info.max:
        raise FormatError(f"{what} {v} isn't representable in {dtype}")
    return dt.type(v)


def _int(v, what, lo=0, hi=None) -> int:
    if not isinstance(v, int) or isinstance(v, bool) or v < lo or (hi is not None and v > hi):
        raise FormatError(f"bad {what}: {v!r}")
    return v


@dataclass
class Axis:
    name: str
    values: object  # pyarrow array
    sorted: bool
    meta: dict

    def __len__(self):
        return len(self.values)


def _check_axis_values(name, vals, is_sorted, type_):
    if vals.null_count:
        raise FormatError(f"axis {name!r} has nulls")
    py = vals.to_pylist()
    if type_ in ("float32", "float64") and any(math.isnan(v) for v in py):
        raise FormatError(f"float axis {name!r} has NaN")
    key = (lambda v: v.encode()) if type_ == "string" else (lambda v: v)
    if type_.startswith("list"):
        raise FormatError(f"axis {name!r} of list type")
    ks = [key(v) for v in py]
    if is_sorted:
        if any(not ks[i] < ks[i + 1] for i in range(len(ks) - 1)):
            raise FormatError(f"sorted axis {name!r} isn't strictly increasing")
    elif len(set(ks)) != len(ks):
        raise FormatError(f"axis {name!r} has repeated values")


class Array:
    def __init__(self, file: File, name: str, m: dict):
        self.file, self.name, self.meta = file, check_name("array", name), m
        src, grid = file.src, file.grid
        if not isinstance(m, dict):
            raise FormatError(f"array {name!r} isn't an object")
        self.id = _int(m.get("id"), "array id", 0, 0xFFFF)
        self.blocked = None  # why the array can't be read, if it can't
        try:
            check_requires(m, f"array {name!r}")
            if m.get("dtype") not in codecs.DTYPES:
                raise Unsupported(f"array {name!r}: unknown dtype {m.get('dtype')!r}")
            self.fill = parse_scalar(m.get("fill_value"), m["dtype"])
        except Unsupported as e:
            self.blocked = e
            return
        self.dtype = m["dtype"]
        self.np_dtype = codecs.np_dtype(self.dtype)
        self.axes = []
        for ax in m.get("axes") or []:
            if not isinstance(ax, dict):
                raise FormatError(f"array {name!r}: bad axis {ax!r}")
            an = check_name("axis", ax.get("name"))
            if an in RESERVED_AXES:
                raise FormatError(f"array {name!r}: axis name {an!r} is reserved")
            if an in (a.name for a in self.axes):
                raise FormatError(f"array {name!r}: axis {an!r} appears twice")
            t = table.read(src, ax.get("values"))
            if t.header.names != [an] or an in t.unreadable:
                raise FormatError(f"array {name!r}: axis {an!r} values aren't one column named after it")
            is_sorted = ax.get("sorted")
            if not isinstance(is_sorted, bool):
                raise FormatError(f"array {name!r}: axis {an!r} needs a sorted flag")
            _check_axis_values(an, t[an], is_sorted, t.type(an))
            if ax.get("bounds") is not None:
                b = table.read(src, ax["bounds"], ["start", "end"])
                for c in ("start", "end"):
                    if c not in b.header.columns or b.type(c) != t.type(an):
                        raise FormatError(f"array {name!r}: axis {an!r} bounds lack a {c} column of the axis type")
                if b.rows != t.rows:
                    raise FormatError(f"array {name!r}: axis {an!r} has {b.rows} bounds for {t.rows} values")
            self.axes.append(Axis(an, t[an], is_sorted, ax))
        self.k = len(self.axes)
        spatial = ["y", "x"] if isinstance(grid, RegularGrid) else ["cell"]
        self.dims = ["entry", *(a.name for a in self.axes), *spatial]
        if m.get("dims") != self.dims:
            raise FormatError(f"array {name!r}: dims {m.get('dims')!r} don't match the axes and grid")
        self.catalog_ref = m.get("catalog")
        if self.catalog_ref is not None:
            self.catalog = table.read(src, self.catalog_ref)
            names = self.catalog.header.names
            for c in names:
                check_name("catalog column", c)
                if c.startswith("__"):
                    raise FormatError(f"array {name!r}: catalog column {c!r} starts with __")
                if c in (a.name for a in self.axes):
                    raise FormatError(f"array {name!r}: catalog column {c!r} has an axis's name")
            self.n_entries = self.catalog.rows
        else:
            self.catalog, self.n_entries = None, 0
        nd = len(self.dims)
        ch = m.get("chunks")
        if not (isinstance(ch, list) and len(ch) == nd):
            raise FormatError(f"array {name!r}: chunks must have {nd} values")
        self.chunks = [_int(c, "chunk size", 1) for c in ch]
        if math.prod(self.chunks) * self.np_dtype.itemsize > MAX_CHUNK_BYTES:
            raise FormatError(f"array {name!r}: chunks of more than {MAX_CHUNK_BYTES} bytes")
        if m.get("shape") != list(self.shape(0)):
            raise FormatError(f"array {name!r}: shape {m.get('shape')!r} doesn't match the catalog, axes and grid")
        if math.prod(self.n_chunks(0)[1:]) > MAX_PAGE_CHUNKS:
            raise FormatError(f"array {name!r}: more than {MAX_PAGE_CHUNKS} chunks per entry chunk")
        pl = m.get("pipelines")
        if not isinstance(pl, list) or not pl:
            raise FormatError(f"array {name!r}: needs a list of pipelines")
        self.pipelines, self.unsupported = [], {}
        for i, p in enumerate(pl):
            if not isinstance(p, list):
                raise FormatError(f"array {name!r}: pipeline {i} isn't a list")
            try:
                for s in p:
                    codecs.check_step(s)
                codecs.split(p)
            except Unsupported as e:
                self.unsupported[i] = e
            self.pipelines.append(p)
        ov = m.get("overview")
        if not isinstance(ov, dict):
            raise FormatError(f"array {name!r}: needs an overview object")
        self.levels = _int(ov.get("levels"), "overview levels", 0, grid.levels)
        if isinstance(grid, SubsetGrid) and self.levels:
            raise FormatError(f"array {name!r}: overview levels on a cell subset")
        if self.levels and ov.get("method") is None:
            raise FormatError(f"array {name!r}: overview levels without a method")
        idx = m.get("index", [])
        if not isinstance(idx, list) or len(idx) > self.levels + 1 or not all(r is None or is_ref(r) for r in idx):
            raise FormatError(f"array {name!r}: bad index list")
        self.index_refs = idx + [None] * (self.levels + 1 - len(idx))
        self.shared = m.get("shared_chunks", False)
        if not isinstance(self.shared, bool):
            raise FormatError(f"array {name!r}: shared_chunks must be a bool")
        st = m.get("stats")
        self.stats = None
        if st is not None:
            if not isinstance(st, dict) or set(st) - {"min", "max"}:
                raise FormatError(f"array {name!r}: bad stats")
            self.stats = (parse_scalar(st.get("min"), self.dtype, "stats min"),
                          parse_scalar(st.get("max"), self.dtype, "stats max"))
        self.coverage_ref = m.get("coverage")
        self._dirs, self._pages = {}, {}

    # --- shape --------------------------------------------------------------------------------

    def _usable(self):
        if self.blocked is not None:
            raise self.blocked

    def shape(self, level=0) -> tuple:
        return (self.n_entries, *(len(a) for a in self.axes), *self.file.grid.spatial_shape(level))

    def n_chunks(self, level=0) -> list:
        return [-(-n // c) for n, c in zip(self.shape(level), self.chunks)]

    def chunk_shape(self, coords, level=0) -> tuple:
        """The decoded shape of a chunk: full along entry and axes, clipped spatially (§2.3)."""
        s = self.shape(level)
        nd = len(s)
        return tuple(c if i <= self.k else min(c, s[i] - x * c)
                     for i, (x, c) in enumerate(zip(coords, self.chunks)) if i < nd)

    def coverage(self) -> np.ndarray:
        """The coverage boxes (§2.4), one row per box of start_0, stop_0, start_i, stop_i, ..."""
        cols = ["start_0", "stop_0"] + [f"{p}_{i}" for i in range(1, self.k + 1) for p in ("start", "stop")]
        if self.coverage_ref is None:
            return np.zeros((0, len(cols)), np.int64)
        c = table.aux(self.file.src, self.coverage_ref, {n: "int64" for n in cols})
        return np.column_stack([c[n] for n in cols]) if c["__rows__"] else np.zeros((0, len(cols)), np.int64)

    # --- index --------------------------------------------------------------------------------

    def directory(self, level) -> np.ndarray:
        """The page directory of a level (§4.6): rows of chunk page ref, slice page ref, n_i."""
        if level not in self._dirs:
            names = ["chunks_offset", "chunks_length", "slices_offset", "slices_length"] + [f"n_{i}" for i in range(1, self.k + 1)]
            r = self.index_refs[level]
            if r is None:
                d = np.zeros((0, len(names)), np.int64)
            else:
                c = table.aux(self.file.src, r, {n: "int64" for n in names})
                d = np.column_stack([c[n] for n in names]) if c["__rows__"] else np.zeros((0, len(names)), np.int64)
            n = self.n_chunks(level)
            if len(d) > n[0]:
                raise FormatError(f"array {self.name!r}: page directory has more rows than entry chunks")
            if (d[:, :4] < 0).any() or any((d[:, 4 + j] < 0).any() or (d[:, 4 + j] > n[1 + j]).any() for j in range(self.k)):
                raise FormatError(f"array {self.name!r}: page directory row out of range")
            self._dirs[level] = d
        return self._dirs[level]

    def page(self, level, e) -> dict:
        """Entry chunk ``e``'s index at a level: {"chunks": {coords: (ref, stats)}, "slices": [...]}."""
        key = (level, e)
        if key in self._pages:
            return self._pages[key]
        src, d = self.file.src, self.directory(level)
        n = self.n_chunks(level)
        chunks, slices = {}, []
        if e < len(d):
            row = d[e]
            if row[1]:
                pshape = [int(x) for x in row[4:]] + n[1 + self.k :]
                chunks = self._chunk_page(src, {"offset": int(row[0]), "length": int(row[1])}, e, pshape)
            elif row[0]:
                raise FormatError(f"array {self.name!r}: chunk page ref with offset but no length")
            if row[3]:
                slices = self._slice_page(src, {"offset": int(row[2]), "length": int(row[3])}, level, e)
            elif row[2]:
                raise FormatError(f"array {self.name!r}: slice page ref with offset but no length")
        self._pages[key] = p = {"chunks": chunks, "slices": slices}
        return p

    def _stats(self, t, rows):
        have = [c in t.header.columns for c in ("min", "max", "valid")]
        if not any(have):
            return None
        if not all(have):
            raise FormatError(f"array {self.name!r}: an index page has some of min, max and valid but not all")
        for c, ty in (("min", self.dtype), ("max", self.dtype), ("valid", "int64")):
            if t.type(c) != ty:
                raise FormatError(f"array {self.name!r}: index page column {c!r} is {t.type(c)}, expected {ty}")
        return [t["min"].to_pylist(), t["max"].to_pylist(), t["valid"].to_pylist()]

    def _chunk_page(self, src, ref, e, pshape) -> dict:
        t = table.read(src, ref)
        off = t.numpy("offset", "uint64")
        ln = t.numpy("length", "uint64")
        if t.rows != math.prod(pshape):
            raise FormatError(f"array {self.name!r}: chunk page has {t.rows} rows for shape {pshape}")
        st = self._stats(t, t.rows)
        out = {}
        for i, rest in enumerate(np.ndindex(*pshape)):
            o, l = int(off[i]), int(ln[i])
            if l == 0:
                if o:
                    raise FormatError(f"array {self.name!r}: index entry with offset but no length")
                continue
            s = None
            if st is not None:
                s = (st[0][i], st[1][i], st[2][i])
                if s[2] is None or s[2] < 0:
                    raise FormatError(f"array {self.name!r}: chunk statistics without a valid count")
            out[(e, *rest)] = ({"offset": o, "length": l}, s)
        return out

    def _slice_page(self, src, ref, level, e) -> list:
        nd = len(self.dims)
        names = [f"{p}_{i}" for p in ("chunk", "start", "shape") for i in range(nd)] + ["offset", "length"]
        t = table.read(src, ref)
        cols = [t.numpy(c, "int64") for c in names]
        st = self._stats(t, t.rows)
        n = self.n_chunks(level)
        out = []
        for r in range(t.rows):
            v = [int(c[r]) for c in cols]
            coords, start, shape = tuple(v[:nd]), v[nd : 2 * nd], v[2 * nd : 3 * nd]
            if coords[0] != e or any(not 0 <= c < m for c, m in zip(coords, n)):
                raise FormatError(f"array {self.name!r}: slice index row outside its entry chunk or the chunk grid")
            cs = self.chunk_shape(coords, level)
            if any(s < 0 or k < 0 or s + k > m for s, k, m in zip(start, shape, cs)):
                raise FormatError(f"array {self.name!r}: slice box outside its chunk")
            if v[-1] <= 0 or v[-2] <= 0:
                raise FormatError(f"array {self.name!r}: slice index row without a record")
            out.append({"coords": coords, "start": start, "shape": shape,
                        "ref": {"offset": v[-2], "length": v[-1]},
                        "stats": None if st is None else (st[0][r], st[1][r], st[2][r])})
        return out

    # --- chunks -------------------------------------------------------------------------------

    def _pipeline(self, i):
        if i >= len(self.pipelines):
            raise FormatError(f"array {self.name!r}: no pipeline {i}")
        if i in self.unsupported:
            raise self.unsupported[i]
        return self.pipelines[i]

    def _key(self, aid, lv, coords, want, level, what):
        if aid != self.id or lv != level or len(coords) != len(want):
            raise FormatError(f"array {self.name!r}: {what} key mismatch at {want}")
        if not (self.shared and what == "chunk") and tuple(coords) != tuple(want):
            raise FormatError(f"array {self.name!r}: {what} key mismatch at {want}")

    def records(self, coords, level=0):
        """(CHNK ref or None, its stats, slice rows) of a chunk."""
        p = self.page(level, coords[0])
        ref, st = p["chunks"].get(tuple(coords), (None, None))
        return ref, st, [s for s in p["slices"] if s["coords"] == tuple(coords)]

    def decode_record(self, ref, coords, level):
        """The decoded values of a chunk's CHNK record."""
        src = self.file.src
        aid, lv, key, pidx, data = parse_chunk(read_record(src, ref, b"CHNK"))
        self._key(aid, lv, key, coords, level, "chunk")
        return codecs.decode(data, self._pipeline(pidx), self.dtype, self.chunk_shape(coords, level))

    def decode_slice(self, s, level):
        aid, lv, key, start, shape, pidx, data = parse_slice(read_record(self.file.src, s["ref"], b"SLCE"))
        self._key(aid, lv, key, s["coords"], level, "slice")
        if list(start) != s["start"] or list(shape) != s["shape"]:
            raise FormatError(f"array {self.name!r}: slice box differs from its index row")
        return codecs.decode(data, self._pipeline(pidx), self.dtype, tuple(shape))

    def blank(self, shape):
        f = self.fill if self.fill is not None else self.np_dtype.type(0)
        return np.full(shape, f, self.np_dtype)

    def read_chunk(self, coords, level=0) -> np.ndarray:
        """A chunk's value (§2.3): its CHNK record, or fill, with its slices applied in order."""
        self._usable()
        coords = tuple(int(c) for c in coords)
        n = self.n_chunks(level)
        if len(coords) != len(n) or any(not 0 <= c < m for c, m in zip(coords, n)):
            raise IndexError(f"chunk {coords} outside the chunk grid {n}")
        ref, _, slices = self.records(coords, level)
        out = self.decode_record(ref, coords, level) if ref else self.blank(self.chunk_shape(coords, level))
        out = out.copy()
        for s in slices:
            b = self.decode_slice(s, level)
            out[tuple(slice(a, a + k) for a, k in zip(s["start"], s["shape"]))] = b
        return out

    # --- reading ------------------------------------------------------------------------------

    def read(self, entries=None, *, level=0) -> Result:
        """Every value of the given entries (default all) at a level, as stored, with fill at
        masked-out cells when the array has a fill value (§4.4)."""
        self._usable()
        if not 0 <= level <= self.levels:
            raise IndexError(f"array {self.name!r} has levels 0..{self.levels}")
        shape = self.shape(level)
        ent = np.arange(shape[0]) if entries is None else np.asarray(entries, np.int64).reshape(-1)
        if ((ent < 0) | (ent >= shape[0])).any():
            raise IndexError("entry out of range")
        out = self.blank((len(ent), *shape[1:]))
        c0 = self.chunks[0]
        nch = self.n_chunks(level)
        for e in sorted(set((ent // c0).tolist())):
            want = np.nonzero(ent // c0 == e)[0]
            for rest in np.ndindex(*nch[1:]):
                coords = (e, *rest)
                ref, _, slices = self.records(coords, level)
                if ref is None and not slices:
                    continue
                v = self.read_chunk(coords, level)
                dst = [slice(None)]
                srcs = [ent[want] - e * c0]
                for i, x in enumerate(rest, 1):
                    lo = x * self.chunks[i]
                    hi = min(lo + self.chunks[i], shape[i])
                    dst.append(slice(lo, hi))
                    srcs.append(slice(0, hi - lo))
                out[(want, *dst[1:])] = v[tuple(srcs)]
        m = self.file.grid.mask(level)
        if m is not None and self.fill is not None:
            out[..., ~m] = self.fill
        return Result(out, ent, level)

    def __repr__(self):
        return f"<Array {self.name!r} {self.dims} {self.shape(0)}>"


@dataclass
class Result:
    data: np.ndarray
    entries: np.ndarray
    level: int


def _grid_files(grids):
    if grids is None:
        return []
    if isinstance(grids, dict):
        return [(fp, p) for fp, p in grids.items()]
    if isinstance(grids, (str, os.PathLike)):
        grids = [grids]
    return [(None, p) for p in grids]


def resolve_grid(fingerprint, grids):
    """An external grid by fingerprint (§1.5) from ``grids``: {fingerprint: path} or paths."""
    for fp, path in _grid_files(grids):
        if fp is not None and fp != fingerprint:
            continue
        try:
            f = File(path)
        except (OSError, FormatError):
            if fp is not None:
                raise
            continue
        if "type" in f.manifest["grid"] and f.grid.definition.get("fingerprint") == fingerprint:
            return f
        f.close()
        if fp is not None:
            raise FormatError(f"grid file {path} doesn't have the fingerprint {fingerprint}")
    raise GridNotFound(f"grid {fingerprint} not found")


class File:
    """A Gulfo file open for reading."""

    def __init__(self, path, grids=None, src=None):
        self.path = os.fspath(path) if path is not None else None
        self.src = src or Source(self.path)
        self.grid_file = None
        try:
            self.manifest, self.footer_offset, self.footer_length = read_manifest(self.src)
            m = self.manifest
            gdef = m.get("grid")
            if not isinstance(gdef, dict):
                raise FormatError("the manifest has no grid")
            if "type" in gdef:
                self.grid = read_grid(gdef, self.src)
            else:
                check_requires(gdef, "the grid reference")
                fp = gdef.get("fingerprint")
                if not isinstance(fp, str):
                    raise FormatError("a grid reference needs a fingerprint")
                self.grid_file = resolve_grid(fp, grids)
                self.grid = self.grid_file.grid
                if "cells" in gdef:
                    self.grid = SubsetGrid(self.grid, gdef, self.src)
            arrs = m.get("arrays", {})
            if not isinstance(arrs, dict):
                raise FormatError("arrays must be an object")
            self.arrays = {}
            ids = set()
            for name, am in arrs.items():
                a = Array(self, name, am)
                if a.id in ids:
                    raise FormatError(f"array id {a.id} used twice")
                ids.add(a.id)
                self.arrays[name] = a
        except BaseException:
            self.close()
            raise

    @property
    def names(self):
        return list(self.arrays)

    def __getitem__(self, name) -> Array:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __iter__(self):
        return iter(self.arrays)

    def close(self):
        if self.grid_file is not None:
            self.grid_file.close()
            self.grid_file = None
        self.src.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def open(path, grids=None) -> File:
    """Open a file for reading; ``grids`` locates external grids: {fingerprint: path} or paths."""
    return File(path, grids)
