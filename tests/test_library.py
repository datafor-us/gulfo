import json

import numpy as np
import pytest
import shapely

import gulfo_reference
from gulfo_reference import library as L

RNG = np.random.default_rng(11)
CRS = "EPSG:26915"


def _regular():
    mask = np.zeros((40, 50), bool)
    mask[5:35, 5:45] = True
    return gulfo_reference.RegularGrid(CRS, [100, 0, 500000, 0, -100, 3300000], (40, 50), mask=mask, levels=1)


def _irregular():
    geoms = np.array([shapely.box(500000 + i * 500, 3296000 + j * 500, 500000 + (i + 1) * 500, 3296000 + (j + 1) * 500)
                      for j in range(8) for i in range(10)], dtype=object)
    return gulfo_reference.IrregularGrid.from_geometries(np.arange(len(geoms)) + 1, geoms, CRS, min_cells=8)


def _populate(d):
    """A directory of each kind of thing a library lists; returns the regular grid."""
    g = _regular()
    gulfo_reference.write_grid(d / "grid.gulfo", g).close()
    years = np.arange(2020, 2026)
    with gulfo_reference.create(d / "stage.gulfo", grid_file=d / "grid.gulfo", attrs={"title": "Stage", "description": "Water level"}) as f:
        a = f.create_array("stage", "float32", axes={"year": years}, chunks=(1, 2, 16, 16), fill_value=np.nan,
                           overview="mean", attrs={"units": "m"})
        a.append({"run": [1, 2, 3], "scenario": ["low", "high", "low"]})
        v = RNG.random((40, 50)).astype("float32")
        for e in range(3):
            for y in range(6 if e < 2 else 3):  # run 3 has data for 2020-2022 only
                a.write(v[None, None], entry=e, year=y)
    ig = _irregular()
    with gulfo_reference.create(d / "parcels.gulfo", ig) as f:  # embeds its grid
        f.create_array("use", "int16", chunks=(1, 64), fill_value=-1).append({"kind": ["a", "b"]},
                                                                             RNG.integers(0, 9, (2, 80)).astype("int16"))
    (d / "coll").mkdir()
    for i in range(2):
        with gulfo_reference.create(d / "coll" / f"m{i}.gulfo", grid_file=d / "grid.gulfo") as f:
            f.create_array("elev", "int32", chunks=(1, 16, 16), fill_value=-1).append(
                {"run": [10 + i]}, RNG.integers(0, 99, (1, 40, 50)).astype("int32"))
    gulfo_reference.write_collection_index(d / "coll" / "elev.gulfoc", sorted((d / "coll").glob("m*.gulfo")), grids=d / "grid.gulfo")
    gulfo_reference.write_crosswalk(d / "xw.gulfo", d / "grid.gulfo", d / "parcels.gulfo")
    (d / "junk.gulfo").write_bytes(b"not a GULFo file")
    return g, ig


def test_library_records(tmp_path):
    g, ig = _populate(tmp_path)
    path = gulfo_reference.write_library(tmp_path, title="Test", description="Everything")
    with open(path) as fh:
        raw = json.load(fh)
    assert raw["gulfo_library"] == 1 and raw["title"] == "Test"
    lib = gulfo_reference.open_library(tmp_path)

    assert {d["href"]: d["kind"] for d in lib.datasets} == {
        "coll/elev.gulfoc": "collection", "parcels.gulfo": "file", "stage.gulfo": "file"}  # members listed under it
    assert [s["href"] for s in raw["skipped"]] == ["junk.gulfo"]
    grids = {x["fingerprint"]: x for x in lib.grids}
    assert grids[g.fingerprint]["href"] == "grid.gulfo" and grids[ig.fingerprint]["href"] == "parcels.gulfo"
    rg = grids[g.fingerprint]
    assert rg["type"] == "regular" and rg["shape"] == [40, 50] and rg["bbox"] == [500000, 3296000, 505000, 3300000]
    lon0, lat0, lon1, lat1 = rg["bbox_wgs84"]
    assert -94 < lon0 < lon1 < -92 and 29 < lat0 < lat1 < 30
    assert grids[ig.fingerprint]["cells"] == 80 and grids[ig.fingerprint]["bbox"] == [500000, 3296000, 505000, 3300000]

    st = lib.dataset("stage.gulfo")
    assert st["title"] == "Stage" and st["description"] == "Water level" and st["grid"] == g.fingerprint
    a = st["arrays"]["stage"]
    assert a["dtype"] == "float32" and a["fill_value"] == "NaN" and a["entries"] == 3 and a["entries_with_data"] == 3
    assert a["attrs"] == {"units": "m"} and a["levels"] == 1
    assert a["catalog"]["columns"] == [["run", "int64"], ["scenario", "string"]]
    assert a["catalog"]["values"] == {"run": [1, 2, 3], "scenario": ["high", "low"]}
    (ax,) = a["axes"]
    assert ax == {"name": "year", "dtype": "int64", "sorted": True, "count": 6, "first": 2020, "last": 2025,
                  "data": {"count": 6, "first": 2020, "last": 2025}}
    with lib.open(st) as f:  # the grid comes through the library
        assert f["stage"].read(run=3, year=2021).data.shape == (1, 1, 40, 50)

    co = lib.dataset("coll/elev.gulfoc")
    assert co["members"] == ["coll/m0.gulfo", "coll/m1.gulfo"]
    assert co["arrays"]["elev"]["entries"] == 2 and co["arrays"]["elev"]["catalog"]["values"] == {"run": [10, 11]}
    with lib.open_collection(co) as c:
        assert c["elev"].catalog["run"].to_list() == [10, 11]

    (xw,) = lib.crosswalks
    assert xw["href"] == "xw.gulfo" and xw["kind"] == "zones" and (xw["source"], xw["target"]) == (g.fingerprint, ig.fingerprint)
    assert lib.crosswalks_for(ig.fingerprint) == [xw] and lib.crosswalks_for("sha256:none") == []
    assert lib.stale() == []


def test_library_coverage_gaps(tmp_path):
    gulfo_reference.write_grid(tmp_path / "grid.gulfo", _regular()).close()
    with gulfo_reference.create(tmp_path / "d.gulfo", grid_file=tmp_path / "grid.gulfo") as f:
        a = f.create_array("v", "int16", axes={"year": np.arange(2000, 2010)}, chunks=(1, 1, 16, 16), fill_value=-1)
        a.append({"run": [1, 2]})
        for y in (2, 3, 7):
            a.write(np.ones((1, 1, 40, 50), "int16"), entry=0, year=y)
    lib = gulfo_reference.open_library(gulfo_reference.write_library(tmp_path))
    a = lib.dataset("d.gulfo")["arrays"]["v"]
    assert a["entries_with_data"] == 1
    assert a["axes"][0]["data"] == {"count": 3, "first": 2002, "last": 2007, "values": [2002, 2003, 2007]}


def test_grids_through_library_and_children(tmp_path):
    (tmp_path / "a").mkdir()
    g, _ = _populate(tmp_path / "a")
    gulfo_reference.write_library(tmp_path / "a", title="Branch A")
    (tmp_path / "b").mkdir()
    with gulfo_reference.create(tmp_path / "b" / "x.gulfo", grid_file=tmp_path / "a" / "grid.gulfo") as f:
        f.create_array("x", "uint8", chunks=(1, 16, 16), fill_value=0).append({"k": [1]}, np.ones((1, 40, 50), "uint8"))
    root = gulfo_reference.open_library(gulfo_reference.write_library(tmp_path))
    assert [d["href"] for d in root.datasets] == ["b/x.gulfo"] and root.grids == []  # a/ is a child, not scanned
    (kid,) = root.children
    assert kid["href"] == "a/gulfo-library.json" and kid["title"] == "Branch A" and g.fingerprint in kid["grids"]
    assert root.grid_href(g.fingerprint) == str(tmp_path / "a" / "grid.gulfo")
    assert root.grid_href("sha256:none") is None
    assert [lib.title for lib in root.walk()] == [None, "Branch A"]
    with root.open("b/x.gulfo") as f:  # grid found in the child library
        assert f.grid.fingerprint == g.fingerprint
    with gulfo_reference.open(tmp_path / "b" / "x.gulfo", grids=tmp_path / "gulfo-library.json") as f:  # a library path as grids=
        assert f.grid.fingerprint == g.fingerprint
    with pytest.raises(gulfo_reference.GridNotFound):
        gulfo_reference.open(tmp_path / "b" / "x.gulfo", grids=gulfo_reference.Library("empty", {"gulfo_library": 1}))


def test_stale_and_cli(tmp_path, capsys):
    from gulfo_reference.cli import main
    _populate(tmp_path)
    assert main(["library", str(tmp_path), "--title", "T"]) == 0
    assert "3 datasets, 2 grids, 1 crosswalks, 0 children" in capsys.readouterr().out
    assert main(["stale", str(tmp_path)]) == 0
    with gulfo_reference.open(tmp_path / "stage.gulfo", "a", grids=tmp_path / "grid.gulfo") as f:
        f["stage"].append({"run": [4], "scenario": ["mid"]})
    (tmp_path / "parcels.gulfo").unlink()
    capsys.readouterr()
    assert main(["stale", str(tmp_path)]) == 1
    assert capsys.readouterr().out.split() == ["parcels.gulfo", "stage.gulfo", "parcels.gulfo"]  # datasets, then the grid


def test_not_a_library(tmp_path):
    p = tmp_path / "x.json"
    p.write_text('{"title": "no"}')
    with pytest.raises(L.LibraryError):
        gulfo_reference.open_library(p)


def test_library_over_http(http_dir):
    d, url, _log = http_dir
    g, _ = _populate(d)
    gulfo_reference.write_library(d)
    lib = gulfo_reference.open_library(url)
    assert lib.location == url + "gulfo-library.json"
    assert lib.grid_href(g.fingerprint) == url + "grid.gulfo"
    with lib.open("stage.gulfo") as f:
        assert f.grid.fingerprint == g.fingerprint and f["stage"].catalog["run"].to_list() == [1, 2, 3]
    with gulfo_reference.open(url + "stage.gulfo", grids=url + "gulfo-library.json") as f:
        assert f.grid.fingerprint == g.fingerprint
    assert lib.stale() == []


@pytest.fixture
def http_dir(tmp_path):
    import importlib.util
    import pathlib
    spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parent / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    log = []
    srv, url = mod.serve(str(tmp_path), log=log)
    yield tmp_path, url, log
    srv.shutdown()


def test_grid_with_cells_without_geometry(tmp_path):
    """Cells without geometry have NaN bounds; the grid's bbox leaves them out."""
    geoms = np.array([None] + [shapely.box(500000 + i * 500, 3296000, 500000 + (i + 1) * 500, 3296500) for i in range(4)],
                     dtype=object)
    gulfo_reference.write_grid(tmp_path / "g.gulfo", gulfo_reference.IrregularGrid.from_geometries(np.arange(5), geoms, CRS, min_cells=2)).close()
    gulfo_reference.write_library(tmp_path)
    (rec,) = gulfo_reference.open_library(tmp_path).grids
    assert rec["bbox"] == [500000, 3296000, 502000, 3296500] and rec["bbox_wgs84"] is not None
