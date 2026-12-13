"""Lossless codec pipelines (SPEC §5).

A pipeline is a list of step dicts. Phases: array->array filters, one array->bytes
serializer, then bytes->bytes compressors. An array declares several pipelines; each
chunk records which one encoded it. ``encode_best`` chooses one per chunk.
"""

from __future__ import annotations

import struct

import numpy as np
import zstandard
from numcodecs import PCodec


class NotApplicable(Exception):
    """A conditional step refused the chunk; the writer falls back to the next pipeline."""


# --- array -> array filters ---------------------------------------------------------------


def _uint_view(a: np.ndarray) -> np.ndarray:
    return a.view({4: np.uint32, 8: np.uint64, 2: np.uint16, 1: np.uint8}[a.dtype.itemsize])


_CANONICAL_NAN = {4: np.uint32(0x7FC00000), 8: np.uint64(0x7FF8000000000000)}


def _special_mask(a, step):
    """For ``"nan": "mask"``: positions of the values ``decimal`` can't store as ``int / 10^e``
    (NaN and -0.0), and which of them are -0.0; ``(None, None)`` when there are none. Refuses
    any NaN that isn't the canonical quiet NaN, since the decoder restores that bit pattern only.
    Without the mask, NaN and -0.0 make the chunk fall through to another pipeline."""
    nan = np.isnan(a)
    negz = (a == 0) & np.signbit(a)
    mask = nan | negz
    if not mask.any():
        return None, None
    if step.get("nan") != "mask":
        raise NotApplicable("NaN or -0.0")
    if nan.any() and (a.dtype.itemsize not in _CANONICAL_NAN or
                      (_uint_view(np.ascontiguousarray(a))[nan] != _CANONICAL_NAN[a.dtype.itemsize]).any()):
        raise NotApplicable("non-canonical NaN payload")
    return mask, negz


def _decimal_enc(a, step):
    if a.dtype.kind != "f":
        raise NotApplicable("decimal applies to floats only")
    if np.isinf(a).any():
        raise NotApplicable("infinite values")
    mask, negz = _special_mask(a, step)
    if mask is not None:
        a = np.where(mask, a.dtype.type(0), a)
    scale = 10.0 ** step["exponent"]
    ints = np.round(a.astype(np.float64) * scale)
    if ints.size and np.abs(ints).max() >= 2**53:
        raise NotApplicable("out of exact integer range")
    ints = ints.astype(np.int64)
    # check through the stored int64, as the decoder sees it
    back = (ints.astype(np.float64) / scale).astype(a.dtype)
    if not np.array_equal(_uint_view(back), _uint_view(np.ascontiguousarray(a))):
        raise NotApplicable("not exactly representable")
    if step.get("nan") == "mask":
        if mask is None:
            return ints, b""
        ints[negz] = 1  # under the mask: 0 stands for NaN, 1 for -0.0 (SPEC §5)
        return ints, zstandard.ZstdCompressor(level=5).compress(np.packbits(mask, axis=None, bitorder="big").tobytes())
    return ints


def _decimal_dec(a, step, dtype, side=None):
    out = (a.astype(np.float64) / 10.0 ** step["exponent"]).astype(dtype)
    if side:
        bits = np.frombuffer(zstandard.ZstdDecompressor().decompress(side), np.uint8)
        mask = np.unpackbits(bits, count=out.size, bitorder="big").astype(bool).reshape(out.shape)
        code = a[mask]
        if ((code != 0) & (code != 1)).any():
            raise ValueError("decimal: a masked value must be stored as 0 (NaN) or 1 (-0.0)")
        t = np.dtype(dtype).type
        out[mask] = np.where(code == 1, t(-0.0), t(np.nan))
    return out


SIDE_DATA = {"decimal": lambda step: step.get("nan") == "mask"}  # steps that carry side data


def _accumulate(ufunc, a, ax):
    """``ufunc.accumulate`` along ``ax``. Along any axis but the last, a loop of whole-slab
    operations: numpy's accumulate there walks memory with a stride and is ~10x slower."""
    if ax == a.ndim - 1 or a.ndim == 0:
        return ufunc.accumulate(a, axis=ax, dtype=a.dtype)
    out = np.empty_like(a)
    lead = (slice(None),) * ax
    if a.shape[ax]:
        out[lead + (0,)] = a[lead + (0,)]
    for i in range(1, a.shape[ax]):
        ufunc(out[lead + (i - 1,)], a[lead + (i,)], out=out[lead + (i,)])
    return out


def _delta_enc(a, step):
    if a.dtype.kind not in "iu":
        raise NotApplicable("delta applies to integers only")
    ax = step["axis"]
    out = np.empty_like(a)
    lead = (slice(None),) * ax
    out[lead + (slice(0, 1),)] = a[lead + (slice(0, 1),)]
    np.subtract(a[lead + (slice(1, None),)], a[lead + (slice(None, -1),)], out=out[lead + (slice(1, None),)])
    return out


def _delta_dec(a, step, dtype):
    return _accumulate(np.add, a, step["axis"])


def _xor_enc(a, step):
    if a.dtype.kind != "f":
        raise NotApplicable("xor applies to floats only")
    ax = step["axis"]
    u = _uint_view(np.ascontiguousarray(a))
    out = u.copy()
    if a.shape[ax] >= 2:
        s1 = [slice(None)] * a.ndim
        s0 = list(s1)
        s1[ax] = slice(1, None)
        s0[ax] = slice(None, -1)
        out[tuple(s1)] ^= u[tuple(s0)]
    return out


def _xor_dec(a, step, dtype):
    return _accumulate(np.bitwise_xor, a, step["axis"]).view(dtype)


FILTERS = {
    "decimal": (_decimal_enc, _decimal_dec),
    "delta": (_delta_enc, _delta_dec),
    "xor": (_xor_enc, _xor_dec),
}

# --- array -> bytes serializers -----------------------------------------------------------


def _bytes_enc(a, step):
    return np.ascontiguousarray(a).astype(a.dtype.newbyteorder("<"), copy=False).tobytes()


def _bytes_dec(b, step, dtype, shape):
    return np.frombuffer(b, dtype=np.dtype(dtype).newbyteorder("<")).reshape(shape)


def _pcodec_enc(a, step):
    if a.dtype.itemsize < 2:
        raise NotApplicable("pcodec supports 16-, 32- and 64-bit numbers only")
    return PCodec(level=step.get("level", 8)).encode(np.ascontiguousarray(a))


def _pcodec_dec(b, step, dtype, shape):
    return np.frombuffer(PCodec().decode(b), dtype=dtype).reshape(shape)


SERIALIZERS = {"bytes": (_bytes_enc, _bytes_dec), "pcodec": (_pcodec_enc, _pcodec_dec)}

# --- bytes -> bytes compressors -----------------------------------------------------------

_SHUFFLE_BLOCK = 65536  # elements per pass, so a block's output stays in cache


def _shuffle_enc(b, step):
    """Byte shuffle: byte k of every element, for k = 0..s-1. Trailing bytes that don't make a
    whole element are copied unchanged, so the output has the input's length."""
    return _shuffle(b, step["element_size"], True)


def _shuffle_dec(b, step):
    return _shuffle(b, step["element_size"], False)


def _shuffle(b, s, enc):
    """One strided copy per byte position, in cache-sized blocks: about twice as fast as a
    numpy transpose, and it scales on threads. Returns a memoryview of the new buffer."""
    src = np.frombuffer(b, np.uint8)
    n = len(src) // s
    out = np.empty(len(src), np.uint8)
    out[n * s :] = src[n * s :]
    if enc:
        elems, planes = src[: n * s].reshape(n, s), out[: n * s].reshape(s, n)
    else:
        planes, elems = src[: n * s].reshape(s, n), out[: n * s].reshape(n, s)
    for i in range(0, n, _SHUFFLE_BLOCK):
        j = min(i + _SHUFFLE_BLOCK, n)
        for k in range(s):
            if enc:
                planes[k, i:j] = elems[i:j, k]
            else:
                elems[i:j, k] = planes[k, i:j]
    return memoryview(out)


def _zstd_enc(b, step):
    return zstandard.ZstdCompressor(level=step.get("level", 5)).compress(b)


def _zstd_dec(b, step):
    return zstandard.ZstdDecompressor().decompress(b)


COMPRESSORS = {"shuffle": (_shuffle_enc, _shuffle_dec), "zstd": (_zstd_enc, _zstd_dec)}


# --- pipeline -----------------------------------------------------------------------------


def _split(pipeline):
    for i, step in enumerate(pipeline):
        if step["name"] in SERIALIZERS:
            return pipeline[:i], step, pipeline[i + 1 :]
    raise ValueError(f"pipeline has no serializer: {pipeline}")


def validate(pipeline):
    filters, _ser, comps = _split(pipeline)
    for s in filters:
        if s["name"] not in FILTERS:
            raise ValueError(f"unknown or misplaced filter {s['name']!r}")
        if s["name"] == "decimal":
            if not isinstance(s.get("exponent"), int):
                raise ValueError("decimal needs an integer exponent")
            if s.get("nan") not in (None, "mask"):
                raise ValueError("decimal nan must be absent or 'mask'")
    for s in comps:
        if s["name"] not in COMPRESSORS:
            raise ValueError(f"unknown or misplaced compressor {s['name']!r}")
        if s["name"] == "shuffle" and s.get("element_size") not in (2, 4, 8):
            raise ValueError("shuffle needs element_size 2, 4 or 8")


def _has_side(step) -> bool:
    f = SIDE_DATA.get(step["name"])
    return bool(f and f(step))


def encode(a: np.ndarray, pipeline, cache: dict | None = None) -> bytes:
    """Encode ``a`` with ``pipeline``. ``cache`` (a dict, one per array) keeps intermediate
    results keyed by the steps that produced them, so pipelines that share leading steps
    (``encode_best``) compute them once."""
    filters, ser, comps = _split(pipeline)
    key = ()

    def step(s, fn, x):
        nonlocal key
        key += (repr(sorted(s.items())),)
        if cache is None:
            return fn(x)
        if key not in cache:
            cache[key] = fn(x)
        return cache[key]

    sides = []
    for s in filters:
        a = step(s, lambda x, s=s: FILTERS[s["name"]][0](x, s), a)
        if _has_side(s):
            a, side = a
            sides.append(struct.pack("<I", len(side)) + side)
    b = step(ser, lambda x: SERIALIZERS[ser["name"]][0](x, ser), a)
    for s in comps:
        b = step(s, lambda x, s=s: COMPRESSORS[s["name"]][0](x, s), b)
    return b"".join([*sides, b])  # b may be a memoryview


def decode(b: bytes, pipeline, dtype, shape, box=None) -> np.ndarray:
    """Decode an array of ``shape``. With ``box`` (a (start, stop) pair per axis), return only
    that region: the serializer still decodes everything, but filters are undone only where
    the region needs them (a running filter along an axis needs the positions before the
    region; for a single position it is a reduction instead of a running total)."""
    filters, ser, comps = _split(pipeline)
    sides = {}
    pos = 0
    for i, s in enumerate(filters):  # side data comes first, in filter order (SPEC §5)
        if _has_side(s):
            (n,) = struct.unpack_from("<I", b, pos)
            sides[i] = bytes(b[pos + 4 : pos + 4 + n])
            pos += 4 + n
    b = b[pos:]
    for s in reversed(comps):
        b = COMPRESSORS[s["name"]][1](b, s)
    # dtype after the filters: walk them forward on a 0-size array to discover it
    probe = np.zeros((0,) * len(shape), dtype=dtype)
    dtypes = [np.dtype(dtype)]
    for s in filters:
        probe = _probe(probe, s)
        dtypes.append(probe.dtype)
    a = SERIALIZERS[ser["name"]][1](b, ser, dtypes[-1], shape)
    undo = list(zip(reversed(range(len(filters))), reversed(filters), reversed(dtypes[:-1])))
    if box is not None and not sides:
        want = [tuple(box)]  # the region each undo step must produce, last step first
        for _, s, _ in reversed(undo[1:]):
            want.append(_needs(s, want[-1]))
        want.reverse()
        a = a[tuple(slice(*r) for r in (_needs(undo[0][1], want[0]) if undo else box))]
        for (_, s, dt), w in zip(undo, want):
            a = _undo_region(s, a, dt, w)
        return np.asarray(a, dtype=dtype)
    for i, s, dt in undo:
        if i in sides:
            a = FILTERS[s["name"]][1](a, s, dt, sides[i])
        else:
            a = FILTERS[s["name"]][1](a, s, dt)
    a = np.asarray(a, dtype=dtype).reshape(shape)
    return a if box is None else a[tuple(slice(*r) for r in box)]


RUNNING = {"delta": np.add, "xor": np.bitwise_xor}  # filters undone by a running total along an axis


def _needs(step, region):
    """The input region undoing ``step`` needs to produce ``region``."""
    if step["name"] not in RUNNING:
        return region
    r = list(region)
    r[step["axis"]] = (0, r[step["axis"]][1])
    return r


def _undo_region(step, a, dt, region):
    """Undo ``step`` on ``a``, which covers ``_needs(step, region)``, giving ``region``."""
    uf = RUNNING.get(step["name"])
    if uf is None:
        return FILTERS[step["name"]][1](a, step, dt)
    ax = step["axis"]
    lo, hi = region[ax]
    if hi - lo == 1:
        r = uf.reduce(a, axis=ax, dtype=a.dtype, keepdims=True)
    else:
        r = _accumulate(uf, a, ax)[(slice(None),) * ax + (slice(lo, hi),)]
    return r.view(dt) if step["name"] == "xor" else r


def _probe(probe, step):
    name = step["name"]
    if name == "decimal":
        return probe.astype(np.int64)
    if name == "xor":
        return _uint_view(probe)
    return probe


RANK_MARGIN = 0.10  # "ranked": candidates within this fraction of the best estimate are encoded in full
RANK_ZSTD_LEVEL = 1  # "ranked": zstd level used for the estimates


def encode_best(a: np.ndarray, pipelines, mode="ranked") -> tuple[int, bytes]:
    """Encode ``a`` with one of ``pipelines``; returns (pipeline index, bytes). Modes:

    - ``smallest``: encode with every pipeline and keep the smallest result;
    - ``ranked``: estimate each pipeline's size with zstd at a fast level (pipelines without
      zstd are encoded as they are), then encode in full only those within ``RANK_MARGIN`` of
      the best estimate. The last pipeline, the unconditional fallback, is tried only when no
      other applies. About 3x faster than ``smallest`` and within ~0.01% of its size;
    - ``first``: the first pipeline that applies."""
    if mode == "ranked":
        cache, est = {}, {}
        for i, p in enumerate(pipelines[:-1]):
            q = [{**s, "level": min(s.get("level", 5), RANK_ZSTD_LEVEL)} if s["name"] == "zstd" else s for s in p]
            try:
                est[i] = (q == p, encode(a, q, cache))
            except NotApplicable:
                continue
        if not est:
            return len(pipelines) - 1, encode(a, pipelines[-1])
        low = min(len(b) for _, b in est.values())
        best = None
        for i, (exact, b) in est.items():
            if len(b) <= low * (1 + RANK_MARGIN):
                b = b if exact else encode(a, pipelines[i], cache)
                if best is None or len(b) < len(best[1]):
                    best = (i, b)
        return best
    best = None
    for i, p in enumerate(pipelines):
        try:
            b = encode(a, p)
        except NotApplicable:
            continue
        if best is None or len(b) < len(best[1]):
            best = (i, b)
        if mode == "first":
            break
    if best is None:
        raise ValueError("no pipeline could encode the chunk (last pipeline must be unconditional)")
    return best


# --- defaults -----------------------------------------------------------------------------


def detect_decimal_exponent(sample: np.ndarray, max_exponent=6):
    """Smallest e such that every finite value round-trips through round(v*10^e). -0.0 is
    ignored: the exponent concerns the other values, and ``"nan": "mask"`` stores -0.0."""
    if sample.dtype.kind != "f":
        return None
    v = sample[np.isfinite(sample) & ~((sample == 0) & np.signbit(sample))]
    if v.size == 0:
        return None
    for e in range(max_exponent + 1):
        try:
            _decimal_enc(v, {"exponent": e})
            return e
        except NotApplicable:
            continue
    return None


def default_pipelines(dtype, axis: int | None, sample: np.ndarray | None = None):
    """Candidate pipelines for an array; the writer chooses one per chunk (``encode_best``). ``axis`` is
    the dimension to try delta/xor along (a sorted axis such as time), or None."""
    dtype = np.dtype(dtype)
    ts = dtype.itemsize
    out = []
    if dtype.kind == "f":
        e = detect_decimal_exponent(sample) if sample is not None else None
        if e is not None:
            p = [{"name": "decimal", "exponent": e, "nan": "mask"}]
            if axis is not None:
                p.append({"name": "delta", "axis": axis})
            out.append(p + [{"name": "pcodec", "level": 8}])
        if axis is not None:
            out.append([{"name": "xor", "axis": axis}, {"name": "bytes"},
                        {"name": "shuffle", "element_size": ts}, {"name": "zstd", "level": 5}])
        out.append([{"name": "pcodec", "level": 8}])
    elif dtype.kind in "iu":
        shuf = [{"name": "shuffle", "element_size": ts}] if ts >= 2 else []
        if axis is not None:
            # delta + pcodec first: it is usually smallest, and slices use the first pipeline
            if ts >= 2:
                out.append([{"name": "delta", "axis": axis}, {"name": "pcodec", "level": 8}])
            out.append([{"name": "delta", "axis": axis}, {"name": "bytes"}, *shuf, {"name": "zstd", "level": 5}])
        if shuf:
            out.append([{"name": "bytes"}, *shuf, {"name": "zstd", "level": 5}])
    # unconditional fallback, always last
    out.append([{"name": "bytes"}, {"name": "zstd", "level": 5}])
    return out
