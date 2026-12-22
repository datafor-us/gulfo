"""README "Analyses" table: the analysis engine (ANALYSIS.md) against the same computation in
NumPy on full reads, and in Polars on the same data shaped long (for reference).

    uv run --project crates/gulfo-py python benchmarks/analysis_figures.py [OUT_DIR] [--reps 5]

Dataset: ``depth``, float32 with 2 decimals, NaN for dry cells, on a 1024x1024 masked raster
(about 70% of cells inside the mask), 16 entries (4 scenarios x 4 runs) and 5 years: 335 MB,
chunks (1, 5, 256, 256), mean overviews to level 3.

Analyses:
- calculate: ``where(depth > 0.3, depth * 3.2808, 0)``, every entry, year and cell;
- reduce: the mean over runs of each scenario;
- probability: the fraction of runs of each scenario where depth exceeds 1 (a calculate, then a
  reduce);
- domain: the number of cells deeper than 1 per entry and year (a projection to the domain);
- window: the probability over a 128x128 window;
- overview: the probability at level 2, read fast (from the stored overviews) and exact (built
  from level 0), and the time to materialize it.

The NumPy baseline reads ``depth`` with ``gulfo`` and computes with NumPy, so both columns
include reading and decoding. The Polars column times only the computation on a frame built
beforehand, one row per valid value: (entry, scenario, year, cell, depth). Each case is run
``--reps`` times, interleaving the three; the best time is shown.
"""

import argparse
import gc
import pathlib
import time
import warnings

import numpy as np
import polars as pl

import gulfo

warnings.filterwarnings("ignore", "Mean of empty slice")  # NumPy's nanmean of all-missing cells

ap = argparse.ArgumentParser()
ap.add_argument("out", nargs="?", default="/tmp/gulfo-bench/analysis")
ap.add_argument("--reps", type=int, default=5)
ap.add_argument("--cooldown", type=float, default=5.0, help="seconds to pause before timing")
args = ap.parse_args()
OUT = pathlib.Path(args.out)
OUT.mkdir(parents=True, exist_ok=True)
(OUT / "prob.gulfo").unlink(missing_ok=True)

H = W = 1024
SCENARIOS, RUNS, YEARS = ["s1", "s2", "s3", "s4"], [1, 2, 3, 4], [2030, 2040, 2050, 2060, 2070]
WIN = (448, 576, 448, 576)


def dataset():
    rng = np.random.default_rng(7)
    y, x = np.mgrid[0:H, 0:W] / 1024.0
    edge = 0.75 + 0.08 * np.sin(x * 9) + 0.03 * np.sin(x * 41)
    mask = y < edge
    ground = 1.5 * np.sin(x * 5 + 1) * np.cos(y * 4) + 2.0 * y + rng.normal(0, 0.05, (H, W))
    depth = np.empty((len(SCENARIOS) * len(RUNS), len(YEARS), H, W), np.float32)
    for s in range(len(SCENARIOS)):
        for r in range(len(RUNS)):
            for t in range(len(YEARS)):
                level = 0.4 * s + 0.15 * t + rng.normal(0, 0.1) + 1.0
                d = level - ground + rng.normal(0, 0.05, (H, W))
                depth[s * len(RUNS) + r, t] = np.where(d > 0, np.round(d, 2), np.nan)
    grid = gulfo.RegularGrid("EPSG:32615", [10, 0, 500_000, 0, -10, 3_210_240], (H, W), mask=mask, levels=3)
    with gulfo.create(OUT / "depth.gulfo", grid) as f:
        f.create_array("depth", "float32", axes={"year": YEARS}, chunks=(1, len(YEARS), 256, 256),
                       fill_value=float("nan"), overview="mean").append(
            {"scenario": [s for s in SCENARIOS for _ in RUNS], "run": RUNS * len(SCENARIOS)}, depth)


def analysis(steps, outputs="  out: {}"):
    return gulfo.open_analysis(text=f"""
gulfo_analysis: 1
inputs:
  depth: {{href: depth.gulfo, array: depth}}
steps:
{steps}
outputs:
{outputs}
""", base=OUT)


if not (OUT / "depth.gulfo").exists():  # the data are seeded: a file from an earlier run is the same
    t0 = time.perf_counter()
    dataset()
    print(f"wrote {OUT / 'depth.gulfo'} in {time.perf_counter() - t0:.1f} s", flush=True)
CALC = analysis('  - calculate: "where(depth > 0.3, depth * 3.2808, 0)"')
REDUCE = analysis("  - reduce: {by: [scenario], aggregate: mean}")
PROB = analysis('  - calculate: "depth > 1"\n  - reduce: {by: [scenario], aggregate: mean}')
PROB_MEAN = analysis('  - calculate: "depth > 1"\n  - reduce: {by: [scenario], aggregate: mean}',
                     "  out: {overview: mean}")
DOMAIN = analysis('  - calculate: "where(depth > 1, 1, 0)"\n  - project: {to: domain, method: sum}')

SRC = gulfo.open(OUT / "depth.gulfo")["depth"]
MASK = SRC.grid.mask(0)
NS, NR = len(SCENARIOS), len(RUNS)


def depth(**kw):
    return SRC.read(**kw).data


def np_calc():
    # in float64, like the engine; `where` gives its third argument where the condition is
    # missing, but masked pixels stay missing
    d = depth().astype(np.float64)
    return np.where(MASK, np.where(d > 0.3, d * 3.2808, 0.0), np.nan)


def np_reduce():
    d = depth().reshape(NS, NR, len(YEARS), H, W).astype(np.float64)
    return np.nanmean(d, axis=1)


def np_prob(**kw):
    d = depth(**kw)
    wet = np.where(np.isnan(d), np.nan, d > 1)  # `depth > 1` is missing where depth is
    return np.nanmean(wet.reshape(NS, NR, *d.shape[1:]), axis=1)


def np_domain():
    d = depth()
    return np.sum(d > 1, axis=(2, 3))


def np_window_prob():
    return np_prob(window=WIN)


def np_level2_prob():
    return np_prob(level=2)


# --- the long frame -------------------------------------------------------------------------

def long_frame():
    d = depth()
    e, t, r, c = np.nonzero(~np.isnan(d))
    return pl.DataFrame({
        "entry": e.astype(np.int16), "year": np.asarray(YEARS, np.int16)[t],
        "cell": (r * W + c).astype(np.int32), "depth": d[e, t, r, c],
        "scenario": (e // NR).astype(np.int8),
    })


t0 = time.perf_counter()
LONG = long_frame()
print(f"long frame: {LONG.height:,} rows, {LONG.estimated_size() / 1e6:.0f} MB, built in "
      f"{time.perf_counter() - t0:.1f} s", flush=True)
WIN_CELLS = (np.arange(WIN[0], WIN[1])[:, None] * W + np.arange(WIN[2], WIN[3])).ravel()


def pl_calc():
    d = pl.col("depth").cast(pl.Float64)
    return LONG.select("entry", "year", "cell", pl.when(d > 0.3).then(d * 3.2808).otherwise(0.0))


def pl_reduce():
    return LONG.group_by("scenario", "year", "cell").agg(pl.col("depth").cast(pl.Float64).mean())


def pl_prob(df=None):
    df = LONG if df is None else df
    # dry cells have no rows: count the wet ones over the runs
    return df.group_by("scenario", "year", "cell").agg(p=(pl.col("depth") > 1).sum() / NR)


def pl_domain():
    return LONG.filter(pl.col("depth") > 1).group_by("entry", "year").len()


def pl_window_prob():
    return pl_prob(LONG.filter(pl.col("cell").is_in(WIN_CELLS)))


# --- checks ---------------------------------------------------------------------------------

def same(a, b, what):
    a, b = np.asarray(a, np.float64), np.asarray(b, np.float64)
    assert a.shape == b.shape, (what, a.shape, b.shape)
    ok = np.isnan(a) == np.isnan(b)
    ok &= np.where(np.isnan(a), True, np.isclose(a, b, rtol=1e-12, atol=0))
    assert ok.all(), (what, int((~ok).sum()))


same(CALC["out"].read().data, np_calc(), "calculate")
same(REDUCE["out"].read().data, np_reduce(), "reduce")
same(PROB["out"].read().data, np_prob(), "probability")
same(DOMAIN["out"].read().data[..., 0, 0], np_domain(), "domain")
print("engine matches NumPy", flush=True)

# --- timing ---------------------------------------------------------------------------------

CASES = [
    ("calculate", lambda: CALC["out"].read(), np_calc, pl_calc),
    ("reduce", lambda: REDUCE["out"].read(), np_reduce, pl_reduce),
    ("probability", lambda: PROB["out"].read(), np_prob, pl_prob),
    ("domain", lambda: DOMAIN["out"].read(), np_domain, pl_domain),
    ("window 128x128", lambda: PROB["out"].read(window=WIN), np_window_prob, pl_window_prob),
    ("level 2, fast", lambda: PROB_MEAN["out"].read(level=2, prefer="speed"), np_level2_prob, None),
    ("level 2, exact", lambda: PROB_MEAN["out"].read(level=2), None, None),
]
best = {}
time.sleep(args.cooldown)
for rep in range(args.reps):
    for name, *fns in CASES:
        for col, fn in zip(("engine", "numpy", "polars"), fns, strict=True):
            if fn is None:
                continue
            gc.collect()
            t = time.perf_counter()
            r = fn()
            s = time.perf_counter() - t
            del r
            best[name, col] = min(best.get((name, col), s), s)
    print(f"rep {rep + 1}/{args.reps}", flush=True)

gc.collect()
t = time.perf_counter()
PROB_MEAN.materialize(OUT / "prob.gulfo")
t_mat = time.perf_counter() - t
same(PROB_MEAN["out"].read(level=2).data, gulfo.open(OUT / "prob.gulfo", grids=OUT / "depth.gulfo")["out"].read(level=2).data, "materialized")
t = time.perf_counter()
PROB_MEAN["out"].read(level=2)
t_mat_read = time.perf_counter() - t


def fmt(s):
    return "" if s is None else (f"{s:.2f} s" if s >= 0.1 else f"{s * 1000:.0f} ms")


print()
print("| Analysis | Engine | NumPy | Polars (long) |")
print("|---|---:|---:|---:|")
for name, *_ in CASES:
    print(f"| {name} | " + " | ".join(fmt(best.get((name, c))) for c in ("engine", "numpy", "polars")) + " |")
print()
print(f"materialize (all levels): {fmt(t_mat)}; level 2 exact from the materialized file: {fmt(t_mat_read)}")
