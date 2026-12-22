"""gulfo against the conformance corpus (conformance/README.md)."""

import json
import math
import pathlib
import shutil

import gulfo
import numpy as np
import pyarrow as pa
import pytest
from gulfo import _table

ROOT = pathlib.Path(__file__).resolve().parents[3] / "conformance"
CASES = json.loads((ROOT / "cases.json").read_text(encoding="utf-8"))["cases"]


def _case(kind):
    return [pytest.param(c, id=c["name"]) for c in CASES if c["kind"] == kind]


def _grids(case):
    return {fp: str(ROOT / rel) for fp, rel in case.get("grids", {}).items()} or None


def _same(a, b):
    a, b = np.asarray(a), np.asarray(b)
    assert a.shape == b.shape and a.dtype == b.dtype, (a.shape, a.dtype, b.shape, b.dtype)
    if a.dtype.kind == "f":
        assert np.array_equal(a.view(f"u{a.itemsize}"), b.view(f"u{b.itemsize}"))
    else:
        assert np.array_equal(a, b)


def _jv(x):
    if isinstance(x, float) and not math.isfinite(x):
        return "NaN" if math.isnan(x) else ("Infinity" if x > 0 else "-Infinity")
    if isinstance(x, (bytes, bytearray)):
        return bytes(x).hex()
    if isinstance(x, list):
        return [_jv(v) for v in x]
    return x


def _column_json(d: dict) -> dict:
    arr, tname = _table.from_native(d), d["type"]
    if tname == "date32":
        arr = arr.cast(pa.int32())
    elif tname.startswith(("timestamp[", "duration[")):
        arr = arr.cast(pa.int64())
    return {"type": tname, "values": _jv(arr.to_pylist())}


def _table_json(cols: list[dict]) -> dict:
    return {c["name"]: _column_json(c) for c in cols}


@pytest.mark.parametrize("case", _case("file"))
def test_file(case, tmp_path):
    want = json.loads((ROOT / case["expect"]).read_text(encoding="utf-8"))
    path = tmp_path / pathlib.Path(case["path"]).name
    shutil.copy(ROOT / case["path"], path)  # some readers modify files; keep the corpus intact
    with gulfo.open(path, grids=_grids(case)) as f:
        g, wg = f.grid, want["grid"]
        assert g.fingerprint == wg["fingerprint"]
        if "cells" in wg:
            assert g._info["indexes"] == wg["cells"]
        if "levels" in wg:
            assert g.type == wg["type"] and g.levels == len(wg["levels"]) - 1
            for lv, w in enumerate(wg["levels"]):
                if g.type == "regular":
                    assert list(g.spatial_shape(lv)) == w["shape"]
                    m = g.mask(lv)
                    if w["mask"] is None:
                        assert m is None
                    else:
                        _same(m, np.load(ROOT / w["mask"]))
                else:
                    assert g.spatial_shape(lv)[0] == w["count"]
                    assert _table_json(f._native.grid_cells(lv)) == w["cells"]
        assert sorted(f.arrays) == sorted(want["arrays"])
        for name, w in want["arrays"].items():
            a = f[name]
            assert str(a.dtype) == w["dtype"] and list(a.dims) == w["dims"]
            assert a.meta["fill_value"] == w["fill_value"]
            assert [list(a.shape(lv)) for lv in range(a.levels + 1)] == w["shape"]
            assert _table_json(f._native.catalog(name)) == w["catalog"]
            assert {x: _column_json(f._native.axis(name, x)) for x in a.axis_names} == w["axes"]
            assert a.coverage_rows().tolist() == w["coverage"]
            for lv, rel in enumerate(w["data"]):
                _same(a.read(level=lv).data, np.load(ROOT / rel))


@pytest.mark.parametrize("case", _case("error"))
def test_error(case):
    if case.get("collection"):
        with pytest.raises((gulfo.FormatError, gulfo.CollectionError)), \
                gulfo.open_collection(ROOT / case["path"], grids=_grids(case)) as c:
            c[case["array"]].read(level=case["level"])
    elif case["stage"] == "open":
        with pytest.raises(gulfo.FormatError):
            gulfo.open(ROOT / case["path"], grids=_grids(case))
    else:
        with gulfo.open(ROOT / case["path"], grids=_grids(case)) as f, pytest.raises(gulfo.FormatError):
            f[case["array"]].read(level=case["level"])


@pytest.mark.parametrize("case", _case("collection"))
def test_collection(case):
    want = json.loads((ROOT / case["expect"]).read_text(encoding="utf-8"))
    with gulfo.open_collection(ROOT / case["path"], grids=_grids(case)) as c:
        for name, w in want["arrays"].items():
            for lv, rel in enumerate(w["data"]):
                _same(c[name].read(level=lv).data, np.load(ROOT / rel))


@pytest.mark.parametrize("case", _case("collection_stale"))
def test_collection_stale(case):
    with gulfo.open_collection(ROOT / case["path"], grids=_grids(case)) as c:
        a = c[case["array"]]
        _same(a.read(entries=case["readable"]["entries"]).data, np.load(ROOT / case["readable"]["data"]))
        with pytest.raises(gulfo.CollectionError):
            a.read(entries=case["rejected"]["entries"])


@pytest.mark.parametrize("case", _case("journal"))
def test_journal(case, tmp_path):
    import hashlib

    q = tmp_path / pathlib.Path(case["path"]).name
    shutil.copy(ROOT / case["path"], q)
    jp = pathlib.Path(str(q) + ".gulfo-journal")
    shutil.copy(ROOT / case["journal"], jp)
    digest = lambda p: hashlib.sha256(p.read_bytes()).hexdigest()
    before = digest(q), digest(jp)
    with gulfo.open(q) as f:  # readers read through the journal and change nothing (§4.3)
        _same(f["v"].read().data, np.load(ROOT / case["data"]))
    assert jp.exists() and (digest(q), digest(jp)) == before
    with gulfo.open(q, "a") as f:  # a writer replays or deletes it
        assert not jp.exists()
        _same(f["v"].read().data, np.load(ROOT / case["data"]))


@pytest.mark.parametrize("case", _case("analysis"))
def test_analysis(case):
    want = json.loads((ROOT / case["expect"]).read_text(encoding="utf-8"))["outputs"]
    a = gulfo.open_analysis(ROOT / case["path"], params=case.get("params"), grids=_grids(case))
    assert sorted(a.outputs) == sorted(want)
    for name, w in want.items():
        o = a[name]
        assert str(o.dtype) == w["dtype"] and list(o.dims) == w["dims"]
        assert o.meta["fill_value"] == w["fill_value"]
        assert o.overview == w["overview"] and o.levels == w["levels"]
        assert _table_json(a._native.catalog(name)) == w["catalog"]
        assert {x: _column_json(a._native.axis(name, x)) for x in o.axis_names} == w["axes"]
        for lv, rel in enumerate(w["data"]):
            _same(o.read(level=lv).data, np.load(ROOT / rel))


@pytest.mark.parametrize("case", _case("analysis_error"))
def test_analysis_error(case):
    with pytest.raises(gulfo.AnalysisError):
        gulfo.open_analysis(ROOT / case["path"], params=case.get("params"), grids=_grids(case))
