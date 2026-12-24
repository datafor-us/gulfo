"""Overviews of analyses (ANALYSIS.md §10, §11.2): the inferred method, exact and fast reads,
and materialized results, which exact reads must match level for level."""

import os
import time

import gulfo
import numpy as np
import pytest

H, W = 37, 45  # odd sizes: partial overview cells at the edges
YEARS = [2020, 2021, 2022]
RNG = np.random.default_rng(7)


def _mask():
    m = np.ones((H, W), bool)
    m[:9, :13] = False
    m[20:, 30:] = False
    m[5, 20:40] = False
    return m


def _yaml(d, text, name="a"):
    p = d / f"{name}.gulfo-analysis.yaml"
    p.write_text(text, encoding="utf-8")
    return p


@pytest.fixture(scope="module")
def data(tmp_path_factory):
    d = tmp_path_factory.mktemp("ovr")
    grid = gulfo.RegularGrid("EPSG:32615", [10, 0, 500, 0, -10, 900], (H, W), mask=_mask(), levels=4)
    depth = (RNG.random((2, 3, H, W)) * 4 - 1).astype(np.float32)
    depth[RNG.random(depth.shape) < 0.1] = np.nan
    cls = RNG.integers(0, 6, (2, 3, H, W)).astype(np.int16)
    cls[RNG.random(cls.shape) < 0.1] = -1
    with gulfo.create(d / "v.gulfo", grid, attrs={"id": "v"}) as f:
        f.create_array("depth", "float32", axes={"year": YEARS}, chunks=(1, 3, 16, 16), fill_value=float("nan"),
                       overview="mean", overview_decimals=3).append({"scenario": ["low", "high"]}, depth)
        f.create_array("cls", "int16", axes={"year": YEARS}, chunks=(1, 3, 16, 16), fill_value=-1,
                       overview="nearest").append({"scenario": ["low", "high"]}, cls)
        f.create_array("hi", "int16", axes={"year": YEARS}, chunks=(1, 3, 16, 16), fill_value=-1,
                       overview="max").append({"scenario": ["low", "high"]}, cls)
    # a reopened grid's default depth is its automatic one: 1 level for 300 x 300 cells
    fine = gulfo.RegularGrid("EPSG:32615", [5, 0, 400, 0, -5, 950], (300, 300))
    with gulfo.create(d / "c.gulfo", fine, attrs={"id": "c"}) as f:
        f.create_array("w", "uint8", chunks=(1, 64, 64)).append({"k": [1]}, np.ones((1, 300, 300), np.uint8))
    gulfo.write_library(d)
    return d


def _levels_equal(out, ref, levels, prefer="exact"):
    for lv in range(levels + 1):
        a = out.read(level=lv, prefer=prefer).data
        b = ref.read(level=lv).data
        np.testing.assert_array_equal(a, b, err_msg=f"level {lv}")


def _materialized(a, path, grids):
    a.materialize(path)
    return gulfo.open(path, grids=grids)


def test_mean_is_computed_from_level_0(data, tmp_path):
    lib = gulfo.open_library(data)
    a = gulfo.open_analysis(_yaml(tmp_path, """
gulfo_analysis: 1
inputs: {x: {dataset: v, array: depth}}
steps:
  - calculate: x * 2 + 1
outputs:
  y: {overview: mean, decimals: 2}
"""), library=lib)
    y = a["y"]
    assert y.overview == "mean" and not y.exact_from_inputs and y.levels == 4
    assert y.is_exact(2) and not y.is_exact(2, prefer="speed") and y.is_exact(0, prefer="speed")
    # exact reads before materializing equal the materialized overviews
    exact = [y.read(level=lv).data for lv in range(5)]
    sel = y.read(level=2, window=(1, 7, 2, 9), year=2021, prefer="exact").data
    f = _materialized(a, tmp_path / "y.gulfo", data)
    assert f.attrs["analysis"]["pipeline"] == a.hash and a.materialized
    for lv in range(5):
        np.testing.assert_array_equal(exact[lv], f["y"].read(level=lv).data, err_msg=f"level {lv}")
    np.testing.assert_array_equal(sel, f["y"].read(level=2, window=(1, 7, 2, 9), year=2021).data)
    # a fast read is the analysis on the input's means: not the same values
    fast = y.read(level=2, prefer="speed").data
    assert not np.array_equal(fast, exact[2], equal_nan=True)
    f.close()


def test_nearest_fast_reads_are_exact(data, tmp_path):
    lib = gulfo.open_library(data)
    # coalesce makes masked and missing cells valid at level 0; exact nearest overviews keep
    # the masked ones missing
    a = gulfo.open_analysis(_yaml(tmp_path, """
gulfo_analysis: 1
inputs: {c: {dataset: v, array: cls}}
steps:
  - calculate: coalesce(c * 3, 99)
outputs:
  r: {dtype: int32, fill: -9}
"""), library=lib)
    r = a["r"]
    assert r.overview == "nearest" and r.exact_from_inputs and r.is_exact(3, prefer="speed")
    fast = [r.read(level=lv, prefer="speed").data for lv in range(5)]
    with _materialized(a, tmp_path / "r.gulfo", data) as f:
        for lv in range(5):
            np.testing.assert_array_equal(fast[lv], f["r"].read(level=lv).data, err_msg=f"level {lv}")


def test_max_of_max_and_widening_casts(data, tmp_path):
    lib = gulfo.open_library(data)
    a = gulfo.open_analysis(_yaml(tmp_path, """
gulfo_analysis: 1
inputs: {h: {dataset: v, array: hi}}
steps:
  - reduce: {axis: year, aggregate: max}
    as: top
  - cast: {dtype: int32, fill: -1}
outputs:
  m: {}
  n: {from: top, dtype: int8, fill: -1}
"""), library=lib)
    assert a["m"].overview == "max" and a["m"].exact_from_inputs
    # a narrowing cast keeps no method but nearest: n falls back to the input's method
    assert a["n"].overview == "max" and not a["n"].exact_from_inputs
    fast = [a["m"].read(level=lv, prefer="speed").data for lv in range(5)]
    exact_n = [a["n"].read(level=lv).data for lv in range(5)]
    with _materialized(a, tmp_path / "m.gulfo", data) as f:
        for lv in range(5):
            np.testing.assert_array_equal(fast[lv], f["m"].read(level=lv).data, err_msg=f"level {lv}")
            np.testing.assert_array_equal(exact_n[lv], f["n"].read(level=lv).data, err_msg=f"level {lv}")


def test_irregular_grid(tmp_path):
    shapely = pytest.importorskip("shapely")
    n = 12
    geoms = np.array([shapely.box(10 * (i % n), 10 * (i // n), 10 * (i % n) + 10, 10 * (i // n) + 10) for i in range(n * n)],
                     dtype=object)
    g = gulfo.IrregularGrid.from_geometries(np.arange(n * n) + 100, geoms, "EPSG:32615", min_cells=4)
    v = (RNG.random((2, n * n)) * 10).astype(np.float64)
    v[0, ::7] = np.nan
    with gulfo.create(tmp_path / "z.gulfo", g) as f:
        f.create_array("v", "float64", chunks=(1, 50), fill_value=float("nan"), overview="mean").append({"k": [1, 2]}, v)
    a = gulfo.open_analysis(_yaml(tmp_path, """
gulfo_analysis: 1
inputs: {v: {href: z.gulfo}}
steps:
  - calculate: v * v
    as: sq
outputs:
  sq: {from: sq, overview: mean}
  hi: {from: sq, overview: max}
"""))
    levels = a["sq"].levels
    assert levels >= 2
    exact = {k: [a[k].read(level=lv).data for lv in range(levels + 1)] for k in ("sq", "hi")}
    part = a["sq"].read(level=1, cells=a["sq"].grid.ids(1)[[3, 0, 5]]).data
    with _materialized(a, tmp_path / "sq.gulfo", tmp_path) as f:
        for k in ("sq", "hi"):
            for lv in range(levels + 1):
                np.testing.assert_array_equal(exact[k][lv], f[k].read(level=lv).data, err_msg=f"{k} level {lv}")
        np.testing.assert_array_equal(part, f["sq"].read(level=1).data[:, [3, 0, 5]])


def test_projected_outputs_have_overviews(data, tmp_path):
    lib = gulfo.open_library(data)
    a = gulfo.open_analysis(_yaml(tmp_path, """
gulfo_analysis: 1
inputs:
  x: {dataset: v, array: depth}
  c: {dataset: c, array: w}
steps:
  - project: {of: x, to: grid(c), method: mean}
outputs:
  p: {overview: mean}
"""), library=lib)
    p = a["p"]
    assert p.levels == 1 and not p.exact_from_inputs
    exact = [p.read(level=lv).data for lv in range(2)]
    assert np.isfinite(exact[1]).any()
    # a projection evaluates only at level 0: speed reads build up from there too
    np.testing.assert_array_equal(exact[1], p.read(level=1, prefer="speed").data)
    with _materialized(a, tmp_path / "p.gulfo", data) as f:
        for lv in range(2):
            np.testing.assert_array_equal(exact[lv], f["p"].read(level=lv).data, err_msg=f"level {lv}")


def test_library_cache(data, tmp_path):
    import shutil
    d = tmp_path / "lib"
    shutil.copytree(data, d)
    (d / "analyses").mkdir()
    (d / "analyses" / "y.gulfo-analysis.yaml").write_text("""
gulfo_analysis: 1
id: y
inputs: {x: {dataset: v, array: depth}}
steps:
  - calculate: x + 1
outputs:
  y: {overview: mean, decimals: 3}
""")
    gulfo.write_library(d)
    lib = gulfo.open_library(d)
    a = lib.open_analysis("y")
    assert not a.materialized
    exact = a["y"].read(level=3).data
    path = a.materialize()
    assert os.path.dirname(path).endswith(".gulfo-cache") and a.materialized
    np.testing.assert_array_equal(exact, a["y"].read(level=3).data)
    gulfo.write_library(d)
    lib = gulfo.open_library(d)
    rec = next(r for r in lib.datasets if r.get("id") == "y")
    assert rec["materialized"]["href"].startswith(".gulfo-cache/")
    assert rec["arrays"]["y"]["overview"] == {"method": "mean", "exact_from_inputs": False}
    assert not any(".gulfo-cache" in r["href"] for r in lib.datasets)
    assert lib.open_analysis("y").materialized
    # an input that changes makes the result stale
    time.sleep(0.01)
    with gulfo.open(d / "v.gulfo", "a") as f:
        f["depth"].append({"scenario": ["mid"]}, np.zeros((1, 3, H, W), np.float32))
    b = lib.open_analysis("y")
    assert not b.materialized
    assert b["y"].read(level=3).data.shape[0] == 3
