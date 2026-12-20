"""Collections (SPEC §8.1) and collection indexes (§8.2), read-only."""

from __future__ import annotations

import math
import os
import re

import numpy as np

from . import table
from .container import HEADER_FIELDS, HEADER_SIZE, FormatError, Source, check_requires, read_manifest
from .file import File, parse_scalar, resolve_grid
from .grid import SubsetGrid


class CollectionError(FormatError):
    pass


_SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")


def member_path(index_path: str, rel, allow_outside=False) -> str:
    """Resolve a member ``path`` against the index's directory, rejecting escapes (§6.3)."""
    if not isinstance(rel, str) or not rel:
        raise CollectionError(f"bad member path {rel!r}")
    if not allow_outside and (rel.startswith(("/", "\\")) or _SCHEME.match(rel)):
        raise CollectionError(f"member path {rel!r} is absolute or has a scheme")
    base = os.path.realpath(os.path.dirname(os.path.abspath(index_path)))
    p = os.path.realpath(os.path.join(base, rel))
    if not allow_outside and os.path.commonpath([base, p]) != base:
        raise CollectionError(f"member path {rel!r} resolves outside the index's directory")
    return p


def _same_fill(a, b, dtype) -> bool:
    x, y = parse_scalar(a, dtype), parse_scalar(b, dtype)
    if x is None or y is None:
        return x is None and y is None
    if isinstance(x, np.floating) and math.isnan(x):
        return bool(np.isnan(y))
    return x == y


def signature(a) -> dict:
    cat = [[n, a.catalog.type(n)] for n in a.catalog.header.names] if a.catalog is not None else []
    return {"dtype": a.dtype, "fill_value": a.meta.get("fill_value"), "catalog": cat,
            "axes": [[x.name, x.meta.get("dtype", ""), x.sorted] for x in a.axes]}


def _same_signature(s, t) -> bool:
    return (s["dtype"] == t["dtype"] and s["catalog"] == t["catalog"]
            and [x[0::2] for x in s["axes"]] == [x[0::2] for x in t["axes"]]
            and _same_fill(s["fill_value"], t["fill_value"], s["dtype"]))


def _prefix(short, long) -> bool:
    return len(short) <= len(long) and short.equals(long.slice(0, len(short)))


class CollectionArray:
    def __init__(self, coll, name, sig, levels, axes, member, entry):
        self.coll, self.name, self.signature, self.levels = coll, name, sig, levels
        self.axes, self.member, self.entry = axes, member, entry  # axes: [(name, sorted, values)]
        self.dtype = sig["dtype"]
        self.fill = parse_scalar(sig["fill_value"], self.dtype)

    @property
    def n_entries(self):
        return len(self.member)

    def read(self, entries=None, *, level=0):
        from .file import Result

        if not 0 <= level <= self.levels:
            raise IndexError(f"collection array {self.name!r} has levels 0..{self.levels}")
        ent = np.arange(self.n_entries) if entries is None else np.asarray(entries, np.int64).reshape(-1)
        if ((ent < 0) | (ent >= self.n_entries)).any():
            raise IndexError("entry out of range")
        spatial = self.coll.grid.spatial_shape(level)
        fill = self.fill if self.fill is not None else 0
        from .codecs import np_dtype

        out = np.full((len(ent), *(len(v) for _, _, v in self.axes), *spatial), fill, np_dtype(self.dtype))
        for mi in sorted(set(self.member[ent].tolist())):
            sel = np.nonzero(self.member[ent] == mi)[0]
            a = self.coll.member(mi)[self.name]
            got = a.read(self.entry[ent[sel]], level=level).data
            out[(sel, *(slice(0, n) for n in got.shape[1:]))] = got
        return Result(out, ent, level)


class Collection:
    """A collection read through its index: members are opened, and checked against what the
    index recorded (§8.2), when an entry of theirs is read."""

    def __init__(self, path, grids=None, allow_outside=False):
        self.path, self.grids = os.fspath(path), grids
        self._files, self._grid_file = {}, None
        src = Source(self.path)
        try:
            m, _, _ = read_manifest(src)
            ci = m.get("collection")
            if not isinstance(ci, dict):
                raise FormatError("not a collection index: no collection key")
            check_requires(ci, "the collection index")
            if m.get("arrays") not in ({}, None):
                raise FormatError("a collection index has no arrays of its own")
            gref = m.get("grid")
            if not isinstance(gref, dict) or "type" in gref or "cells" in gref or not isinstance(gref.get("fingerprint"), str):
                raise FormatError("a collection index references its grid by fingerprint")
            self.fingerprint = gref["fingerprint"]
            mem = ci.get("members")
            if not isinstance(mem, list):
                raise FormatError("collection members must be a list")
            self.members = []
            for x in mem:
                if not isinstance(x, dict) or not isinstance(x.get("entries"), dict):
                    raise FormatError(f"bad collection member {x!r}")
                self.members.append({**x, "file": member_path(self.path, x.get("path"), allow_outside)})
            self.arrays = {}
            for name, d in (ci.get("arrays") or {}).items():
                cat = table.read(src, d["catalog"])
                mcol = cat.numpy("__member", ("int32", "int64", "uint32"))
                ecol = cat.numpy("__entry", ("int32", "int64", "uint32", "uint64"))
                if len(mcol) and (mcol.min() < 0 or mcol.max() >= len(self.members)):
                    raise FormatError(f"collection array {name!r}: __member out of range")
                axes = []
                for ax in d.get("axes", []):
                    t = table.read(src, ax["values"])
                    axes.append((ax["name"], ax["sorted"], t[ax["name"]]))
                levels = d.get("levels", 0)
                if not isinstance(levels, int) or levels < 0:
                    raise FormatError(f"collection array {name!r}: bad levels")
                self.arrays[name] = CollectionArray(self, name, d["signature"], levels, axes,
                                                    mcol.astype(np.int64), ecol.astype(np.int64))
        finally:
            src.close()
        self.grid = self._find_grid()

    def _find_grid(self):
        try:
            self._grid_file = resolve_grid(self.fingerprint, self.grids)
        except FormatError:
            # a member that embeds the grid serves as the grid file (§8.2)
            f = self.member(0) if self.members else None
            if f is None:
                raise
            return f.grid
        return self._grid_file.grid

    def member(self, mi) -> File:
        """Member ``mi``, opened and checked against the index on first use (§8.2)."""
        if mi in self._files:
            return self._files[mi]
        rec = self.members[mi]
        f = File(rec["file"], self.grids)
        try:
            if isinstance(f.grid, SubsetGrid):
                raise CollectionError(f"{rec['path']}: a member on a cell subset")
            fp = f.grid_file.grid.definition["fingerprint"] if f.grid_file else f.grid.definition.get("fingerprint")
            if fp != self.fingerprint:
                raise CollectionError(f"{rec['path']}: grid fingerprint differs from the index's")
            if f.manifest.get("uuid") != rec.get("uuid"):
                raise CollectionError(f"{rec['path']}: another file (uuid differs from the index's)")
            _, _, _, fo, fl, fc = HEADER_FIELDS.unpack_from(f.src.read_at(0, HEADER_SIZE), 8)
            ft = rec.get("footer") or {}
            moved = (fo, fl, fc) != (ft.get("offset"), ft.get("length"), ft.get("crc")) or \
                f.manifest.get("generation") != rec.get("generation")
            for name, ca in self.arrays.items():
                n = rec["entries"].get(name)
                if n is None:
                    continue
                a = f.arrays.get(name)
                if a is None or a.blocked is not None or not _same_signature(signature(a), ca.signature):
                    raise CollectionError(f"{rec['path']}: array {name!r} differs from the index's signature")
                if moved and (a.n_entries != n or not all(_prefix(x.values, v) for x, (_, _, v) in zip(a.axes, ca.axes))):
                    raise CollectionError(f"{rec['path']}: entries or axes changed since the index was written; "
                                          "the index needs rewriting")
                if len(a.axes) != len(ca.axes) or not all(_prefix(x.values, v) for x, (_, _, v) in zip(a.axes, ca.axes)):
                    raise CollectionError(f"{rec['path']}: axes of {name!r} aren't prefixes of the index's")
                if a.levels < ca.levels:
                    raise CollectionError(f"{rec['path']}: {name!r} has fewer overview levels than the index says")
        except BaseException:
            f.close()
            raise
        self._files[mi] = f
        return f

    def __getitem__(self, name) -> CollectionArray:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def close(self):
        for f in self._files.values():
            f.close()
        self._files.clear()
        if self._grid_file is not None:
            self._grid_file.close()
            self._grid_file = None

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def open_collection(path, grids=None, allow_outside=False) -> Collection:
    """Open a collection index (§8.2). ``allow_outside`` permits member paths outside its directory."""
    return Collection(path, grids, allow_outside)
