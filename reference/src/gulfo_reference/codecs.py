"""Decoding codec pipelines (SPEC §5).

A pipeline is a list of steps: array -> array filters, one array -> bytes serializer, then
bytes -> bytes compressors. Decoding runs them in reverse. Every decoder knows the size its
output must have and rejects anything else (§6.3).

``CORE_ONLY`` makes this a core reader (§5): ``pcodec`` is then an unsupported step.
"""

from __future__ import annotations

import struct

import numpy as np

from .container import FormatError, Unsupported, unzstd

CORE_ONLY = False

DTYPES = ("bool", "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float32", "float64")
_PARAMS = {  # the parameters each step may have (§2.6: an unknown parameter makes it unsupported)
    "decimal": {"exponent", "mask"}, "delta": {"axis"}, "xor": {"axis"}, "bytes": set(),
    "pcodec": {"level"}, "zstd": {"level"}, "shuffle": {"element_size"},
}
FILTERS = ("decimal", "delta", "xor")
SERIALIZERS = ("bytes", "pcodec")
COMPRESSORS = ("zstd", "shuffle")
_CANONICAL_NAN = {4: 0x7FC00000, 8: 0x7FF8000000000000}


def np_dtype(name: str) -> np.dtype:
    if name not in DTYPES:
        raise Unsupported(f"unknown dtype {name!r}")
    return np.dtype(name).newbyteorder("<") if name != "bool" else np.dtype(bool)


def _uint(dt: np.dtype) -> np.dtype:
    return np.dtype(f"<u{dt.itemsize}")


def check_step(s) -> None:
    """Raise Unsupported for a step this reader can't decode, FormatError for a malformed one."""
    if not isinstance(s, dict) or not isinstance(s.get("name"), str):
        raise FormatError(f"bad pipeline step {s!r}")
    name = s["name"]
    if name not in _PARAMS or (CORE_ONLY and name == "pcodec"):
        raise Unsupported(f"unsupported codec step {name!r}")
    extra = set(s) - {"name"} - _PARAMS[name]
    if extra:
        raise Unsupported(f"codec step {name!r} has unknown parameters {sorted(extra)}")
    if name == "decimal":
        e = s.get("exponent")
        if not isinstance(e, int) or isinstance(e, bool) or not 0 <= e <= 22:
            raise FormatError(f"decimal exponent {e!r} isn't an integer from 0 to 22")
        if not isinstance(s.get("mask", False), bool):
            raise FormatError("decimal mask must be true or false")
    if name in ("delta", "xor") and (not isinstance(s.get("axis"), int) or isinstance(s.get("axis"), bool)):
        raise FormatError(f"{name} needs an integer axis")
    if name == "shuffle" and s.get("element_size") not in (2, 4, 8):
        raise FormatError("shuffle needs element_size 2, 4 or 8")


def split(pipeline):
    """(filters, serializer, compressors), after checking every step and the phase order."""
    if not isinstance(pipeline, list):
        raise FormatError(f"a pipeline must be a list: {pipeline!r}")
    for s in pipeline:
        check_step(s)
    names = [s["name"] for s in pipeline]
    sers = [i for i, n in enumerate(names) if n in SERIALIZERS]
    if len(sers) != 1:
        raise FormatError(f"a pipeline needs exactly one serializer: {names}")
    i = sers[0]
    if any(n not in FILTERS for n in names[:i]) or any(n not in COMPRESSORS for n in names[i + 1 :]):
        raise FormatError(f"pipeline steps out of order: {names}")
    return pipeline[:i], pipeline[i], pipeline[i + 1 :]


def _types(filters, dtype: np.dtype, ndim: int) -> list[np.dtype]:
    """The dtype entering each filter, then the serializer's input dtype (§5)."""
    out = [dtype]
    for s in filters:
        dt = out[-1]
        if s["name"] == "decimal":
            if dt.kind != "f":
                raise FormatError("decimal applies to floats only")
            out.append(np.dtype("<i8"))
        elif s["name"] == "delta":
            if dt.kind not in "iu":
                raise FormatError("delta applies to integers only")
            out.append(dt)
        else:  # xor
            if dt.kind != "f":
                raise FormatError("xor applies to floats only")
            out.append(_uint(dt))
        if s["name"] != "decimal" and not 0 <= s["axis"] < ndim:
            raise FormatError(f"{s['name']} axis {s['axis']} out of range for {ndim} dimensions")
    return out


def _bytes_dec(b, dt, shape):
    n = int(np.prod(shape, dtype=np.int64))
    if len(b) != n * dt.itemsize:
        raise FormatError(f"bytes: {len(b)} bytes for {n} values of {dt}")
    if dt == np.dtype(bool):
        u = np.frombuffer(b, np.uint8)
        if (u > 1).any():
            raise FormatError("bool bytes other than 0 and 1")
        return u.view(bool).reshape(shape)
    return np.frombuffer(b, dt).reshape(shape)


def _pcodec_dec(b, dt, shape):
    if dt.itemsize < 2 or dt.kind not in "iuf":
        raise FormatError(f"pcodec doesn't take {dt}")
    n = int(np.prod(shape, dtype=np.int64))
    try:
        from pcodec import standalone
    except ImportError as e:  # pragma: no cover
        raise Unsupported("pcodec isn't installed") from e
    try:
        out = standalone.simple_decompress(bytes(b))
    except Exception as e:  # noqa: BLE001 - pcodec raises its own errors
        raise FormatError(f"bad pcodec stream: {e}") from None
    out = np.asarray(out)
    if out.dtype.kind != dt.kind or out.dtype.itemsize != dt.itemsize:
        raise FormatError(f"pcodec stream holds {out.dtype}, expected {dt}")
    if out.size != n:
        raise FormatError(f"pcodec stream holds {out.size} values, expected {n}")
    return out.astype(dt, copy=False).reshape(shape)


def _shuffle_dec(b, s):
    src = np.frombuffer(b, np.uint8)
    n = len(src) // s
    out = np.empty(len(src), np.uint8)
    out[n * s :] = src[n * s :]
    out[: n * s] = src[: n * s].reshape(s, n).T.reshape(-1)
    return out.tobytes()


def _running(ufunc, a, ax):
    if a.shape[ax] == 0:
        return a
    return ufunc.accumulate(a, axis=ax, dtype=a.dtype)


def bits(side: bytes, n: int) -> np.ndarray:
    """A zstd-compressed MSB-first bit array of ``n`` bits."""
    raw = unzstd(side, (n + 7) // 8)
    return np.unpackbits(np.frombuffer(raw, np.uint8), count=n, bitorder="big").astype(bool)


def decode(b: bytes, pipeline, dtype, shape) -> np.ndarray:
    """Decode an encoded chunk, slice box or table part of ``dtype`` and ``shape``."""
    dt = np_dtype(dtype) if isinstance(dtype, str) else np.dtype(dtype)
    shape = tuple(int(x) for x in shape)
    n = int(np.prod(shape, dtype=np.int64))
    filters, ser, comps = split(pipeline)
    types = _types(filters, dt, len(shape))
    b = memoryview(bytes(b))
    sides = {}
    for i, s in enumerate(filters):  # side data comes first, in filter order (§5)
        if s["name"] == "decimal" and s.get("mask"):
            if len(b) < 4:
                raise FormatError("truncated side data")
            (k,) = struct.unpack_from("<I", b, 0)
            if 4 + k > len(b):
                raise FormatError("truncated side data")
            sides[i] = bytes(b[4 : 4 + k])
            b = b[4 + k :]
    # bytes give exactly n * itemsize; pcodec output has no fixed size, so zstd before it is capped
    exact = n * types[-1].itemsize if ser["name"] == "bytes" else None
    out = bytes(b)
    for s in reversed(comps):
        if s["name"] == "zstd":
            out = unzstd(out, exact, limit=max(1 << 16, 2 * n * types[-1].itemsize + 4096))
        else:
            out = _shuffle_dec(out, s["element_size"])
    a = _bytes_dec(out, types[-1], shape) if ser["name"] == "bytes" else _pcodec_dec(out, types[-1], shape)
    for i in reversed(range(len(filters))):
        s, t = filters[i], types[i]
        if s["name"] == "delta":
            a = _running(np.add, np.array(a, dtype=t), s["axis"])
        elif s["name"] == "xor":
            a = _running(np.bitwise_xor, np.array(a, dtype=_uint(t)), s["axis"]).view(t)
        else:
            a = _decimal_dec(np.asarray(a, np.int64), s, t, sides.get(i))
    return np.ascontiguousarray(a, dtype=dt).reshape(shape)


def _decimal_dec(a, s, dt, side):
    out = (a.astype(np.float64) / 10.0 ** s["exponent"]).astype(dt)
    if s.get("mask") and side:
        mask = bits(side, a.size).reshape(a.shape)
        code = a[mask]
        if ((code != 0) & (code != 1)).any():
            raise FormatError("decimal: a masked value must be stored as 0 (NaN) or 1 (-0.0)")
        u = out.view(_uint(dt))
        u[mask] = np.where(code == 1, np.array(-0.0, dt).view(_uint(dt)), _CANONICAL_NAN[dt.itemsize])
    return out
