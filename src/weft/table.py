"""Table BLOBs (SPEC §2.5): small columnar tables encoded with weft's own chunk codecs.

Used for catalogs, catalog rows (CATL), axis values, grid cell tables and the collection index.
In memory, tables are pyarrow Tables; nothing on disk depends on Arrow or Parquet.

Layout: ``[u32 n][zstd(JSON header), n bytes][part bytes ...]``. The header lists the row
count and, per column, its name, type and parts as ``[byte length, pipeline]``. Parts are
1-D arrays encoded by a codec pipeline (SPEC §5); their element counts follow from the type.
"""

from __future__ import annotations

import json
import re
import struct

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import zstandard

from . import codecs
from . import container as C

_U32 = struct.Struct("<I")
_ZLEVEL = 9

_PRIMITIVE = {
    "bool": np.uint8, "int8": np.int8, "int16": np.int16, "int32": np.int32, "int64": np.int64,
    "uint8": np.uint8, "uint16": np.uint16, "uint32": np.uint32, "uint64": np.uint64,
    "float32": np.float32, "float64": np.float64, "date32": np.int32,
}
_UNITS = ("s", "ms", "us", "ns")


# --- types ------------------------------------------------------------------------------


def type_name(t: pa.DataType) -> str:
    """The weft type of an Arrow type (after normalization)."""
    if pa.types.is_boolean(t):
        return "bool"
    if pa.types.is_integer(t) or pa.types.is_floating(t):
        name = str(t)
        if name in ("float", "double", "halffloat"):
            name = {"float": "float32", "double": "float64"}.get(name)
            if name is None:
                raise TypeError("float16 columns are not supported")
        return name
    if pa.types.is_date32(t):
        return "date32"
    if pa.types.is_timestamp(t):
        return f"timestamp[{t.unit}]"
    if pa.types.is_duration(t):
        return f"duration[{t.unit}]"
    if pa.types.is_string(t):
        return "string"
    if pa.types.is_binary(t):
        return "binary"
    if pa.types.is_list(t):
        return f"list<{type_name(t.value_type)}>"
    if pa.types.is_null(t):
        return "null"
    raise TypeError(f"unsupported column type {t}")


def arrow_type(name: str, tz: str | None = None) -> pa.DataType:
    if name in _PRIMITIVE:
        return pa.bool_() if name == "bool" else (pa.date32() if name == "date32" else pa.from_numpy_dtype(_PRIMITIVE[name]))
    if name in ("string", "binary", "null"):
        return {"string": pa.string(), "binary": pa.binary(), "null": pa.null()}[name]
    m = re.fullmatch(r"(timestamp|duration)\[(s|ms|us|ns)\]", name)
    if m:
        return pa.timestamp(m[2], tz) if m[1] == "timestamp" else pa.duration(m[2])
    m = re.fullmatch(r"list<(.+)>", name)
    if m:
        return pa.list_(arrow_type(m[1]))
    raise C.FormatError(f"unknown table column type {name!r}")


def _normalize(arr: pa.Array) -> pa.Array:
    """Map Arrow variants with the same logical content onto the supported types."""
    t = arr.type
    if pa.types.is_dictionary(t):
        return _normalize(arr.cast(t.value_type))
    if pa.types.is_large_string(t) or pa.types.is_string_view(t):
        return arr.cast(pa.string())
    if pa.types.is_large_binary(t) or pa.types.is_binary_view(t):
        return arr.cast(pa.binary())
    if pa.types.is_large_list(t) or pa.types.is_list_view(t) or pa.types.is_fixed_size_list(t):
        arr = arr.cast(pa.list_(arr.type.value_type))
        t = arr.type
    if pa.types.is_list(t):
        child = _normalize(arr.flatten())
        offsets = pa.array(_list_lengths(arr).cumsum().astype(np.int32), pa.int32())
        offsets = pa.concat_arrays([pa.array([0], pa.int32()), offsets])
        return pa.ListArray.from_arrays(offsets, child, mask=_null_mask(arr))
    return arr


def _null_mask(arr):
    return pa.array(~_valid(arr)) if arr.null_count else None


# --- encoding -----------------------------------------------------------------------------


def _valid(arr: pa.Array) -> np.ndarray:
    return np.asarray(arr.is_valid().to_numpy(zero_copy_only=False), bool)


def _list_lengths(arr) -> np.ndarray:
    """Lengths that match ``arr.flatten()``: null lists count as empty, whatever their offsets."""
    return pc.list_value_length(arr).fill_null(0).to_numpy(zero_copy_only=False).astype(np.int32)


def _candidates(a: np.ndarray):
    if a.dtype.itemsize == 1:
        return [[{"name": "bytes"}, {"name": "zstd", "level": _ZLEVEL}]]
    out = []
    if a.dtype.kind in "iu":
        out.append([{"name": "delta", "axis": 0}, {"name": "pcodec", "level": 8}])
        out.append([{"name": "pcodec", "level": 8}])
    else:
        e = codecs.detect_decimal_exponent(a)
        if e is not None:
            out.append([{"name": "decimal", "exponent": e, "nan": "mask"}, {"name": "pcodec", "level": 8}])
        out.append([{"name": "pcodec", "level": 8}])
    out.append([{"name": "bytes"}, {"name": "shuffle", "element_size": a.dtype.itemsize}, {"name": "zstd", "level": _ZLEVEL}])
    out.append([{"name": "bytes"}, {"name": "zstd", "level": _ZLEVEL}])
    return out


def _part(a: np.ndarray, parts: list, data: list):
    a = np.ascontiguousarray(a)
    if a.size == 0:
        pipeline, b = [{"name": "bytes"}], b""
    else:
        cands = _candidates(a)
        i, b = codecs.encode_best(a, cands, "smallest")  # table parts are small
        pipeline = cands[i]
    parts.append([len(b), pipeline])
    data.append(b)


def _encode_values(arr: pa.Array, tname: str, parts, data, top: bool):
    if arr.null_count and not top:
        raise TypeError("nulls are allowed only at the top level of a column")
    if tname == "null":
        return
    if tname.startswith("list<"):
        _part(_list_lengths(arr), parts, data)
        _encode_values(arr.flatten(), tname[5:-1], parts, data, False)
    elif tname in ("string", "binary"):
        if arr.null_count:  # null slots hold an empty value (SPEC §2.5)
            arr = arr.fill_null("" if tname == "string" else b"")
        n = len(arr)
        offs = np.frombuffer(arr.buffers()[1], np.int32)[arr.offset : arr.offset + n + 1] if n else np.zeros(1, np.int32)
        _part(np.diff(offs).astype(np.int32), parts, data)
        buf = arr.buffers()[2]
        raw = bytes(buf)[offs[0] : offs[-1]] if buf is not None and n else b""
        _part(np.frombuffer(raw, np.uint8), parts, data)
    else:
        phys = _PRIMITIVE.get(tname, np.int64)  # timestamps and durations are int64
        if tname == "bool":
            v = arr.fill_null(False).to_numpy(zero_copy_only=False).astype(np.uint8)
        else:
            storage = arr.cast(pa.from_numpy_dtype(phys)) if not (pa.types.is_integer(arr.type) or pa.types.is_floating(arr.type)) else arr
            v = storage.fill_null(0).to_numpy(zero_copy_only=False).astype(phys, copy=False)
        _part(v, parts, data)


def encode(table) -> bytes:
    """Encode a pyarrow Table or polars DataFrame as a table BLOB payload."""
    if not isinstance(table, pa.Table):
        table = table.to_arrow()
    cols, data = [], []
    for field, col in zip(table.schema, table.columns):
        arr = _normalize(col.combine_chunks() if col.num_chunks != 1 else col.chunk(0))
        tname = type_name(arr.type)
        parts, start = [], len(data)
        if arr.null_count and tname != "null":
            valid = _valid(arr)
            _part(np.packbits(valid, bitorder="big"), parts, data)
        _encode_values(arr, tname, parts, data, True)
        c = {"name": field.name, "type": tname, "parts": parts}
        if arr.null_count and tname != "null":
            c["nulls"] = True
        if pa.types.is_timestamp(arr.type) and arr.type.tz:
            c["tz"] = arr.type.tz
        cols.append(c)
    header = zstandard.ZstdCompressor(level=_ZLEVEL).compress(
        json.dumps({"rows": table.num_rows, "columns": cols}, separators=(",", ":")).encode())
    return _U32.pack(len(header)) + header + b"".join(data)


# --- decoding -----------------------------------------------------------------------------


def _parse_header(b: bytes) -> tuple[dict, int]:
    (n,) = _U32.unpack_from(b, 0)
    if 4 + n > len(b):
        raise C.FormatError("truncated table header")
    h = json.loads(zstandard.ZstdDecompressor().decompress(bytes(b[4 : 4 + n])))
    return h, 4 + n


def _column_spans(h: dict, start: int) -> dict:
    spans, pos = {}, start
    for c in h["columns"]:
        size = sum(p[0] for p in c["parts"])
        spans[c["name"]] = (pos, size)
        pos += size
    return spans


class _Parts:
    def __init__(self, c: dict, buf: bytes):
        self.parts, self.buf, self.i, self.pos = c["parts"], buf, 0, 0

    def take(self, dtype, count) -> np.ndarray:
        length, pipeline = self.parts[self.i]
        b = self.buf[self.pos : self.pos + length]
        self.i += 1
        self.pos += length
        if count == 0:
            return np.zeros(0, dtype)
        return codecs.decode(b, pipeline, np.dtype(dtype), (count,))


def _decode_values(p: _Parts, tname: str, n: int, validity, tz=None) -> pa.Array:
    t = arrow_type(tname, tz)
    if tname == "null":
        return pa.nulls(n)
    if tname.startswith("list<"):
        lens = p.take(np.int32, n)
        offs = np.zeros(n + 1, np.int32)
        np.cumsum(lens, out=offs[1:])
        child = _decode_values(p, tname[5:-1], int(offs[-1]), None)
        return pa.Array.from_buffers(t, n, [validity, pa.py_buffer(offs)], children=[child])
    if tname in ("string", "binary"):
        lens = p.take(np.int32, n)
        offs = np.zeros(n + 1, np.int32)
        np.cumsum(lens, out=offs[1:])
        raw = p.take(np.uint8, int(offs[-1]))
        return pa.Array.from_buffers(t, n, [validity, pa.py_buffer(offs), pa.py_buffer(raw.tobytes())])
    v = p.take(_PRIMITIVE.get(tname, np.int64), n)
    if tname == "bool":
        mask = None if validity is None else ~np.unpackbits(np.frombuffer(validity, np.uint8), count=n, bitorder="little").astype(bool)
        return pa.array(v.astype(bool), pa.bool_(), mask=mask)
    return pa.Array.from_buffers(t, n, [validity, pa.py_buffer(np.ascontiguousarray(v))])


def _decode_column(c: dict, buf: bytes, n: int) -> pa.Array:
    p = _Parts(c, buf)
    validity = None
    if c.get("nulls"):
        valid = np.unpackbits(p.take(np.uint8, (n + 7) // 8), count=n, bitorder="big").astype(bool)
        validity = pa.py_buffer(np.packbits(valid, bitorder="little"))  # Arrow bitmaps are LSB first
    return _decode_values(p, c["type"], n, validity, c.get("tz"))


def decode(b: bytes, columns=None) -> pa.Table:
    """Decode a table BLOB payload (all columns, or the named ones in that order)."""
    h, start = _parse_header(b)
    spans = _column_spans(h, start)
    by_name = {c["name"]: c for c in h["columns"]}
    names = [c["name"] for c in h["columns"]] if columns is None else list(columns)
    arrays = []
    for name in names:
        off, size = spans[name]
        arrays.append(_decode_column(by_name[name], b[off : off + size], h["rows"]))
    return pa.Table.from_arrays(arrays, names=names)


def read(reader: C.Reader, ref: dict, columns=None, *, probe=1 << 16) -> pa.Table:
    """Read a table BLOB through ``reader``. With ``columns``, only the header and those
    columns' byte ranges are read (the record CRC is then not checked)."""
    if columns is None:
        return decode(reader.record(ref))
    start = ref["offset"] + C.RECORD_HEADER.size
    size = ref["length"] - C.RECORD_HEADER.size
    head = reader.read_at(start, min(size, probe))
    (n,) = _U32.unpack_from(head, 0)
    if 4 + n > len(head):
        head = reader.read_at(start, 4 + n)
    h, hstart = _parse_header(head)
    spans = _column_spans(h, hstart)
    by_name = {c["name"]: c for c in h["columns"]}
    missing = [c for c in columns if c not in by_name]
    if missing:
        raise KeyError(f"no columns {missing} in table")
    bufs = reader.read_many([(start + spans[c][0], spans[c][1]) for c in columns])
    arrays = [_decode_column(by_name[c], buf, h["rows"]) for c, buf in zip(columns, bufs)]
    return pa.Table.from_arrays(arrays, names=list(columns))


def columns_of(b: bytes) -> list[tuple[str, str]]:
    h, _ = _parse_header(b)
    return [(c["name"], c["type"]) for c in h["columns"]]
