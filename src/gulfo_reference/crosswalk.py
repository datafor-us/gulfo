"""Crosswalks between grids (SPEC §1.7, §3.8, §3.9): which cells of one grid overlap which
cells of another, and by how much, so values can be projected from one grid onto the other.

Three kinds:

- ``overlay`` (irregular → irregular): a table of overlapping cell pairs and their
  intersection areas, stored in a crosswalk file;
- ``zones`` (regular → irregular): a raster of target cell indexes, one per pixel, stored in
  a crosswalk file as an ordinary int32 array on the source grid;
- ``resample`` (regular → regular, same CRS): not stored; the overlaps follow from the two
  grid definitions.

Each serves both directions (``project(..., reverse=True)``).
"""

from __future__ import annotations

import math

import numpy as np
import pyarrow as pa
import pyproj
import shapely
import zstandard

from . import container as C
from . import file as F
from . import table as WT
from .grid import IrregularGrid, RegularGrid, SubsetGrid

METHODS = ("mean", "sum", "min", "max", "count", "mode")
PAIR_BLOCK = 1 << 22  # pairs gathered at once while projecting
MAX_MODE_VALUES = 1024


def _same_crs(a, b) -> bool:
    return a == b or pyproj.CRS.from_user_input(a) == pyproj.CRS.from_user_input(b)


def _check_regular(g):
    if g.transform[1] or g.transform[3]:
        raise NotImplementedError("crosswalks need north-up (unrotated) regular grids")


def _pixel_area(g: RegularGrid) -> float:
    a, _, _, _, e, _ = g.transform
    return abs(a * e)


def _n_cells(g) -> int:
    return int(np.prod(g.spatial_shape(0)))


def _valid(v, fill):
    ok = ~np.isnan(v) if v.dtype.kind == "f" else np.ones(v.shape, bool)
    if fill is not None and not (isinstance(fill, float) and math.isnan(fill)):
        ok &= v != fill
    return ok


def _intervals(origin, step, n):
    edges = origin + step * np.arange(n + 1, dtype=np.float64)
    return np.minimum(edges[:-1], edges[1:]), np.maximum(edges[:-1], edges[1:])


def _overlaps_1d(src, dst):
    """(source index, target index, overlap length) of every pair of intervals that overlap
    with positive length. ``src`` and ``dst`` are (lo, hi) arrays of equal-width intervals."""
    s_lo, s_hi = src
    d_lo, d_hi = dst
    order = np.argsort(s_lo, kind="stable")
    lo_sorted, hi_sorted = s_lo[order], s_hi[order]
    i0 = np.searchsorted(hi_sorted, d_lo, side="right")  # first source ending after the target starts
    i1 = np.searchsorted(lo_sorted, d_hi, side="left")  # sources starting before the target ends
    n = np.maximum(i1 - i0, 0)
    t = np.repeat(np.arange(len(d_lo)), n)
    k = np.repeat(i0, n) + (np.arange(n.sum()) - np.repeat(np.cumsum(n) - n, n))
    s = order[k]
    length = np.minimum(s_hi[s], d_hi[t]) - np.maximum(s_lo[s], d_lo[t])
    keep = length > 0
    return s[keep], t[keep], length[keep]


class Crosswalk:
    """Pairs of overlapping cells of a ``source`` and a ``target`` grid. Open a stored one with
    ``open_crosswalk``, write one with ``write_crosswalk``, or derive a ``resample`` crosswalk
    between two regular grids with ``Crosswalk.resample``."""

    def __init__(self, kind, source, target, *, pairs=None, zone=None, pixels=None, file=None, owned=()):
        self.kind = kind
        self.source = source
        self.target = target
        self._pairs = pairs  # overlay: (source, target, area) arrays
        self._zone = zone  # zones: the zone Array
        self._pixels = pixels  # zones: pixels per target cell
        self._file = file
        self._owned = [r for r in owned if r is not None]
        if kind == "resample":
            self._x = _overlaps_1d(_intervals(source.transform[2], source.transform[0], source.shape[1]),
                                   _intervals(target.transform[2], target.transform[0], target.shape[1]))
            self._y = _overlaps_1d(_intervals(source.transform[5], source.transform[4], source.shape[0]),
                                   _intervals(target.transform[5], target.transform[4], target.shape[0]))

    @classmethod
    def resample(cls, source: RegularGrid, target: RegularGrid) -> Crosswalk:
        """The crosswalk between two regular grids in the same CRS (SPEC §3.8): pixel pairs
        whose rectangles overlap, computed from the grid definitions."""
        if not (isinstance(source, RegularGrid) and isinstance(target, RegularGrid)):
            raise TypeError("resample needs two regular grids")
        for g in (source, target):
            _check_regular(g)
        if not _same_crs(source.crs, target.crs):
            raise ValueError(f"grids are in different CRSs ({source.crs}, {target.crs})")
        return cls("resample", source, target)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        if self._file is not None:
            self._file.close()
            self._file = None
        for r in self._owned:
            r.close()
        self._owned = []

    def __repr__(self):
        return f"Crosswalk({self.kind}, {self.source!r} -> {self.target!r})"

    @property
    def pixels(self) -> np.ndarray:
        """zones: the number of source pixels in each target cell."""
        return self._pixels

    def table(self) -> pa.Table:
        """overlay: the pairs as cell ids with their intersection area and the fraction of the
        source cell (``source_fraction``) and of the target cell (``target_fraction``) it is."""
        if self.kind != "overlay":
            raise ValueError("table() is for overlay crosswalks")
        s, t, area = self._pairs
        return pa.table({"source_id": self.source.ids()[s], "target_id": self.target.ids()[t], "area": area,
                         "source_fraction": area / self.source.area()[s],
                         "target_fraction": area / self.target.area()[t]})

    # pairs ----------------------------------------------------------------------------
    def _blocks(self, reverse):
        """(source index, target index, overlap area, overlap / source cell area) in blocks,
        with source and target swapped when ``reverse``."""
        if self.kind == "overlay":
            s, t, area = self._pairs
            if reverse:
                s, t = t, s
            src_area = (self.target if reverse else self.source).area()
            for i in range(0, len(s), PAIR_BLOCK):
                ss, tt, aa = s[i : i + PAIR_BLOCK], t[i : i + PAIR_BLOCK], area[i : i + PAIR_BLOCK]
                yield ss, tt, aa, aa / src_area[ss]
        elif self.kind == "zones":
            pa_ = _pixel_area(self.source)
            h, w = self.source.shape
            ch = self._zone.chunks[1]
            for r0 in range(0, h, ch):
                r1 = min(h, r0 + ch)
                z = self._zone.read(0, window=(r0, r1, 0, w)).data[0].ravel()
                px = np.flatnonzero(z >= 0)
                z = z[px].astype(np.int64)
                px += r0 * w
                area = np.full(len(px), pa_)
                if reverse:
                    yield z, px, area, 1.0 / self._pixels[z]
                else:
                    yield px, z, area, np.ones(len(px))
        else:  # resample
            src, dst = (self.target, self.source) if reverse else (self.source, self.target)
            xs, xt, xl = self._x
            ys, yt, yl = self._y
            if reverse:
                xs, xt, ys, yt = xt, xs, yt, ys
            sw, tw = src.shape[1], dst.shape[1]
            per = max(1, PAIR_BLOCK // max(len(xs), 1))
            src_cell = _pixel_area(src)
            for i in range(0, len(ys), per):
                yy, yt_, yl_ = ys[i : i + per], yt[i : i + per], yl[i : i + per]
                s = (yy[:, None] * sw + xs[None, :]).ravel()
                t = (yt_[:, None] * tw + xt[None, :]).ravel()
                area = (yl_[:, None] * xl[None, :]).ravel()
                yield s, t, area, area / src_cell

    # projection -----------------------------------------------------------------------
    def project(self, values, method="mean", *, fill=None, reverse=False) -> np.ndarray:
        """Project ``values`` from the source grid to the target grid (SPEC §3.9), or from the
        target to the source with ``reverse``. ``values`` has the source's level-0 spatial dims
        last, after any leading dims (entries, axes), or is a ``Selection`` of all cells at
        level 0. ``fill`` is the value marking missing data (default: the Selection's fill
        value; NaN is always missing).

        Methods: ``mean`` (weighted by overlap area), ``sum`` (each value allocated by the
        fraction of its cell that overlaps the target), ``min``, ``max``, ``count`` (valid
        values that overlap), and ``mode`` (the value with the largest overlap area). ``mean``
        and ``sum`` return float64 with NaN where nothing valid overlaps; ``count`` returns
        int64; ``min``, ``max`` and ``mode`` keep the dtype and use ``fill`` (float64 and NaN
        for integers without a fill value)."""
        if method not in METHODS:
            raise ValueError(f"unknown method {method!r}; use one of {METHODS}")
        if isinstance(values, F.Selection):
            if values.level != 0 or (values.window is not None and values.window[0::2] != (0, 0)):
                raise ValueError("project a selection of all level-0 cells")
            fill = values.fill_value if fill is None else fill
            values = values.data
        src, dst = (self.target, self.source) if reverse else (self.source, self.target)
        values = np.asarray(values)
        sshape = tuple(src.spatial_shape(0))
        if values.shape[values.ndim - len(sshape):] != sshape:
            raise ValueError(f"values must end with the {'target' if reverse else 'source'} grid's shape {sshape}")
        lead = values.shape[: values.ndim - len(sshape)]
        n_lead, n_out = int(np.prod(lead)), _n_cells(dst)
        v = values.reshape(n_lead, -1)
        smask = src.mask(0).ravel() if isinstance(src, RegularGrid) and src.mask(0) is not None else None
        cats = None
        if method == "mode":
            ok = _valid(v, fill) if smask is None else _valid(v, fill) & smask
            cats = np.unique(v[ok])
            if len(cats) > MAX_MODE_VALUES:
                raise ValueError(f"mode supports at most {MAX_MODE_VALUES} distinct values")
        size = n_lead * n_out
        n = np.zeros(size, np.int64)
        acc = {"mean": lambda: (np.zeros(size), np.zeros(size)), "sum": lambda: np.zeros(size),
               "min": lambda: np.full(size, np.inf), "max": lambda: np.full(size, -np.inf),
               "count": lambda: None, "mode": lambda: np.zeros(size * max(len(cats), 1))}[method]()
        rows = np.arange(n_lead, dtype=np.int64)[:, None] * n_out
        for s, t, area, frac in self._blocks(reverse):
            if not len(s):
                continue
            vals = v[:, s]
            ok = _valid(vals, fill)
            if smask is not None:
                ok &= smask[s]
            k = (rows + t[None, :])[ok]
            n += np.bincount(k, minlength=size)
            if method == "mean":
                acc[0][:] += np.bincount(k, (vals * area)[ok], minlength=size)
                acc[1][:] += np.bincount(k, np.broadcast_to(area, vals.shape)[ok], minlength=size)
            elif method == "sum":
                acc += np.bincount(k, (vals * frac)[ok], minlength=size)
            elif method in ("min", "max"):
                (np.minimum if method == "min" else np.maximum).at(acc, k, vals[ok].astype(np.float64))
            elif method == "mode":
                ci = np.searchsorted(cats, vals[ok])
                acc += np.bincount(k * len(cats) + ci, np.broadcast_to(area, vals.shape)[ok],
                                   minlength=size * len(cats))
        has = n > 0
        if method == "count":
            out, out_fill = n, 0
        else:
            if method == "mean":
                res = acc[0] / np.where(has, acc[1], 1.0)
            elif method == "mode":
                res = cats[acc.reshape(size, len(cats)).argmax(1)] if len(cats) else np.zeros(size)
            else:
                res = acc
            keep_dtype = method in ("min", "max", "mode") and (values.dtype.kind == "f" or fill is not None)
            if keep_dtype:
                out_fill = np.nan if fill is None else fill
                out = np.where(has, res, out_fill).astype(values.dtype)
            else:
                out_fill = np.nan
                out = np.where(has, res, np.nan)
        out = out.reshape(*lead, *dst.spatial_shape(0))
        if isinstance(dst, RegularGrid) and dst.mask(0) is not None:
            out[..., ~dst.mask(0)] = out_fill
        return out


# --------------------------------------------------------------------------------------
# building and storing crosswalks
# --------------------------------------------------------------------------------------


def _grid_of(x):
    """(grid, file to close or None) for a grid object or the path/URL of a file embedding one."""
    if isinstance(x, (RegularGrid, IrregularGrid, SubsetGrid)):
        return x, None
    f = F.open_file(x)
    return f.grid, f


def _overlay_pairs(source: IrregularGrid, target: IrregularGrid):
    sg, tg = source.geometries(0), target.geometries(0)
    tree = shapely.STRtree(sg)  # cells without geometry aren't indexed
    ti, si = tree.query(tg, predicate="intersects")
    area = np.zeros(len(si))
    step = 1 << 16
    for i in range(0, len(si), step):
        area[i : i + step] = shapely.area(shapely.intersection(sg[si[i : i + step]], tg[ti[i : i + step]]))
    keep = area > 0  # boundary-only touches have no area
    s, t, area = si[keep], ti[keep], area[keep]
    order = np.lexsort((t, s))
    return s[order].astype(np.int32), t[order].astype(np.int32), area[order].astype(np.float64)


def _zones(f, source: RegularGrid, target: IrregularGrid, chunks):
    """Write the zone array of a regular → irregular crosswalk into ``f``; return pixels per cell."""
    a, _, c, _, e, ff = source.transform
    h, w = source.shape
    ch, cw = chunks
    arr = f.create_array("zone", "int32", chunks=(1, ch, cw), fill_value=-1)
    arr.append({"target": [target.fingerprint]})
    geoms = target.geometries(0)
    xs = c + a * (np.arange(w) + 0.5)
    box = [target.column(k) for k in ("xmin", "ymin", "xmax", "ymax")]
    pixels = np.zeros(target.counts[0], np.int64)
    mask = source.mask(0)
    for r0 in range(0, h, ch):
        r1 = min(h, r0 + ch)
        ys = ff + e * (np.arange(r0, r1) + 0.5)
        band = np.full((r1 - r0, w), -1, np.int32)
        cand = target.cells_in_bbox((xs.min(), ys.min(), xs.max(), ys.max()))
        for t in np.sort(cand)[::-1]:  # lowest storage index last, so it wins ties on shared boundaries
            if geoms[t] is None:
                continue
            cols = np.flatnonzero((xs >= box[0][t]) & (xs <= box[2][t]))
            rws = np.flatnonzero((ys >= box[1][t]) & (ys <= box[3][t]))
            if not len(cols) or not len(rws):
                continue
            hit = shapely.intersects_xy(geoms[t], xs[cols][None, :], ys[rws][:, None])
            rr, cc = np.nonzero(hit)
            band[rws[rr], cols[cc]] = t
        if mask is not None:
            band[~mask[r0:r1]] = -1
        pixels += np.bincount(band[band >= 0], minlength=len(pixels))
        arr.write(band[None], entry=0, window_origin=(r0, 0))
    return pixels


def write_crosswalk(path, source, target, *, chunks=(512, 512), attrs=None) -> str:
    """Compute the crosswalk from ``source`` to ``target`` and write it as a crosswalk file
    (SPEC §3.8). Each is a grid as read from a file, or the path of a file that embeds one.

    - irregular → irregular: an ``overlay`` (pairs of cells and their intersection area);
    - regular → irregular: ``zones`` (the target cell containing each pixel's centre), in
      chunks of ``chunks`` (rows, cols); match the data it will be used with.

    Each file serves both directions. Regular → regular crosswalks aren't stored
    (``Crosswalk.resample``)."""
    (src, sf), (tgt, tf) = _grid_of(source), _grid_of(target)
    try:
        for g in (src, tgt):
            if isinstance(g, SubsetGrid) or not g.fingerprint:
                raise ValueError("crosswalks are between whole grids as written to files")
        if not _same_crs(src.crs, tgt.crs):
            raise ValueError(f"grids are in different CRSs ({src.crs}, {tgt.crs})")
        if isinstance(tgt, RegularGrid):
            raise TypeError("resample crosswalks aren't stored (use Crosswalk.resample); for irregular → regular, "
                             "write the regular → irregular crosswalk and project with reverse=True")
        f = F.create(path, grid_file=src, attrs=attrs)
        try:
            if isinstance(src, IrregularGrid):
                s, t, area = _overlay_pairs(src, tgt)
                blob = WT.encode(pa.table({"source": s, "target": t, "area": area}))
                f.crosswalk_def = {"kind": "overlay", "target": tgt.fingerprint, "count": len(s),
                                   "pairs": f._writer.write_record(b"BLOB", blob)}
            else:
                _check_regular(src)
                pixels = _zones(f, src, tgt, chunks)
                blob = zstandard.ZstdCompressor(level=9).compress(pixels.astype("<i8").tobytes())
                f.crosswalk_def = {"kind": "zones", "target": tgt.fingerprint, "array": "zone",
                                   "pixels": f._writer.write_record(b"BLOB", blob)}
        finally:
            f.close()
    finally:
        for x in (sf, tf):
            if x is not None:
                x.close()
    return path


def open_crosswalk(path, *, grids=None) -> Crosswalk:
    """Open a crosswalk file. ``grids`` finds the source and target grids, which the file
    references by fingerprint (SPEC §1.5)."""
    f = F.open_file(path, grids=grids)
    owned = None
    try:
        d = f.crosswalk_def
        if d is None:
            raise C.FormatError(f"{path} is not a crosswalk file")
        if isinstance(f.grid, SubsetGrid):
            raise C.FormatError("a crosswalk's source can't be a cell subset")
        target, owned = F.Grids.of(grids).resolve(d["target"])
        kind = d["kind"]
        if kind == "overlay":
            if not (isinstance(f.grid, IrregularGrid) and isinstance(target, IrregularGrid)) or f.arrays:
                raise C.FormatError("an overlay crosswalk is between irregular grids and has no arrays")
            t = WT.read(f._reader, d["pairs"])
            s, tt, area = (t.column(k).to_numpy() for k in ("source", "target", "area"))
            if len(s) != d["count"]:
                raise C.FormatError(f"{len(s)} pairs, count says {d['count']}")
            if len(s) and (s.min() < 0 or s.max() >= f.grid.counts[0] or tt.min() < 0
                           or tt.max() >= target.counts[0] or not (area > 0).all()):
                raise C.FormatError("overlay pairs out of range")
            key = s.astype(np.int64) * target.counts[0] + tt
            if (np.diff(key) <= 0).any():
                raise C.FormatError("overlay pairs must be sorted by (source, target) without duplicates")
            return Crosswalk(kind, f.grid, target, pairs=(s, tt, area), file=f, owned=[owned])
        if kind == "zones":
            if not (isinstance(f.grid, RegularGrid) and isinstance(target, IrregularGrid)):
                raise C.FormatError("a zones crosswalk is from a regular to an irregular grid")
            z = f.arrays.get(d["array"])
            if z is None or z.dtype != np.int32 or z.axes or z.n_entries != 1 or set(f.arrays) != {d["array"]}:
                raise C.FormatError("a zones crosswalk has one int32 array with one entry and no axes")
            pixels = np.frombuffer(zstandard.ZstdDecompressor().decompress(f._reader.record(d["pixels"])), "<i8")
            if len(pixels) != target.counts[0]:
                raise C.FormatError(f"{len(pixels)} pixel counts for {target.counts[0]} target cells")
            return Crosswalk(kind, f.grid, target, zone=z, pixels=pixels, file=f, owned=[owned])
        raise C.FormatError(f"unknown crosswalk kind {kind!r}")
    except Exception:
        if owned is not None:
            owned.close()
        f.close()
        raise
