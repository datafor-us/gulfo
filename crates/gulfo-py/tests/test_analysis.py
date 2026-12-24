"""Analyses (ANALYSIS.md) over small synthetic files, checked against the same computation
in NumPy on full reads of the inputs."""

import json

import gulfo
import numpy as np
import pyarrow as pa
import pytest

RNG = np.random.default_rng(11)
H, W = 12, 10
YEARS = [2020, 2021, 2022]


def _grid():
    mask = np.ones((H, W), bool)
    mask[0, :3] = False
    return gulfo.RegularGrid("EPSG:32615", [10, 0, 500, 0, -10, 900], (H, W), mask=mask, levels=2)


@pytest.fixture(scope="module")
def data(tmp_path_factory):
    """``d.gulfo``: ``depth`` (float32, NaN fill, mean overviews; scenario low/high; year
    2020-2022), ``ground`` (int16, fill -32768, one entry without a catalog) and ``cls``
    (int8, fill -1; scenario high/low; year 2021-2023), plus a library over the directory."""
    d = tmp_path_factory.mktemp("analysis")
    depth = (RNG.random((2, 3, H, W)) * 4 - 1).astype(np.float32)
    depth[0, 1, 4:6, 4:6] = np.nan
    ground = RNG.integers(-300, 300, (1, H, W)).astype(np.int16)
    ground[0, 7, 7] = -32768
    cls = RNG.integers(0, 4, (2, 3, H, W)).astype(np.int8)
    cls[1, 0, 2, 2] = -1
    with gulfo.create(d / "d.gulfo", _grid()) as f:
        f.create_array("depth", "float32", axes={"year": YEARS}, chunks=(1, 3, 8, 8), fill_value=float("nan"),
                       overview="mean", attrs={"units": "m"}).append({"scenario": ["low", "high"]}, depth)
        f.create_array("ground", "int16", chunks=(1, 8, 8), fill_value=-32768,
                       overview="mean").append(pa.table({"x": [0]}).drop(["x"]), ground)
        f.create_array("cls", "int8", axes={"year": [2021, 2022, 2023]}, chunks=(1, 1, 8, 8), fill_value=-1,
                       overview="mode").append({"scenario": ["high", "low"]}, cls)
    gulfo.write_library(d)
    return d


def _yaml(d, text):
    p = d / "a.yaml"
    p.write_text(text, encoding="utf-8")
    return p


def _full(f, name, level=0):
    return f[name].read(level=level).data


def test_calculate_matches_numpy(data):
    a = gulfo.open_analysis(_yaml(data, """
gulfo_analysis: 1
title: Height over ground
inputs:
  depth: {href: d.gulfo, array: depth}
  ground: {href: d.gulfo, array: ground}
steps:
  - calculate: depth * 100 - ground
    as: height
outputs:
  height: {}
  wet: {from: height, dtype: int8, fill: -1}
"""))
    assert a.title == "Height over ground" and set(a.outputs) == {"height", "wet"}
    assert a.hash.startswith("sha256:") and len(a.hash) == 71
    h = a["height"]
    assert h.dtype == np.float64 and h.dims == ("entry", "year", "y", "x")
    assert h.catalog["scenario"].to_list() == ["low", "high"]
    assert list(h.axis("year")) == YEARS
    with gulfo.open(data / "d.gulfo") as f:
        for level in range(3):
            depth = _full(f, "depth", level).astype(np.float64)
            g = _full(f, "ground", level)
            gf = np.where(g == -32768, np.nan, g.astype(np.float64))
            want = depth * 100 - gf[:, None]
            got = h.read(level=level, prefer="speed").data  # the formula on the stored overviews
            assert got.shape == want.shape
            np.testing.assert_array_equal(np.isnan(got), np.isnan(want))
            np.testing.assert_allclose(got[~np.isnan(got)], want[~np.isnan(want)], rtol=1e-12)
        # a selection reads the same values as the full read
        got = h.read(scenario="high", year=(2021, 2022), window=(2, 9, 1, 6)).data
        full = h.read().data
        np.testing.assert_array_equal(got, full[1:2, 1:3, 2:9, 1:6])
        # cast to int8 truncates; out of range is an error unless saturating
        with pytest.raises(gulfo.AnalysisError, match="int8"):
            a["wet"].read()


def test_alignment_and_mask(data):
    a = gulfo.open_analysis(_yaml(data, """
gulfo_analysis: 1
inputs:
  depth: {href: d.gulfo, array: depth}
  cls: {href: d.gulfo, array: cls}
steps:
  - calculate: depth
  - mask: cls >= 2
outputs:
  deep: {}
"""))
    o = a["deep"]
    # entries follow the first operand (depth); years are the intersection 2021-2022
    assert o.catalog["scenario"].to_list() == ["low", "high"]
    assert list(o.axis("year")) == [2021, 2022]
    with gulfo.open(data / "d.gulfo") as f:
        depth = _full(f, "depth")[:, 1:3]
        cls = _full(f, "cls")[::-1, 0:2]
    want = np.where((cls >= 2) & (cls != -1), depth.astype(np.float64), np.nan)
    got = o.read().data
    assert got.dtype == np.float64  # calculate results are float64 (§6.3)
    np.testing.assert_array_equal(got, want)


def test_selectors_params_and_library(data):
    doc = {
        "gulfo_analysis": 1,
        "params": {"a": {"type": "value", "of": "depth.scenario"}, "t": {"type": "float", "default": 0.5}},
        "inputs": {"depth": {"dataset": "d", "array": "depth"}},
        "steps": [{"calculate": "where(depth[scenario = $a] > $t, 1)", "as": "over"}],
        "outputs": {"over": {"dtype": "uint8", "fill": 0}},
    }
    lib = gulfo.open_library(data)
    a = gulfo.open_analysis(doc, library=lib, params={"a": "high"})
    with gulfo.open(data / "d.gulfo") as f:
        depth = _full(f, "depth")[1]
    o = a["over"]
    assert o.dims == ("year", "y", "x") or o.n_entries == 1
    got = o.read().data
    want = np.where(depth > 0.5, 1, 0).astype(np.uint8)
    np.testing.assert_array_equal(got.reshape(want.shape), want)
    # the pipeline hash doesn't depend on parameter values (§1.3)
    b = gulfo.open_analysis(doc, library=data, params={"a": "low", "t": 0.25})
    assert a.hash == b.hash
    np.testing.assert_array_equal(b["over"].read().data.reshape(want.shape), np.where(_low(data) > 0.25, 1, 0))
    with pytest.raises(gulfo.AnalysisError, match="medium"):
        gulfo.open_analysis(doc, library=lib, params={"a": "medium"})
    with pytest.raises(gulfo.AnalysisError):
        gulfo.open_analysis(doc, library=lib)


def _low(d):
    with gulfo.open(d / "d.gulfo") as f:
        return _full(f, "depth")[0]


def test_errors(data):
    with pytest.raises(gulfo.AnalysisError, match="line 4"):
        gulfo.open_analysis(text="gulfo_analysis: 1\ninputs:\n  depth: {href: d.gulfo, array: depth}\nsteps: [{calculate: 'depth +'}]\noutputs: {x: {}}\n",
                            base=data)
    with pytest.raises(gulfo.AnalysisError, match="nope"):
        gulfo.open_analysis(text=json.dumps({"gulfo_analysis": 1, "inputs": {"x": {"href": "d.gulfo", "array": "nope"}},
                                             "outputs": {"x": {}}}), base=data)
    with pytest.raises(TypeError):
        gulfo.open_analysis()


# Reductions (§4.5) over ``r.gulfo``: ``v`` (float64, NaN fill; four entries; a day axis with
# bounds), ``n`` (int64 near its limits) and ``m`` (int8 with ties for mode).
RH, RW = 4, 5
DAYS = [0, 31, 59, 90, 120, 151]
ENDS = DAYS[1:] + [181]
CAT = {"scenario": ["low", "low", "high", "high"], "run": [1, 2, 1, 2], "w": [1.0, 2.0, 3.0, 4.0],
       "site": ["a", "a", "a", "a"]}


@pytest.fixture(scope="module")
def rdata(tmp_path_factory):
    d = tmp_path_factory.mktemp("reduce")
    g = gulfo.RegularGrid("EPSG:32615", [10, 0, 500, 0, -10, 900], (RH, RW))
    v = RNG.random((4, 6, RH, RW)) * 10 - 5
    v[0, 2] = np.nan
    v[:, :, 0, 0] = np.nan
    v[1, :, 1, 1] = np.nan
    v[1, 3, 1, 1] = 2.5
    big = np.iinfo(np.int64).max // 2 + 1
    n = np.full((2, RH, RW), big, np.int64)
    m = np.array([[1, 2, 2, 1, 3, 3], [4, 4, 1, 1, 1, -1]], np.int8)[:, :, None, None] * np.ones((1, 1, RH, RW), np.int8)
    with gulfo.create(d / "r.gulfo", g) as f:
        f.create_array("v", "float64", axes={"day": gulfo.Axis(DAYS, bounds=(DAYS, ENDS))}, chunks=(2, 6, 4, 4),
                       fill_value=float("nan")).append(CAT, v)
        f.create_array("n", "int64", chunks=(1, 4, 4), fill_value=0).append({"k": [1, 2]}, n)
        f.create_array("m", "int8", axes={"day": DAYS}, chunks=(1, 6, 4, 4), fill_value=-1).append({"k": [1, 2]}, m)
    return d, v, m


def _reduce(d, step, array="v"):
    return gulfo.open_analysis(_yaml(d, f"""
gulfo_analysis: 1
inputs:
  x: {{href: r.gulfo, array: {array}}}
steps:
  - reduce: {step}
outputs:
  r: {{}}
"""))["r"]


def _close(got, want):
    np.testing.assert_array_equal(np.isnan(got), np.isnan(want))
    np.testing.assert_allclose(got[~np.isnan(got)], want[~np.isnan(want)], rtol=1e-12)


@pytest.mark.filterwarnings("ignore::RuntimeWarning")
def test_reduce_entries(rdata):
    d, v, _ = rdata
    with np.errstate(all="ignore"):
        o = _reduce(d, "{by: [scenario], aggregate: mean}")
        # groups are ordered by first entry; constant columns within groups stay
        assert o.catalog.columns == ["scenario", "site"]
        assert o.catalog["scenario"].to_list() == ["low", "high"]
        _close(o.read().data, np.stack([np.nanmean(v[:2], 0), np.nanmean(v[2:], 0)]))
        # over reduces its columns and groups by every other one
        assert _reduce(d, "{over: [scenario], aggregate: sum}").n_entries == 4
        o = _reduce(d, "{over: [scenario, w], aggregate: sum}")
        assert o.catalog.columns == ["run", "site"]
        valid = ~np.isnan(v)
        want = np.stack([np.nansum(v[[0, 2]], 0), np.nansum(v[[1, 3]], 0)])
        cnt = np.stack([valid[[0, 2]].sum(0), valid[[1, 3]].sum(0)])
        _close(o.read().data, np.where(cnt > 0, want, np.nan))
        # weights from a column, skipping missing values
        w = np.array(CAT["w"])[:, None, None, None]
        o = _reduce(d, "{by: [], aggregate: mean, weight: w}")
        assert o.n_entries == 1
        want = np.nansum(v * w, 0) / (valid * w).sum(0)
        _close(o.read().data[0], want)
        # weights from a map of values; min_count counts valid values, not weight
        o = _reduce(d, "{by: [], aggregate: sum, weight: {run: {1: 0.5, 2: 2}}, min_count: 3}")
        w = np.array([0.5, 2, 0.5, 2])[:, None, None, None]
        want = np.where(valid.sum(0) >= 3, np.nansum(v * w, 0), np.nan)
        _close(o.read().data[0], want)
        for agg, fn in [("min", np.nanmin), ("max", np.nanmax)]:
            _close(_reduce(d, f"{{by: [], aggregate: {agg}}}").read().data[0], fn(v, 0))
        o = _reduce(d, "{by: [], aggregate: count}")
        assert o.dtype == np.int64
        with pytest.raises(KeyError, match=r"step 1 \(reduce\) removed it"):
            o.read(scenario="low")
        np.testing.assert_array_equal(o.read().data[0], valid.sum(0))


def _first_valid(v, axis, last=False):
    valid = ~np.isnan(v)
    idx = np.moveaxis(valid, axis, -1)
    n = idx.shape[-1]
    pos = (n - 1 - np.argmax(idx[..., ::-1], -1)) if last else np.argmax(idx, -1)
    got = np.take_along_axis(np.moveaxis(v, axis, -1), pos[..., None], -1)[..., 0]
    return np.where(idx.any(-1), got, np.nan)


@pytest.mark.filterwarnings("ignore::RuntimeWarning")
def test_reduce_axis(rdata):
    d, v, _ = rdata
    days = np.array(DAYS)
    dur = (np.array(ENDS) - days)[None, :, None, None].astype(float)
    valid = ~np.isnan(v)
    with np.errstate(all="ignore"):
        o = _reduce(d, "{axis: day, aggregate: mean, weight: duration(day)}")
        assert o.dims == ("entry", "y", "x")
        _close(o.read().data, np.nansum(v * dur, 1) / (valid * dur).sum(1))
        _close(_reduce(d, "{axis: day, aggregate: first}").read().data, _first_valid(v, 1))
        _close(_reduce(d, "{axis: day, aggregate: last}").read().data, _first_valid(v, 1, last=True))
        for agg, fn in [("argmin", np.nanargmin), ("argmax", np.nanargmax)]:
            o = _reduce(d, f"{{axis: day, aggregate: {agg}}}")
            assert o.dtype == np.int64
            got = o.read().data
            allnan = ~valid.any(1)
            want = days[fn(np.where(allnan[:, None], 0, v), 1)]
            np.testing.assert_array_equal(got[~allnan], want[~allnan])
            assert (got[allnan] == o.fill_value).all()
        # binned: a cartesian product of keys, sorted when keys increase; bounds span each bin
        o = _reduce(d, "{axis: day, to: [{name: late, key: day >= 90}, {name: odd, key: day % 2}], aggregate: max}")
        assert o.dims == ("entry", "late", "odd", "y", "x")
        assert list(o.axis("late")) == [False, True] and list(o.axis("odd")) == [0, 1]
        got = o.read().data
        for li, late in enumerate([False, True]):
            for oi in range(2):
                sel = [p for p, day in enumerate(DAYS) if (day >= 90) == late and day % 2 == oi]
                want = np.nanmax(v[:, sel], 1) if sel else np.full(got.shape[:1] + got.shape[3:], np.nan)
                _close(got[:, li, oi], want)
        # first-appearance order when keys don't increase
        o = _reduce(d, "{axis: day, to: {name: b, key: '-(day // 60)'}, aggregate: count}")
        assert list(o.axis("b")) == [0, -1, -2]
        got = o.read().data
        for bi, b in enumerate([0, -1, -2]):
            sel = [p for p, day in enumerate(DAYS) if -(day // 60) == b]
            np.testing.assert_array_equal(got[:, bi], valid[:, sel].sum(1))


def test_reduce_mode_overflow_and_errors(rdata):
    d, _, _m = rdata
    # ties go to the smaller value; the missing value is skipped
    o = _reduce(d, "{axis: day, aggregate: mode}", "m")
    assert o.dtype == np.int8
    np.testing.assert_array_equal(o.read().data[:, 0, 0], [1, 1])
    o = _reduce(d, "{axis: day, aggregate: mode, weight: 'day >= 90'}", "m")
    np.testing.assert_array_equal(o.read().data[:, 0, 0], [3, 1])
    with pytest.raises(gulfo.AnalysisError, match="overflows"):
        _reduce(d, "{by: [], aggregate: sum}", "n").read()
    np.testing.assert_array_equal(_reduce(d, "{by: [], aggregate: mean}", "n").read().data, float(np.iinfo(np.int64).max // 2 + 1))
    for step, msg in [
        ("{by: [], aggregate: quantile}", "quantile"),
        ("{axis: day, aggregate: count_by_value}", "count_by_value"),
        ("{by: [], aggregate: first, weight: w}", "weights"),
        ("{axis: day, aggregate: sum, weight: {run: {1: 2}}}", "expression"),
        ("{axis: day, to: {name: site, key: day}, aggregate: sum}", "already"),
        ("{by: [nope], aggregate: sum}", "nope"),
    ]:
        with pytest.raises(gulfo.AnalysisError, match=msg):
            _reduce(d, step)
    with pytest.raises(gulfo.AnalysisError, match="bounds"):
        _reduce(d, "{axis: day, aggregate: sum, weight: duration(day)}", "m")


# Projections (§4.6) over ``p/``: ``v.gulfo`` (the masked 12 x 10 grid: ``depth`` float32
# NaN fill, ``cls`` int8 fill -1), ``c.gulfo`` (a 6 x 5 grid of 20 m cells over it), a zones
# grid with a crosswalk from the 12 x 10 grid, and ``z.gulfo`` (values on the zones grid).


@pytest.fixture(scope="module")
def pdata(tmp_path_factory):
    shapely = pytest.importorskip("shapely")
    d = tmp_path_factory.mktemp("project")
    depth = (RNG.random((2, 3, H, W)) * 4 - 1).astype(np.float32)
    depth[1, 2, 3:7, 2:5] = np.nan
    cls = RNG.integers(0, 4, (2, H, W)).astype(np.int8)
    cls[0, 5, 5] = -1
    with gulfo.create(d / "v.gulfo", _grid()) as f:
        f.create_array("depth", "float32", axes={"year": YEARS}, chunks=(1, 3, 8, 8), fill_value=float("nan"),
                       overview="mean").append({"scenario": ["low", "high"]}, depth)
        f.create_array("cls", "int8", chunks=(1, 4, 4), fill_value=-1).append({"scenario": ["low", "high"]}, cls)
    with gulfo.create(d / "c.gulfo", gulfo.RegularGrid("EPSG:32615", [20, 0, 500, 0, -20, 900], (6, 5))) as f:
        f.create_array("w", "uint8", chunks=(1, 6, 5)).append({"k": [1]}, np.ones((1, 6, 5), np.uint8))
    geoms = np.array([shapely.box(500, 840, 560, 900), shapely.box(560, 800, 600, 900), shapely.box(500, 780, 600, 840),
                      shapely.box(520, 700, 590, 780)], dtype=object)
    zg = gulfo.IrregularGrid.from_geometries(np.arange(4) + 10, geoms, "EPSG:32615", min_cells=4)
    gulfo.write_grid(d / "zones.gulfo", zg).close()
    xp = gulfo.write_crosswalk(d / "zx.gulfo", d / "v.gulfo", d / "zones.gulfo", chunks=(4, 10))
    zv = RNG.random((2, 4)) * 10
    with gulfo.open(d / "zones.gulfo") as zf, gulfo.create(d / "z.gulfo", grid_file=zf) as f:
        f.create_array("zv", "float64", chunks=(1, 4), fill_value=float("nan")).append({"scenario": ["low", "high"]}, zv)
    gulfo.write_library(d)
    with gulfo.open(d / "zones.gulfo") as zf:
        zfp = zf.grid.fingerprint
    return d, depth, cls, zv, xp, zfp


def _project(d, src, step, extra=""):
    return gulfo.open_analysis(_yaml(d, f"""
gulfo_analysis: 1
inputs:
  x: {{dataset: v, array: {src}}}
  c: {{dataset: c, array: w}}
  z: {{dataset: z, array: zv}}
steps:
  - project: {{of: x, {step}}}
outputs:
  r: {{{extra}}}
"""), library=d)["r"]


def test_project_resample_and_domain(pdata):
    d, depth, _cls, *_ = pdata
    with gulfo.open(d / "v.gulfo") as v, gulfo.open(d / "c.gulfo") as c:
        xw = gulfo.Crosswalk.resample(v, c)
        dfull, cfull = v["depth"].read().data, v["cls"].read().data
    for method in ["mean", "sum", "min", "max", "count", "mode"]:
        o = _project(d, "depth", f"to: grid(c), method: {method}")
        assert o.dims == ("entry", "year", "y", "x")
        assert o.shape() == (2, 3, 6, 5)
        got, want = o.read().data, xw.project(dfull, method)
        assert got.dtype == want.dtype, method
        np.testing.assert_allclose(got, want, rtol=1e-12, equal_nan=True, err_msg=method)
        # a window reads only the source cells it needs, and the same values
        np.testing.assert_array_equal(o.read(window=(1, 4, 2, 5), year=2021).data, got[:, 1:2, 1:4, 2:5])
    # each 10 m cell lies in one 20 m cell, so an integer sum stays an integer
    o = _project(d, "cls", "to: c, method: sum")
    assert o.dtype == np.int64
    want = np.where(cfull != -1, cfull, 0).reshape(2, 6, 2, 5, 2).sum((2, 4))
    np.testing.assert_array_equal(o.read().data, want)
    # domain: one cell over the grid's box
    m = np.ones((H, W), bool)
    m[0, :3] = False
    for method, fn in [("mean", np.nanmean), ("sum", np.nansum), ("max", np.nanmax)]:
        o = _project(d, "depth", f"to: domain, method: {method}")
        assert o.shape() == (2, 3, 1, 1)
        vals = np.where(m, depth.astype(np.float64), np.nan)
        np.testing.assert_allclose(o.read().data[..., 0, 0], fn(vals, (2, 3)), rtol=1e-12)
    o = _project(d, "depth", "to: domain, method: count")
    np.testing.assert_array_equal(o.read().data[..., 0, 0], (~np.isnan(depth) & m).sum((2, 3)))


def test_project_zones(pdata):
    d, _depth, _cls, zv, xp, zfp = pdata
    with gulfo.open(d / "v.gulfo") as v:
        dfull, cfull = v["depth"].read().data, v["cls"].read()
    with gulfo.open_crosswalk(xp, grids=[d / "v.gulfo", d / "zones.gulfo"]) as xw:
        for method in ["mean", "sum", "max", "count", "mode"]:
            o = _project(d, "depth", f"to: z, method: {method}")
            assert o.dims == ("entry", "year", "cell")
            np.testing.assert_allclose(o.read().data, xw.project(dfull, method), rtol=1e-12, equal_nan=True, err_msg=method)
        # by grid fingerprint, and the cells read alone
        o = _project(d, "cls", f"to: '{zfp}', method: mode")
        want = xw.project(cfull.data, "mode", fill=-1)
        np.testing.assert_array_equal(o.read().data, want)
        with gulfo.open(d / "zones.gulfo") as zf:
            ids = list(np.asarray(zf.grid.ids()))
        np.testing.assert_array_equal(o.read(cells=[12, 10]).data, want[:, [ids.index(12), ids.index(10)]])
        # reverse: zone values to the pixels in each zone
        r = gulfo.open_analysis(_yaml(d, """
gulfo_analysis: 1
inputs:
  z: {dataset: z, array: zv}
  x: {dataset: v, array: depth}
steps:
  - project: {of: z, to: grid(x), method: mean}
outputs:
  r: {}
"""), library=d)["r"]
        assert r.dims == ("entry", "y", "x")
        np.testing.assert_allclose(r.read().data, xw.project(zv, "mean", reverse=True), rtol=1e-12, equal_nan=True)
def test_project_broadcast_overviews(tmp_path):
    """Zone values projected onto pixels: every method gives each pixel its zone's value,
    and a read at an overview level evaluates there, giving the `nearest` overview."""
    shapely = pytest.importorskip("shapely")
    d = tmp_path
    n = 520  # two default overview levels
    mask = np.ones((n, n), bool)
    mask[:7, :] = False
    grid = gulfo.RegularGrid("EPSG:32615", [10, 0, 0, 0, -10, 10 * n], (n, n), mask=mask)
    with gulfo.create(d / "p.gulfo", grid) as f:
        f.create_array("k", "uint8", chunks=(1, 128, 128)).append({"k": [1]}, np.ones((1, n, n), np.uint8))
    boxes = [(0, 0, 2600, 5200), (2600, 2000, 5200, 5200), (2600, 0, 4000, 2000), (4100, 100, 5000, 1900)]
    zg = gulfo.IrregularGrid.from_geometries(np.arange(4), np.array([shapely.box(*b) for b in boxes], dtype=object),
                                             "EPSG:32615", min_cells=4)
    gulfo.write_grid(d / "zones.gulfo", zg).close()
    gulfo.write_crosswalk(d / "zx.gulfo", d / "p.gulfo", d / "zones.gulfo", chunks=(128, 128), overviews=False)
    gulfo.write_crosswalk(d / "zxo.gulfo", d / "p.gulfo", d / "zones.gulfo", chunks=(128, 128))
    zv = RNG.random((2, 4)) * 10
    zv[1, 2] = np.nan
    zv[0, 1] = -0.0
    with gulfo.open(d / "zones.gulfo") as zf, gulfo.create(d / "z.gulfo", grid_file=zf) as f:
        f.create_array("zv", "float64", chunks=(1, 4), fill_value=float("nan")).append({"s": ["a", "b"]}, zv)
    gulfo.write_library(d)
    with gulfo.open(d / "zxo.gulfo", grids=[d / "p.gulfo"]) as f:
        assert f["zone"].levels == 2
    with gulfo.open_crosswalk(d / "zx.gulfo", grids=[d / "p.gulfo", d / "zones.gulfo"]) as xw:
        for method in ["mean", "sum", "min", "max", "count", "mode"]:
            reads = {}
            for xwf in ("zx.gulfo", "zxo.gulfo"):
                r = gulfo.open_analysis(_yaml(d, f"""
gulfo_analysis: 1
inputs:
  z: {{dataset: z, array: zv}}
  p: {{dataset: p, array: k}}
steps:
  - project: {{of: z, to: grid(p), method: {method}, crosswalk: {xwf}}}
outputs:
  r: {{}}
"""), library=d)["r"]
                full = r.read().data
                # masked pixels are missing in the analysis
                np.testing.assert_allclose(full[:, mask], xw.project(zv, method, reverse=True)[:, mask], rtol=1e-12,
                                           equal_nan=True, err_msg=method)
                # each pixel folds one value, so the bits are those of a one-pair fold
                zone = xw.project(np.arange(4.0), "max", reverse=True)
                has = mask & ~np.isnan(zone)
                v = zv[:, zone[has].astype(int)]
                pixels = np.bincount(zone[has].astype(int), minlength=4)
                want = {"mean": (0.0 + 100.0 * v) / 100.0, "sum": 0.0 + (1.0 / pixels[zone[has].astype(int)]) * v,
                        "mode": np.where(v == 0, 0.0, v)}.get(method)
                if want is not None:
                    assert full[:, has].tobytes() == want.tobytes(), method
                assert r.is_exact(2, prefer="speed")
                reads[xwf] = [full]
                for level in (1, 2):
                    want = full[:, :: 1 << level, :: 1 << level]
                    for prefer in ("speed", "exact"):
                        got = r.read(level=level, prefer=prefer).data
                        np.testing.assert_array_equal(got, want, err_msg=f"{method} {level}")
                    reads[xwf].append(got)
                    # a window at the level reads the same values
                    np.testing.assert_array_equal(r.read(level=level, window=(3, 40, 5, 60)).data, want[:, 3:40, 5:60])
            for a, b in zip(reads["zx.gulfo"], reads["zxo.gulfo"]):
                assert a.tobytes() == b.tobytes()


def test_blocks_are_deterministic(pdata):
    """Small output chunks (many blocks, on several threads) give the same bits as one block."""
    d, *_ = pdata
    one = _project(d, "depth", "to: domain, method: mean").read().data
    many = _project(d, "depth", "to: domain, method: mean", "chunks: [1, 1, 1, 1]").read().data
    np.testing.assert_array_equal(one, many)
    big = _project(d, "depth", "to: grid(c), method: sum").read().data
    small = _project(d, "depth", "to: grid(c), method: sum", "chunks: [1, 1, 2, 3]").read().data
    assert big.tobytes() == small.tobytes()
