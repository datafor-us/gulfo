"""Irregular-grid figures in SPEC.md §2.5 (tables), §3.2 (row groups and the spatial index), §3.3
(cells), §3.4 (overviews) and §3.5 (topology), on a synthetic 100,000-polygon coverage (see synthetic.py).

    uv run --project crates/gulfo-py python benchmarks/grid_figures.py [OUT_DIR]

Takes a few minutes; most of it is building overviews and cleaning. Grids are written with
`gulfo`; stored tables are read back with the independent reader (`gulfo_reference`).
"""

import os
import sys
import time
from unittest import mock

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
import shapely

import gulfo
import gulfo_reference
from gulfo import _gulfo, _irregular
from gulfo._table import to_native
from gulfo_reference import table as RT
from gulfo_reference.container import read_record

sys.path.insert(0, os.path.dirname(__file__))
import synthetic as S

OUT = sys.argv[1] if len(sys.argv) > 1 else "/tmp/gulfo-bench"
os.makedirs(OUT, exist_ok=True)


def mb(n):
    return f"{n / 1e6:.2f} MB"


def parquet(tbl, **kw):
    sink = pa.BufferOutputStream()
    pq.write_table(tbl, sink, compression="zstd", compression_level=9, **kw)
    return sink.getvalue().to_pybytes()


def timed(fn, reps=5):
    best = float("inf")
    for _ in range(reps):
        t0 = time.perf_counter()
        fn()
        best = min(best, time.perf_counter() - t0)
    return best


def build(ids, geoms, path, encoding):
    g = gulfo.IrregularGrid.from_geometries(ids, geoms, S.CRS, geometry_encoding=encoding, quantum=S.QUANTUM)
    gulfo.write_grid(path, g).close()
    return g


def encode(tbl: pa.Table) -> bytes:
    """A table as gulfo encodes it (a BLOB payload, SPEC §2.5)."""
    return _gulfo._encode_table([to_native(n, tbl.column(n)) for n in tbl.column_names], tbl.num_rows)


def ref_grid(path):
    """A grid file's grid, opened with the independent reader."""
    return gulfo_reference.open(path).grid


t0 = time.perf_counter()
ids, geoms = S.coverage(100_000)
print(f"coverage: {len(geoms):,} cells, {shapely.get_num_coordinates(geoms).sum():,} vertices "
      f"({time.perf_counter() - t0:.0f} s)")

# --- §3.5 cleaning
dids, dgeoms = S.digitize(ids, geoms)
bad = ~shapely.is_empty(shapely.coverage_invalid_edges(dgeoms))
t0 = time.perf_counter()
clean = gulfo.clean_coverage(dgeoms, quantum=S.QUANTUM)
gone = shapely.is_missing(clean)
have = ~gone
change = shapely.hausdorff_distance(dgeoms[have], clean[have])
area = shapely.area(dgeoms[gone])
print(f"cleaning: {bad.sum()} of {len(dgeoms):,} cells have mismatched edges; median boundary change "
      f"{np.median(change):.3g} m (95th percentile {np.percentile(change, 95):.3g} m); {gone.sum()} cells vanish "
      f"(areas {area.min():.2f}–{area.max():.2f} m²) ({time.perf_counter() - t0:.0f} s)")

# --- §3.5 sizes, §3.4 overviews
topo_path, poly_path = f"{OUT}/synthetic_topo.grid.gulfo", f"{OUT}/synthetic_poly.grid.gulfo"
t0 = time.perf_counter()
gt = build(ids, geoms, topo_path, "topology")
print(f"topology grid: {gt.levels} overview levels, counts {gt.counts} ({time.perf_counter() - t0:.0f} s)")
gp = build(ids, geoms, poly_path, "polygons")
with mock.patch.object(_irregular.shapely, "buffer", lambda g, *a, **k: g):  # overviews without the closing
    gn = build(ids, geoms, f"{OUT}/synthetic_poly_noclose.grid.gulfo", "polygons")

ft, fp, fn = ref_grid(topo_path), ref_grid(poly_path), ref_grid(f"{OUT}/synthetic_poly_noclose.grid.gulfo")
topo = gulfo.open(topo_path).grid  # for geometry, through gulfo


def rec(g, lv, key="cells"):
    """The payload of a level's cells (or arcs) BLOB."""
    return read_record(g.src, g.defs[lv][key], b"BLOB")


arcs0 = rec(ft, 0, "arcs")
n_vertices = int(np.frombuffer(arcs0[8:16], "<u8")[0])
poly_vertices = int(shapely.get_num_coordinates(geoms).sum())
print(f"sizes: polygons {mb(os.path.getsize(poly_path))}, topology {mb(os.path.getsize(topo_path))}; "
      f"level-0 arcs {mb(len(arcs0))} for {n_vertices:,} vertices ({len(arcs0) / n_vertices:.1f} B/vertex; "
      f"independent polygons have {poly_vertices:,})")
t = timed(lambda: gulfo.open(topo_path).grid.geometries(0), reps=3)
print(f"decoding level 0 of the topology grid to shapely: {t:.2f} s")

small_ids, small = S.coverage(2_000, seed=3)
build(small_ids, small, f"{OUT}/small_poly.grid.gulfo", "polygons")
build(small_ids, small, f"{OUT}/small_topo.grid.gulfo", "topology")
print(f"{len(small):,}-cell grid: polygons {mb(os.path.getsize(f'{OUT}/small_poly.grid.gulfo'))}, "
      f"topology {mb(os.path.getsize(f'{OUT}/small_topo.grid.gulfo'))}")

top = ft.levels
tg = topo.geometries(top)
parent = np.arange(ft.counts[0])
for lv in range(1, top + 1):
    parent = np.where(parent >= 0, topo.parent(lv)[np.maximum(parent, 0)], -1)
l0 = topo.geometries(0)
ok = ~shapely.is_missing(l0)
exact = np.array([shapely.coverage_union_all(l0[ok & (parent == c)]) for c in range(ft.counts[top])], dtype=object)
disp = shapely.area(shapely.symmetric_difference(tg, exact)).sum() / shapely.area(exact).sum()
print(f"topology overviews: valid coverage at every level: "
      f"{all(shapely.coverage_is_valid(g[~shapely.is_missing(g)]) for g in map(topo.geometries, range(top + 1)))}; "
      f"top level {ft.counts[top]} cells, {shapely.get_num_coordinates(tg).sum():,} vertices, "
      f"{disp:.1%} area displacement")


def overview_bytes(g):
    return sum(len(rec(g, lv)) for lv in range(1, g.levels + 1))


print(f"polygon overviews: {fp.levels} levels {mb(overview_bytes(fn))} without the closing, "
      f"{mb(overview_bytes(fp))} with it; top level ({fp.counts[-1]} cells) {mb(len(rec(fn, fn.levels)))} -> "
      f"{mb(len(rec(fp, fp.levels)))}")

# --- §2.5 why not Parquet
tot_w = tot_p = 0
for lv in range(ft.levels + 1):
    blob = rec(ft, lv)
    tbl = RT.decode(blob).to_arrow()
    pb = parquet(tbl)
    tot_w, tot_p = tot_w + len(blob), tot_p + len(pb)
    if lv == 0:
        floats = [c for c in tbl.column_names if pa.types.is_floating(tbl.schema.field(c).type)]
        tuned = parquet(tbl, use_dictionary=False,
                        column_encoding={**dict.fromkeys(floats, "BYTE_STREAM_SPLIT"), "id": "DELTA_BINARY_PACKED"})
        tw = timed(lambda b=blob: _gulfo._decode_table(b))
        tp = timed(lambda b=pb: pq.read_table(pa.BufferReader(b)))
        print(f"level-0 cells table: {mb(len(blob))} vs Parquet+zstd {mb(len(pb))} "
              f"({mb(len(tuned))} with byte-stream-split and delta); decode {tw * 1e3:.0f} ms vs {tp * 1e3:.0f} ms")
print(f"all {ft.levels + 1} levels: {mb(tot_w)} vs {mb(tot_p)}")
cat = pa.table({"run": pa.array([1, 2, 3, 4], pa.int64()), "scenario": ["low", "low", "high", "high"],
                "model": ["A", "B", "A", "B"], "start": pa.array([2030] * 4, pa.int32()),
                "note": ["", None, "rerun", None]})
for k in (1, 4):
    t = cat.slice(0, k)
    print(f"catalog of {k} row(s): {len(encode(t))} B vs Parquet {len(parquet(t))} B")

# --- §3.3 snapped representative points
xy = gt._levels[0]["pts"]
raw = _irregular._rep_points(gt._levels[0]["geoms"])  # not snapped


def col(name, v):
    return len(encode(pa.table({name: pa.array(v, pa.float64())})))


snapped_xy = col("x", xy[:, 0]) + col("y", xy[:, 1])
raw_xy = col("x", raw[:, 0]) + col("y", raw[:, 1])
print(f"representative points: x and y {mb(raw_xy)} unsnapped, {mb(snapped_xy)} snapped; level-0 table "
      f"{mb(len(rec(ft, 0)) - snapped_xy + raw_xy)} -> {mb(len(rec(ft, 0)))}; "
      f"{np.mean(np.all(xy == np.rint(xy * 100) / 100, axis=1) | np.isnan(xy[:, 0])):.2%} on the quantum")

# ... and as integers in units of the quantum instead of float64
q, (ox, oy) = ft.quantum, ft.origin
as_float = as_int = 0
for lv in range(ft.levels + 1):
    t = ft.cells(lv)
    for c, base in (("xmin", ox), ("xmax", ox), ("ymin", oy), ("ymax", oy), ("x", ox), ("y", oy)):
        v = t[c].to_numpy(zero_copy_only=False)
        n = np.where(np.isnan(v), 0, np.rint((np.nan_to_num(v) - base) / q)).astype(np.int64)
        as_float += col(c, v)
        as_int += len(encode(pa.table({c: pa.array(n)})))
print(f"bounds and points, all levels: {mb(as_float)} as float64, {mb(as_int)} as integers")

# --- §3.2 row groups and the spatial index: a 2 km box query on a freshly opened grid. Bytes
# read are what a reader fetching byte ranges needs: the BLOB's record header and table header,
# then the bounds and id columns of the row groups whose boxes meet the query (all of them
# without groups).
x0, y0 = S.X0 + S.W * 0.4, S.Y0 + S.H * 0.4
box = (x0, y0, x0 + 2000, y0 + 2000)


def query_bytes(g, box):
    payload = rec(g, 0)
    h = g.cells(0).header
    gb = g.group_bounds(0)
    meet = [i for i in range(len(h.sizes)) if gb is None or (
        gb[i][0] is not None and gb[i][0] <= box[2] and gb[i][2] >= box[0] and gb[i][1] <= box[3] and gb[i][3] >= box[1])]
    head = 16 + 4 + int(np.frombuffer(payload[:4], "<u4")[0])
    return head + sum(h.groups[c][i][1] for c in ("xmin", "ymin", "xmax", "ymax", "id") for i in meet)


for gr in (None, 4096, _irregular.GROUP_ROWS, 16384):
    path = f"{OUT}/groups_{gr}.grid.gulfo"
    gt.group_rows = gr or 10**9
    gulfo.write_grid(path, gt).close()
    g = ref_grid(path)
    tables = sum(len(rec(g, lv)) for lv in range(g.levels + 1))
    with gulfo.open(path) as f:
        cells = f.grid.ids()[f.grid.cells_in_bbox(box)]
    print(f"groups of {gr or 'all'} cells: cells tables {mb(tables)}; box query ({len(cells)} cells, with "
          f"their ids) reads {query_bytes(g, box) / 1e3:.0f} kB")
gt.group_rows = _irregular.GROUP_ROWS
