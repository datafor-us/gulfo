"""Table columns between Arrow and the native module's column dicts (see ``src/lib.rs``).

The Gulfo table types (SPEC §2.5) are bool, integers, floats, date32, timestamp[unit] (with an
optional time zone), duration[unit], string, binary, null and list<T>. Arrow variants with the
same content (large and view strings, dictionaries, large lists...) map onto those, as in the
reference implementation. Null rows hold zero or an empty value; lists may not hold nulls.
"""

from __future__ import annotations

import re

import numpy as np
import polars as pl
import pyarrow as pa
import pyarrow.compute as pc

_PHYSICAL = {
    "bool": np.bool_, "int8": np.int8, "int16": np.int16, "int32": np.int32, "int64": np.int64,
    "uint8": np.uint8, "uint16": np.uint16, "uint32": np.uint32, "uint64": np.uint64,
    "float32": np.float32, "float64": np.float64, "date32": np.int32,
}


def type_name(t: pa.DataType) -> str:
    if pa.types.is_boolean(t):
        return "bool"
    if pa.types.is_integer(t) or pa.types.is_floating(t):
        name = {"float": "float32", "double": "float64", "halffloat": None}.get(str(t), str(t))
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
    if name == "bool":
        return pa.bool_()
    if name == "date32":
        return pa.date32()
    if name in _PHYSICAL:
        return pa.from_numpy_dtype(_PHYSICAL[name])
    if name in ("string", "binary", "null"):
        return {"string": pa.string(), "binary": pa.binary(), "null": pa.null()}[name]
    m = re.fullmatch(r"(timestamp|duration)\[(s|ms|us|ns)\]", name)
    if m:
        return pa.timestamp(m[2], tz) if m[1] == "timestamp" else pa.duration(m[2])
    m = re.fullmatch(r"list<(.+)>", name)
    if m:
        return pa.list_(arrow_type(m[1]))
    raise TypeError(f"unknown table column type {name!r}")


def _normalize(arr: pa.Array) -> pa.Array:
    t = arr.type
    if pa.types.is_dictionary(t):
        return _normalize(arr.cast(t.value_type))
    if pa.types.is_large_string(t) or pa.types.is_string_view(t):
        return arr.cast(pa.string())
    if pa.types.is_large_binary(t) or pa.types.is_binary_view(t):
        return arr.cast(pa.binary())
    if pa.types.is_large_list(t) or pa.types.is_list_view(t) or pa.types.is_fixed_size_list(t):
        return arr.cast(pa.list_(_normalize(arr.flatten()).type))
    if pa.types.is_list(t) and _normalize(arr.flatten()).type != t.value_type:
        return arr.cast(pa.list_(_normalize(arr.flatten()).type))
    return arr


def _values(arr: pa.Array, tname: str) -> dict:
    """The values of ``arr`` (normalized) as a native dict, without name or validity."""
    d = {"type": tname, "len": len(arr)}
    if tname == "null":
        return d
    if tname.startswith("list<"):
        child = arr.flatten()
        if child.null_count:
            raise TypeError("nulls are allowed only at the top level of a column")
        d["lens"] = pc.list_value_length(arr).fill_null(0).to_numpy(zero_copy_only=False).astype(np.int32)
        d["child"] = _values(child, tname[5:-1])
    elif tname in ("string", "binary"):
        if arr.null_count:
            arr = arr.fill_null("" if tname == "string" else b"")
        n = len(arr)
        offs = np.frombuffer(arr.buffers()[1], np.int32)[arr.offset : arr.offset + n + 1] if n else np.zeros(1, np.int32)
        buf = arr.buffers()[2]
        d["lens"] = np.diff(offs).astype(np.int32)
        d["data"] = bytes(buf)[offs[0] : offs[-1]] if buf is not None and n else b""
    elif tname == "bool":
        d["values"] = np.asarray(arr.fill_null(False).to_numpy(zero_copy_only=False), np.bool_)
    else:
        phys = _PHYSICAL.get(tname, np.int64)  # timestamps and durations are int64
        if not (pa.types.is_integer(arr.type) or pa.types.is_floating(arr.type)):
            arr = arr.cast(pa.from_numpy_dtype(phys))
        d["values"] = np.ascontiguousarray(arr.fill_null(0).to_numpy(zero_copy_only=False).astype(phys, copy=False))
    return d


def to_native(name: str, arr) -> dict:
    """An Arrow array (or chunked array) as a native column dict."""
    if isinstance(arr, pa.ChunkedArray):
        arr = arr.combine_chunks() if arr.num_chunks != 1 else arr.chunk(0)
    arr = _normalize(arr)
    tname = type_name(arr.type)
    d = {"name": name, **_values(arr, tname)}
    if pa.types.is_timestamp(arr.type) and arr.type.tz:
        d["tz"] = arr.type.tz
    if arr.null_count and tname != "null":
        d["valid"] = np.asarray(arr.is_valid().to_numpy(zero_copy_only=False), np.bool_)
    return d


def _bitmap(valid) -> pa.Buffer | None:
    return None if valid is None else pa.py_buffer(np.packbits(valid, bitorder="little").tobytes())


def _offsets(lens) -> pa.Buffer:
    return pa.py_buffer(np.concatenate([[0], np.cumsum(lens, dtype=np.int64)]).astype(np.int32).tobytes())


def _arrow(d: dict, tz=None, valid=None) -> pa.Array:
    tname, n = d["type"], d["len"]
    t = arrow_type(tname, tz)
    if tname == "null":
        return pa.nulls(n)
    if tname.startswith("list<"):
        return pa.Array.from_buffers(t, n, [_bitmap(valid), _offsets(d["lens"])], children=[_arrow(d["child"])])
    if tname in ("string", "binary"):
        return pa.Array.from_buffers(t, n, [_bitmap(valid), _offsets(d["lens"]), pa.py_buffer(d["data"])])
    if tname == "bool":
        return pa.array(d["values"], pa.bool_(), mask=None if valid is None else ~valid)
    return pa.Array.from_buffers(t, n, [_bitmap(valid), pa.py_buffer(np.ascontiguousarray(d["values"]).tobytes())])


def from_native(d: dict) -> pa.Array:
    """A native column dict as an Arrow array."""
    return _arrow(d, d.get("tz"), d.get("valid"))


def to_polars(columns: list[dict]) -> pl.DataFrame:
    if not columns:
        return pl.DataFrame()
    return pl.from_arrow(pa.table({c["name"]: from_native(c) for c in columns}))


def frame_to_native(rows) -> tuple[list[dict], int]:
    """Catalog rows (a polars DataFrame, a pyarrow Table, or a dict of columns) as native
    columns and a row count."""
    if isinstance(rows, dict):
        rows = pl.DataFrame(rows)
    t = rows if isinstance(rows, pa.Table) else rows.to_arrow()
    return [to_native(name, col) for name, col in zip(t.column_names, t.columns)], t.num_rows


def values_to_native(name: str, values) -> dict:
    """Axis values (anything ``np.asarray`` takes) as a native column."""
    return to_native(name, pa.array(np.asarray(values)))


def values_from_native(d: dict) -> np.ndarray:
    return from_native(d).to_numpy(zero_copy_only=False)
