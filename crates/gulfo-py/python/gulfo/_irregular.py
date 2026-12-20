"""Building irregular grids (SPEC §3): storage order, overview levels and canonical geometry.

The geometry work (coverage checks, dissolving and simplifying overview levels) uses shapely;
the topology encoding, the cells tables and the fingerprint are done in Rust when the grid
is written (``create`` / ``write_grid``). Output is identical to the reference
implementation's.
"""

from __future__ import annotations

import json
import math

import numpy as np
import shapely

from . import _gulfo

HILBERT_BITS = 16
GROUP_ROWS = 8192  # cells per row group of a cells table (SPEC §3.2)
EMPTY = shapely.MultiPolygon()
EMPTY_POLY = shapely.Polygon()

# --------------------------------------------------------------------------------------
# helpers
# --------------------------------------------------------------------------------------


def hilbert_index(x: np.ndarray, y: np.ndarray, bits: int = HILBERT_BITS) -> np.ndarray:
    """Hilbert index of integer coordinates in [0, 2**bits)."""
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


def _to_float(q, quantum):
    """Integer units -> coordinates (origin 0); decimal quanta divide by a power of ten."""
    inv = 1.0 / quantum
    if quantum < 1 and abs(inv - round(inv)) < 1e-9 * inv:
        return q / round(inv)
    return q * quantum


def snap(geoms, quantum):
    """Coordinates -> the exact doubles the topology encoding decodes to."""
    return shapely.transform(geoms, lambda c: _to_float(np.rint(c / quantum).astype(np.int64), quantum))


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
        q = 10.0**-d
        if np.all(np.abs(c - np.rint(c / q) * q) <= max(scale * 4e-16, q * 1e-6)):
            return q
    return 10.0**-max_decimals


def _polygons_only(x):
    if x is None or shapely.is_empty(x):
        return EMPTY
    t = shapely.get_type_id(x)
    if t in (3, 6):
        return x
    ps = [p for p in shapely.get_parts(x) if shapely.get_type_id(p) in (3, 6) and not p.is_empty]
    return shapely.union_all(ps) if ps else EMPTY


def clean_coverage(geoms, quantum=None, **kw) -> np.ndarray:
    """Make polygons a valid coverage (``shapely.coverage_clean``): overlaps and narrow gaps are
    given to the neighbour with the longest shared border. Coordinates are then snapped to
    ``quantum`` (default: the input's precision). Cells that vanish become None. This is a
    preprocessing step: its output is meant to become the canonical grid."""
    geoms = np.asarray(geoms, dtype=object).copy()
    have = ~shapely.is_missing(geoms)
    q = quantum or detect_quantum(geoms[have])
    out = shapely.coverage_clean(geoms[have], **kw)
    out = np.array([_polygons_only(x) for x in out], dtype=object)
    for _ in range(3):  # snapping can create tiny overlaps; re-clean on the snapped coordinates
        out = shapely.set_precision(out, q, mode="pointwise")
        out = np.array([_polygons_only(x if x.is_valid else shapely.make_valid(x)) for x in out], dtype=object)
        if shapely.coverage_is_valid(out[~shapely.is_empty(out)]):
            break
        out = np.array([_polygons_only(x) for x in shapely.coverage_clean(out, **kw)], dtype=object)
    out[shapely.is_empty(out)] = None
    geoms[have] = snap(out, q)
    return geoms


def _rings(geoms) -> dict:
    """A coverage's rings, flattened, for the Rust topology encoder."""
    present = ~(shapely.is_missing(geoms) | shapely.is_empty(geoms))
    g = shapely.orient_polygons(geoms[present], exterior_cw=False)
    parts, part_face = shapely.get_parts(g, return_index=True)
    rings, ring_part = shapely.get_rings(parts, return_index=True)
    coords, coord_ring = shapely.get_coordinates(rings, return_index=True)
    return {"coords": np.ascontiguousarray(coords, np.float64).ravel(), "coord_ring": coord_ring.astype(np.int64),
            "ring_part": ring_part.astype(np.int64), "ring_face": np.flatnonzero(present)[part_face[ring_part]].astype(np.int64),
            "present": np.ascontiguousarray(present, bool)}


def _canonical(geoms, quantum, origin) -> np.ndarray:
    """Geometry as a reader decodes it from the topology encoding (exterior CCW, rings
    starting at a node); None for cells without geometry."""
    wkb = _gulfo.topology_roundtrip(_rings(geoms), float(quantum), [float(v) for v in origin])
    return shapely.from_wkb(np.array(wkb, dtype=object))


def _rep_points(geoms, quantum=None) -> np.ndarray:
    """Representative points (inside each polygon; NaN for cells without geometry). With a
    ``quantum`` each point is snapped to it where the snapped point is still inside."""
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


def _union(geoms):
    try:
        return shapely.union_all(geoms)
    except shapely.errors.GEOSException:
        return shapely.union_all(shapely.make_valid(geoms))


def _drop_small(geom, amin):
    if shapely.is_empty(geom):
        return geom
    keep = []
    for p in shapely.get_parts(geom):
        if p.area < amin:
            continue
        holes = [r for r in p.interiors if shapely.Polygon(r).area >= amin]
        keep.append(shapely.Polygon(p.exterior, holes))
    if not keep:
        return EMPTY
    return keep[0] if len(keep) == 1 else shapely.MultiPolygon(keep)


def _coverage_level(prev_geoms, parent, n_out, min_part_fraction=1 / 400, tol_fraction=1 / 50):
    """Overview geometry for one level of a coverage hierarchy: children dissolved per parent,
    parts and holes smaller than ``min_part_fraction`` x the mean cell area removed and their
    gaps merged into a neighbour, then ``coverage_simplify``, so the level still tiles exactly.
    Returns (unsimplified geometry for building the next level, display geometry)."""
    order = np.argsort(parent, kind="stable")
    order = order[parent[order] >= 0]
    p = parent[order]
    starts = np.flatnonzero(np.r_[True, p[1:] != p[:-1]])
    ends = np.r_[starts[1:], len(p)]
    out = np.full(n_out, EMPTY, dtype=object)
    for s, e in zip(starts, ends, strict=True):
        x = prev_geoms[order[s:e]]
        x = x[~(shapely.is_missing(x) | shapely.is_empty(x))]
        if len(x):
            try:
                out[p[s]] = _polygons_only(shapely.coverage_union_all(x))
            except shapely.errors.GEOSException:
                out[p[s]] = _polygons_only(shapely.union_all(shapely.make_valid(x)))
    area = shapely.area(out)
    mean = area[area > 0].mean()
    tol = np.sqrt(mean) * tol_fraction
    gen = np.array([_drop_small(x, mean * min_part_fraction) for x in out], dtype=object)
    gen = np.array([_polygons_only(x) for x in shapely.coverage_clean(gen, gap_width=2 * tol)], dtype=object)
    disp = shapely.coverage_simplify(gen, tol)
    return gen, disp


# --------------------------------------------------------------------------------------
# the grid
# --------------------------------------------------------------------------------------


class IrregularGrid:
    """A new irregular grid for ``create`` and ``write_grid``, built with ``from_geometries``."""

    type = "irregular"
    spatial_dims = ("cell",)

    def __init__(self):
        self.crs = None
        self.crs_epoch = None
        self.geometry_encoding = "polygons"
        self.topology = None
        self.group_rows = GROUP_ROWS
        self.order: dict = {}
        self.counts: list[int] = []
        self._levels: list[dict] = []  # per level: ids, geoms, area, pts, bounds, parent (overviews)

    @property
    def levels(self):
        return len(self.counts) - 1

    def spatial_shape(self, level=0):
        return (self.counts[level],)

    def mask(self, level=0):
        return None

    def ids(self, level=0) -> np.ndarray:
        return self._levels[level]["ids"]

    def area(self, level=0) -> np.ndarray:
        return self._levels[level]["area"]

    def parent(self, level) -> np.ndarray:
        if level < 1:
            raise ValueError("level 0 has no parent")
        return self._levels[level]["parent"]

    def geometries(self, level=0) -> np.ndarray:
        """Cell geometries at ``level``, in storage order, as they will be stored."""
        return self._levels[level]["geoms"]

    def __repr__(self):
        return f"IrregularGrid({self.counts[0]} cells, {self.crs}, {self.geometry_encoding}, levels={self.levels})"

    @classmethod
    def from_geometries(cls, ids, geometries, crs: str, levels="auto", min_cells=64, reduction=3.0,
                        simplify=True, geometry_encoding="auto", quantum=None, group_rows=GROUP_ROWS,
                        attributes=None):
        """Build a grid from cell ids and shapely geometries (None allowed).
        Cells are put in Hilbert storage order and a quadtree overview hierarchy is built.

        ``geometry_encoding``: "topology" (arc-node; requires a valid coverage, see
        :func:`clean_coverage`), "polygons" (WKB per cell), or "auto" (topology if the input is
        a valid coverage). Topology coordinates are stored as integers in units of ``quantum``
        (default: the input's decimal precision, so the encoding is lossless).

        Cells tables with more than ``group_rows`` cells are stored in row groups of that many
        cells, with a bounding box per group, so bbox queries read only the groups they hit.

        ``attributes`` (optional) maps column names to per-cell values (anything
        ``pyarrow.array`` accepts, in the order of ``ids``), such as zone names or basin codes.
        They are stored as further columns of the level-0 cells table and aren't part of the
        grid's fingerprint."""
        if geometry_encoding not in ("auto", "topology", "polygons"):
            raise ValueError(f"geometry_encoding must be 'auto', 'topology' or 'polygons', not {geometry_encoding!r}")
        if int(group_rows) < 1:
            raise ValueError("group_rows must be positive")
        ids = np.asarray(ids, dtype=np.int64)
        geoms = np.asarray(geometries, dtype=object)
        if ids.ndim != 1 or geoms.shape != ids.shape:
            raise ValueError("ids and geometries must be 1-D and of the same length")
        if len(np.unique(ids)) != len(ids):
            raise ValueError("cell ids must be unique")
        geoms = geoms.copy()
        geoms[~shapely.is_missing(geoms) & shapely.is_empty(geoms)] = None
        have = ~shapely.is_missing(geoms)
        if not have.any():
            raise ValueError("no cell has a geometry")
        if geometry_encoding in ("auto", "topology"):
            valid = bool(shapely.coverage_is_valid(geoms[have]))
            if geometry_encoding == "topology" and not valid:
                raise ValueError("topology encoding needs a valid coverage; clean it first with gulfo.clean_coverage()")
            geometry_encoding = "topology" if valid else "polygons"
        if geometry_encoding == "topology":
            q = quantum or detect_quantum(geoms[have])
            b = shapely.total_bounds(geoms[have])
            origin = (math.floor(b[0] / q) * q, math.floor(b[1] / q) * q)
            c = shapely.get_coordinates(geoms[have]) - origin
            scale = max(np.abs(c + origin).max(), 1.0)
            if np.abs(c - np.rint(c / q) * q).max() > max(q * 1e-3, scale * 4e-16):
                raise ValueError(f"coordinates are not on a {q:g} grid; pass quantum= or clean_coverage(quantum=)")
            geoms = _canonical(geoms, q, origin)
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
        g._levels = [{"ids": ids, "geoms": geoms, "pts": pts, "bounds": bounds, "area": area}]
        if attributes:
            import pyarrow as pa
            cols = {}
            for name, v in attributes.items():
                a = v if isinstance(v, (pa.Array, pa.ChunkedArray)) else pa.array(v)
                if len(a) != len(ids):
                    raise ValueError(f"attribute {name!r} has {len(a)} values for {len(ids)} cells")
                cols[str(name)] = a.take(pa.array(order))
            g._levels[0]["attributes"] = cols
        g.counts = [len(ids)]
        if levels:
            g._build_hierarchy(h, missing, min_cells, reduction, simplify, levels)
        return g

    def _build_hierarchy(self, h, missing, min_cells, reduction, simplify, levels):
        keys = h[~missing]
        prev_geoms = self._levels[0]["geoms"][~missing]
        prev_gen = prev_geoms
        prev_area = self._levels[0]["area"][~missing]
        shift, prev_count = 0, len(keys)
        prev_keys = keys
        max_levels = 99 if levels == "auto" else int(levels)
        while prev_count > min_cells and self.levels < max_levels:
            found = None
            for s in range(shift + 1, HILBERT_BITS + 1):
                cnt = len(np.unique(keys >> (2 * s)))
                if cnt <= prev_count / reduction:
                    found = s
                    break
            if found is None:
                break
            s = found
            # parent map from the previous level's cells to this level's
            uniq, parent = np.unique(prev_keys >> (2 * (s - shift)), return_inverse=True)
            if self.levels == 0:
                full_parent = np.full(len(missing), -1, np.int32)
                full_parent[~missing] = parent
            else:
                full_parent = parent.astype(np.int32)
            starts = np.flatnonzero(np.r_[True, np.diff(parent) != 0])
            ends = np.r_[starts[1:], len(parent)]
            area = np.add.reduceat(prev_area, starts)
            if self.geometry_encoding == "topology":
                # exact tiling: dissolve, drop tiny parts/holes, clean, coverage-simplify
                gen, geoms = _coverage_level(prev_gen, parent, len(uniq))
                if not simplify:
                    geoms = gen
                q = self.topology["quantum"]
                geoms = shapely.set_precision(geoms, q, mode="pointwise")
                geoms = np.array([_polygons_only(x if x.is_valid else shapely.make_valid(x)) for x in geoms], dtype=object)
                geoms = _canonical(snap(geoms, q), q, self.topology["origin"])
                geoms[shapely.is_missing(geoms)] = EMPTY_POLY
                prev_gen = gen
                bounds = np.full((len(geoms), 4), np.nan)
                ok = ~shapely.is_empty(geoms)
                pts = _rep_points(np.where(ok, geoms, None), q)
                bounds[ok] = shapely.bounds(geoms[ok])
                geoms = np.where(ok, geoms, None)
            else:
                # union of children, simplified
                geoms = np.array([_union(prev_geoms[a:b]) if b - a > 1 else prev_geoms[a]
                                  for a, b in zip(starts, ends, strict=True)], dtype=object)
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
                prev_geoms = geoms
            self._levels.append({"parent": full_parent, "geoms": geoms, "area": area, "pts": pts, "bounds": bounds,
                                 "ids": np.arange(len(geoms), dtype=np.int64)})
            self.counts.append(len(geoms))
            prev_area, prev_keys, prev_count, shift = area, uniq, len(geoms), s

    def _create(self, path, attrs: str, stream: bool, core_only: bool = False):
        """Write the grid into a new file (the native ``File``)."""
        def f64(a):
            return np.ascontiguousarray(a, np.float64)

        levels = []
        for lv in self._levels:
            e = {"ids": np.ascontiguousarray(lv["ids"], np.int64), "area": f64(lv["area"]),
                 "x": f64(lv["pts"][:, 0]), "y": f64(lv["pts"][:, 1])}
            for j, c in enumerate(("xmin", "ymin", "xmax", "ymax")):
                e[c] = f64(lv["bounds"][:, j])
            if "parent" in lv:
                e["parent"] = np.ascontiguousarray(lv["parent"], np.int32)
            if lv.get("attributes"):
                from ._table import to_native
                e["attributes"] = [to_native(k, a) for k, a in lv["attributes"].items()]
            if self.topology is not None:
                e["rings"] = _rings(lv["geoms"])
            else:
                e["wkb"] = list(shapely.to_wkb(lv["geoms"], include_srid=False, byte_order=1))
            levels.append(e)
        topo = None if self.topology is None else json.dumps(self.topology)
        from . import _crs_arg
        return _gulfo.create_irregular(path, _crs_arg(self.crs), topo, json.dumps(self.order), self.group_rows, levels, attrs, stream,
                                       self.crs_epoch, core_only)
