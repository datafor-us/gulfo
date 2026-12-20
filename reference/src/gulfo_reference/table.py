"""Table BLOBs (SPEC §2.5): ``[u32 n][zstd JSON header][parts]``, decoded to Arrow arrays.

Columns are found by name. A column of a type this reader doesn't know is skipped (its parts'
byte lengths are in the header) and listed in ``Table.unreadable``.
"""

from __future__ import annotations

import re
import struct

import numpy as np
import pyarrow as pa

from . import codecs
from .container import FormatError, Unsupported, check_requires, loads, read_record, unzstd

_PRIMITIVE = {
    "bool": "<u1", "int8": "<i1", "int16": "<i2", "int32": "<i4", "int64": "<i8",
    "uint8": "<u1", "uint16": "<u2", "uint32": "<u4", "uint64": "<u8",
    "float32": "<f4", "float64": "<f8", "date32": "<i4",
}
_TIME = re.compile(r"(timestamp|duration)\[(s|ms|us|ns)\]")
MAX_ELEMENTS = 1 << 31  # per part: list and string lengths can't claim more than this


def arrow_type(name: str, tz=None) -> pa.DataType:
    if name in _PRIMITIVE:
        if name == "bool":
            return pa.bool_()
        if name == "date32":
            return pa.date32()
        return pa.from_numpy_dtype(np.dtype(_PRIMITIVE[name]))
    if name in ("string", "binary", "null"):
        return {"string": pa.string(), "binary": pa.binary(), "null": pa.null()}[name]
    m = _TIME.fullmatch(name)
    if m:
        return pa.timestamp(m[2], tz) if m[1] == "timestamp" else pa.duration(m[2])
    if name.startswith("list<") and name.endswith(">"):
        return pa.list_(arrow_type(name[5:-1]))
    raise Unsupported(f"unknown table column type {name!r}")


def known(name: str) -> bool:
    try:
        arrow_type(name)
        return True
    except Unsupported:
        return False


class Header:
    """A parsed table header, with the byte span of each group of each column."""

    def __init__(self, payload: bytes):
        if len(payload) < 4:
            raise FormatError("truncated table header")
        (n,) = struct.unpack_from("<I", payload, 0)
        if 4 + n > len(payload):
            raise FormatError("truncated table header")
        self.json = h = loads(unzstd(payload[4 : 4 + n]))
        if not isinstance(h, dict):
            raise FormatError("a table header must be an object")
        check_requires(h, "a table")
        rows = h.get("rows")
        if not isinstance(rows, int) or isinstance(rows, bool) or rows < 0:
            raise FormatError(f"bad table row count {rows!r}")
        g = h.get("group_rows")
        if g is not None and (not isinstance(g, int) or isinstance(g, bool) or not 0 < g < rows):
            raise FormatError(f"bad group_rows {g!r} for {rows} rows")
        cols = h.get("columns")
        if not isinstance(cols, list):
            raise FormatError("a table header needs a columns list")
        self.rows, self.group_rows = rows, g
        self.sizes = [rows] if g is None else [min(g, rows - s) for s in range(0, rows, g)]
        if len(self.sizes) > n:  # each group needs parts described in the header
            raise FormatError("a table header claims more row groups than it can describe")
        self.columns, self.groups = {}, {}
        pos = 4 + n
        for c in cols:
            if not isinstance(c, dict) or not isinstance(c.get("name"), str) or not isinstance(c.get("type"), str):
                raise FormatError(f"bad table column {c!r}")
            if c["name"] in self.columns:
                raise FormatError(f"duplicate table column {c['name']!r}")
            parts = c.get("parts")
            if not isinstance(parts, list) or len(parts) % len(self.sizes):
                raise FormatError(f"column {c['name']!r}: parts don't divide into {len(self.sizes)} groups")
            for p in parts:
                if (not isinstance(p, list) or len(p) != 2 or not isinstance(p[0], int) or isinstance(p[0], bool)
                        or p[0] < 0 or not isinstance(p[1], list)):
                    raise FormatError(f"column {c['name']!r}: bad part {p!r}")
            k = len(parts) // len(self.sizes)
            spans = []
            for gi in range(len(self.sizes)):
                ps = parts[gi * k : (gi + 1) * k]
                size = sum(p[0] for p in ps)
                spans.append((pos, size, ps))
                pos += size
            self.columns[c["name"]] = c
            self.groups[c["name"]] = spans
        if pos > len(payload):
            raise FormatError("table parts run past the end of the payload")
        self.end = pos

    @property
    def names(self):
        return list(self.columns)

    def type(self, name):
        return self.columns[name]["type"]


class _Parts:
    def __init__(self, name, parts: list, buf: bytes):
        self.name, self.parts, self.buf, self.i, self.pos = name, parts, buf, 0, 0

    def take(self, dtype, count) -> np.ndarray:
        if self.i >= len(self.parts):
            raise FormatError(f"column {self.name!r}: too few parts")
        length, pipeline = self.parts[self.i]
        b = self.buf[self.pos : self.pos + length]
        self.i += 1
        self.pos += length
        if count > MAX_ELEMENTS:
            raise FormatError(f"column {self.name!r}: a part of {count} elements")
        if count == 0:
            if length:
                raise FormatError(f"column {self.name!r}: a part of 0 elements has {length} bytes")
            return np.zeros(0, dtype)
        return codecs.decode(b, pipeline, np.dtype(dtype), (count,))


def _lengths(p: _Parts, n) -> np.ndarray:
    lens = p.take("<i4", n)
    if (lens < 0).any():
        raise FormatError(f"column {p.name!r}: negative lengths")
    offs = np.zeros(n + 1, np.int64)
    np.cumsum(lens, out=offs[1:])
    if offs[-1] >= 2**31:
        raise FormatError(f"column {p.name!r}: lengths overflow int32")
    return offs.astype(np.int32)


def _values(p: _Parts, tname: str, n: int, validity, tz=None) -> pa.Array:
    t = arrow_type(tname, tz)
    if tname == "null":
        return pa.nulls(n)
    if tname.startswith("list<"):
        offs = _lengths(p, n)
        child = _values(p, tname[5:-1], int(offs[-1]), None)
        return pa.Array.from_buffers(t, n, [validity, pa.py_buffer(offs)], children=[child])
    if tname in ("string", "binary"):
        offs = _lengths(p, n)
        raw = p.take("<u1", int(offs[-1]))
        a = pa.Array.from_buffers(t, n, [validity, pa.py_buffer(offs), pa.py_buffer(raw.tobytes())])
        if tname == "string":
            try:
                a.validate(full=True)
            except pa.ArrowInvalid:
                raise FormatError(f"column {p.name!r}: invalid UTF-8") from None
        return a
    v = p.take(_PRIMITIVE.get(tname, "<i8"), n)
    if tname == "bool":
        if (v > 1).any():
            raise FormatError(f"column {p.name!r}: bool values other than 0 and 1")
        mask = None if validity is None else ~np.unpackbits(np.frombuffer(validity, np.uint8), count=n, bitorder="little").astype(bool)
        return pa.array(v.astype(bool), pa.bool_(), mask=mask)
    return pa.Array.from_buffers(t, n, [validity, pa.py_buffer(np.ascontiguousarray(v))])


def _group(c: dict, parts: list, buf: bytes, n: int) -> pa.Array:
    p = _Parts(c["name"], parts, buf)
    validity = None
    if c.get("nulls"):
        valid = np.unpackbits(p.take("<u1", (n + 7) // 8), count=n, bitorder="big").astype(bool)
        validity = pa.py_buffer(np.packbits(valid, bitorder="little"))  # Arrow bitmaps are LSB first
    out = _values(p, c["type"], n, validity, c.get("tz"))
    if p.i != len(parts):
        raise FormatError(f"column {c['name']!r}: {len(parts)} parts, {p.i} used")
    return out


class Table:
    """A decoded table: ``rows``, and Arrow arrays by column name, in header order."""

    def __init__(self, header: Header, arrays: dict, unreadable: list):
        self.header, self.rows, self.arrays, self.unreadable = header, header.rows, arrays, unreadable

    @property
    def names(self):
        return list(self.arrays)

    def type(self, name):
        return self.header.type(name)

    def __getitem__(self, name) -> pa.Array:
        return self.arrays[name]

    def __contains__(self, name):
        return name in self.arrays

    def to_arrow(self) -> pa.Table:
        return pa.Table.from_arrays(list(self.arrays.values()), names=self.names)

    def numpy(self, name, type_: str | tuple) -> np.ndarray:
        """A column without nulls as numpy, after checking its type (auxiliary tables, §2.5)."""
        types = (type_,) if isinstance(type_, str) else type_
        if name not in self.header.columns:
            raise FormatError(f"table lacks the column {name!r}")
        if self.type(name) not in types:
            raise FormatError(f"column {name!r} is {self.type(name)}, expected {' or '.join(types)}")
        a = self.arrays[name]
        if a.null_count:
            raise FormatError(f"column {name!r} has nulls")
        if pa.types.is_boolean(a.type):
            return a.to_numpy(zero_copy_only=False)
        return np.asarray(a.cast(pa.int32()) if pa.types.is_date32(a.type) else a.to_numpy(zero_copy_only=False))


def decode(payload: bytes, columns=None) -> Table:
    """Decode a table payload: every column, or the named ones."""
    payload = bytes(payload)
    h = Header(payload)
    names = h.names if columns is None else [c for c in columns if c in h.columns]
    arrays, unreadable = {}, []
    for name in names:
        c = h.columns[name]
        if not known(c["type"]):
            unreadable.append(name)
            continue
        parts = [_group(c, ps, payload[o : o + s], n) for (o, s, ps), n in zip(h.groups[name], h.sizes)]
        arrays[name] = parts[0] if len(parts) == 1 else pa.concat_arrays(parts)
    return Table(h, arrays, unreadable)


def read(src, ref, columns=None) -> Table:
    return decode(read_record(src, ref, b"BLOB"), columns)


def aux(src, ref, columns: dict) -> dict:
    """An auxiliary table's columns ``{name: type or (types)}`` as numpy arrays (§2.5)."""
    t = read(src, ref, list(columns))
    return {name: t.numpy(name, ty) for name, ty in columns.items()} | {"__rows__": t.rows}
