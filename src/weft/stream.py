"""Sequential (non-seeking) reading of a weft file or stream (SPEC §7)."""

from __future__ import annotations

import bisect
import json
import math
import os
import struct
import zlib
from dataclasses import dataclass

import numpy as np
import polars as pl
import zstandard

from . import codecs
from . import container as C
from . import table
from .file import _axis_values
from .grid import read_grid


@dataclass
class GridEvent:
    grid: object


@dataclass
class SchemaEvent:
    name: str
    meta: dict
    axes: dict  # axis name -> values, in dimension order


@dataclass
class CatalogEvent:
    name: str
    start: int  # first entry index
    rows: pl.DataFrame


@dataclass
class ChunkEvent:
    name: str
    level: int
    coords: tuple
    start: tuple  # index of the chunk's first element; entry and axis chunks are never trimmed
    data: np.ndarray


@dataclass
class SliceEvent:
    """Part of a chunk (SPEC §2.3): ``data`` replaces the box starting at ``start``."""
    name: str
    level: int
    coords: tuple
    start: tuple  # absolute index of the box's first element
    data: np.ndarray


@dataclass
class EndEvent:
    manifest: dict | None  # None if the stream had no footer


class _BlobStore:
    """Holds the BLOB records seen so far and serves reads by absolute offset, so that
    grid and axis definitions can be decoded exactly as from a random-access file."""

    def __init__(self):
        self._starts: list[int] = []
        self._recs: list[bytes] = []
        self.reads = self.bytes_read = 0

    def add(self, offset, rec):
        self._starts.append(offset)
        self._recs.append(rec)

    def read_at(self, offset, length):
        i = bisect.bisect_right(self._starts, offset) - 1
        if i < 0:
            raise C.FormatError(f"stream reference to offset {offset} before any BLOB")
        rel = offset - self._starts[i]
        rec = self._recs[i]
        if rel + length > len(rec):
            raise C.FormatError(f"stream reference to offset {offset} is not inside an earlier BLOB")
        return rec[rel : rel + length]

    def record(self, r, verify=True):
        return C.unpack_record(self.read_at(r["offset"], r["length"]), verify)[1]


def _read_exact(f, n):
    b = f.read(n)
    while len(b) < n:
        more = f.read(n - len(b))
        if not more:
            break
        b += more
    return b


def iter_stream(f, grid=None, base_dir=None, decode=True):
    """Yield events from a binary file object read strictly sequentially.

    ``grid`` supplies the grid when the stream references an external grid file; otherwise
    ``href`` is resolved against ``base_dir``. A chunk key can appear more than once (after
    appends), and slices write parts of chunks: apply CHNK and SLCE events in order.
    """
    head = _read_exact(f, C.HEADER_SIZE)
    C.unpack_header(head)
    pos = C.HEADER_SIZE
    blobs = _BlobStore()
    arrays_by_id: dict[int, dict] = {}
    while True:
        rh = _read_exact(f, C.RECORD_HEADER.size)
        if len(rh) == 0:
            yield EndEvent(None)
            return
        if len(rh) < C.RECORD_HEADER.size:
            raise C.FormatError("truncated stream")
        rtype, n, crc = C.RECORD_HEADER.unpack(rh)
        if rtype == C.TRAILER_MAGIC[:4] or not rtype.isalpha():
            raise C.FormatError(f"bad record type at offset {pos}")
        payload = _read_exact(f, n)
        if len(payload) < n:
            raise C.FormatError("truncated stream")
        if zlib.crc32(payload) != crc:
            raise C.FormatError(f"CRC mismatch in {rtype!r} record at {pos}")
        if rtype == b"BLOB":
            blobs.add(pos, rh + payload)
        elif rtype == b"GRID":
            gdef = json.loads(payload)
            if "href" in gdef:
                if grid is None:
                    from .file import open_file
                    gf = open_file(os.path.join(base_dir or ".", gdef["href"]))
                    grid = gf.grid
                if grid.fingerprint != gdef["fingerprint"]:
                    raise C.FormatError("external grid fingerprint does not match")
            else:
                grid = read_grid(gdef, blobs)
            yield GridEvent(grid)
        elif rtype == b"SCHM":
            meta = json.loads(payload)
            axes = {a["name"]: _axis_values(blobs.record(a["values"]))
                    for a in meta.get("axes", [])}
            meta["fill_value"] = C.parse_fill(meta["fill_value"])
            arrays_by_id[meta["id"]] = meta
            yield SchemaEvent(meta["name"], meta, axes)
        elif rtype == b"CATL":
            aid, start = struct.unpack_from("<HQ", payload)
            rows = pl.from_arrow(table.decode(payload[10:]))
            yield CatalogEvent(arrays_by_id[aid]["name"], start, rows)
        elif rtype == b"CHNK":
            aid, level, coords, pidx, data = C.parse_chunk_payload(payload)
            meta = arrays_by_id.get(aid)
            if meta is None:
                raise C.FormatError("CHNK before its SCHM")
            ch = meta["chunks"]
            # entry and axis chunks are full size; spatial edge chunks are trimmed
            full = (*[math.inf] * (1 + len(meta.get("axes", []))), *grid.spatial_shape(level))
            start = tuple(c * s for c, s in zip(coords, ch))
            shape = tuple(min(s, n - a) for s, n, a in zip(ch, full, start))
            arr = None
            if decode:
                arr = codecs.decode(data, meta["pipelines"][pidx], np.dtype(meta["dtype"]), shape)
            yield ChunkEvent(meta["name"], level, tuple(coords), start, arr)
        elif rtype == b"SLCE":
            aid, level, coords, bs, bn, pidx, data = C.parse_slice_payload(payload)
            meta = arrays_by_id.get(aid)
            if meta is None:
                raise C.FormatError("SLCE before its SCHM")
            start = tuple(c * s + b for c, s, b in zip(coords, meta["chunks"], bs))
            arr = codecs.decode(data, meta["pipelines"][pidx], np.dtype(meta["dtype"]), tuple(bn)) if decode else None
            yield SliceEvent(meta["name"], level, tuple(coords), start, arr)
        elif rtype == b"FOOT":
            man = json.loads(zstandard.ZstdDecompressor().decompress(payload))
            # a footer is a commit point; later records may follow (appends)
            tail = _read_exact(f, C.TRAILER.size)
            pos += C.RECORD_HEADER.size + n + len(tail)
            nxt = _peek_end(f)
            if nxt:
                yield EndEvent(man)
                return
            continue
        # unknown record types are skipped (SPEC §2.2)
        pos += C.RECORD_HEADER.size + n


def _peek_end(f):
    """True if nothing follows. Works on non-seekable streams via peek() when available."""
    if hasattr(f, "peek"):
        return len(f.peek(1)) == 0
    if f.seekable():
        here = f.tell()
        b = f.read(1)
        f.seek(here)
        return len(b) == 0
    raise ValueError("stream must support peek() or seek()")


def read_stream(f, grid=None, base_dir=None):
    """Assemble a whole stream into memory: (grid, {array name: {catalog, axes, levels}})."""
    out, grid_obj = {}, None
    for ev in iter_stream(f, grid, base_dir):
        if isinstance(ev, GridEvent):
            grid_obj = ev.grid
        elif isinstance(ev, SchemaEvent):
            # a later SCHM for the same array (an axis extended) replaces meta and axes only
            out.setdefault(ev.name, {"catalog": [], "chunks": []}).update(meta=ev.meta, axes=ev.axes)
        elif isinstance(ev, CatalogEvent):
            out[ev.name]["catalog"].append((ev.start, ev.rows))
        elif isinstance(ev, (ChunkEvent, SliceEvent)):
            out[ev.name]["chunks"].append((ev.level, ev.start, ev.data))  # applied in stream order
    result = {}
    for name, a in out.items():
        parts = {}
        for start, rows in a["catalog"]:
            for i, row in enumerate(rows.iter_rows()):
                parts[start + i] = row
        n = len(parts)
        cols = a["catalog"][0][1].columns if a["catalog"] else []
        cat = pl.DataFrame([parts[i] for i in range(n)], schema=cols, orient="row") if n else pl.DataFrame()
        m = a["meta"]
        alens = [len(v) for v in a["axes"].values()]
        levels = {}
        fill = m["fill_value"] if m["fill_value"] is not None else 0
        for level, start, data in a["chunks"]:
            if level not in levels:
                levels[level] = np.full((n, *alens, *grid_obj.spatial_shape(level)), fill, np.dtype(m["dtype"]))
            dst = levels[level]
            sl = tuple(slice(s, min(s + d, lim)) for s, d, lim in zip(start, data.shape, dst.shape))
            dst[sl] = data[tuple(slice(0, x.stop - x.start) for x in sl)]
        result[name] = {"catalog": cat, "axes": a["axes"], "levels": levels}
    return grid_obj, result
