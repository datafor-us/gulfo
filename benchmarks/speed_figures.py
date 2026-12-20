"""README "Speed" table: ``gulfo`` writing and reading synthetic files locally and over HTTP.

    uv run --project crates/gulfo-py python benchmarks/speed_figures.py [OUT_DIR] [--latency-ms 20] [--mb-per-s 100]

Datasets (see synthetic.py):
- raster: a 2048x2048 int32 raster with 15 years (240 MB), chunks (1, 15, 512, 512), 3 overview
  levels, written whole, and again one year per session and then compacted;
- daily: 10 years of daily float32 values for 2 runs on a 10,000-polygon topology grid
  (290 MB), chunks (1, 366, 256), with mean overviews.

Each read opens the file anew and is timed without the open; the best of 3 is shown. Over HTTP, files
are served by crates/gulfo-py/tests/range_server.py, which adds ``--latency-ms`` to each request and
sends each response at ``--mb-per-s``, like one connection to an object store; the request
counts come from ``io_stats``.
"""

import argparse
import importlib.util
import os
import pathlib
import shutil
import sys
import time

import numpy as np

import gulfo

sys.path.insert(0, os.path.dirname(__file__))
import synthetic as S

ap = argparse.ArgumentParser()
ap.add_argument("out", nargs="?", default="/tmp/gulfo-bench/speed")
ap.add_argument("--latency-ms", type=float, default=20.0)
ap.add_argument("--mb-per-s", type=float, default=100.0)
ap.add_argument("--reps", type=int, default=3)
args = ap.parse_args()
OUT = pathlib.Path(args.out)
shutil.rmtree(OUT, ignore_errors=True)
OUT.mkdir(parents=True)
rows = []  # (dataset, operation, where, seconds, requests or None)


def timed(fn):
    t = time.perf_counter()
    r = fn()
    return time.perf_counter() - t, r


def record(dataset, op, where, s, n=None):
    rows.append((dataset, op, where, s, n))
    print(f"{dataset:7s} {op:34s} {where:5s} {s:7.2f} s" + (f" {n:4d} req" if n is not None else ""), flush=True)


def once(dataset, op, fn):
    """Time ``fn()`` once (writes)."""
    record(dataset, op, "local", timed(fn)[0])


def best_of(loc, fn, **kw):
    """(seconds, requests) of the fastest of ``fn(file)``, each on a fresh open, timed
    without the open."""
    best = (float("inf"), 0)
    for _ in range(args.reps):
        with gulfo.open(loc, **kw) as f:
            before = f.io_stats["requests"]
            s, _ = timed(lambda f=f: fn(f))
            best = min(best, (s, f.io_stats["requests"] - before), key=lambda t: t[0])
    return best


def reads(dataset, op, name, fn, grid=None):
    """Time ``fn(file)`` on file ``name``, locally and over HTTP."""
    for where, base in (("local", f"{OUT}/"), ("http", URL)):
        kw = {"grids": base + grid} if grid else {}
        s, n = best_of(base + name, fn, **kw)
        record(dataset, op, where, s, n if where == "http" else None)


spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parents[1] / "crates" / "gulfo-py" / "tests" / "range_server.py")
range_server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(range_server)
srv, URL = range_server.serve(str(OUT), latency_ms=args.latency_ms, mb_per_s=args.mb_per_s)
print(f"{os.cpu_count()} cores; HTTP: {args.latency_ms:g} ms per request, {args.mb_per_s:g} MB/s per response\n")

# --- raster --------------------------------------------------------------------------------------
H = W = 2048
YEARS = 15
CHUNKS = (1, YEARS, 512, 512)
years = np.arange(2030, 2030 + YEARS)
cube = np.stack([d for _, d in S.annual_raster((H, W), YEARS)])[None]
grid_args = (S.CRS, [10.0, 0, S.X0, 0, -10.0, S.Y0 + H * 10], (H, W))


def write_raster(path):
    with gulfo.create(path, gulfo.RegularGrid(*grid_args, levels=3)) as f:
        f.create_array("v", "int32", axes={"year": years}, chunks=CHUNKS, fill_value=-1, overview="mean").append({"run": [1]}, cube)


def write_raster_sessions(path):
    with gulfo.create(path, gulfo.RegularGrid(*grid_args, levels=3)) as f:
        f.create_array("v", "int32", axes={"year": years}, chunks=CHUNKS, fill_value=-1, overview="mean").append({"run": [1]})
    for y in range(YEARS):
        with gulfo.open(path, "a") as f:
            f["v"].write(cube[:, y : y + 1], year=y)


once("raster", "write (with overviews)", lambda: write_raster(OUT / "raster.gulfo"))
once("raster", "write one year per session", lambda: write_raster_sessions(OUT / "slices.gulfo"))
once("raster", "compact those sessions", lambda: gulfo.compact(OUT / "slices.gulfo"))
name = "raster.gulfo"
path, url = OUT / name, URL + name

record("raster", "open", "local", min(timed(lambda: gulfo.open(path).close())[0] for _ in range(args.reps)))
best = min((timed(lambda: gulfo.open(url)) for _ in range(args.reps)), key=lambda t: t[0])
record("raster", "open", "http", best[0], best[1].io_stats["requests"])
best[1].close()
reads("raster", "whole array (240 MB)", name, lambda f: f["v"].read())
reads("raster", "one year (16 MB)", name, lambda f: f["v"].read(year=2040))
reads("raster", "256x256 window, all years", name, lambda f: f["v"].read(window=(1000, 1256, 600, 856)))
reads("raster", "one pixel, all years", name, lambda f: f["v"].read(window=(1000, 1001, 600, 601)))
reads("raster", "overview level 3, all years", name, lambda f: f["v"].read(level=3))

# --- daily series on an irregular grid -------------------------------------------------------------
N_CELLS, RUNS, DAILY_YEARS = 10_000, 2, 10
ids, geoms = S.coverage(N_CELLS, seed=3)
days, data = S.daily(len(ids), years=DAILY_YEARS, runs=RUNS)
data = np.stack(data)


def build_grid():
    g = gulfo.IrregularGrid.from_geometries(ids, geoms, S.CRS, quantum=S.QUANTUM)
    gulfo.write_grid(OUT / "daily.grid.gulfo", g).close()


def write_daily():
    with gulfo.create(OUT / "daily.gulfo", grid_file=OUT / "daily.grid.gulfo") as f:
        f.create_array("t", "float32", axes={"day": days}, chunks=(1, 366, 256), overview="mean").append({"run": list(range(RUNS))}, data)


once("daily", "build and write the grid", build_grid)
once("daily", "write (with overviews)", write_daily)
cell = int(ids[len(ids) // 2])
reads("daily", "grid: cell geometries, level 0", "daily.grid.gulfo", lambda f: f.grid.geometries(0))
reads("daily", "one cell, all runs and days", "daily.gulfo", lambda f: f["t"].read(cells=[cell]), grid="daily.grid.gulfo")
reads("daily", "one day, all cells and runs", "daily.gulfo", lambda f: f["t"].read(day=slice(1980, 1981)), grid="daily.grid.gulfo")
reads("daily", "overview level 2, all days", "daily.gulfo", lambda f: f["t"].read(level=2), grid="daily.grid.gulfo")
srv.shutdown()

# --- the table ----------------------------------------------------------------------------------
def req(n):
    return f" ({n} req.)" if n is not None else ""


print("\n| Dataset | Operation | Where | gulfo |")
print("|---|---|---|---|")
for dataset, op, where, s, n in rows:
    print(f"| {dataset} | {op} | {where} | {s:.2f} s{req(n)} |")
