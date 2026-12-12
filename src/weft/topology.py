"""Arc-node topology for polygon coverages (SPEC §3.5), and coverage-based overview geometry.

A coverage is a set of polygons that don't overlap and whose shared boundaries have identical
vertices (``shapely.coverage_is_valid``). Its topology stores every shared boundary once:

- **arcs**: polylines on an integer grid (``origin + quantum * q``). An arc ends wherever the
  pair of faces on its two sides changes, or where three or more arcs meet;
- **faces**: per cell, polygons -> rings -> signed arc indexes (``~i`` = arc ``i`` reversed),
  exteriors counter-clockwise and holes clockwise.
"""

from __future__ import annotations

import numpy as np
import pyarrow as pa
import shapely
from shapely import GeometryType

EMPTY = shapely.Polygon()


# --------------------------------------------------------------------------------------
# encoding
# --------------------------------------------------------------------------------------


def _quantize(coords, origin, quantum):
    return np.rint(coords / quantum).astype(np.int64) - np.rint(np.asarray(origin) / quantum).astype(np.int64)


def to_float(q, origin, quantum):
    """Integer units -> coordinates. For decimal quanta (0.1, 1e-4, ...) this divides the integer
    by a power of ten, which gives the double nearest the decimal value: coordinates parsed from
    text with that many decimals round-trip bit for bit."""
    n = q + np.rint(np.asarray(origin, float) / quantum).astype(np.int64)
    inv = 1.0 / quantum
    if quantum < 1 and abs(inv - round(inv)) < 1e-9 * inv:
        return n / round(inv)
    return n * quantum


def encode(geoms: np.ndarray, quantum: float, origin=None):
    """Polygonal coverage -> (arcs, faces, origin).

    ``arcs`` is a list of (n, 2) int64 arrays in quantized units; ``faces`` is a list (one per
    geometry, None for missing/empty) of polygons -> rings -> signed arc indexes.
    """
    geoms = np.asarray(geoms, dtype=object)
    present = ~(shapely.is_missing(geoms) | shapely.is_empty(geoms))
    g = shapely.orient_polygons(geoms[present], exterior_cw=False)
    if origin is None:
        b = shapely.total_bounds(g)
        origin = (float(np.floor(b[0])), float(np.floor(b[1])))
    origin = np.asarray(origin, float)

    # rings of every face: (face, polygon, ring) with quantized coordinates (closing point dropped)
    face_idx = np.flatnonzero(present)
    parts, part_face = shapely.get_parts(g, return_index=True)
    rings, ring_part = shapely.get_rings(parts, return_index=True)
    coords, coord_ring = shapely.get_coordinates(rings, return_index=True)
    q = _quantize(coords, origin, quantum)
    # drop each ring's closing vertex
    last = np.r_[coord_ring[1:] != coord_ring[:-1], True]
    q, coord_ring = q[~last], coord_ring[~last]
    # drop repeated consecutive vertices created by quantization
    dup = np.r_[False, (q[1:] == q[:-1]).all(1) & (coord_ring[1:] == coord_ring[:-1])]
    q, coord_ring = q[~dup], coord_ring[~dup]

    verts, vid = np.unique(q, axis=0, return_inverse=True)
    vid = vid.ravel()
    n_rings = len(rings)
    ring_start = np.searchsorted(coord_ring, np.arange(n_rings))
    ring_end = np.searchsorted(coord_ring, np.arange(n_rings), side="right")
    ring_face = face_idx[part_face[ring_part]]

    # directed edges u -> v around each ring
    nxt = np.arange(len(vid)) + 1
    wrap = nxt == ring_end[coord_ring]
    nxt[wrap] = ring_start[coord_ring[wrap]]
    u, v = vid, vid[nxt]
    efaces = ring_face[coord_ring]
    # undirected edge id, and the (sorted) pair of faces on its sides; -1 = outside
    lo, hi = np.minimum(u, v), np.maximum(u, v)
    ekey, eid = np.unique(np.stack([lo, hi], 1), axis=0, return_inverse=True)
    eid = eid.ravel()
    n_e = len(ekey)
    f1 = np.full(n_e, -1, np.int64)
    f2 = np.full(n_e, -1, np.int64)
    order = np.argsort(eid, kind="stable")
    first = np.r_[True, eid[order][1:] != eid[order][:-1]]
    f1[eid[order][first]] = efaces[order][first]
    f2[eid[order][~first]] = efaces[order][~first]
    sig = np.stack([np.minimum(f1, f2), np.maximum(f1, f2)], 1)

    # node vertices: degree != 2, or the two incident edges separate different face pairs
    deg = np.bincount(ekey.ravel(), minlength=len(verts))
    is_node = deg != 2
    # for degree-2 vertices compare the signatures of their two edges
    inc_v = ekey.ravel()
    inc_e = np.repeat(np.arange(n_e), 2)
    o = np.argsort(inc_v, kind="stable")
    inc_v, inc_e = inc_v[o], inc_e[o]
    starts = np.searchsorted(inc_v, np.arange(len(verts)))
    two = np.flatnonzero(deg == 2)
    ea, eb = inc_e[starts[two]], inc_e[starts[two] + 1]
    is_node[two] |= (sig[ea] != sig[eb]).any(1)

    arcs: list[np.ndarray] = []
    arc_key: dict[tuple, int] = {}
    faces: list = [None] * len(geoms)
    for f in face_idx:
        faces[f] = []
    ring_poly_of = {}
    for r in range(n_rings):
        a, b = ring_start[r], ring_end[r]
        ids = vid[a:b]
        if len(ids) < 3:
            continue  # collapsed by quantization
        nodes = np.flatnonzero(is_node[ids])
        if len(nodes) == 0:  # an isolated ring: one closed arc, canonical start = smallest vertex
            k = int(np.argmin(ids))
            ids = np.r_[ids[k:], ids[:k]]
            chains = [np.r_[ids, ids[0]]]
        else:
            k = nodes[0]
            ids = np.r_[ids[k:], ids[:k]]
            cut = np.r_[nodes - k, len(ids)]
            ids = np.r_[ids, ids[0]]
            chains = [ids[cut[i] : cut[i + 1] + 1] for i in range(len(cut) - 1)]
        ring = []
        for ch in chains:
            t = tuple(ch.tolist())
            rt = t[::-1]
            if t[0] == t[-1]:  # closed arc: canonical rotation is already fixed; pick direction
                fwd = t[1] <= t[-2]
            else:
                fwd = t <= rt
            key = t if fwd else rt
            i = arc_key.get(key)
            if i is None:
                i = arc_key[key] = len(arcs)
                arcs.append(verts[list(key)])
            ring.append(i if fwd else ~i)
        part_key = (ring_face[r], ring_part[r])
        if part_key not in ring_poly_of:
            ring_poly_of[part_key] = len(faces[ring_face[r]])
            faces[ring_face[r]].append([])
        faces[ring_face[r]][ring_poly_of[part_key]].append(ring)
    return arcs, faces, tuple(origin)


# --------------------------------------------------------------------------------------
# storage: arcs as a pcodec BLOB, faces as a nested-list column of a cells table (table.py)
# --------------------------------------------------------------------------------------

ARCS_PIPELINE_LENGTHS = [{"name": "pcodec", "level": 8}]
ARCS_PIPELINE_COORDS = [{"name": "delta", "axis": 1}, {"name": "pcodec", "level": 8}]


def arcs_blob(arcs) -> bytes:
    """``u64 n_arcs, u64 n_vertices, u64 len(L)`` + L + C, where L = vertex count per arc
    (int64, pcodec) and C = all arc vertices concatenated, as a (2, n) int64 array of x row
    then y row, delta-coded along the row, pcodec."""
    from . import codecs

    lens = np.array([len(a) for a in arcs], np.int64)
    xy = (np.concatenate(arcs) if arcs else np.zeros((0, 2), np.int64)).T.copy()
    L = codecs.encode(lens, ARCS_PIPELINE_LENGTHS) if len(lens) else b""
    Cb = codecs.encode(xy, ARCS_PIPELINE_COORDS) if xy.shape[1] else b""
    return np.array([len(lens), xy.shape[1], len(L)], "<u8").tobytes() + L + Cb


def read_arcs(blob: bytes):
    """-> (flat int64 coords (n, 2), offsets)."""
    from . import codecs

    n_arcs, n_verts, nl = np.frombuffer(blob[:24], "<u8").tolist()
    if n_arcs == 0:
        return np.zeros((0, 2), np.int64), np.zeros(1, np.int64)
    lens = codecs.decode(blob[24 : 24 + nl], ARCS_PIPELINE_LENGTHS, np.int64, (n_arcs,))
    xy = codecs.decode(blob[24 + nl :], ARCS_PIPELINE_COORDS, np.int64, (2, n_verts))
    return np.ascontiguousarray(xy.T), np.r_[0, np.cumsum(lens)]


FACES_TYPE = pa.list_(pa.list_(pa.list_(pa.int32())))


def faces_array(faces) -> pa.Array:
    return pa.array([f if f is not None else None for f in faces], FACES_TYPE)


def decode(faces_col: pa.ChunkedArray | pa.Array, arcs_blob_: bytes, origin, quantum) -> np.ndarray:
    """faces column + arcs BLOB -> shapely (Multi)Polygons (None for null faces)."""
    coords, offs = read_arcs(arcs_blob_)
    fc = faces_col.combine_chunks() if isinstance(faces_col, pa.ChunkedArray) else faces_col
    n = len(fc)
    valid = ~np.asarray(fc.is_null().to_numpy(zero_copy_only=False))
    if not valid.any():
        return np.full(n, None, dtype=object)
    # flatten: face -> polygons -> rings -> arc refs
    poly_off = fc.offsets.to_numpy()
    polys = fc.values
    ring_off = polys.offsets.to_numpy()
    rings = polys.values
    ref_off = rings.offsets.to_numpy()
    refs = rings.values.to_numpy()
    rev = refs < 0
    a = np.where(rev, ~refs, refs)
    # each ref contributes its arc's vertices except the last; the ring is closed at the end
    start, stop = offs[a], offs[a + 1]
    cnt = stop - start - 1
    tot = int(cnt.sum())
    ref_of = np.repeat(np.arange(len(refs)), cnt)
    k = np.arange(tot) - np.repeat(np.cumsum(cnt) - cnt, cnt)
    pos = np.where(rev[ref_of], stop[ref_of] - 1 - k, start[ref_of] + k)
    pts = coords[pos]
    # ring boundaries in pts, plus a closing point per ring
    ring_cnt = np.add.reduceat(cnt, ref_off[:-1]) if len(ref_off) > 1 else np.zeros(0, np.int64)
    ring_cnt = np.where(np.diff(ref_off) == 0, 0, ring_cnt)
    rstart = np.r_[0, np.cumsum(ring_cnt)[:-1]]
    closed_idx = np.insert(np.arange(tot), np.cumsum(ring_cnt), rstart)
    pts = pts[closed_idx]
    xy = to_float(pts, origin, quantum)
    ring_offsets = np.r_[0, np.cumsum(ring_cnt + 1)]
    geom_off = np.r_[poly_off]
    geoms = shapely.from_ragged_array(GeometryType.MULTIPOLYGON, xy, (ring_offsets, ring_off, geom_off))
    out = np.asarray(geoms, dtype=object)
    single = shapely.get_num_geometries(out) == 1
    out[single] = shapely.get_geometry(out[single], 0)
    out[~valid] = None
    return out


# --------------------------------------------------------------------------------------
# coverage generalization for overview levels
# --------------------------------------------------------------------------------------


def _polygons_only(x):
    if x is None or shapely.is_empty(x):
        return EMPTY
    t = shapely.get_type_id(x)
    if t in (3, 6):
        return x
    ps = [p for p in shapely.get_parts(x) if shapely.get_type_id(p) in (3, 6) and not p.is_empty]
    return shapely.union_all(ps) if ps else EMPTY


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


def coverage_level(prev_geoms, parent, n_out, min_part_fraction=1 / 400, tol_fraction=1 / 50):
    """Overview geometry for one level of a coverage hierarchy.

    Children are dissolved per parent (``coverage_union``). Parts and holes smaller than
    ``min_part_fraction`` x the mean cell area are removed, and the gaps this leaves are merged
    into the neighbour with the longest shared border (``coverage_clean``). The result is
    simplified with ``coverage_simplify``, so the level still tiles exactly.

    Returns (unsimplified generalized geometry for building the next level, display geometry).
    """
    order = np.argsort(parent, kind="stable")
    order = order[parent[order] >= 0]
    p = parent[order]
    starts = np.flatnonzero(np.r_[True, p[1:] != p[:-1]])
    ends = np.r_[starts[1:], len(p)]
    out = np.full(n_out, EMPTY, dtype=object)
    for s, e in zip(starts, ends):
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
