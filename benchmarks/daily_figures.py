"""Daily-series figures: the README compaction table (entry chunk of 1 run vs 4 runs), overview
rounding (SPEC §1.6), and the NaN and -0.0 mask of the `decimal` step (SPEC §5), on synthetic
daily values on a 2,000-polygon grid.

    uv run --project reference python benchmarks/daily_figures.py [OUT_DIR]
"""

import os
import sys
import time

import numpy as np

import gulfo_reference
from gulfo_reference import codecs

sys.path.insert(0, os.path.dirname(__file__))
import synthetic as S

OUT = sys.argv[1] if len(sys.argv) > 1 else "/tmp/gulfo-bench"
os.makedirs(OUT, exist_ok=True)
RUNS = 4


def mb(n):
    return f"{n / 1e6:.1f} MB"


grid = f"{OUT}/daily.grid.gulfo"
ids, geoms = S.coverage(2_000, seed=3)
gulfo_reference.write_grid(grid, gulfo_reference.IrregularGrid.from_geometries(ids, geoms, S.CRS, quantum=S.QUANTUM)).close()
N = len(ids)

# --- README: compaction cost with runs in their own or in a shared entry chunk
days, data = S.daily(N, years=10, runs=RUNS)
year_of = days.astype("datetime64[Y]").astype(int) + 1970
for ec in (1, 4):
    p = f"{OUT}/daily_e{ec}.gulfo"
    with gulfo_reference.create(p, grid_file=grid) as f:
        f.create_array("temp", "float32", axes={"calendar_day": days}, chunks=(ec, 366, 256),
                       overview="mean").append({"run": list(range(RUNS))})
    rewritten, t0 = [], time.perf_counter()
    for r in range(RUNS):
        for y in np.unique(year_of):
            sel = np.flatnonzero(year_of == y)
            with gulfo_reference.open(p, "a", grids=grid) as f:
                f["temp"].write(data[r][sel][None], entry=r, calendar_day=int(sel[0]))
        st = gulfo_reference.compact(p, grids=grid)
        rewritten.append(st["rewritten"])
    print(f"{N:,} cells, 10 years, entry chunk {ec}: rewritten {', '.join(mb(b) for b in rewritten)}; "
          f"before the last compaction {mb(st['size_before'])}, final {mb(os.path.getsize(p))} "
          f"({time.perf_counter() - t0:.0f} s)")

# --- SPEC §1.6: overview rounding. The same 10 years written at once, with exact means
# (overview_decimals=None) and rounded to the data's 2 decimals (the default). For the exact file,
# "lossless best" re-encodes each overview chunk with the smallest of the default pipelines and
# some extra lossless ones (the rejected alternative to rounding).
EXTRA = [[{"name": "xor", "axis": 1}, {"name": "pcodec", "level": 8}],
         [{"name": "pcodec", "level": 12}],
         [{"name": "xor", "axis": 1}, {"name": "bytes"}, {"name": "shuffle", "element_size": 4},
          {"name": "zstd", "level": 19}]]


def smallest(block, pipes):
    sizes = []
    for pipe in pipes:
        try:
            sizes.append(len(codecs.encode(block, pipe)))
        except codecs.NotApplicable:
            pass
    return min(sizes)


cube = np.stack(data)
ov = {}
for label, dec in (("exact", None), ("rounded", "auto")):
    p = f"{OUT}/daily_overview_{label}.gulfo"
    with gulfo_reference.create(p, grid_file=grid) as f:
        f.create_array("temp", "float32", axes={"calendar_day": days}, chunks=(1, 366, 256), overview="mean",
                       overview_decimals=dec).append({"run": list(range(RUNS))}, cube)
    gulfo_reference.compact(p, grids=grid)
    with gulfo_reference.open(p, grids=grid) as f:
        a = f["temp"]
        ov[label] = sum(int(pg.c[..., 1].sum()) for lv in range(1, a.levels + 1) for pg in a._level(lv).all().values())
        if label == "exact":
            best = 0
            for lv in range(1, a.levels + 1):
                d = a.read(level=lv).data
                for r in range(d.shape[0]):
                    for t in range(0, d.shape[1], 366):
                        for c in range(0, d.shape[2], 256):
                            blk = np.ascontiguousarray(d[r : r + 1, t : t + 366, c : c + 256])
                            best += smallest(blk, a.pipelines + EXTRA)
            ov["lossless best"] = best
print(f"{N:,} cells, 10 years, overview levels: exact {mb(ov['exact'])}, exact with the smallest extra lossless "
      f"pipeline {mb(ov['lossless best'])}, rounded to 2 decimals {mb(ov['rounded'])}")

# --- SPEC §5: NaN mask. 3 years = 1,096 days, so the last 366-day chunk is padded with NaN.
# Both files get the default pipelines chosen from the data, with and without decimal's mask.
days, data = S.daily(N, years=3, runs=RUNS, seed=1)
cube = np.stack(data)
for masked in (True, False):
    pipes = codecs.default_pipelines("float32", 1, cube)
    if not masked:
        pipes = [[{k: v for k, v in s.items() if k != "mask"} for s in p] for p in pipes]
    p = f"{OUT}/daily_mask_{masked}.gulfo"
    with gulfo_reference.create(p, grid_file=grid) as f:
        a = f.create_array("temp", "float32", axes={"calendar_day": days}, chunks=(1, 366, 256),
                           overview="mean", pipelines=pipes)
        a.append({"run": list(range(RUNS))}, cube)
    gulfo_reference.compact(p, grids=grid)  # writes all the data at once, so there is nothing to merge; the last time chunk is padded with NaN
    with gulfo_reference.open(p, grids=grid) as f:
        a = f["temp"]
        lv0 = sum(int(pg.c[..., 1].sum()) for pg in a._level(0).all().values())
    print(f"{RUNS} runs x {len(days):,} days x {N:,} cells, decimal mask={masked}: level 0 {mb(lv0)}, "
          f"file {mb(os.path.getsize(p))}")

# --- SPEC §5: -0.0 under the mask. Values around 5 C cross zero, and rounding leaves -0.0 in
# every time chunk. Before -0.0 went under the mask, `decimal` refused all those chunks; the
# second file drops `decimal` from the pipelines to show what level 0 cost then.
days, data = S.daily(N, years=3, runs=RUNS, seed=1, mean=5, negative_zero=True)
cube = np.stack(data)
n_neg = int(((cube == 0) & np.signbit(cube)).sum())
pipes = codecs.default_pipelines("float32", 1, cube)
for stem, label, ps in (("mask", "-0.0 masked", pipes),
                        ("nodecimal", "without decimal", [p for p in pipes if p[0]["name"] != "decimal"])):
    p = f"{OUT}/daily_negzero_{stem}.gulfo"
    with gulfo_reference.create(p, grid_file=grid) as f:
        f.create_array("temp", "float32", axes={"calendar_day": days}, chunks=(1, 366, 256),
                       overview="mean", pipelines=ps).append({"run": list(range(RUNS))}, cube)
    gulfo_reference.compact(p, grids=grid)
    with gulfo_reference.open(p, grids=grid) as f:
        lv0 = sum(int(pg.c[..., 1].sum()) for pg in f["temp"]._level(0).all().values())
    print(f"{RUNS} runs x {len(days):,} days x {N:,} cells around 5 C ({n_neg:,} -0.0 values), {label}: "
          f"level 0 {mb(lv0)}")
