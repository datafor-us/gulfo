"""gulfo.browse: the selection cascade (SPEC §2.8, §8.3) over libraries, collections and
files, and the reads it resolves to."""

import gulfo
import numpy as np
import pytest
from gulfo.browse import Browser, grid_info, resolve_style

DIMS = [{"name": "scenario", "long_name": "Scenario", "labels": [{"value": "low", "label": "Low"}, {"value": "high", "label": "High"}]},
        "year"]
STYLE = {"type": "ramp", "stops": [[0, "#000000"], [10, "#ffffff"]]}


def _grid():
    return gulfo.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 4000], (40, 60), levels=2)


def _data(e, k):
    return np.full((1, 1, 40, 60), 10 * e + k, np.float32) + np.arange(60, dtype=np.float32) / 100


def _build(path, facets=None, attrs=None):
    with gulfo.create(path, _grid(), attrs={"title": path.stem.upper(), **({"facets": facets} if facets else {})}) as f:
        a = f.create_array("stage", "float32", axes={"year": np.array([2030, 2040, 2050], np.int32)}, chunks=(1, 1, 20, 20),
                           overview="mean", attrs={"units": "m", "long_name": "Stage", "dimensions": DIMS, "style": STYLE,
                                                   "default": {"scenario": "high"}, **(attrs or {})})
        a.append({"scenario": ["low", "high"], "run": [1, 2]})
        for e, years in [(0, (0, 1, 2)), (1, (0, 1))]:  # the high scenario has no 2050
            for k in years:
                a.write(_data(e, k), entry=e, year=k)


def test_file_cascade(tmp_path):
    p = tmp_path / "s.gulfo"
    _build(p)
    b = Browser(p)
    assert (b.kind, b.title) == ("file", "S")
    assert b.datasets() == [{"id": "s", "title": "S", "kind": "file", "facets": {}}]
    st = b.state()
    keys = [(c["stage"], c["key"]) for c in st["choices"]]
    assert keys == [("array", "array"), ("dims", "scenario"), ("dims", "year")]  # run follows from scenario
    scen = st["choices"][1]
    assert [o["label"] for o in scen["options"]] == ["Low", "High"] and scen["value"] == "high"  # the default
    year = st["choices"][2]
    assert [o["available"] for o in year["options"]] == [True, True, False]
    assert st["read"] == {"dataset": "s", "array": "stage", "entry": 1, "positions": [0]}
    assert st["selection"]["dims"] == {"scenario": "high", "year": 2030, "run": 2}
    assert st["name"] == "S: High, 2030"
    assert st["style"]["kind"] == "ramp" and st["array"]["title"] == "Stage (m)"
    # an unavailable request falls back to the first available value
    st = b.state({"dims": {"scenario": "high", "year": 2050}})
    assert st["selection"]["dims"]["year"] == 2030
    st = b.state({"dims": {"scenario": "low", "year": 2050}})
    assert st["read"]["positions"] == [2]
    got = b.read_window(st["read"], (5, 15, 10, 30))
    np.testing.assert_array_equal(got, _data(0, 2)[0, 0, 5:15, 10:30])
    lvl = b.read(st["read"], [np.arange(10), np.arange(15)], level=1)
    with gulfo.open(p) as f:
        np.testing.assert_array_equal(lvl, f["stage"].read(entries=[0], year=2050, level=1).data[0, 0, :10, :15])
    info = grid_info(b.grid("s", "stage"))
    assert info["type"] == "regular" and info["crs"] == "EPSG:26915" and info["shapes"][1] == [20, 30]
    assert b.level_for("s", "stage", 100) == 0
    assert b.level_for("s", "stage", 250) == 1
    assert b.level_for("s", "stage", 1e6) == 2


def test_library_cascade(tmp_path):
    _build(tmp_path / "a.gulfo", {"variable": "stage", "period": "annual"})
    _build(tmp_path / "b.gulfo", {"variable": "stage", "period": "monthly"})
    _build(tmp_path / "c.gulfo", {"variable": "salinity"})
    (tmp_path / "sub").mkdir()
    _build(tmp_path / "sub" / "d.gulfo", {"variable": "wind"})
    gulfo.write_library(tmp_path / "sub", facets=[{"name": "variable"}, {"name": "source"}])
    gulfo.write_library(tmp_path, facets=[{"name": "variable", "long_name": "Variable", "labels": [{"value": "stage", "label": "Water level"}]}])
    b = Browser(tmp_path)
    assert b.kind == "library"
    ds = b.datasets()
    assert [d["id"] for d in ds] == ["a", "b", "c", "d"] and ds[0]["title"] == "A"
    assert ds[1]["facets"] == {"variable": "stage", "period": "monthly"} and ds[1]["kind"] == "file"
    st = b.state()
    facets = [c for c in st["choices"] if c["stage"] == "facet"]
    # the child's undeclared facet follows the parent's
    assert [c["key"] for c in facets] == ["variable", "period", "source"]
    assert [o["label"] for o in facets[0]["options"]] == ["Water level", "salinity", "wind"]
    assert st["selection"]["dataset"] == "a"
    st = b.state({"facets": {"variable": "stage", "period": "monthly"}})
    assert st["selection"]["dataset"] == "b"
    assert [o["value"] for o in st["choices"][3]["options"]] == ["b"]
    st = b.state({"facets": {"variable": "wind"}})
    # ids are the child library's
    assert st["selection"]["dataset"] == "d" and st["read"]["dataset"] == "d"
    assert st["selection"]["facets"]["period"] is None
    b.read_window(st["read"], (0, 2, 0, 2))
    # a requested dataset fixes the facets
    st = b.state({"dataset": "c", "facets": {"variable": "stage"}})
    assert st["selection"]["facets"]["variable"] == "salinity"


def test_collection_cascade(tmp_path):
    for n in ("m1", "m2"):
        _build(tmp_path / f"{n}.gulfo")
    gulfo.write_collection_index(tmp_path / "c.gulfoc", [tmp_path / "m1.gulfo", tmp_path / "m2.gulfo"])
    b = Browser(tmp_path / "c.gulfoc")
    assert b.kind == "collection"
    st = b.state()
    # the index carries the array attrs, so the cascade has its labels and default
    scen = next(c for c in st["choices"] if c["key"] == "scenario")
    assert scen["long_name"] == "Scenario" and scen["value"] == "high"
    # two entries per scenario, told apart by the members' run (both 2)... and so by entry order
    assert st["read"]["entry"] == 1
    # through a library too: the collection's record carries the array attrs
    gulfo.write_library(tmp_path)
    rec = gulfo.open_library(tmp_path).dataset("c.gulfoc")
    assert rec["arrays"]["stage"]["attrs"]["default"] == {"scenario": "high"}
    st = Browser(tmp_path).state({"dataset": "c"})
    scen = next(c for c in st["choices"] if c["key"] == "scenario")
    assert scen["long_name"] == "Scenario" and scen["value"] == "high"


def test_style_and_validation(tmp_path):
    assert resolve_style({"categories": [{"value": 1, "label": "A", "color": "#ff000080"}]})["classes"][0]["color"] == [255, 0, 0, 128]
    assert resolve_style({})["kind"] == "stretch"
    _build(tmp_path / "a.gulfo")
    gulfo.write_library(tmp_path)
    b = Browser(tmp_path)
    doc = "gulfo_analysis: 1\ninputs:\n  s: {dataset: %s}\nsteps:\n  - calculate: s * 2\noutputs:\n  twice: {}\n"
    ok = b.validate_analysis(doc % "a", tmp_path)
    assert ok["ok"], ok
    assert ok["outputs"][0]["name"] == "twice"
    bad = b.validate_analysis(doc % "nope", tmp_path)
    assert not bad["ok"] and "nope" in bad["error"]
    a = Browser.from_analysis(doc % "a", tmp_path, library=tmp_path)
    st = a.state()
    assert a.kind == "analysis" and st["selection"]["array"] == "twice"
    np.testing.assert_array_equal(a.read_window(st["read"], (0, 1, 0, 3)), 2 * b.read_window(b.state()["read"], (0, 1, 0, 3)))
    with pytest.raises(ValueError, match="no entry"):
        b.read({"dataset": "a", "array": "stage"}, [[0], [0]])


def _range_server():
    import importlib.util
    import pathlib

    spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parent / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_http_proxy(tmp_path, monkeypatch):
    """Every request of a remote library session (the library and its child, a referenced
    grid, files, an analysis and its inputs) goes through the proxy in reader_options."""
    gulfo.write_grid(tmp_path / "g.gulfo", _grid()).close()
    with gulfo.create(tmp_path / "ref.gulfo", grid_file=tmp_path / "g.gulfo") as f:
        a = f.create_array("stage", "float32", chunks=(1, 20, 20), overview="mean")
        a.append({"run": [1]})
        a.write(_data(0, 0)[:, 0], entry=0)
    (tmp_path / "sub").mkdir()
    _build(tmp_path / "sub" / "d.gulfo", {"variable": "wind"})
    gulfo.write_library(tmp_path / "sub")
    (tmp_path / "twice.gulfo-analysis.yaml").write_text(
        "gulfo_analysis: 1\ninputs:\n  s: {dataset: d}\nsteps:\n  - calculate: s * 2\noutputs:\n  twice: {}\n", encoding="utf-8")
    gulfo.write_library(tmp_path)
    rs = _range_server()
    srv, url = rs.serve(str(tmp_path))
    tunnels = []
    psrv, purl = rs.proxy(tunnels)
    try:
        dead = "http://127.0.0.1:9"  # the discard port: nothing answers there
        for k in ("ALL_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "all_proxy", "https_proxy", "http_proxy", "NO_PROXY", "no_proxy"):
            monkeypatch.delenv(k, raising=False)
        monkeypatch.setenv("HTTP_PROXY", dead)
        with pytest.raises(OSError):
            Browser(url)  # the environment's proxy, which isn't there
        b = Browser(url, {"proxy": purl})
        host = url.split("/")[2]
        assert tunnels and set(tunnels) == {host}
        for ds in ("ref", "d", "twice"):
            st = b.state({"dataset": ds})
            assert st["selection"]["dataset"] == ds
            b.read_window(st["read"], (0, 2, 0, 2))
        st = b.state({"dataset": "twice"})
        np.testing.assert_array_equal(b.read_window(st["read"], (0, 1, 0, 3)), 2 * _data(1, 0)[0, 0, :1, :3])
        text = (tmp_path / "twice.gulfo-analysis.yaml").read_text(encoding="utf-8")
        a = Browser.from_analysis(text, url, library=url, reader_options={"proxy": purl})
        a.read_window(a.state()["read"], (0, 1, 0, 1))
        # "" connects directly, whatever the environment says
        assert Browser(url, {"proxy": ""}).kind == "library"
        with pytest.raises(ValueError, match="proxy"):
            Browser(url, {"proxy": "gopher://x"})
    finally:
        srv.shutdown()
        psrv.shutdown()


DIFFERENCE = """gulfo_analysis: 1
title: Difference
label: "Difference: A − B"
attrs: {id: tools/difference}
params:
  data:      {type: dataset, match: {attrs: {facets: {variable: stage}}}}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data, categorical: false}
  a:         {type: value, of: data.dimension, title: From, description: The value subtracted from}
  b:         {type: value, of: data.dimension}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - calculate: "x[$dimension = $a] - x[$dimension = $b]"
outputs:
  difference:
    attrs: {long_name: Difference, style: {type: stretch, colors: ["#0000ff", "#ffffff", "#ff0000"], center: 0}}
"""

# a template with a fixed input: not a tool, and left out of browsing
FIXED = """gulfo_analysis: 1
params:
  a: {type: value, of: s.scenario}
inputs:
  s: {dataset: a}
steps:
  - calculate: "s[scenario = $a]"
outputs:
  o: {}
"""


def test_dimension_tools(tmp_path):
    _build(tmp_path / "a.gulfo", {"variable": "stage"})
    _build(tmp_path / "c.gulfo", {"variable": "salinity"})
    (tmp_path / "tools").mkdir()
    (tmp_path / "tools" / "difference.gulfo-analysis.yaml").write_text(DIFFERENCE, encoding="utf-8")
    (tmp_path / "tools" / "fixed.gulfo-analysis.yaml").write_text(FIXED, encoding="utf-8")
    gulfo.write_library(tmp_path, facets=[{"name": "variable"}])
    b = Browser(tmp_path)
    assert [d["id"] for d in b.datasets()] == ["a", "c"]
    st = b.state({"facets": {"variable": "stage"}})
    dims = [c for c in st["choices"] if c["stage"] == "dims"]
    assert [c["key"] for c in dims] == ["scenario", "year"]
    assert all(c["tools"] == [{"id": "tools/difference", "title": "Difference", "label": "Difference: A − B"}] for c in dims)
    # the match leaves the tool off other datasets
    st = b.state({"facets": {"variable": "salinity"}})
    assert not any("tools" in c for c in st["choices"])

    # along the year: a is the row's value, b the next one not taken
    req = {"facets": {"variable": "stage"}, "dims": {"year": 2040}, "tool": {"id": "tools/difference", "dimension": "year"}}
    st = b.state(req)
    rows = [(c["stage"], c["key"]) for c in st["choices"] if c["stage"] in ("dims", "param")]
    assert rows == [("dims", "scenario"), ("dims", "year"), ("param", "a"), ("param", "b")]
    a_row = next(c for c in st["choices"] if c["key"] == "a")
    assert (a_row["long_name"], a_row["description"]) == ("From", "The value subtracted from")
    assert next(c for c in st["choices"] if c["key"] == "b")["long_name"] == "B"
    year = next(c for c in st["choices"] if c["key"] == "year")
    assert year["tool"] == "tools/difference"
    assert st["selection"]["tool"] == {"id": "tools/difference", "dimension": "year", "params": {"a": 2040, "b": 2030}}
    assert st["name"] == "A – Difference (year: 2040, 2030): High"
    assert st["array"]["kind"] == "analysis" and st["array"]["title"] == "Difference"
    assert st["style"]["kind"] == "stretch" and st["style"]["center"] == 0 and len(st["style"]["colors"]) == 3
    got = b.read(st["read"], [np.arange(2), np.arange(3)])
    np.testing.assert_allclose(got, np.ones((2, 3)), rtol=1e-6)

    # along the scenario: the run that follows from the scenario doesn't keep the two apart
    req["tool"] = {"id": "tools/difference", "dimension": "scenario"}
    st = b.state(req)
    assert st["selection"]["tool"]["params"] == {"a": "high", "b": "low"}
    assert [c["key"] for c in st["choices"] if c["stage"] in ("dims", "param")] == ["scenario", "a", "b", "year"]
    a_row = next(c for c in st["choices"] if c["key"] == "a")
    assert [o["label"] for o in a_row["options"]] == ["Low", "High"]
    assert st["name"] == "A – Difference (Scenario: High, Low): 2040"
    np.testing.assert_allclose(b.read(st["read"], [np.arange(2), np.arange(3)]), np.full((2, 3), 10.0), rtol=1e-6)
    req["tool"]["params"] = {"a": "low", "b": "high"}
    st = b.state(req)
    np.testing.assert_allclose(b.read(st["read"], [np.arange(2), np.arange(3)]), np.full((2, 3), -10.0), rtol=1e-6)
    # a tool that doesn't apply, or an unknown one, is ignored
    st = b.state({**req, "facets": {"variable": "salinity"}})
    assert "tool" not in st["selection"]

    lib = gulfo.open_library(tmp_path)
    with pytest.raises(gulfo.AnalysisError, match='no array "nope"'):
        lib.open_analysis("tools/difference", params={"data": "a", "dimension": "year", "array": "nope", "a": 2030, "b": 2040})


SPREAD = """gulfo_analysis: 1
title: Spread
params:
  data:      {type: dataset}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data, categorical: false}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - reduce: {dimension: $dimension, aggregate: range}
outputs:
  spread:
    attrs: {long_name: Range, style: {type: stretch, min: 0, percentiles: [0, 98]}}
"""


def test_spread_tool(tmp_path):
    # a tool with no values to ask for, reducing a catalog column or an axis alike
    _build(tmp_path / "a.gulfo", {"variable": "stage"})
    (tmp_path / "tools").mkdir()
    (tmp_path / "tools" / "spread.gulfo-analysis.yaml").write_text(SPREAD, encoding="utf-8")
    gulfo.write_library(tmp_path, facets=[{"name": "variable"}])
    b = Browser(tmp_path)
    req = {"facets": {"variable": "stage"}, "dims": {"year": 2040}, "tool": {"id": "tools/spread", "dimension": "scenario"}}
    st = b.state(req)
    assert not any(c["stage"] == "param" for c in st["choices"])
    assert st["name"] == "A – Spread (Scenario): 2040"  # run follows from the scenario and goes with it
    assert st["style"]["percentiles"] == [0.0, 98.0]
    np.testing.assert_allclose(b.read(st["read"], [np.arange(2), np.arange(3)]), np.full((2, 3), 10.0), rtol=1e-6)
    req["tool"]["dimension"] = "year"
    st = b.state(req)
    assert st["name"].startswith("A – Spread (year)")
