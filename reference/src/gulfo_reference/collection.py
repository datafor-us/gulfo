"""Collections: several GULFo files on one grid read as one dataset (SPEC §8).

A collection is a list of member files with the same grid fingerprint and, per array, the
same dtype, fill value, catalog schema and axes (names, dtypes, sortedness). A sorted axis
may be shorter in some members, as long as it is a prefix of the longest one (runs that
haven't reached their last year yet); a categorical axis must match exactly.

A collection index (``write_collection_index``) is an optional small GULFo file listing the
members with their footer pointers and the union catalog, so a reader can find entries
without opening every member. The members stay authoritative: a member whose footer has
moved since the index was written is re-read.
"""

from __future__ import annotations

import glob as _glob
import json
import os

import numpy as np
import polars as pl
import pyarrow as pa

from . import container as C
from . import table
from .file import Array, File, GridNotFound, Grids, Selection, _axis_bytes, _axis_values, _AxisState, _output, _spatial_selection, open_file
from .grid import SubsetGrid

INDEX_KEY = "collection"


class CollectionError(C.FormatError):
    pass


def _signature(a: Array, catalog_schema) -> dict:
    return {"dtype": a.dtype.name, "fill_value": C.dumps(a.fill_value).decode(),
            "catalog": catalog_schema,
            "axes": [(x.name, x.dtype, x.sorted) for x in a.axes]}


def _schema_of(cat: pl.DataFrame):
    """Catalog column names and types, as table types (SPEC §2.5)."""
    t = cat.to_arrow()
    return [(f.name, table.type_name(table._normalize(pa.array([], f.type)).type)) for f in t.schema]


class _Member:
    def __init__(self, path, footer=None, entries=None, options=None):
        self.path = path
        self.options = options or {}  # for open_file
        self.footer = footer  # footer ref + crc from the index, if any
        self.entries = entries or {}  # array -> entry count when the index was written
        self._file: File | None = None

    @property
    def file(self) -> File:
        if self._file is None:
            self._file = open_file(self.path, **self.options)
        return self._file

    def close(self):
        if self._file is not None:
            self._file.close()
            self._file = None


class CollectionArray:
    """One array across the members, with the same read API as ``Array``."""

    def __init__(self, coll: Collection, name: str, axes: list[_AxisState], catalog: pl.DataFrame,
                 member: np.ndarray, local: np.ndarray, sig: dict, levels: int):
        self.collection = coll
        self.name = name
        self.axes = axes
        self.catalog = catalog
        self._member = member  # member index of each collection entry
        self._local = local  # entry index within that member
        self._sig = sig
        self.dtype = np.dtype(sig["dtype"])
        self.fill_value = C.parse_fill(json.loads(sig["fill_value"]))
        self.levels = levels

    @property
    def grid(self):
        return self.collection.grid

    @property
    def n_entries(self):
        return len(self._member)

    @property
    def axis_names(self):
        return tuple(a.name for a in self.axes)

    def axis(self, name):
        return self.axes[self.axis_names.index(name)].values

    @property
    def dims(self):
        return ("entry", *self.axis_names, *self.grid.spatial_dims)

    def shape(self, level=0):
        return (self.n_entries, *(len(a.values) for a in self.axes), *self.grid.spatial_shape(level))

    def __repr__(self):
        return (f"CollectionArray({self.name!r}, {self.dtype}, shape={self.shape()}, "
                f"members={len(np.unique(self._member))}, dims={self.dims})")

    select = Array.select  # works on .catalog and .n_entries

    def members(self, entries=None, **filters) -> pl.DataFrame:
        """Which member file holds each selected entry."""
        e = self.select(entries, **filters)
        paths = [m.path for m in self.collection.members]
        return pl.DataFrame({"entry": e, "path": [paths[i] for i in self._member[e]],
                             "member_entry": self._local[e]})

    def read(self, entries=None, *, cells=None, bbox=None, window=None, level=0, out=None, **sel) -> Selection:
        """As ``Array.read``. Entries come from whichever members hold them; positions past
        the end of a member's (shorter) sorted axis read as fill."""
        if level > self.levels:
            raise ValueError(f"array {self.name!r} has {self.levels} overview levels in every member")
        names = self.axis_names
        e_idx = self.select(entries, **{k: v for k, v in sel.items() if k not in names})
        a_idx = [a.positions(sel.get(a.name)) for a in self.axes]
        s_idx, win, cell_ids = _spatial_selection(self.grid, level, cells, bbox, window)
        out = _output(out, (e_idx, *a_idx, *s_idx), self.dtype, self.fill_value)
        if out.size:
            for mi in np.unique(self._member[e_idx]):
                rows = np.flatnonzero(self._member[e_idx] == mi)
                arr = self.collection._member_file(mi)[self.name]
                keep, local = [], []
                for a, idx in zip(arr.axes, a_idx):
                    ok = idx < len(a.values)  # members may have a shorter sorted axis
                    keep.append(np.flatnonzero(ok))
                    local.append(idx[ok])
                arr._gather([self._local[e_idx[rows]], *local, *s_idx], level, out, [rows, *keep, *[None] * len(s_idx)])
        return Selection(out, self.catalog[e_idx] if len(self.catalog) else self.catalog,
                         {a.name: a.values[i] for a, i in zip(self.axes, a_idx)}, level, cells=cell_ids,
                         window=win, fill_value=self.fill_value, entries=e_idx)

    def extent(self) -> pl.DataFrame:
        parts = []
        for mi in np.unique(self._member):
            f = self.collection._member_file(mi)
            parts.append(f[self.name].extent().with_columns(pl.lit(self.collection.members[mi].path).alias("path")))
        return pl.concat(parts, how="vertical_relaxed")

    def coverage(self, expand=False) -> pl.DataFrame:
        """Each member's ``Array.coverage``, with a ``path`` column."""
        parts = []
        for mi in np.unique(self._member):
            f = self.collection._member_file(mi)
            parts.append(f[self.name].coverage(expand).with_columns(
                pl.lit(self.collection.members[mi].path).alias("path")))
        return pl.concat(parts, how="vertical_relaxed")


class Collection:
    def __init__(self, members: list[_Member], index: dict | None = None):
        self.members = members
        self.arrays: dict[str, CollectionArray] = {}
        self.grid = None
        self._from_index = index is not None
        info = index if index is not None else self._scan()
        for name, d in info["arrays"].items():
            self.arrays[name] = CollectionArray(self, name, d["axes"], d["catalog"], d["member"], d["local"],
                                                d["sig"], d["levels"])
        if index is not None:
            self.grid = index["grid"]

    def __getitem__(self, name) -> CollectionArray:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def __repr__(self):
        return f"gulfo_reference.Collection({len(self.members)} members, grid={self.grid!r}, arrays={list(self.arrays)})"

    def close(self):
        for m in self.members:
            m.close()
        if getattr(self, "_grid_reader", None) is not None:
            self._grid_reader.close()
            self._grid_reader = None

    @property
    def io_stats(self):
        st = [m._file._reader for m in self.members if m._file is not None and m._file._reader]
        return {"files_open": len(st), "reads": sum(r.reads for r in st), "requests": sum(r.requests for r in st),
                "bytes": sum(r.bytes_read for r in st)}

    def _member_file(self, mi) -> File:
        """Open a member; with an index, check it still agrees with what the index recorded."""
        m = self.members[mi]
        new = m._file is None
        f = m.file
        if new and isinstance(f.grid, SubsetGrid):
            raise CollectionError(f"{m.path}: a file on a cell subset cannot be a collection member")
        if new and self._from_index:
            h = C.unpack_header(f._reader.read_at(0, C.HEADER_SIZE))
            moved = (h["footer_offset"], h["footer_length"], h["footer_crc"]) != \
                (m.footer["offset"], m.footer["length"], m.footer["crc"])
            if moved:  # appended to or compacted since: still usable if nothing we index changed
                if f.grid.fingerprint != self.grid.fingerprint:
                    raise CollectionError(f"{m.path}: grid changed since the collection index was written")
                for name, n in m.entries.items():
                    a = f.arrays.get(name)
                    ca = self.arrays[name]
                    if a is None or a.n_entries != n or any(
                            len(x.values) > len(y.values) or not np.array_equal(x.values, y.values[: len(x.values)])
                            for x, y in zip(a.axes, ca.axes)):
                        raise CollectionError(f"{m.path}: entries or axes changed since the collection index was "
                                              "written; rewrite it with write_collection_index")
        return f

    def _scan(self) -> dict:
        """Open every member, check the SPEC §8 rules and build the union catalogs."""
        fp = None
        arrays: dict[str, dict] = {}
        for mi, m in enumerate(self.members):
            f = m.file
            if isinstance(f.grid, SubsetGrid):
                raise CollectionError(f"{m.path}: a file on a cell subset cannot be a collection member")
            if fp is None:
                fp, self.grid = f.grid.fingerprint, f.grid
            elif f.grid.fingerprint != fp:
                raise CollectionError(f"{m.path}: grid fingerprint differs from the first member")
            for name, a in f.arrays.items():
                cat = a.catalog if len(a.catalog) else pl.DataFrame({"entry": np.arange(a.n_entries)})
                s = _signature(a, _schema_of(cat))
                if name not in arrays:
                    arrays[name] = {"sig": s, "axes": [_AxisState(x.name, x.values, x.sorted, None) for x in a.axes],
                                    "levels": a.levels, "parts": []}
                elif s != arrays[name]["sig"]:
                    raise CollectionError(f"{m.path}: array {name!r} differs ({s} != {arrays[name]['sig']})")
                d = arrays[name]
                d["levels"] = min(d["levels"], a.levels)
                for j, x in enumerate(a.axes):
                    cur = d["axes"][j]
                    longer, shorter = (x.values, cur.values) if len(x.values) > len(cur.values) else \
                        (cur.values, x.values)
                    if not np.array_equal(longer[: len(shorter)], shorter) or \
                            (not x.sorted and len(longer) != len(shorter)):
                        raise CollectionError(f"{m.path}: axis {x.name!r} of {name!r} is neither equal to nor a "
                                              "prefix of the other members' (union axes are not supported)")
                    if len(x.values) > len(cur.values):
                        d["axes"][j] = _AxisState(x.name, x.values, x.sorted, None)
                d["parts"].append((mi, cat))
            if mi:  # the first member stays open: the collection reads its grid
                m.close()  # reopened on demand; keeps file handles bounded for large collections
        for d in arrays.values():
            parts = d.pop("parts")
            d["catalog"] = pl.concat([c for _, c in parts], how="vertical_relaxed")
            d["member"] = np.concatenate([np.full(len(c), mi, np.int32) for mi, c in parts])
            d["local"] = np.concatenate([np.arange(len(c)) for _, c in parts])
        return {"arrays": arrays}


def open_collection(source, *, grids=None, **options) -> Collection:
    """Open a collection from a list of member paths, a glob pattern, or a collection index
    file written by ``write_collection_index``. ``grids`` finds the grid when the members (or
    the index) reference it by fingerprint, as in ``open_file``. ``options`` (``workers``,
    ``max_memory``, ``reader_options``) apply to each member as in ``open_file``."""
    options = {**options, "grids": Grids.of(grids)}
    if C.is_url(source):
        return _open_index(source, options)
    if isinstance(source, (str, os.PathLike)) and not _glob.has_magic(os.fspath(source)):
        return _open_index(os.fspath(source), options)
    paths = sorted(_glob.glob(os.fspath(source))) if isinstance(source, (str, os.PathLike)) else \
        [p if C.is_url(p) else os.fspath(p) for p in source]
    if not paths:
        raise FileNotFoundError(f"no member files for {source!r}")
    return Collection([_Member(p, options=options) for p in paths])


def write_collection_index(path, members, *, grids=None) -> dict:
    """Write a collection index: a small GULFo file without arrays of its own. Its manifest
    lists the members (relative paths, footer pointers, entry counts) and, per array, the
    signature, axes and overview levels; BLOBs hold the axis values and the union catalog
    (with ``__member`` and ``__entry`` columns). The grid is referenced by fingerprint;
    ``grids`` is needed if the members reference it too."""
    coll = open_collection(list(members), grids=grids)
    base = os.path.dirname(os.path.abspath(path))
    w = C.Writer(path, "w")
    try:
        gdef = {"fingerprint": coll.grid.fingerprint}
        w.write_record(b"GRID", C.dumps(gdef))
        mem = []
        for m in coll.members:
            h = C.unpack_header(m.file._reader.read_at(0, C.HEADER_SIZE))
            mem.append({"path": os.path.relpath(os.path.abspath(m.path), base),
                        "footer": {"offset": h["footer_offset"], "length": h["footer_length"], "crc": h["footer_crc"]},
                        "entries": {n: a.n_entries for n, a in m.file.arrays.items()}})
        arrays = {}
        for name, ca in coll.arrays.items():
            df = ca.catalog.with_columns(pl.Series("__member", ca._member), pl.Series("__entry", ca._local))
            arrays[name] = {
                "signature": {**ca._sig, "catalog": [list(c) for c in ca._sig["catalog"]],
                              "axes": [list(x) for x in ca._sig["axes"]]},
                "levels": ca.levels,
                "axes": [{"name": a.name, "sorted": a.sorted,
                          "values": w.write_record(b"BLOB", _axis_bytes(a.name, a.values))}
                         for a in ca.axes],
                "catalog": w.write_record(b"BLOB", table.encode(df)),
            }
        manifest = {"format": "gulfo", "version": list(C.VERSION), "grid": gdef, "arrays": {},
                    INDEX_KEY: {"members": mem, "arrays": arrays}, "attrs": {}}
        w.commit(manifest)
    finally:
        w.close()
        coll.close()
    return manifest


def _open_index(path, options) -> Collection:
    r = C.open_reader(path)
    try:
        info = C.read_manifest(r)
        man = info["manifest"]
        if INDEX_KEY not in man:
            r.close()
            return Collection([_Member(path, options=options)])  # a plain GULFo file: a collection of one
        ci = man[INDEX_KEY]
        members = [_Member(C.join(path, m["path"]), m["footer"], m["entries"], options) for m in ci["members"]]
        arrays = {}
        for name, d in ci["arrays"].items():
            sig = {**d["signature"], "catalog": [tuple(c) for c in d["signature"]["catalog"]],
                   "axes": [tuple(x) for x in d["signature"]["axes"]]}
            df = pl.from_arrow(table.decode(r.record(d["catalog"])))
            axes = [_AxisState(a["name"], _axis_values(r.record(a["values"])),
                               a["sorted"], None) for a in d["axes"]]
            arrays[name] = {"sig": sig, "levels": d["levels"], "axes": axes,
                            "catalog": df.drop("__member", "__entry"),
                            "member": df["__member"].to_numpy().astype(np.int32),
                            "local": df["__entry"].to_numpy().astype(np.int64)}
        fp = man["grid"]["fingerprint"]
        try:
            grid, owned = options["grids"].resolve(fp)
        except GridNotFound:
            # a member that embeds the grid serves as the grid file
            got = Grids._open(members[0].path, fp, strict=False)
            if got is None:
                raise
            grid, owned = got
    finally:
        r.close()
    coll = Collection(members, {"arrays": arrays, "grid": grid})
    coll._grid_reader = owned
    return coll
