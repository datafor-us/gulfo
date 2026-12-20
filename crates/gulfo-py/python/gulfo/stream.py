"""Sequential (non-seeking) reading of a Gulfo file or stream (SPEC §7): records are read in order from a binary file object (a socket's
file, an HTTP response, a pipe) and decoded in Rust as they arrive."""

from __future__ import annotations

import json
from dataclasses import dataclass

import numpy as np
import polars as pl

from . import Grid, _fill, _gulfo, _resolver, _table


@dataclass
class GridEvent:
    grid: Grid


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
    data: np.ndarray | None


@dataclass
class SliceEvent:
    """Part of a chunk (SPEC §2.3): ``data`` replaces the box starting at ``start``."""
    name: str
    level: int
    coords: tuple
    start: tuple  # absolute index of the box's first element
    data: np.ndarray | None


@dataclass
class EndEvent:
    manifest: dict | None  # None if the stream had no footer


def iter_stream(f, grids=None, decode=True):
    """Yield events from a binary file object read strictly sequentially (only its
    ``read``). ``grids`` finds the grid when the stream references it by fingerprint, as in
    ``open``. A chunk key can appear more than once (after appends), and slices write parts
    of chunks: apply ``ChunkEvent`` and ``SliceEvent`` in order. With ``decode=False`` their
    ``data`` is None."""
    for ev in _gulfo.StreamReader(f, _resolver(grids), decode):
        kind = ev[0]
        if kind == "grid":
            yield GridEvent(Grid(ev[1], json.loads(ev[1].grid_info()), None))
        elif kind == "schema":
            meta = json.loads(ev[2])
            meta["fill_value"] = _fill(meta["fill_value"])
            yield SchemaEvent(ev[1], meta, {c["name"]: _table.values_from_native(c) for c in ev[3]})
        elif kind == "catalog":
            yield CatalogEvent(ev[1], ev[2], _table.to_polars(ev[3]))
        elif kind in ("chunk", "slice"):
            cls = ChunkEvent if kind == "chunk" else SliceEvent
            yield cls(ev[1], ev[2], tuple(ev[3]), tuple(ev[4]), ev[5])
        else:
            yield EndEvent(None if ev[1] is None else json.loads(ev[1]))


def read_stream(f, grids=None):
    """Assemble a whole stream into memory: (grid, {array name: {catalog, axes, levels}}),
    where ``levels`` maps each overview level to its array."""
    out, grid = {}, None
    for ev in iter_stream(f, grids):
        if isinstance(ev, GridEvent):
            grid = ev.grid
        elif isinstance(ev, SchemaEvent):
            # a later SCHM for the same array (an axis extended) replaces meta and axes only
            out.setdefault(ev.name, {"catalog": [], "chunks": []}).update(meta=ev.meta, axes=ev.axes)
        elif isinstance(ev, CatalogEvent):
            out[ev.name]["catalog"].append((ev.start, ev.rows))
        elif isinstance(ev, (ChunkEvent, SliceEvent)):
            out[ev.name]["chunks"].append((ev.level, ev.start, ev.data))  # applied in stream order
    result = {}
    for name, a in out.items():
        cat = _catalog(a["catalog"])
        n = cat.height
        m = a["meta"]
        alens = [len(v) for v in a["axes"].values()]
        levels = {}
        fill = m["fill_value"] if m["fill_value"] is not None else 0
        for level, start, data in a["chunks"]:
            if level not in levels:
                levels[level] = np.full((n, *alens, *grid.spatial_shape(level)), fill, np.dtype(m["dtype"]))
            dst = levels[level]
            sl = tuple(slice(s, min(s + d, lim)) for s, d, lim in zip(start, data.shape, dst.shape, strict=True))
            dst[sl] = data[tuple(slice(0, x.stop - x.start) for x in sl)]
        result[name] = {"catalog": cat, "axes": a["axes"], "levels": levels}
    return grid, result


_ROW = "__gulfo_row"


def _catalog(pieces) -> pl.DataFrame:
    """The catalog from its (first row, rows) pieces in stream order; a later piece's rows
    replace an earlier one's. The pieces are joined as frames, so the columns keep their
    stored types."""
    frames = [rows.with_columns(pl.int_range(start, start + rows.height, dtype=pl.Int64).alias(_ROW))
              for start, rows in pieces if rows.height]
    if not frames:
        return pl.DataFrame()
    cat = pl.concat(frames, how="vertical").unique(_ROW, keep="last", maintain_order=True).sort(_ROW)
    return cat.drop(_ROW)
