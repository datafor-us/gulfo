"""Engine timings over the kinds of analysis the evaluator handles differently, to compare
versions of the engine with each other (no NumPy or Polars columns; see analysis_figures.py).

    uv run --project crates/gulfo-py python benchmarks/analysis_cases.py [OUT_DIR] [--reps 5]
        [--save results.json] [--compare baseline.json]

Uses the ``depth`` dataset of analysis_figures.py (run that first, or this builds it the same
way), plus two small synthetic files beside it:
- ``ground.gulfo``: float32 on the same grid, one entry, chunks (1, 512, 512): an input
  chunked differently from ``depth``;
- ``coarse.gulfo``: a one-entry array on a 512x512 grid of the same extent, as a target for
  ``project``.

Each case is run ``--reps`` times, interleaved; the best time is shown.
"""

import argparse
import gc
import json
import pathlib
import subprocess
import sys
import time

import numpy as np

import gulfo

ap = argparse.ArgumentParser()
ap.add_argument("out", nargs="?", default="/tmp/gulfo-bench/analysis")
ap.add_argument("--reps", type=int, default=5)
ap.add_argument("--cooldown", type=float, default=5.0, help="seconds to pause before timing")
ap.add_argument("--save", type=pathlib.Path, help="write the best times here, as JSON")
ap.add_argument("--compare", type=pathlib.Path, help="show the change from these saved times")
ap.add_argument("--only", help="run only the cases whose name contains this")
args = ap.parse_args()
OUT = pathlib.Path(args.out)
OUT.mkdir(parents=True, exist_ok=True)
for name in ("mat.gulfo",):
    (OUT / name).unlink(missing_ok=True)

if not (OUT / "depth.gulfo").exists():
    subprocess.run([sys.executable, pathlib.Path(__file__).with_name("analysis_figures.py"), str(OUT),
                    "--reps", "1", "--cooldown", "0"], check=True)

H = W = 1024
SRC = gulfo.open(OUT / "depth.gulfo")["depth"]
GRID = SRC.grid

if not (OUT / "ground.gulfo").exists():
    rng = np.random.default_rng(11)
    ground = (rng.normal(0, 0.5, (1, H, W))).astype(np.float32)
    with gulfo.create(OUT / "ground.gulfo", GRID) as f:
        f.create_array("ground", "float32", chunks=(1, 512, 512), fill_value=float("nan")).append({"kind": ["dem"]}, ground)

if not (OUT / "coarse.gulfo").exists():
    coarse = gulfo.RegularGrid("EPSG:32615", [20, 0, 500_000, 0, -20, 3_210_240], (H // 2, W // 2))
    with gulfo.create(OUT / "coarse.gulfo", coarse) as f:
        f.create_array("zone", "int16", chunks=(1, 256, 256), fill_value=-1).append(
            {"kind": ["zone"]}, np.zeros((1, H // 2, W // 2), np.int16))


def analysis(steps, outputs="  out: {}", inputs=""):
    return gulfo.open_analysis(text=f"""
gulfo_analysis: 1
inputs:
  depth: {{href: depth.gulfo, array: depth}}
{inputs}
steps:
{steps}
outputs:
{outputs}
""", base=OUT)


GROUND = "  ground: {href: ground.gulfo, array: ground}"
COARSE = "  coarse: {href: coarse.gulfo, array: zone}"
WIN = (448, 576, 448, 576)

CALC = analysis('  - calculate: "where(depth > 0.3, depth * 3.2808, 0)"')
CALC32 = analysis('  - calculate: "where(depth > 0.3, depth * 3.2808, 0)"', "  out: {dtype: float32}")
REDUCE = analysis("  - reduce: {by: [scenario], aggregate: mean}")
PROB = analysis('  - calculate: "depth > 1"\n  - reduce: {by: [scenario], aggregate: mean}')
def prob_mean():  # opened afresh for each run: an analysis keeps the overview levels it computes
    return analysis('  - calculate: "depth > 1"\n  - reduce: {by: [scenario], aggregate: mean}', "  out: {overview: mean}")


PROB_MEAN = prob_mean()
DOMAIN = analysis('  - calculate: "where(depth > 1, 1, 0)"\n  - project: {to: domain, method: sum}')
CELLS = analysis("  - select: {cells: [[256, 768], [256, 768]]}\n"
                 '  - calculate: "depth * 2"')
BBOX = analysis("  - select: {bbox: [502560, 3200000, 507680, 3205120]}\n"
                '  - calculate: "depth * 2"')
ANOMALY = analysis("  - reduce: {by: [scenario], aggregate: mean}\n    as: m\n"
                   '  - calculate: "depth - m"')
AXIS = analysis('  - calculate: "where(depth > 1, axis.year)"')
CATALOG = analysis('  - calculate: "depth * catalog.run"')
TWO = analysis('  - calculate: "depth - ground"', inputs=GROUND)
YEARMAX = analysis("  - reduce: {axis: year, aggregate: max}")
COARSEN = analysis("  - project: {of: depth, to: grid(coarse), method: mean}", inputs=COARSE)

CASES = [
    ("calculate", lambda: CALC["out"].read()),
    ("calculate, float32 out", lambda: CALC32["out"].read()),
    ("reduce over runs", lambda: REDUCE["out"].read()),
    ("probability", lambda: PROB["out"].read()),
    ("domain sum", lambda: DOMAIN["out"].read()),
    ("window 128x128", lambda: PROB["out"].read(window=WIN)),
    ("cell selection", lambda: CELLS["out"].read()),
    ("bbox selection", lambda: BBOX["out"].read()),
    ("broadcast operand", lambda: ANOMALY["out"].read()),
    ("axis leaf", lambda: AXIS["out"].read()),
    ("catalog leaf", lambda: CATALOG["out"].read()),
    ("two inputs, other chunks", lambda: TWO["out"].read()),
    ("reduce over an axis", lambda: YEARMAX["out"].read()),
    ("project to a coarser grid", lambda: COARSEN["out"].read()),
    ("level 2, fast", lambda: prob_mean()["out"].read(level=2, prefer="speed")),
    ("level 2, exact", lambda: prob_mean()["out"].read(level=2)),
    ("materialize", lambda: prob_mean().materialize(OUT / "mat.gulfo")),
]
if args.only:
    CASES = [c for c in CASES if args.only in c[0]]

# checks the timings don't make: results that should agree, do
d = SRC.read().data.astype(np.float64)
mask = GRID.mask(0)
assert np.array_equal(np.isnan(CELLS["out"].read().data[:, :, 256:768, 256:768]), np.isnan(d[:, :, 256:768, 256:768]))
g = gulfo.open(OUT / "ground.gulfo")["ground"].read().data.astype(np.float64)
two = TWO["out"].read().data
assert np.allclose(np.where(mask, d - g, np.nan), two, equal_nan=True, rtol=0, atol=0)
del d, g, two
print("checks pass", flush=True)

best = {}
time.sleep(args.cooldown)
for rep in range(args.reps):
    for name, fn in CASES:
        if name == "materialize":
            (OUT / "mat.gulfo").unlink(missing_ok=True)
        gc.collect()
        t = time.perf_counter()
        r = fn()
        s = time.perf_counter() - t
        del r
        best[name] = min(best.get(name, s), s)
    print(f"rep {rep + 1}/{args.reps}", flush=True)


def fmt(s):
    return "" if s is None else (f"{s:.2f} s" if s >= 0.1 else f"{s * 1000:.0f} ms")


base = json.loads(args.compare.read_text()) if args.compare else {}
print()
print("| Case | Time |" + (" Before | Change |" if base else ""))
print("|---|---:|" + ("---:|---:|" if base else ""))
for name, _ in CASES:
    row = f"| {name} | {fmt(best[name])} |"
    if base:
        b = base.get(name)
        row += f" {fmt(b)} | {'' if b is None else f'{(best[name] / b - 1) * 100:+.0f}%'} |"
    print(row)
if args.save:
    args.save.write_text(json.dumps(best, indent=1))
