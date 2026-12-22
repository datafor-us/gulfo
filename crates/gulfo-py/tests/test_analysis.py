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
    p.write_text(text)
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
            got = h.read(level=level).data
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
