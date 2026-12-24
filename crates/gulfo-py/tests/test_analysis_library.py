"""Analyses in libraries (ANALYSIS.md §8, §11.1): dataset parameters, templates,
``for_each`` instances, analyses read by other analyses, and staleness."""

import os
import time

import gulfo
import numpy as np
import pytest

H, W = 4, 5
YEARS = [2020, 2021, 2022]


def _grid():
    return gulfo.RegularGrid("EPSG:32615", [10, 0, 500, 0, -10, 900], (H, W))


def _cover(path, attrs, seed):
    v = np.random.default_rng(seed).integers(0, 9, (2, 3, H, W)).astype(np.int8)
    with gulfo.create(path, _grid(), attrs=attrs) as f:
        f.create_array("cover", "int8", axes={"year": YEARS}, chunks=(1, 3, H, W), fill_value=-1).append(
            {"scenario": ["low", "high"]}, v)
    return v


ANALYSES = {
    # one instance per cover dataset: change since each dataset's base year
    "change": """
gulfo_analysis: 1
for_each:
  data: {match: {attrs: {variable: cover}}}
id: change/${data.id}
title: Change in ${data.attrs.variable} since ${data.attrs.base_year}
inputs:
  cover: $data
steps:
  - calculate: cover - cover[year = ${data.attrs.base_year}]
outputs:
  change: {dtype: int16, fill: -32768}
""",
    # a template: the scenarios have no defaults
    "diff": """
gulfo_analysis: 1
params:
  a: {type: value, of: stage.scenario}
  b: {type: value, of: stage.scenario}
inputs:
  stage: {dataset: cover/a}
steps:
  - calculate: "stage[scenario = $a] - stage[scenario = $b]"
outputs:
  diff: {}
""",
    # reads an instance of another analysis, by id
    "peak": """
gulfo_analysis: 1
params:
  dim: {type: dimension, of: c, default: year}
inputs:
  c: {dataset: change/cover/a}
steps:
  - reduce: {axis: $dim, aggregate: max}
outputs:
  peak: {}
""",
    # a cycle: x reads y, which reads x
    "x": "gulfo_analysis: 1\ninputs: {y: {href: y.gulfo-analysis.yaml}}\noutputs: {o: {}}\n",
    "y": "gulfo_analysis: 1\ninputs: {x: {href: x.gulfo-analysis.yaml}}\noutputs: {o: {}}\n",
}


def _make(d):
    (d / "cover").mkdir()
    a = _cover(d / "cover" / "a.gulfo", {"id": "cover/a", "variable": "cover", "base_year": 2021}, 1)
    b = _cover(d / "cover" / "b.gulfo", {"variable": "cover", "base_year": 2022}, 2)
    (d / "analyses").mkdir()
    for k, text in ANALYSES.items():
        (d / "analyses" / f"{k}.gulfo-analysis.yaml").write_text(text, encoding="utf-8")
    gulfo.write_library(d)
    return a, b


@pytest.fixture(scope="module")
def lib(tmp_path_factory):
    d = tmp_path_factory.mktemp("alib")
    a, b = _make(d)
    return gulfo.open_library(d), a, b


def test_records(lib):
    lib, _, _ = lib
    recs = {r["id"]: r for r in lib.datasets if r["kind"] == "analysis"}
    assert set(recs) == {"change/cover/a", "change/cover/b", "analyses/diff", "analyses/peak"}
    ca, cb = recs["change/cover/a"], recs["change/cover/b"]
    assert ca["href"] == cb["href"] == "analyses/change.gulfo-analysis.yaml"
    assert ca["for_each"] == {"data": "cover/a"} and cb["for_each"] == {"data": "cover/b"}
    assert ca["title"] == "Change in cover since 2021" and cb["title"] == "Change in cover since 2022"
    # the pipeline hash doesn't depend on which dataset an instance reads
    assert ca["pipeline"] == cb["pipeline"] and ca["pipeline"].startswith("sha256:")
    rb = lib.find("cover/b")[1]
    ident = rb["uuid"], rb["generation"]
    assert cb["inputs"] == [{"name": "cover", "id": "cover/b", "href": "cover/b.gulfo",
                             "uuid": ident[0], "generation": ident[1]}]
    arr = ca["arrays"]["change"]
    assert arr["dtype"] == "int16" and arr["inferred"] and arr["dims"] == ["entry", "year", "y", "x"]
    assert arr["entries"] == 2 and arr["catalog"]["values"]["scenario"] == ["high", "low"]
    assert arr["axes"][0]["first"] == 2020 and arr["axes"][0]["count"] == 3
    assert ca["grid"] == lib.datasets[0]["grid"] and ca["listed"] is True
    # a template lists its declarations and no schema
    t = recs["analyses/diff"]
    assert set(t["params"]) == {"a", "b"} and "arrays" not in t and "pipeline" not in t
    assert t["params"]["a"] == {"type": "value", "of": "stage.scenario"}
    # an analysis of an analysis records the input's pipeline
    p = recs["analyses/peak"]
    assert p["inputs"][0]["pipeline"] == ca["pipeline"] and p["inputs"][0]["href"] == ca["href"]
    assert p["arrays"]["peak"]["dims"] == ["entry", "y", "x"] and p["params"]["dim"]["default"] == "year"
    skipped = {s["href"]: s["error"] for s in lib.data.get("skipped", [])}
    assert "cycle" in skipped["analyses/x.gulfo-analysis.yaml"]
    assert lib.stale() == []


def test_open_instances_and_chains(lib):
    lib, a, b = lib
    ca = lib.open(lib.find("change/cover/a")[1])
    assert isinstance(ca, gulfo.Analysis) and ca.id == "change/cover/a" and ca.params == {"data": "cover/a"}
    assert ca.inputs == [{"name": "cover", "dataset": "cover/a", "href": None}]
    want_a = a.astype(np.int16) - a[:, 1:2].astype(np.int16)
    np.testing.assert_array_equal(ca["change"].read().data, want_a)
    cb = lib.open_analysis("change/cover/b")
    np.testing.assert_array_equal(cb["change"].read().data, b.astype(np.int16) - b[:, 2:3].astype(np.int16))
    # the chained analysis evaluates its input analysis
    peak = lib.open_analysis("analyses/peak")
    np.testing.assert_array_equal(peak["peak"].read().data, want_a.max(axis=1))
    # a dimension parameter
    with pytest.raises(gulfo.AnalysisError, match='no axis "scenario"'):
        lib.open_analysis("analyses/peak", params={"dim": "scenario"})
    with pytest.raises(gulfo.AnalysisError, match="neither a catalog column nor an axis"):
        lib.open_analysis("analyses/peak", params={"dim": "member"})


def test_templates(lib):
    lib, a, _ = lib
    d = lib.open_analysis("analyses/diff", params={"a": "high", "b": "low"})
    np.testing.assert_array_equal(d["diff"].read().data[0], a[1].astype(np.int64) - a[0])
    with pytest.raises(gulfo.AnalysisError, match="no value and no default"):
        lib.open_analysis("analyses/diff", params={"a": "high"})
    with pytest.raises(gulfo.AnalysisError, match="not a value of"):
        lib.open_analysis("analyses/diff", params={"a": "high", "b": "mid"})
    with pytest.raises(gulfo.AnalysisError, match="not an analysis"):
        lib.open_analysis("cover/a")


def test_dataset_params_outside_for_each(lib):
    lib, _, b = lib
    doc = {
        "gulfo_analysis": 1,
        "params": {"data": {"type": "dataset", "match": {"attrs": {"variable": "cover"}}}},
        "inputs": {"c": "$data"},
        "steps": [{"select": {"year": "${data.attrs.base_year}"}}],
        "outputs": {"o": {}},
    }
    o = gulfo.open_analysis(doc, library=lib, params={"data": "cover/b"})
    np.testing.assert_array_equal(o["o"].read().data, b[:, 2])
    with pytest.raises(gulfo.AnalysisError, match="doesn't match"):
        gulfo.open_analysis(doc, library=lib, params={"data": "change/cover/a"})
    doc["steps"] = [{"calculate": "c * ${data.attrs.nothing}"}]
    with pytest.raises(gulfo.AnalysisError, match="nothing"):
        gulfo.open_analysis(doc, library=lib, params={"data": "cover/b"})


def test_stale(tmp_path):
    a, _ = _make(tmp_path)
    lib = gulfo.open_library(tmp_path)
    assert lib.stale() == []
    # appending to an input makes its instance stale
    with gulfo.open(tmp_path / "cover" / "b.gulfo", "a") as f:
        f["cover"].append({"scenario": ["mid"]}, a[:1])
    stale = {r.get("id") for r in lib.stale()}
    assert stale == {"cover/b", "change/cover/b"}
    # editing an analysis makes it and the analyses that read it stale
    p = tmp_path / "analyses" / "change.gulfo-analysis.yaml"
    p.write_text(p.read_text(encoding="utf-8") + "\n# edited\n", encoding="utf-8")
    t = time.time() + 5
    os.utime(p, (t, t))
    stale = {r.get("id") for r in lib.stale()}
    assert stale == {"cover/b", "change/cover/a", "change/cover/b", "analyses/peak"}
