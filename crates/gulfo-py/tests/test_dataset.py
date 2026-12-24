"""Library.dataset: a library's datasets by id, read from their files or through a Gulfo
server (SERVER.md), with the same values either way."""

from pathlib import Path

import gulfo
import numpy as np
import pytest
import range_server

TWICE = "gulfo_analysis: 1\ninputs:\n  s: {dataset: s, array: stage}\nsteps:\n  - calculate: s * 2\noutputs:\n  twice: {overview: mean}\n"


def _grid():
    return gulfo.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 4000], (40, 60), levels=2)


def _library(d: Path):
    rng = np.random.default_rng(3)
    with gulfo.create(d / "s.gulfo", _grid(), attrs={"title": "Stage"}) as f:
        a = f.create_array("stage", "float32", axes={"year": np.array([2030, 2040, 2050], np.int32)}, chunks=(1, 3, 20, 20),
                           overview="mean", attrs={"units": "m"})
        a.append({"scenario": ["low", "high"]})
        a.write(rng.random((2, 3, 40, 60), np.float32), entry=0)
        n = f.create_array("n", "int16", chunks=(1, 20, 20), fill_value=-1, overview="max")
        n.append({"run": [1]})
        n.write(rng.integers(0, 100, (1, 40, 60), np.int16), entry=0)
    (d / "sub").mkdir()
    with gulfo.create(d / "sub" / "k.gulfo", _grid()) as f:
        a = f.create_array("v", "float64", chunks=(1, 20, 20))
        a.append({"run": [1]})
        a.write(rng.random((1, 40, 60)), entry=0)
    gulfo.write_library(d / "sub")
    (d / "twice.gulfo-analysis.yaml").write_text(TWICE, encoding="utf-8")
    gulfo.write_library(d, title="T")


def _reads(lib: gulfo.Library) -> dict:
    """Every array of every dataset: a few selections at each level."""
    out = {}
    for id in ("s", "k", "twice"):
        ds = lib.dataset(id)
        for name in ds.array_names:
            a = ds[name]
            for level in range(a.levels + 1):
                out[id, name, level, "all"] = a.read(level=level).data
                out[id, name, level, "window"] = a.read(window=(1, 5, 2, 9), level=level).data
            if "year" in a.axis_names:
                for y in (2030, 2040, 2050):  # stepping along an axis
                    out[id, name, y] = a.read(scenario="high", year=y, window=(0, 30, 0, 40)).data
    return out


def test_local_library(tmp_path):
    _library(tmp_path)
    lib = gulfo.open_library(tmp_path)
    s = lib.dataset("s")
    assert lib.dataset("s") is s and not s.remote
    assert (s.id, s.title, s.kind, s.array_names) == ("s", "Stage", "file", ("n", "stage"))
    assert s["stage"].dims == ("entry", "year", "y", "x") and s["stage"].attrs["units"] == "m"
    assert s["stage"].catalog["scenario"].to_list() == ["low", "high"]
    with gulfo.open(tmp_path / "s.gulfo") as f:
        np.testing.assert_array_equal(s["stage"].read(year=2040).data, f["stage"].read(year=2040).data)
        assert s["n"].fill_value == -1 and s["n"].shape(1) == f["n"].shape(1)
    k = lib.dataset("k")  # in a child library
    assert k.kind == "file" and k["v"].dtype == np.float64
    t = lib.dataset("twice")
    assert t.kind == "analysis" and t["twice"].is_exact(1, "exact")
    np.testing.assert_array_equal(t["twice"].read().data, 2 * s["stage"].read().data)
    with pytest.raises(KeyError):
        s["nope"]
    with pytest.raises(ValueError, match="no dataset"):
        lib.dataset("nope")


@pytest.fixture
def server(tmp_path):
    if range_server.gulfo_server_binary() is None:
        pytest.skip("no gulfo-server binary (cargo build -p gulfo-server, or set GULFO_SERVER)")
    _library(tmp_path)
    with range_server.gulfo_server(tmp_path) as url:
        yield tmp_path, url


def test_server_library(server):
    """Reads through the server give the same values, dtypes and metadata as the files;
    ``direct`` reads the server's files instead."""
    root, url = server
    local = gulfo.open_library(root)
    lib = gulfo.open_library(url)
    s = lib.dataset("s")
    assert s.remote and s.kind == "file" and s.title == "Stage"
    assert lib.dataset("twice").remote and lib.dataset("twice").kind == "analysis"
    assert s["stage"].catalog.equals(local.dataset("s")["stage"].catalog)
    want, got = _reads(local), _reads(lib)
    assert want.keys() == got.keys()
    for k in want:
        a, b = np.asarray(want[k]), np.asarray(got[k])
        assert a.dtype == b.dtype and a.shape == b.shape, k
        np.testing.assert_array_equal(a.view(np.uint8), b.view(np.uint8), err_msg=str(k))
    direct = gulfo.open_library(url, reader_options={"direct": True}).dataset("s")
    assert not direct.remote
    np.testing.assert_array_equal(direct["stage"].read().data, want["s", "stage", 0, "all"])
    # Library.open still opens the file itself
    with lib.open(lib.record("s.gulfo")) as f:
        np.testing.assert_array_equal(f["stage"].read().data, want["s", "stage", 0, "all"])
