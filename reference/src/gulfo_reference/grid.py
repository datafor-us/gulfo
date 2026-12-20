"""Grids (SPEC §3): regular, irregular (topology or polygons) and cell subsets, and their
fingerprints (§3.6), recomputed here independently of any writer."""

from __future__ import annotations

import hashlib
import math
import struct

import numpy as np
import shapely
from shapely import GeometryType

from . import codecs, table
from .container import FormatError, Unsupported, canonical_json, check_requires, read_record

SCHEME = "gulfo1-sha256"
ARCS_LENGTHS = [{"name": "pcodec"}]
ARCS_COORDS = [{"name": "delta", "axis": 1}, {"name": "pcodec"}]
MAX_CELLS = 2**31 - 1  # storage indexes are int32 (§3.3)


def _sha(b) -> str:
    return hashlib.sha256(bytes(b)).hexdigest()


def _int(v, what, lo=0, hi=None):
    if not isinstance(v, int) or isinstance(v, bool) or v < lo or (hi is not None and v > hi):
        raise FormatError(f"bad {what}: {v!r}")
    return v


def _crs(d):
    c = d.get("crs")
    if not isinstance(c, (str, dict)):
        raise FormatError("a grid needs a crs")
    return c


# --- regular ------------------------------------------------------------------------------------


class RegularGrid:
    type = "regular"

    def __init__(self, d: dict, src):
        self.definition = d
        self.crs = _crs(d)
        t = d.get("transform")
        if not (isinstance(t, list) and len(t) == 6 and all(isinstance(v, (int, float)) and not isinstance(v, bool) for v in t)):
            raise FormatError("a regular grid needs a transform of 6 numbers")
        if t[0] * t[4] - t[1] * t[3] == 0:
            raise FormatError("a regular grid's transform is singular")
        self.transform = [float(v) for v in t]
        s = d.get("shape")
        if not (isinstance(s, list) and len(s) == 2):
            raise FormatError("a regular grid needs a shape [h, w]")
        self.shape = (_int(s[0], "grid height", 1), _int(s[1], "grid width", 1))
        if self.shape[0] * self.shape[1] > 2**53:
            raise FormatError("a regular grid of more than 2^53 cells")
        self.levels = max(math.ceil(math.log2(max(self.shape))), 0) if max(self.shape) > 1 else 0
        self._bits = None
        self._masks = {}
        if d.get("mask") is not None:
            t_ = table.read(src, d["mask"], ["bits"])
            self._bits = t_.numpy("bits", "uint8")
            n = self.shape[0] * self.shape[1]
            if len(self._bits) != (n + 7) // 8:
                raise FormatError(f"mask has {len(self._bits)} bytes for {n} cells")
            m = np.unpackbits(self._bits, count=n, bitorder="big").astype(bool).reshape(self.shape)
            self._masks[0] = m

    def spatial_shape(self, level=0):
        k = 1 << level
        return (-(-self.shape[0] // k), -(-self.shape[1] // k))

    def mask(self, level=0):
        """Which cells exist at a level, or None when all do (§3.1)."""
        if self._bits is None:
            return None
        if level not in self._masks:
            m = self.mask(level - 1)
            h, w = m.shape
            p = np.zeros((h + h % 2, w + w % 2), bool)
            p[:h, :w] = m
            self._masks[level] = p[0::2, 0::2] | p[0::2, 1::2] | p[1::2, 0::2] | p[1::2, 1::2]
        return self._masks[level]

    def count(self, level=0):
        h, w = self.spatial_shape(level)
        return h * w

    def compute_fingerprint(self) -> str:
        d = {k: v for k, v in self.definition.items() if k != "fingerprint"}
        d["mask"] = None if self._bits is None else _sha(self._bits.astype("<u1").tobytes())
        return f"{SCHEME}:{_sha(canonical_json(d))}"


# --- topology (§3.5) ----------------------------------------------------------------------------


def to_float(n: np.ndarray, origin: float, quantum: float) -> np.ndarray:
    """Integer units -> coordinates (§3.5). Decimal quanta (0.1, 1e-4, ...) divide by a power of
    ten, giving the double nearest the decimal value."""
    inv = 1.0 / quantum
    n = np.asarray(n, np.int64) + round(origin / quantum)
    if quantum < 1 and abs(inv - round(inv)) < 1e-9 * inv:
        return n.astype(np.float64) / float(round(inv))
    return n.astype(np.float64) * quantum


def read_arcs(blob: bytes):
    """(vertices (n, 2) int64, offsets) of an arcs BLOB (§3.5)."""
    if len(blob) < 24:
        raise FormatError("truncated arcs BLOB")
    n_arcs, n_verts, nl = struct.unpack_from("<QQQ", blob, 0)
    if 24 + nl > len(blob):
        raise FormatError("truncated arcs BLOB")
    if n_arcs > len(blob) * 64 or n_verts > len(blob) * 64:  # pcodec packs well, but not without bound
        raise FormatError("arcs BLOB counts out of proportion to its size")
    if n_arcs == 0:
        if n_verts:
            raise FormatError("vertices without arcs")
        return np.zeros((0, 2), np.int64), np.zeros(1, np.int64)
    lens = codecs.decode(blob[24 : 24 + nl], ARCS_LENGTHS, "int64", (n_arcs,))
    if (lens < 2).any():
        raise FormatError("an arc with fewer than 2 vertices")
    if int(lens.sum()) != n_verts:
        raise FormatError("arc lengths don't add up to the vertex count")
    xy = codecs.decode(blob[24 + nl :], ARCS_COORDS, "int64", (2, n_verts))
    return np.ascontiguousarray(xy.T), np.r_[0, np.cumsum(lens)]


def decode_faces(faces, blob: bytes, origin, quantum) -> list:
    """Each cell's polygons as lists of closed rings ((n, 2) float64), or None (§3.5)."""
    coords, offs = read_arcs(blob)
    n_arcs = len(offs) - 1
    out = []
    for face in faces.to_pylist():
        if face is None:
            out.append(None)
            continue
        polys = []
        for poly in face:
            rings = []
            for ring in poly:
                if not ring:
                    raise FormatError("an empty ring")
                parts = []
                for r in ring:
                    a = ~r if r < 0 else r
                    if a >= n_arcs:
                        raise FormatError(f"arc reference {r} outside the {n_arcs} arcs")
                    seg = coords[offs[a] : offs[a + 1]]
                    parts.append((seg[::-1] if r < 0 else seg)[:-1])
                q = np.concatenate(parts)
                q = np.vstack([q, q[:1]])
                xy = np.column_stack([to_float(q[:, 0], origin[0], quantum), to_float(q[:, 1], origin[1], quantum)])
                rings.append(xy)
            polys.append(rings)
        out.append(polys)
    return out


def rings_of(g) -> list | None:
    """A shapely (Multi)Polygon as lists of closed rings, or None."""
    if g is None or shapely.is_empty(g):
        return None
    t = shapely.get_type_id(g)
    if t not in (GeometryType.POLYGON, GeometryType.MULTIPOLYGON):
        raise FormatError(f"cell geometry is a {shapely.get_type_id(g)}, not a polygon")
    out = []
    for p in shapely.get_parts(g):
        out.append([shapely.get_coordinates(p.exterior)] + [shapely.get_coordinates(r) for r in p.interiors])
    return out


def to_shapely(polys):
    if polys is None:
        return None
    ps = [shapely.Polygon(r[0], r[1:]) for r in polys]
    return ps[0] if len(ps) == 1 else shapely.MultiPolygon(ps)


# --- canonical geometry digest (§3.6) -----------------------------------------------------------


def _canonical_ring(r: np.ndarray, exterior: bool) -> list:
    v = []
    for p in (np.asarray(r, np.float64) + 0.0).tolist():  # -0.0 -> +0.0
        p = tuple(p)
        if not v or v[-1] != p:
            v.append(p)
    while len(v) > 1 and v[0] == v[-1]:  # open the ring
        v.pop()
    if len(v) >= 3:
        x = np.array([p[0] for p in v])
        y = np.array([p[1] for p in v])
        a = float(np.sum(x * np.roll(y, -1) - np.roll(x, -1) * y))
        if (a > 0) != exterior and a != 0:
            v.reverse()
    if v:
        best = min(range(len(v)), key=lambda i: v[i:] + v[:i])
        v = v[best:] + v[:best]
    return v


def geometry_digest(cells) -> str:
    """SHA-256 of the level-0 geometry in canonical form, from each cell's rings (or None)."""
    h = hashlib.sha256()
    for polys in cells:
        if polys is None:
            h.update(struct.pack("<I", 0xFFFFFFFF))
            continue
        cp = []
        for rings in polys:
            ext = _canonical_ring(rings[0], True)
            holes = sorted(_canonical_ring(r, False) for r in rings[1:])
            cp.append([ext, *holes])
        cp.sort(key=lambda p: p[0])
        h.update(struct.pack("<I", len(cp)))
        for p in cp:
            h.update(struct.pack("<I", len(p)))
            for ring in p:
                h.update(struct.pack("<I", len(ring)))
                h.update(np.asarray(ring, "<f8").reshape(-1).tobytes())
    return h.hexdigest()


# --- irregular ----------------------------------------------------------------------------------

CELL_COLUMNS = {"id": "int64", "area": "float64", "x": "float64", "y": "float64",
                "xmin": "float64", "ymin": "float64", "xmax": "float64", "ymax": "float64"}


class IrregularGrid:
    type = "irregular"

    def __init__(self, d: dict, src):
        self.definition, self.src = d, src
        self.crs = _crs(d)
        enc = d.get("geometry_encoding")
        if enc not in ("topology", "polygons"):
            raise Unsupported(f"unknown geometry_encoding {enc!r}")
        self.encoding = enc
        if enc == "topology":
            t = d.get("topology")
            if not isinstance(t, dict) or not isinstance(t.get("quantum"), (int, float)) or not t["quantum"] > 0:
                raise FormatError("a topology grid needs a positive quantum")
            o = t.get("origin")
            if not (isinstance(o, list) and len(o) == 2 and all(isinstance(v, (int, float)) for v in o)):
                raise FormatError("a topology grid needs an origin [x, y]")
            self.quantum, self.origin = float(t["quantum"]), [float(v) for v in o]
        lv = d.get("levels", [])
        if not isinstance(lv, list):
            raise FormatError("levels must be a list")
        self.defs = [d, *lv]
        self.levels = len(lv)
        self.counts = [_int(x.get("count") if isinstance(x, dict) else None, "cell count", 0, MAX_CELLS) for x in self.defs]
        for k in range(1, len(self.defs)):
            if "parent" not in self.defs[k]:
                raise FormatError(f"level {k} has no parent map")
        b = d.get("bbox")
        if not (isinstance(b, list) and len(b) == 4 and all(isinstance(v, (int, float)) for v in b)):
            raise FormatError("an irregular grid needs a bbox")
        o = d.get("order")
        if o is not None:
            if not isinstance(o, dict):
                raise FormatError("bad order")
            if "bits" in o:
                _int(o["bits"], "order bits", 1, 31)
        self._cells, self._parents, self._geoms = {}, {}, {}

    def spatial_shape(self, level=0):
        return (self.counts[level],)

    def count(self, level=0):
        return self.counts[level]

    def mask(self, level=0):
        return None

    def cells(self, level=0) -> table.Table:
        if level not in self._cells:
            t = table.read(self.src, self.defs[level]["cells"])
            if t.rows != self.counts[level]:
                raise FormatError(f"level {level} cells table has {t.rows} rows for {self.counts[level]} cells")
            need = dict(CELL_COLUMNS)
            need["faces" if self.encoding == "topology" else "geometry"] = (
                "list<list<list<int32>>>" if self.encoding == "topology" else "binary")
            for name, ty in need.items():
                if name not in t.header.columns:
                    raise FormatError(f"level {level} cells table lacks {name!r}")
                if t.type(name) != ty:
                    raise FormatError(f"level {level} cells column {name!r} is {t.type(name)}, expected {ty}")
            self._cells[level] = t
        return self._cells[level]

    def group_bounds(self, level=0):
        """Each row group's box from the cells table's statistics (§3.2), with None for a group
        whose cells all lack geometry; None for a table without groups."""
        h = self.cells(level).header
        if len(h.sizes) < 2:
            return None
        out = [[None] * 4 for _ in h.sizes]
        for k, name in enumerate(("xmin", "ymin", "xmax", "ymax")):
            st = h.columns[name].get("stats")
            if not isinstance(st, dict) or len(st.get("min", [])) != len(h.sizes) or len(st.get("max", [])) != len(h.sizes):
                raise FormatError(f"grouped level {level} cells table has no statistics for {name}")
            for g, v in enumerate(st["min" if k < 2 else "max"]):
                if v is not None:
                    if isinstance(v, str):
                        raise FormatError(f"non-finite statistic for {name}")
                    out[g][k] = float(v)
        return out

    def column(self, name, level=0) -> np.ndarray:
        return self.cells(level).numpy(name, CELL_COLUMNS[name])

    def ids(self, level=0):
        return self.column("id", level)

    def area(self, level=0):
        return self.column("area", level)

    def parent(self, level) -> np.ndarray:
        """The parent map of level ``level`` (>= 1): one value per cell of the level below."""
        if level not in self._parents:
            p = table.aux(self.src, self.defs[level]["parent"], {"parent": "int32"})["parent"]
            if len(p) != self.counts[level - 1]:
                raise FormatError(f"level {level} parent map has {len(p)} rows for {self.counts[level - 1]} cells")
            lo = -1 if level == 1 else 0
            if len(p) and (p.min() < lo or p.max() >= self.counts[level]):
                raise FormatError(f"level {level} parent values outside the level")
            self._parents[level] = p
        return self._parents[level]

    def rings(self, level=0) -> list:
        """Each cell's polygons as lists of closed rings, or None."""
        if level not in self._geoms:
            t = self.cells(level)
            if self.encoding == "topology":
                blob = read_record(self.src, self.defs[level]["arcs"], b"BLOB")
                self._geoms[level] = decode_faces(t["faces"], blob, self.origin, self.quantum)
            else:
                wkb = t["geometry"].to_pylist()
                try:
                    gs = [None if w is None else shapely.from_wkb(w) for w in wkb]
                except shapely.errors.GEOSException as e:
                    raise FormatError(f"bad WKB: {e}") from None
                self._geoms[level] = [rings_of(g) for g in gs]
        return self._geoms[level]

    def geometries(self, level=0) -> list:
        return [to_shapely(r) for r in self.rings(level)]

    def compute_fingerprint(self) -> str:
        drop = {"bbox", "cells", "arcs", "id_index", "levels", "count", "geometry_encoding", "topology", "order", "fingerprint"}
        d = {k: v for k, v in self.definition.items() if k not in drop}
        hs = [_sha(self.ids(0).astype("<i8").tobytes()), _sha(self.area(0).astype("<f8").tobytes()),
              geometry_digest(self.rings(0))]
        for k in range(1, self.levels + 1):
            hs += [_sha(self.parent(k).astype("<i4").tobytes()), _sha(self.area(k).astype("<f8").tobytes())]
        doc = {"def": d, "counts": self.counts, "digests": hs}
        return f"{SCHEME}:{_sha(canonical_json(doc))}"


class SubsetGrid:
    """Some level-0 cells of an irregular grid (§1.5, §3.7)."""

    type = "subset"

    def __init__(self, grid: IrregularGrid, ref: dict, src):
        if not isinstance(grid, IrregularGrid):
            raise FormatError("a cell subset of a grid that isn't irregular")
        self.grid, self.levels = grid, 0
        c = table.aux(src, ref["cells"], {"cell": "int32"})["cell"]
        if ref.get("count") != len(c):
            raise FormatError(f"subset count {ref.get('count')!r} doesn't match its {len(c)} cells")
        if len(c) and ((np.diff(c.astype(np.int64)) <= 0).any() or c[0] < 0 or c[-1] >= grid.counts[0]):
            raise FormatError("subset cells aren't strictly increasing level-0 cells of the grid")
        self.indexes = c

    def spatial_shape(self, level=0):
        if level:
            raise FormatError("a cell subset has no overview levels")
        return (len(self.indexes),)

    def count(self, level=0):
        return self.spatial_shape(level)[0]

    def mask(self, level=0):
        return None


def read_grid(d: dict, src):
    """An embedded grid definition (§3.1, §3.2)."""
    if not isinstance(d, dict):
        raise FormatError("a grid must be an object")
    check_requires(d, "the grid")
    t = d.get("type")
    if t == "regular":
        return RegularGrid(d, src)
    if t == "irregular":
        return IrregularGrid(d, src)
    raise Unsupported(f"unknown grid type {t!r}")
