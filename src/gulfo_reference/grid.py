"""Grids (SPEC §1.1, §3): regular (optionally masked) and irregular (polygons or an
arc-node topology), with
overview levels, storage order, fingerprints and value aggregation for overviews."""

from __future__ import annotations

import hashlib
import math
import threading

import numpy as np
import pyarrow as pa
import shapely
import zstandard

from . import container as C
from . import table as WT
from . import topology as T

HILBERT_BITS = 16
GROUP_ROWS = 8192  # cells per row group of a cells table (SPEC §3.2)
EMPTY_POLY = shapely.Polygon()

# --------------------------------------------------------------------------------------
# helpers
# --------------------------------------------------------------------------------------


def hilbert_index(x: np.ndarray, y: np.ndarray, bits: int = HILBERT_BITS) -> np.ndarray:
    """Hilbert index of integer coordinates in [0, 2**bits). Vectorized xy2d."""
    n = 1 << bits
    x = x.astype(np.int64).copy()
    y = y.astype(np.int64).copy()
    d = np.zeros(x.shape, dtype=np.uint64)
    s = n >> 1
    while s > 0:
        rx = (x & s) > 0
        ry = (y & s) > 0
        d += np.uint64(s) * np.uint64(s) * ((3 * rx.astype(np.uint64)) ^ ry.astype(np.uint64))
        flip = (~ry) & rx
        x = np.where(flip, n - 1 - x, x)
        y = np.where(flip, n - 1 - y, y)
        swap = ~ry
        x, y = np.where(swap, y, x), np.where(swap, x, y)
        s >>= 1
    return d


def _zstd(b: bytes) -> bytes:
    return zstandard.ZstdCompressor(level=9).compress(b)


def _unzstd(b: bytes) -> bytes:
    return zstandard.ZstdDecompressor().decompress(b)


def _sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def _arcs_digest(blob: bytes) -> str:
    coords, offs = T.read_arcs(blob)
    head = np.array([len(offs) - 1, len(coords)], "<u8").tobytes()
    return _sha(head + np.diff(offs).astype("<i8").tobytes() + coords.T.astype("<i8").tobytes())


def _blob_digest(key: str, payload: bytes) -> str:
    """Digest of a grid BLOB's decoded content (SPEC §3.6), so it doesn't depend on the
    compressor, the pipelines or the row groups a writer chose."""
    if key == "cells":
        return WT.digest(WT.decode(payload))
    if key == "arcs":
        return _arcs_digest(payload)
    return _sha(_unzstd(payload))  # mask bits, parent indexes


def compute_fingerprint(d: dict, payload) -> str:
    """The fingerprint of grid definition ``d`` (SPEC §3.6). ``payload(ref)`` returns a BLOB's
    payload: ``reader.record`` to check a grid read from a file."""
    d = {k: v for k, v in d.items() if k != "fingerprint"}
    if d["type"] == "regular":
        if d.get("mask"):
            d["mask"] = _blob_digest("mask", payload(d["mask"]))
        return "sha256:" + _sha(C.canonical_json(d))
    hashes = [_blob_digest(k, payload(e[k])) for e in [d, *d["levels"]] for k in ("parent", "cells", "arcs") if k in e]
    canon = {k: v for k, v in d.items() if k not in ("cells", "arcs", "index", "levels")}
    canon["counts"] = [d["count"]] + [lv["count"] for lv in d["levels"]]
    return "sha256:" + _sha(C.canonical_json({"def": canon, "blobs": hashes}))


# --------------------------------------------------------------------------------------
# aggregation used to build overviews
# --------------------------------------------------------------------------------------

METHODS = ("mean", "sum", "min", "max", "mode", "nearest")


def _valid(values, fill, mask=None):
    v = ~np.isnan(values) if values.dtype.kind == "f" else np.ones(values.shape, bool)
    if fill is not None and not (isinstance(fill, float) and math.isnan(fill)):
        v &= values != fill
    if mask is not None:
        v &= mask
    return v


def _finish(out, has, fill, dtype, decimals=None):
    if decimals is not None and np.dtype(dtype).kind == "f":
        # rint(v * 10^d) / 10^d in float64, half to even; + 0.0 turns -0.0 (a small negative mean)
        # into +0.0, so `decimal` needn't mask it (SPEC §1.6)
        out = np.round(out, decimals) + 0.0
    out = np.where(has, out, fill if fill is not None else 0)
    if np.dtype(dtype).kind in "iu":
        out = np.rint(out) if np.dtype(dtype).kind != "b" else out
    return out.astype(dtype)


def aggregate_regular(values: np.ndarray, valid: np.ndarray, method: str, fill, out_shape, decimals=None):
    """2x2 reduction over the last two axes; invalid children are ignored. ``decimals`` rounds
    float mean and sum results (the overview's ``decimals``)."""
    *lead, h, w = values.shape
    H2, W2 = out_shape
    if (h, w) != (2 * H2, 2 * W2):
        pad = [(0, 0)] * len(lead) + [(0, 2 * H2 - h), (0, 2 * W2 - w)]
        values, valid = np.pad(values, pad), np.pad(valid, pad)
    if method == "mode":
        v = values.reshape(*lead, H2, 2, W2, 2).swapaxes(-3, -2).reshape(*lead, H2, W2, 4)
        ok = valid.reshape(*lead, H2, 2, W2, 2).swapaxes(-3, -2).reshape(*lead, H2, W2, 4)
        vf = v.astype(np.float64)
        eq = (v[..., :, None] == v[..., None, :]) & ok[..., None, :]
        counts = np.where(ok, eq.sum(-1), -1)
        out = np.take_along_axis(vf, counts.argmax(-1)[..., None], -1)[..., 0]
        return _finish(out, ok.any(-1), fill, values.dtype), ok.any(-1)
    # the four children (UL, UR, LL, LR) as strided views, combined element-wise in that order:
    # much faster than reducing a length-4 axis, and the same arithmetic
    kids = [(values[..., i::2, j::2], valid[..., i::2, j::2]) for i in (0, 1) for j in (0, 1)]
    has = kids[0][1] | kids[1][1] | kids[2][1] | kids[3][1]
    if method in ("mean", "sum"):
        out = np.where(kids[0][1], kids[0][0].astype(np.float64), 0.0)
        for v, ok in kids[1:]:
            out += np.where(ok, v.astype(np.float64), 0.0)
        if method == "mean":
            n = kids[0][1].astype(np.int64)
            for _, ok in kids[1:]:
                n += ok
            out /= np.maximum(n, 1)
    elif method in ("min", "max"):
        f, bad = (np.minimum, np.inf) if method == "min" else (np.maximum, -np.inf)
        out = np.where(kids[0][1], kids[0][0], bad).astype(np.float64)
        for v, ok in kids[1:]:
            f(out, np.where(ok, v.astype(np.float64), bad), out=out)
    elif method == "nearest":  # first valid child (UL, UR, LL, LR)
        out = kids[3][0].astype(np.float64)
        for v, ok in kids[2::-1]:
            out = np.where(ok, v, out)
    else:
        raise ValueError(method)
    return _finish(out, has, fill, values.dtype, decimals if method in ("mean", "sum") else None), has


def aggregate_irregular(values, valid, parent, weights, n_out, method, fill, decimals=None):
    """Aggregate the last axis from child cells to parent cells (parent=-1: no parent).
    ``decimals`` rounds float mean and sum results (the overview's ``decimals``)."""
    keep = parent >= 0
    order = np.argsort(np.where(keep, parent, n_out), kind="stable")
    order = order[keep[order]]
    p = parent[order]
    v = values[..., order]
    ok = valid[..., order]
    w = weights[order]
    present, starts = np.unique(p, return_index=True)
    lead = values.shape[:-1]
    out = np.zeros((*lead, n_out))
    has = np.zeros((*lead, n_out), bool)
    vf = v.astype(np.float64)
    has_seg = np.add.reduceat(ok, starts, axis=-1) > 0
    if method in ("mean", "sum"):
        ww = np.where(ok, w, 0.0)
        s = np.add.reduceat(np.where(ok, vf * (w if method == "mean" else 1.0), 0), starts, axis=-1)
        if method == "mean":
            s = s / np.maximum(np.add.reduceat(ww, starts, axis=-1), 1e-300)
        seg = s
    elif method == "min":
        seg = np.minimum.reduceat(np.where(ok, vf, np.inf), starts, axis=-1)
    elif method == "max":
        seg = np.maximum.reduceat(np.where(ok, vf, -np.inf), starts, axis=-1)
    elif method == "mode":
        cats = np.unique(v[ok])
        if cats.size > 1024:
            raise ValueError("mode overviews support at most 1024 distinct values")
        best = np.full((*lead, len(starts)), -1.0)
        seg = np.zeros((*lead, len(starts)))
        for c in cats:
            wc = np.add.reduceat(np.where(ok & (v == c), w, 0.0), starts, axis=-1)
            better = wc > best
            best = np.where(better, wc, best)
            seg = np.where(better, float(c), seg)
    elif method == "nearest":  # largest-area valid child
        score = np.where(ok, w, -1.0)
        idx = np.empty((*lead, len(starts)), dtype=np.int64)
        bounds = list(starts) + [len(p)]
        for j in range(len(starts)):
            idx[..., j] = bounds[j] + score[..., bounds[j] : bounds[j + 1]].argmax(-1)
        seg = np.take_along_axis(vf, idx, -1)
    else:
        raise ValueError(method)
    out[..., present] = seg
    has[..., present] = has_seg
    return _finish(out, has, fill, values.dtype, decimals if method in ("mean", "sum") else None), has


# --------------------------------------------------------------------------------------
# regular grid
# --------------------------------------------------------------------------------------


class RegularGrid:
    type = "regular"

    def __init__(self, crs: str, transform, shape, mask: np.ndarray | None = None, levels: int | None = None,
                 min_size: int = 256):
        self.crs = crs
        self.transform = [float(v) for v in transform]
        self.shape = (int(shape[0]), int(shape[1]))
        if mask is not None:
            mask = np.asarray(mask, bool)
            if mask.shape != self.shape:
                raise ValueError("mask shape does not match grid shape")
            if mask.all():
                mask = None
        self._mask0 = mask
        self._mask_loader = None  # decodes the mask on first use (readers rarely need it)
        self._mask_lock = threading.RLock()  # writers ask for masks from many threads at once
        if levels is None:
            levels = 0
            while max(self.spatial_shape(levels)) > min_size:
                levels += 1
        self.levels = levels
        self._masks = {0: mask}
        self.fingerprint = None
        self._def = None

    # geometry ------------------------------------------------------------------------
    @property
    def spatial_dims(self):
        return ("y", "x")

    def spatial_shape(self, level=0):
        h, w = self.shape
        return (math.ceil(h / 2**level), math.ceil(w / 2**level))

    def mask(self, level=0):
        if self._mask_loader is None and level in self._masks:
            return self._masks[level]
        with self._mask_lock:  # decode and downsample once, not once per thread
            return self._mask(level)

    def _mask(self, level):
        if self._mask_loader is not None:
            self._mask0 = self._mask_loader()
            self._masks = {0: self._mask0}
            self._mask_loader = None
        if level not in self._masks:
            m = self._mask(level - 1)
            if m is None:
                self._masks[level] = None
            else:
                H2, W2 = self.spatial_shape(level)
                if m.shape != (2 * H2, 2 * W2):
                    m = np.pad(m, ((0, 2 * H2 - m.shape[0]), (0, 2 * W2 - m.shape[1])))
                self._masks[level] = m[0::2, 0::2] | m[0::2, 1::2] | m[1::2, 0::2] | m[1::2, 1::2]
        return self._masks[level]

    def level_transform(self, level):
        a, b, c, d, e, f = self.transform
        k = 2**level
        return [a * k, b * k, c, d * k, e * k, f]

    def window(self, bbox, level=0):
        """(row0, row1, col0, col1) covering bbox=(xmin, ymin, xmax, ymax). Axis-aligned only."""
        a, b, c, d, e, f = self.level_transform(level)
        if b or d:
            raise NotImplementedError("rotated transforms")
        h, w = self.spatial_shape(level)
        xmin, ymin, xmax, ymax = bbox
        cols = sorted([(xmin - c) / a, (xmax - c) / a])
        rows = sorted([(ymax - f) / e, (ymin - f) / e])
        c0, c1 = max(0, math.floor(cols[0])), min(w, math.ceil(cols[1]))
        r0, r1 = max(0, math.floor(rows[0])), min(h, math.ceil(rows[1]))
        return (r0, max(r0, r1), c0, max(c0, c1))

    def xy_to_cell(self, x, y, level=0):
        a, _, c, _, e, f = self.level_transform(level)
        return math.floor((y - f) / e), math.floor((x - c) / a)

    def aggregate(self, values, valid, level_from, method, fill, decimals=None):
        return aggregate_regular(values, valid, method, fill, self.spatial_shape(level_from + 1), decimals)

    # serialization ---------------------------------------------------------------------
    def write(self, w: C.Writer) -> dict:
        d = {"type": "regular", "crs": self.crs, "transform": self.transform, "shape": list(self.shape),
             "levels": self.levels, "mask": None}
        payloads = {}
        if self.mask(0) is not None:
            payload = _zstd(np.packbits(self._mask0, bitorder="big").tobytes())
            d["mask"] = w.write_record(b"BLOB", payload)
            payloads[d["mask"]["offset"]] = payload
        self.fingerprint = compute_fingerprint(d, lambda r: payloads[r["offset"]])
        d["fingerprint"] = self.fingerprint
        self._def = d
        return d

    @classmethod
    def read(cls, d: dict, reader: C.Reader) -> RegularGrid:
        g = cls(d["crs"], d["transform"], d["shape"], levels=d["levels"])
        if d.get("mask"):
            h, w = d["shape"]

            def load():
                bits = np.frombuffer(_unzstd(reader.record(d["mask"])), np.uint8)
                return np.unpackbits(bits, count=h * w, bitorder="big").astype(bool).reshape(h, w)
            g._mask_loader = load
        g.fingerprint = d.get("fingerprint")
        g._def = d
        return g

    def __repr__(self):
        m = "" if self._def is not None and not self._def.get("mask") else \
            ("" if self.mask(0) is None else f", {self.mask(0).mean():.0%} valid")
        return f"RegularGrid({self.shape[0]}x{self.shape[1]}, {self.crs}, levels={self.levels}{m})"


# --------------------------------------------------------------------------------------
# irregular grid
# --------------------------------------------------------------------------------------


def _rep_points(geoms, quantum=None) -> np.ndarray:
    """Representative points (inside each polygon; NaN for cells without geometry). With a
    ``quantum`` each point is snapped to it where the snapped point is still inside, which
    makes the x and y columns compress like the bounds (about half the size)."""
    pts = np.full((len(geoms), 2), np.nan)
    ok = ~shapely.is_missing(geoms) & ~shapely.is_empty(geoms)
    pts[ok] = shapely.get_coordinates(shapely.point_on_surface(geoms[ok]))
    if quantum is not None and ok.any():
        d = -math.log10(quantum)
        if d == round(d) and d >= 0:  # 10^-d: divide, as decoders do (SPEC §3.5)
            snapped = np.rint(pts[ok] * 10 ** round(d)) / 10 ** round(d)
        else:
            snapped = np.rint(pts[ok] / quantum) * quantum
        snapped += 0.0  # -0.0 (rint of a small negative) would need `decimal`'s mask
        inside = shapely.contains_xy(geoms[ok], snapped[:, 0], snapped[:, 1])
        idx = np.flatnonzero(ok)[inside]
        pts[idx] = snapped[inside]
    return pts


def _group_bounds(bounds: np.ndarray, group_rows: int) -> np.ndarray:
    """Bounding box of each group of ``group_rows`` cells; NaN for groups with no geometry."""
    out = np.full(((len(bounds) + group_rows - 1) // group_rows, 4), np.nan)
    for g in range(len(out)):
        b = bounds[g * group_rows : (g + 1) * group_rows]
        if not np.isnan(b[:, 0]).all():
            out[g] = [np.nanmin(b[:, 0]), np.nanmin(b[:, 1]), np.nanmax(b[:, 2]), np.nanmax(b[:, 3])]
    return out + 0.0


def _cells_table(ids, area, pts, bounds, faces, group_rows=None) -> bytes:
    tbl = pa.table({
        "id": pa.array(ids, pa.int64()),
        "faces": T.faces_array(faces),
        "area": pa.array(area, pa.float64()),
        "x": pa.array(pts[:, 0], pa.float64()),
        "y": pa.array(pts[:, 1], pa.float64()),
        "xmin": bounds[:, 0], "ymin": bounds[:, 1], "xmax": bounds[:, 2], "ymax": bounds[:, 3],
    })
    return WT.encode(tbl, group_rows)


def detect_quantum(geoms, max_decimals=9) -> float:
    """Largest power-of-ten step on which every coordinate lies exactly. Limited to steps that
    float64 resolves at the data's magnitude; inputs with no exact decimal precision (e.g.
    reprojected) get that limit, and should be cleaned with an explicit ``quantum``."""
    c = shapely.get_coordinates(geoms)
    if len(c) == 0:
        return 1.0
    scale = max(np.abs(c).max(), 1.0)
    max_decimals = min(max_decimals, math.floor(-math.log10(scale * 2.0**-52 * 64)))
    for d in range(-3, max_decimals + 1):
        q = 10.0 ** -d
        if np.all(np.abs(c - np.rint(c / q) * q) <= max(scale * 4e-16, q * 1e-6)):
            return q
    return 10.0 ** -max_decimals


def clean_coverage(geoms, quantum=None, **kw) -> np.ndarray:
    """Make polygons a valid coverage (``shapely.coverage_clean``): overlaps and narrow gaps are
    given to the neighbour with the longest shared border. Coordinates are then snapped to
    ``quantum`` (default: the input's precision). Cells that vanish become None. This is a
    preprocessing step: its output is meant to become the canonical grid."""
    geoms = np.asarray(geoms, dtype=object).copy()
    have = ~shapely.is_missing(geoms)
    q = quantum or detect_quantum(geoms[have])
    out = shapely.coverage_clean(geoms[have], **kw)
    out = np.array([T._polygons_only(x) for x in out], dtype=object)
    for _ in range(3):  # snapping can create tiny overlaps; re-clean on the snapped coordinates
        out = shapely.set_precision(out, q, mode="pointwise")
        out = np.array([T._polygons_only(x if x.is_valid else shapely.make_valid(x)) for x in out],
                       dtype=object)
        if shapely.coverage_is_valid(out[~shapely.is_empty(out)]):
            break
        out = np.array([T._polygons_only(x) for x in shapely.coverage_clean(out, **kw)], dtype=object)
    out[shapely.is_empty(out)] = None
    geoms[have] = snap(out, q)
    return geoms


def snap(geoms, quantum):
    """Coordinates -> the exact doubles the topology encoding decodes to (see topology.to_float)."""
    return shapely.transform(geoms, lambda c: T.to_float(np.rint(c / quantum).astype(np.int64), (0.0, 0.0), quantum))


def _wkb_cells_table(ids, geoms, area, pts, bounds, group_rows=None) -> bytes:
    wkb = shapely.to_wkb(geoms, include_srid=False, byte_order=1)  # little-endian on every machine
    return WT.encode(pa.table({
        "id": pa.array(ids, pa.int64()),
        "geometry": pa.array(list(wkb), pa.binary()),
        "area": pa.array(area, pa.float64()),
        "x": pa.array(pts[:, 0], pa.float64()),
        "y": pa.array(pts[:, 1], pa.float64()),
        "xmin": bounds[:, 0], "ymin": bounds[:, 1], "xmax": bounds[:, 2], "ymax": bounds[:, 3],
    }), group_rows)


def _union(geoms):
    try:
        return shapely.union_all(geoms)
    except shapely.errors.GEOSException:
        return shapely.union_all(shapely.make_valid(geoms))


class IrregularGrid:
    type = "irregular"

    def __init__(self):
        self.crs = None
        self.geometry_encoding = "polygons"
        self.topology = None
        self.fingerprint = None
        self._def = None
        self._reader = None
        self._cells: dict[int, pa.Table] = {}
        self._cols: dict[tuple, np.ndarray] = {}
        self._parents: dict[int, np.ndarray] = {}
        self._headers: dict[int, WT.Header] = {}
        self._index: dict[int, np.ndarray] = {}
        self._lock = threading.Lock()
        self.group_rows = GROUP_ROWS
        self.counts: list[int] = []
        self.order: dict = {}

    @property
    def levels(self):
        return len(self.counts) - 1

    @property
    def spatial_dims(self):
        return ("cell",)

    def spatial_shape(self, level=0):
        return (self.counts[level],)

    def mask(self, level=0):
        return None

    # construction ----------------------------------------------------------------------
    @classmethod
    def from_geometries(cls, ids, geometries, crs: str, levels="auto", min_cells=64, reduction=3.0,
                        simplify=True, geometry_encoding="auto", quantum=None, group_rows=GROUP_ROWS):
        """Build a grid from cell ids and shapely geometries (None allowed).
        Cells are put in Hilbert storage order and a quadtree overview hierarchy is built.

        ``geometry_encoding``: "topology" (arc-node; requires a valid coverage, see
        :func:`clean_coverage`), "polygons" (WKB per cell), or "auto" (topology if the input is
        a valid coverage). Topology coordinates are stored as integers in units of ``quantum``
        (default: the input's decimal precision, so the encoding is lossless).

        Cells tables with more than ``group_rows`` cells are stored in row groups of that many
        cells, with a bounding box per group, so bbox queries read only the groups they hit."""
        ids = np.asarray(ids, dtype=np.int64)
        geoms = np.asarray(geometries, dtype=object)
        if len(np.unique(ids)) != len(ids):
            raise ValueError("cell ids must be unique")
        geoms = geoms.copy()
        geoms[~shapely.is_missing(geoms) & shapely.is_empty(geoms)] = None
        have = ~shapely.is_missing(geoms)
        if geometry_encoding in ("auto", "topology"):
            valid = bool(shapely.coverage_is_valid(geoms[have]))
            if geometry_encoding == "topology" and not valid:
                raise ValueError("topology encoding needs a valid coverage; clean it first with "
                                 "gulfo_reference.grid.clean_coverage()")
            geometry_encoding = "topology" if valid else "polygons"
        if geometry_encoding == "topology":
            q = quantum or detect_quantum(geoms[have])
            b = shapely.total_bounds(geoms[have])
            origin = (math.floor(b[0] / q) * q, math.floor(b[1] / q) * q)
            c = shapely.get_coordinates(geoms[have]) - origin
            scale = max(np.abs(c + origin).max(), 1.0)
            if np.abs(c - np.rint(c / q) * q).max() > max(q * 1e-3, scale * 4e-16):
                raise ValueError(f"coordinates are not on a {q:g} grid; pass quantum= or clean_coverage(quantum=)")
            # canonical form: as decoded from the topology (exterior CCW, rings start at a node)
            arcs, faces, _ = T.encode(geoms, q, origin)
            geoms = T.decode(T.faces_array(faces), T.arcs_blob(arcs), origin, q)
        topo = {"quantum": q, "origin": list(origin)} if geometry_encoding == "topology" else None
        missing = shapely.is_missing(geoms)
        pts = _rep_points(geoms, topo["quantum"] if topo else None)
        bounds = np.full((len(ids), 4), np.nan)
        bounds[~missing] = shapely.bounds(geoms[~missing])
        area = np.zeros(len(ids))
        area[~missing] = shapely.area(geoms[~missing])
        x0, y0 = np.nanmin(bounds[:, 0]), np.nanmin(bounds[:, 1])
        side = max(np.nanmax(bounds[:, 2]) - x0, np.nanmax(bounds[:, 3]) - y0) * (1 + 1e-9)
        n = (1 << HILBERT_BITS) - 1
        hx = np.zeros(len(ids), np.int64)
        hy = np.zeros(len(ids), np.int64)
        hx[~missing] = np.clip(((pts[~missing, 0] - x0) / side * n).astype(np.int64), 0, n)
        hy[~missing] = np.clip(((pts[~missing, 1] - y0) / side * n).astype(np.int64), 0, n)
        h = hilbert_index(hx, hy)
        # sort: cells with geometry by (hilbert, id); then cells without geometry by id
        order = np.lexsort((ids, h, missing))
        g = cls()
        g.crs = crs
        g.geometry_encoding = geometry_encoding
        g.topology = topo
        g.group_rows = int(group_rows)
        g.order = {"curve": "hilbert", "bits": HILBERT_BITS, "bounds": [x0, y0, x0 + side, y0 + side]}
        ids, geoms, pts, bounds, area, h, missing = (a[order] for a in (ids, geoms, pts, bounds, area, h, missing))
        g._build = {"ids": ids, "geoms": geoms, "pts": pts, "bounds": bounds, "area": area}
        g.counts = [len(ids)]
        g._level_build = []
        if levels:
            g._build_hierarchy(h, missing, min_cells, reduction, simplify, levels)
        return g

    def _build_hierarchy(self, h, missing, min_cells, reduction, simplify, levels):
        keys = h[~missing]
        n_valid = len(keys)
        prev_geoms = self._build["geoms"][~missing]
        prev_gen = prev_geoms
        prev_area = self._build["area"][~missing]
        shift, prev_count = 0, n_valid
        prev_keys = keys
        max_levels = 99 if levels == "auto" else int(levels)
        while prev_count > min_cells and len(self._level_build) < max_levels:
            found = None
            for s in range(shift + 1, HILBERT_BITS + 1):
                k = keys >> (2 * s)
                cnt = len(np.unique(k))
                if cnt <= prev_count / reduction:
                    found = (s, cnt)
                    break
            if found is None:
                break
            s, cnt = found
            # parent map from previous level's cells to this level's cells
            new_keys_of_prev = prev_keys >> (2 * (s - shift))
            uniq, parent = np.unique(new_keys_of_prev, return_inverse=True)
            if len(self._level_build) == 0:
                full_parent = np.full(len(missing), -1, np.int32)
                full_parent[~missing] = parent
            else:
                full_parent = parent.astype(np.int32)
            starts = np.flatnonzero(np.r_[True, np.diff(parent) != 0])
            ends = np.r_[starts[1:], len(parent)]
            area = np.add.reduceat(prev_area, starts)
            if self.geometry_encoding == "topology":
                # exact tiling: dissolve, drop tiny parts/holes, clean, coverage-simplify
                gen, geoms = T.coverage_level(prev_gen, parent, len(uniq))
                if not simplify:
                    geoms = gen
                q = self.topology["quantum"]
                geoms = shapely.set_precision(geoms, q, mode="pointwise")
                geoms = np.array([T._polygons_only(x if x.is_valid else shapely.make_valid(x)) for x in geoms],
                                 dtype=object)
                # canonical form, as a reader will decode it
                origin = self.topology["origin"]
                arcs, faces, _ = T.encode(snap(geoms, q), q, origin)
                geoms = T.decode(T.faces_array(faces), T.arcs_blob(arcs), origin, q)
                geoms[shapely.is_missing(geoms)] = EMPTY_POLY
                prev_gen = gen
                bounds = np.full((len(geoms), 4), np.nan)
                ok = ~shapely.is_empty(geoms)
                pts = _rep_points(np.where(ok, geoms, None), q)
                bounds[ok] = shapely.bounds(geoms[ok])
                geoms = np.where(ok, geoms, None)
                self._level_build.append({"parent": full_parent, "geoms": geoms, "area": area, "pts": pts,
                                          "bounds": bounds, "ids": np.arange(len(geoms), dtype=np.int64)})
                self.counts.append(len(geoms))
                prev_area, prev_keys, prev_count, shift = area, uniq, len(geoms), s
                continue
            # geometry: union of children, simplified
            geoms = np.array([_union(prev_geoms[a:b]) if b - a > 1 else prev_geoms[a]
                              for a, b in zip(starts, ends)], dtype=object)
            if simplify:
                # display geometry only (``area`` keeps the exact sum of children): a
                # morphological closing merges slivers and fills holes smaller than ~tol,
                # which dominate vertex counts at coarse levels, then simplify.
                tol = math.sqrt(area.mean()) / 50
                closed = shapely.buffer(shapely.buffer(geoms, tol, quad_segs=2, join_style="mitre"), -tol,
                                        quad_segs=2, join_style="mitre")
                closed = shapely.simplify(closed, tol, preserve_topology=True)
                ok = ~shapely.is_empty(closed)
                geoms = np.where(ok, closed, shapely.simplify(geoms, tol, preserve_topology=True))
                bad = ~shapely.is_valid(geoms)
                if bad.any():
                    geoms[bad] = shapely.make_valid(geoms[bad])
            pts = shapely.get_coordinates(shapely.point_on_surface(geoms))
            bounds = shapely.bounds(geoms)
            self._level_build.append({"parent": full_parent, "geoms": geoms, "area": area, "pts": pts,
                                      "bounds": bounds, "ids": np.arange(len(geoms), dtype=np.int64)})
            self.counts.append(len(geoms))
            prev_geoms, prev_area, prev_keys, prev_count, shift = geoms, area, uniq, len(geoms), s

    # serialization ---------------------------------------------------------------------
    def write(self, w: C.Writer) -> dict:
        b = self._build
        payloads = {}
        topo = self.geometry_encoding == "topology"

        gr = self.group_rows

        def cells(lv):
            blobs = {}
            if topo:
                arcs, faces, _ = T.encode(lv["geoms"], self.topology["quantum"], self.topology["origin"])
                blobs["cells"] = _cells_table(lv["ids"], lv["area"], lv["pts"], lv["bounds"], faces, gr)
                blobs["arcs"] = T.arcs_blob(arcs)
            else:
                blobs["cells"] = _wkb_cells_table(lv["ids"], lv["geoms"], lv["area"], lv["pts"], lv["bounds"], gr)
            if len(lv["ids"]) > gr:
                blobs["index"] = _zstd(_group_bounds(lv["bounds"], gr).astype("<f8").tobytes())
            return blobs

        def put(entry, blobs):
            for k, b in blobs.items():
                entry[k] = w.write_record(b"BLOB", b)
                payloads[entry[k]["offset"]] = b

        d = {"type": "irregular", "crs": self.crs, "geometry_encoding": self.geometry_encoding,
             "count": self.counts[0], "order": self.order}
        if topo:
            d["topology"] = self.topology
        put(d, cells(b))
        d["levels"] = []
        for lv in self._level_build:
            pp = _zstd(lv["parent"].astype("<i4").tobytes())
            e = {"count": len(lv["ids"]), "parent": w.write_record(b"BLOB", pp)}
            payloads[e["parent"]["offset"]] = pp
            put(e, cells(lv))
            d["levels"].append(e)
        self.fingerprint = compute_fingerprint(d, lambda r: payloads[r["offset"]])
        d["fingerprint"] = self.fingerprint
        self._def = d
        # keep level-0 columns cached so the writer doesn't need to read them back
        for k, lv in enumerate([b, *self._level_build]):
            if k:
                self._parents[k] = lv["parent"]
            self._cols[(k, "id")] = lv["ids"]
            self._cols[(k, "area")] = lv["area"]
            self._cols[(k, "x")], self._cols[(k, "y")] = lv["pts"][:, 0], lv["pts"][:, 1]
            for j, c in enumerate(("xmin", "ymin", "xmax", "ymax")):
                self._cols[(k, c)] = lv["bounds"][:, j]
        return d

    @classmethod
    def read(cls, d: dict, reader: C.Reader) -> IrregularGrid:
        g = cls()
        g.crs = d["crs"]
        g.geometry_encoding = d.get("geometry_encoding", "polygons")
        g.topology = d.get("topology")
        g.order = d["order"]
        g.fingerprint = d.get("fingerprint")
        g.counts = [d["count"]] + [lv["count"] for lv in d["levels"]]
        g._def = d
        g._reader = reader
        return g

    # access ------------------------------------------------------------------------------
    def _cells_ref(self, level, key="cells"):
        return (self._def if level == 0 else self._def["levels"][level - 1]).get(key)

    def column(self, name, level=0) -> np.ndarray:
        key = (level, name)
        if key not in self._cols:
            t = WT.read(self._reader, self._cells_ref(level), [name], header=self._header(level))
            self._cols[key] = t.column(name).to_numpy(zero_copy_only=False)
        return self._cols[key]

    def _header(self, level) -> WT.Header:
        with self._lock:
            if level not in self._headers:
                self._headers[level] = WT.read_header(self._reader, self._cells_ref(level))
            return self._headers[level]

    def _rows(self, columns, groups, level) -> tuple[np.ndarray, pa.Table]:
        """Storage indexes of the cells in row ``groups`` (sorted), and those rows of ``columns``."""
        h = self._header(level)
        t = WT.read(self._reader, self._cells_ref(level), columns, groups=groups, header=h)
        g = h.group_rows or h.rows
        rows = np.concatenate([np.arange(k * g, k * g + h.sizes[k]) for k in groups]) if len(groups) else \
            np.zeros(0, np.int64)
        return rows, t

    def column_at(self, name, rows, level=0) -> np.ndarray:
        """Values of a cells-table column at storage indexes ``rows``, reading only the row
        groups that hold them unless the whole column is already loaded."""
        rows = np.asarray(rows, np.int64)
        if (level, name) in self._cols or self._reader is None:
            return self.column(name, level)[rows]
        h = self._header(level)
        if h.n_groups == 1:
            return self.column(name, level)[rows]
        groups = np.unique(h.group_of(rows))
        have, t = self._rows([name], groups, level)
        return t.column(name).to_numpy(zero_copy_only=False)[np.searchsorted(have, rows)]

    def group_bounds(self, level=0) -> np.ndarray | None:
        """Bounding box of each row group of the level's cells table, or None if it has one group."""
        ref = self._cells_ref(level, "index") if self._def is not None else None
        if ref is None:
            return None
        if level not in self._index:
            n = -(-self.counts[level] // self._header(level).group_rows)
            self._index[level] = np.frombuffer(_unzstd(self._reader.record(ref)), "<f8").reshape(n, 4)
        return self._index[level]

    def ids(self, level=0) -> np.ndarray:
        return self.column("id", level)

    def area(self, level=0) -> np.ndarray:
        return self.column("area", level)

    def parent(self, level) -> np.ndarray:
        """Maps cells of level-1 to cells of ``level``."""
        if level not in self._parents:
            r = self._def["levels"][level - 1]["parent"]
            self._parents[level] = np.frombuffer(_unzstd(self._reader.record(r)), "<i4")
        return self._parents[level]

    def cells(self, level=0, columns=None) -> pa.Table:
        return WT.read(self._reader, self._cells_ref(level), columns)

    def geometries(self, level=0) -> np.ndarray:
        if self._reader is None and hasattr(self, "_build"):
            return (self._build if level == 0 else self._level_build[level - 1])["geoms"]
        if self.geometry_encoding == "topology":
            arcs = self._reader.record(self._cells_ref(level, "arcs"))
            t = self.topology
            return T.decode(self.cells(level, ["faces"]).column("faces"), arcs, t["origin"], t["quantum"])
        return shapely.from_wkb(self.cells(level, ["geometry"]).column("geometry").to_numpy(zero_copy_only=False))

    def index_of(self, ids, level=0) -> np.ndarray:
        """Storage indexes for cell ids (level 0) or overview cell indexes (levels > 0)."""
        ids = np.atleast_1d(np.asarray(ids, np.int64))
        if level > 0:
            return ids
        all_ids = self.ids(0)
        order = np.argsort(all_ids)
        pos = np.searchsorted(all_ids, ids, sorter=order)
        pos = np.clip(pos, 0, len(all_ids) - 1)
        idx = order[pos]
        if not np.array_equal(all_ids[idx], ids):
            bad = ids[all_ids[idx] != ids]
            raise KeyError(f"unknown cell ids: {bad[:10].tolist()}")
        return idx

    def cells_in_bbox(self, bbox, level=0) -> np.ndarray:
        """Storage indexes of the cells whose bounding boxes intersect ``bbox``. Uses the row
        group boxes, when the level has them, to read only the groups that can hold a hit."""
        xmin, ymin, xmax, ymax = bbox
        cols = ("xmin", "ymin", "xmax", "ymax")
        gb = None if self._reader is None or all((level, c) in self._cols for c in cols) else \
            self.group_bounds(level)
        if gb is None:
            b = [self.column(c, level) for c in cols]
            rows = None
        else:
            groups = np.flatnonzero((gb[:, 0] <= xmax) & (gb[:, 2] >= xmin) & (gb[:, 1] <= ymax) & (gb[:, 3] >= ymin))
            rows, t = self._rows(list(cols), groups, level)
            b = [t.column(c).to_numpy(zero_copy_only=False) for c in cols]
        hit = np.flatnonzero((b[0] <= xmax) & (b[2] >= xmin) & (b[1] <= ymax) & (b[3] >= ymin))
        return hit if rows is None else rows[hit]

    def cell_at(self, x, y, level=0) -> int | None:
        cand = self.cells_in_bbox((x, y, x, y), level)
        if len(cand) == 0:
            return None
        geoms = self.geometries(level)[cand]
        hit = shapely.contains_xy(geoms, x, y)
        return int(cand[np.argmax(hit)]) if hit.any() else None

    def aggregate(self, values, valid, level_from, method, fill, decimals=None):
        return aggregate_irregular(values, valid, self.parent(level_from + 1), self.area(level_from),
                                   self.counts[level_from + 1], method, fill, decimals)

    def __repr__(self):
        return f"IrregularGrid({self.counts[0]} cells, {self.crs}, overview counts={self.counts[1:]})"


class SubsetGrid:
    """Some level-0 cells of an irregular ``grid``, given by their storage ``indexes``
    (strictly increasing), as used by a file that stores arrays over those cells only (SPEC
    §1.5). It has no overview levels. Cell ``i`` of the subset is cell ``indexes[i]`` of the
    grid; the fingerprint is the grid's."""
    type = "subset"

    def __init__(self, grid: IrregularGrid, indexes):
        if not isinstance(grid, IrregularGrid):
            raise TypeError("a cell subset needs an irregular grid")
        idx = np.asarray(indexes, np.int64)
        if idx.ndim != 1 or len(idx) == 0:
            raise ValueError("a cell subset needs at least one cell")
        if (np.diff(idx) <= 0).any():
            raise ValueError("subset cells must be strictly increasing storage indexes")
        if idx[0] < 0 or idx[-1] >= grid.counts[0]:
            raise ValueError("subset cells out of range")
        self.grid = grid
        self.indexes = idx
        self.crs = grid.crs
        self.fingerprint = grid.fingerprint
        self.counts = [len(idx)]
        self.levels = 0
        self.spatial_dims = ("cell",)

    def spatial_shape(self, level=0):
        return (len(self.indexes),)

    def mask(self, level=0):
        return None

    def _check(self, level):
        if level:
            raise ValueError("a cell subset has no overview levels")

    def column(self, name, level=0) -> np.ndarray:
        self._check(level)
        return self.grid.column_at(name, self.indexes)

    def column_at(self, name, rows, level=0) -> np.ndarray:
        self._check(level)
        return self.grid.column_at(name, self.indexes[np.asarray(rows, np.int64)])

    def ids(self, level=0) -> np.ndarray:
        return self.column("id", level)

    def area(self, level=0) -> np.ndarray:
        return self.column("area", level)

    def geometries(self, level=0) -> np.ndarray:
        self._check(level)
        return self.grid.geometries(0)[self.indexes]

    def _positions(self, full):
        """Subset positions of the grid's storage indexes ``full``, and which are in the subset."""
        pos = np.clip(np.searchsorted(self.indexes, full), 0, len(self.indexes) - 1)
        return pos, self.indexes[pos] == full

    def index_of(self, ids, level=0) -> np.ndarray:
        self._check(level)
        pos, ok = self._positions(self.grid.index_of(ids))
        if not ok.all():
            bad = np.atleast_1d(np.asarray(ids, np.int64))[~ok]
            raise KeyError(f"cell ids not in the subset: {bad[:10].tolist()}")
        return pos

    def cells_in_bbox(self, bbox, level=0) -> np.ndarray:
        self._check(level)
        pos, ok = self._positions(self.grid.cells_in_bbox(bbox))
        return pos[ok]

    def cell_at(self, x, y, level=0) -> int | None:
        self._check(level)
        c = self.grid.cell_at(x, y)
        if c is None:
            return None
        pos, ok = self._positions(np.array([c]))
        return int(pos[0]) if ok[0] else None

    def aggregate(self, *a, **k):
        raise ValueError("a cell subset has no overview levels")

    def __repr__(self):
        return f"SubsetGrid({len(self.indexes)} of {self.grid.counts[0]} cells, {self.crs})"


def read_grid(d: dict, reader: C.Reader):
    return {"regular": RegularGrid, "irregular": IrregularGrid}[d["type"]].read(d, reader)
