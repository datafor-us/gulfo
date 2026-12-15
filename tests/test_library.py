import json

import numpy as np
import pytest
import shapely

import weft
from weft import library as L

RNG = np.random.default_rng(11)
CRS = "EPSG:26915"


def _regular():
    mask = np.zeros((40, 50), bool)
    mask[5:35, 5:45] = True
    return weft.RegularGrid(CRS, [100, 0, 500000, 0, -100, 3300000], (40, 50), mask=mask, levels=1)


def _irregular():
    geoms = np.array([shapely.box(500000 + i * 500, 3296000 + j * 500, 500000 + (i + 1) * 500, 3296000 + (j + 1) * 500)
                      for j in range(8) for i in range(10)], dtype=object)
    return weft.IrregularGrid.from_geometries(np.arange(len(geoms)) + 1, geoms, CRS, min_cells=8)


def _populate(d):
    """A directory of each kind of thing a library lists; returns the regular grid."""
    g = _regular()
    weft.write_grid(d / "grid.weft", g).close()
    years = np.arange(2020, 2026)
    with weft.create(d / "stage.weft", grid_file=d / "grid.weft", attrs={"title": "Stage", "description": "Water level"}) as f:
        a = f.create_array("stage", "float32", axes={"year": years}, chunks=(1, 2, 16, 16), fill_value=np.nan,
                           overview="mean", attrs={"units": "m"})
        a.append({"run": [1, 2, 3], "scenario": ["low", "high", "low"]})
        v = RNG.random((40, 50)).astype("float32")
        for e in range(3):
            for y in range(6 if e < 2 else 3):  # run 3 has data for 2020-2022 only
                a.write(v[None, None], entry=e, year=y)
    ig = _irregular()
    with weft.create(d / "parcels.weft", ig) as f:  # embeds its grid
        f.create_array("use", "int16", chunks=(1, 64), fill_value=-1).append({"kind": ["a", "b"]},
                                                                             RNG.integers(0, 9, (2, 80)).astype("int16"))
    (d / "coll").mkdir()
    for i in range(2):
        with weft.create(d / "coll" / f"m{i}.weft", grid_file=d / "grid.weft") as f:
            f.create_array("elev", "int32", chunks=(1, 16, 16), fill_value=-1).append(
                {"run": [10 + i]}, RNG.integers(0, 99, (1, 40, 50)).astype("int32"))
    weft.write_collection_index(d / "coll" / "elev.weftc", sorted((d / "coll").glob("m*.weft")), grids=d / "grid.weft")
    weft.write_crosswalk(d / "xw.weft", d / "grid.weft", d / "parcels.weft")
    (d / "junk.weft").write_bytes(b"not a weft file")
    return g, ig


def test_library_records(tmp_path):
    g, ig = _populate(tmp_path)
    path = weft.write_library(tmp_path, title="Test", description="Everything")
    with open(path) as fh:
        raw = json.load(fh)
    assert raw["weft_library"] == 1 and raw["title"] == "Test"
    lib = weft.open_library(tmp_path)

    assert {d["href"]: d["kind"] for d in lib.datasets} == {
        "coll/elev.weftc": "collection", "parcels.weft": "file", "stage.weft": "file"}  # members listed under it
    assert [s["href"] for s in raw["skipped"]] == ["junk.weft"]
    grids = {x["fingerprint"]: x for x in lib.grids}
    assert grids[g.fingerprint]["href"] == "grid.weft" and grids[ig.fingerprint]["href"] == "parcels.weft"
    rg = grids[g.fingerprint]
    assert rg["type"] == "regular" and rg["shape"] == [40, 50] and rg["bbox"] == [500000, 3296000, 505000, 3300000]
    lon0, lat0, lon1, lat1 = rg["bbox_wgs84"]
    assert -94 < lon0 < lon1 < -92 and 29 < lat0 < lat1 < 30
    assert grids[ig.fingerprint]["cells"] == 80 and grids[ig.fingerprint]["bbox"] == [500000, 3296000, 505000, 3300000]

    st = lib.dataset("stage.weft")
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

    co = lib.dataset("coll/elev.weftc")
    assert co["members"] == ["coll/m0.weft", "coll/m1.weft"]
    assert co["arrays"]["elev"]["entries"] == 2 and co["arrays"]["elev"]["catalog"]["values"] == {"run": [10, 11]}
    with lib.open_collection(co) as c:
        assert c["elev"].catalog["run"].to_list() == [10, 11]

    (xw,) = lib.crosswalks
    assert xw["href"] == "xw.weft" and xw["kind"] == "zones" and (xw["source"], xw["target"]) == (g.fingerprint, ig.fingerprint)
    assert lib.crosswalks_for(ig.fingerprint) == [xw] and lib.crosswalks_for("sha256:none") == []
    assert lib.stale() == []


def test_library_coverage_gaps(tmp_path):
    weft.write_grid(tmp_path / "grid.weft", _regular()).close()
    with weft.create(tmp_path / "d.weft", grid_file=tmp_path / "grid.weft") as f:
        a = f.create_array("v", "int16", axes={"year": np.arange(2000, 2010)}, chunks=(1, 1, 16, 16), fill_value=-1)
        a.append({"run": [1, 2]})
        for y in (2, 3, 7):
            a.write(np.ones((1, 1, 40, 50), "int16"), entry=0, year=y)
    lib = weft.open_library(weft.write_library(tmp_path))
    a = lib.dataset("d.weft")["arrays"]["v"]
    assert a["entries_with_data"] == 1
    assert a["axes"][0]["data"] == {"count": 3, "first": 2002, "last": 2007, "values": [2002, 2003, 2007]}


def test_grids_through_library_and_children(tmp_path):
    (tmp_path / "a").mkdir()
    g, _ = _populate(tmp_path / "a")
    weft.write_library(tmp_path / "a", title="Branch A")
    (tmp_path / "b").mkdir()
    with weft.create(tmp_path / "b" / "x.weft", grid_file=tmp_path / "a" / "grid.weft") as f:
        f.create_array("x", "uint8", chunks=(1, 16, 16), fill_value=0).append({"k": [1]}, np.ones((1, 40, 50), "uint8"))
    root = weft.open_library(weft.write_library(tmp_path))
    assert [d["href"] for d in root.datasets] == ["b/x.weft"] and root.grids == []  # a/ is a child, not scanned
    (kid,) = root.children
    assert kid["href"] == "a/weft-library.json" and kid["title"] == "Branch A" and g.fingerprint in kid["grids"]
    assert root.grid_href(g.fingerprint) == str(tmp_path / "a" / "grid.weft")
    assert root.grid_href("sha256:none") is None
    assert [lib.title for lib in root.walk()] == [None, "Branch A"]
    with root.open("b/x.weft") as f:  # grid found in the child library
        assert f.grid.fingerprint == g.fingerprint
    with weft.open(tmp_path / "b" / "x.weft", grids=tmp_path / "weft-library.json") as f:  # a library path as grids=
        assert f.grid.fingerprint == g.fingerprint
    with pytest.raises(weft.GridNotFound):
        weft.open(tmp_path / "b" / "x.weft", grids=weft.Library("empty", {"weft_library": 1}))


def test_stale_and_cli(tmp_path, capsys):
    from weft.cli import main
    _populate(tmp_path)
    assert main(["library", str(tmp_path), "--title", "T"]) == 0
    assert "3 datasets, 2 grids, 1 crosswalks, 0 children" in capsys.readouterr().out
    assert main(["stale", str(tmp_path)]) == 0
    with weft.open(tmp_path / "stage.weft", "a", grids=tmp_path / "grid.weft") as f:
        f["stage"].append({"run": [4], "scenario": ["mid"]})
    (tmp_path / "parcels.weft").unlink()
    capsys.readouterr()
    assert main(["stale", str(tmp_path)]) == 1
    assert capsys.readouterr().out.split() == ["parcels.weft", "stage.weft", "parcels.weft"]  # datasets, then the grid


def test_not_a_library(tmp_path):
    p = tmp_path / "x.json"
    p.write_text('{"title": "no"}')
    with pytest.raises(L.LibraryError):
        weft.open_library(p)


def test_library_over_http(http_dir):
    d, url, _log = http_dir
    g, _ = _populate(d)
    weft.write_library(d)
    lib = weft.open_library(url)
    assert lib.location == url + "weft-library.json"
    assert lib.grid_href(g.fingerprint) == url + "grid.weft"
    with lib.open("stage.weft") as f:
        assert f.grid.fingerprint == g.fingerprint and f["stage"].catalog["run"].to_list() == [1, 2, 3]
    with weft.open(url + "stage.weft", grids=url + "weft-library.json") as f:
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
    weft.write_grid(tmp_path / "g.weft", weft.IrregularGrid.from_geometries(np.arange(5), geoms, CRS, min_cells=2)).close()
    weft.write_library(tmp_path)
    (rec,) = weft.open_library(tmp_path).grids
    assert rec["bbox"] == [500000, 3296000, 502000, 3296500] and rec["bbox_wgs84"] is not None
