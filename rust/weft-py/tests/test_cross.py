"""weft_rs against the reference implementation (``weft``): files written by either must read
the same with both, and the Python API must behave the same."""

import datetime as dt
import json
import shutil

import numpy as np
import polars as pl
import pytest
import shapely
import weft
import weft_rs

RNG = np.random.default_rng(7)
MODS = {"py": weft, "rs": weft_rs}


def _same(a, b):
    a, b = np.asarray(a), np.asarray(b)
    assert a.shape == b.shape and a.dtype == b.dtype, (a.shape, a.dtype, b.shape, b.dtype)
    if a.dtype.kind == "f":
        assert np.array_equal(a.view(f"u{a.itemsize}"), b.view(f"u{b.itemsize}"))
    else:
        assert np.array_equal(a, b)


def _frames(a: pl.DataFrame, b: pl.DataFrame):
    """Frames equal; Object columns (lists, from ``Selection.to_polars``) by value."""
    assert a.schema == b.schema, (a.schema, b.schema)
    obj = [c for c, t in a.schema.items() if t == pl.Object]
    assert a.drop(obj).equals(b.drop(obj))
    for c in obj:
        assert [None if v is None else list(v) for v in a[c]] == [None if v is None else list(v) for v in b[c]]


def _catalog(rows, start):
    n = len(rows)
    return pl.DataFrame({
        "run": rows,
        "name": [None if i % 3 == 1 else f"run-{start + i}" for i in range(n)],
        "day": [dt.date(2030, 1, 1) + dt.timedelta(days=start + i) for i in range(n)],
        "at": pl.Series([dt.datetime(2030, 1, 1, 12) + dt.timedelta(hours=start + i) for i in range(n)]).dt.replace_time_zone("UTC"),
        "w": [None if i % 2 else 0.5 * (start + i) for i in range(n)],
        "tags": [[start + i, 7] if i % 2 else [] for i in range(n)],
        "ok": [bool(i % 2) for i in range(n)],
        "blob": [bytes([start + i]) * i for i in range(n)],
    })


# awkward JSON for byte-identical output: non-ASCII text, floats in exponent form, key order
ATTRS = {"title": "synthetic", "note": "caf\u00e9 \u2713 \U0001f30a \"q\"\n", "z": 1e-05, "a": 1e16, "m": [0.1, -2.5e-7, 3]}


# --- regular -----------------------------------------------------------------------------------


def _regular_grid(mod):
    mask = np.zeros((70, 90), bool)
    mask[10:60, 5:85] = True
    return mod.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), mask=mask, levels=2)


def _build_regular(mod, path):
    rng = np.random.default_rng(1)
    years = np.array([2030, 2040, 2050], np.int32)
    with mod.create(path, _regular_grid(mod), attrs=ATTRS) as f:
        a = f.create_array("depth", "float32", axes={"year": years}, chunks=(1, 2, 32, 32), fill_value=float("nan"),
                           overview="mean", attrs={"units": "m"})
        b = f.create_array("cls", "uint8", axes={"kind": mod.Axis(np.array(["b", "a"]), sorted=False)}, chunks=(2, 1, 64, 64),
                           fill_value=255, overview="mode")
        d = np.round(rng.random((2, 3, 70, 90)) * 10, 2).astype(np.float32)
        d[:, :, ::7, ::5] = np.nan
        a.append(_catalog([1, 2], 0), d)
        a.append(_catalog([3], 2))
        a.write(d[:1, 1:, 20:40, 30:60], entry=2, window_origin=(20, 30), year=1)
        b.append({"run": [1, 2, 3]}, rng.integers(0, 5, (3, 2, 70, 90), dtype=np.uint8))
        c = f.create_array("total", "float64", chunks=(1, 70, 90), overview="sum", overview_decimals=None, codec_selection="smallest")
        c.append({"run": [1]}, rng.random((1, 70, 90)) * 1e3)
    with mod.open(path, "a") as f:
        f["depth"].extend_axis("year", [2060])
        f["depth"].write(np.full((1, 1, 70, 90), 4.25, np.float32), entry=1, year=3)
        f["cls"].append({"run": [4]})
        f.attrs["edited"] = True


def _compare(fa, fb, **sel):
    assert sorted(fa.arrays) == sorted(fb.arrays)
    assert fa.attrs == fb.attrs
    assert fa.grid.fingerprint == fb.grid.fingerprint
    for name in fa.arrays:
        a, b = fa[name], fb[name]
        assert a.dtype == b.dtype and a.dims == b.dims and a.levels == b.levels and a.chunks == b.chunks
        assert a.catalog.equals(b.catalog), (a.catalog, b.catalog)
        for x in a.axis_names:
            _same(a.axis(x), b.axis(x))
        assert a.coverage().equals(b.coverage())
        for lv in range(a.levels + 1):
            assert a.shape(lv) == b.shape(lv)
            _same(a.read(level=lv).data, b.read(level=lv).data)


@pytest.mark.parametrize("writer", ["py", "rs"])
def test_regular(tmp_path, writer):
    p = tmp_path / "r.weft"
    _build_regular(MODS[writer], p)
    with weft.open(p) as fa, weft_rs.open(p) as fb:
        _compare(fa, fb)
        assert fb["depth"].attrs == {"units": "m"} and fb.attrs == {**ATTRS, "edited": True}


def _identical(a, b):
    """The Rust writer writes the same bytes as the reference implementation."""
    ba, bb = a.read_bytes(), b.read_bytes()
    assert len(ba) == len(bb) and ba == bb, f"{a.name} and {b.name} differ from byte {next(i for i, (x, y) in enumerate(zip(ba, bb)) if x != y) if len(ba) == len(bb) else min(len(ba), len(bb))}"


def test_regular_writers_agree(tmp_path):
    for k, mod in MODS.items():
        _build_regular(mod, tmp_path / f"{k}.weft")
    _identical(tmp_path / "py.weft", tmp_path / "rs.weft")
    with weft.open(tmp_path / "py.weft") as fa, weft_rs.open(tmp_path / "rs.weft") as fb:
        _compare(fa, fb)


@pytest.mark.parametrize("stream", [False, True])
def test_new_file_writers_agree(tmp_path, stream):
    """One session, grid-only files and streams."""
    for k, mod in MODS.items():
        mod.write_grid(tmp_path / f"{k}.grid.weft", _regular_grid(mod)).close()
        with mod.create(tmp_path / f"{k}.weft", _regular_grid(mod), attrs=ATTRS, stream=stream) as f:
            a = f.create_array("v", "int16", chunks=(1, 32, 32), fill_value=-1, overview="max")
            a.append({"run": [1, 2]}, np.arange(2 * 70 * 90, dtype=np.int16).reshape(2, 70, 90))
    _identical(tmp_path / "py.grid.weft", tmp_path / "rs.grid.weft")
    _identical(tmp_path / "py.weft", tmp_path / "rs.weft")


def test_selections(tmp_path):
    p = tmp_path / "r.weft"
    _build_regular(weft, p)
    with weft.open(p) as fa, weft_rs.open(p) as fb:
        for kw in [{}, {"entries": [2, 0], "year": (2035, 2060)}, {"run": [1, 3], "bbox": (1000, 2000, 4000, 5000)},
                   {"entries": pl.col("name").is_null(), "window": (1, 5, 2, 9), "level": 1}, {"year": slice(1, None, 2), "level": 2},
                   {"year": 2040, "ok": True}]:
            x, y = fa["depth"].read(**kw), fb["depth"].read(**kw)
            _same(x.data, y.data)
            assert x.catalog.equals(y.catalog) and x.window == y.window and x.level == y.level
            _frames(x.to_polars(), y.to_polars())
        x, y = fa["cls"].read(kind="a"), fb["cls"].read(kind="a")
        _same(x.data, y.data)
        _frames(x.to_polars(drop_fill=False), y.to_polars(drop_fill=False))
        out = np.empty_like(y.data)
        assert fb["cls"].read(kind="a", out=out).data is out
        _same(fa["depth"].read_chunk((0, 1, 1, 2), level=0), fb["depth"].read_chunk((0, 1, 1, 2), level=0))
        assert fa["depth"].coverage(expand=True).equals(fb["depth"].coverage(expand=True))
        assert fa.grid.window((1000, 2000, 4000, 5000), 1) == fb.grid.window((1000, 2000, 4000, 5000), 1)
        _same(fa.grid.mask(1), fb.grid.mask(1))
        with pytest.raises(KeyError):
            fb["depth"].read(year=2031)
        with pytest.raises(KeyError):
            fb["depth"].read(nope=1)


def test_random_windows(tmp_path):
    """Reads decode only the part of each chunk (and slice) they need: compare many."""
    p = tmp_path / "r.weft"
    _build_regular(weft, p)
    rng = np.random.default_rng(7)
    with weft.open(p) as fa, weft_rs.open(p) as fb:
        for name in ["depth", "cls", "total"]:
            for lv in range(fa[name].levels + 1):
                h, w = fa[name].shape(lv)[-2:]
                for _ in range(15):
                    r0, c0 = int(rng.integers(0, h)), int(rng.integers(0, w))
                    kw = {"window": (r0, int(rng.integers(r0 + 1, h + 1)), c0, int(rng.integers(c0 + 1, w + 1))), "level": lv}
                    if name == "depth":
                        kw["year"] = sorted(rng.choice([2030, 2040, 2050, 2060], int(rng.integers(1, 4)), replace=False).tolist())
                    _same(fa[name].read(**kw).data, fb[name].read(**kw).data)




@pytest.mark.parametrize("merge", [True, "full", False])
def test_compact(tmp_path, merge):
    for k, mod in MODS.items():
        _build_regular(weft, tmp_path / f"{k}.weft")
        r = mod.compact(tmp_path / f"{k}.weft", tmp_path / f"{k}.c.weft", merge=merge)
        assert set(r) == {"size_before", "size_after", "rewritten"}
    _identical(tmp_path / "py.c.weft", tmp_path / "rs.c.weft")
    for k, mod in MODS.items():  # in place
        mod.compact(tmp_path / f"{k}.weft", merge=merge)
    _identical(tmp_path / "py.weft", tmp_path / "rs.weft")
    with weft.open(tmp_path / "py.c.weft") as fa, weft_rs.open(tmp_path / "rs.c.weft") as fb:
        _compare(fa, fb)
    with weft.open(tmp_path / "rs.c.weft") as fa, weft_rs.open(tmp_path / "py.weft") as fb:
        _compare(fa, fb)


def test_errors(tmp_path):
    with pytest.raises(weft_rs.FormatError):
        (tmp_path / "x.weft").write_bytes(b"not a weft file at all" * 10)
        weft_rs.open(tmp_path / "x.weft")
    with pytest.raises(ValueError):
        weft_rs.create(tmp_path / "y.weft")
    p = tmp_path / "r.weft"
    _build_regular(weft_rs, p)
    with weft_rs.open(p) as f, pytest.raises(OSError):
        f.create_array("z", "int8", chunks=(1, 8, 8))
    f = weft_rs.open(p)
    f.close()
    f.close()


# --- irregular ---------------------------------------------------------------------------------


@pytest.fixture(scope="module")
def grid_file(tmp_path_factory):
    n = 400
    pts = RNG.random((n, 2)) * 5000
    geoms = shapely.buffer(shapely.points(pts), 30, quad_segs=2)
    geoms[:3] = None
    ids = RNG.permutation(np.arange(1000, 1000 + 2 * n))[:n]
    p = tmp_path_factory.mktemp("grid") / "g.grid.weft"
    weft.write_grid(p, weft.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=16)).close()
    return p


def _build_irregular(mod, path, grid_file, how):
    g = weft.open(grid_file).grid
    if how == "embed":
        f = mod.create(path, g if mod is weft else grid_file)
    elif how == "reference":
        f = mod.create(path, grid_file=grid_file)
    else:
        f = mod.create(path, grid_file=grid_file, cells=g.ids()[::3])
    with f:
        rng = np.random.default_rng(2)
        n = f.grid.spatial_shape(0)[0]
        days = np.array(["2030-01-01", "2030-01-02", "2030-01-05"], "datetime64[D]")
        a = f.create_array("v", "float64", axes={"date": days}, chunks=(1, 2, 64), fill_value=-9999.0,
                           overview=None if how == "subset" else "mean")
        d = np.round(rng.random((2, 3, n)) * 100, 1)
        d[:, :, ::11] = -9999.0
        a.append(_catalog([1, 2], 0), d)
        a.write(d[:1, :1], entry=1, date=2)


@pytest.mark.parametrize("how", ["embed", "reference", "subset"])
@pytest.mark.parametrize("writer", ["py", "rs"])
def test_irregular(tmp_path, grid_file, how, writer):
    p = tmp_path / "i.weft"
    _build_irregular(MODS[writer], p, grid_file, how)
    grids = None if how == "embed" else [grid_file]
    with weft.open(p, grids=grids) as fa, weft_rs.open(p, grids=grids) as fb:
        _compare(fa, fb)
        ga, gb = fa.grid, fb.grid
        assert ga.levels == gb.levels and ga.spatial_shape(0) == gb.spatial_shape(0)
        _same(ga.ids(), gb.ids())
        ids = ga.ids()[[5, 0, 9]]
        _same(ga.index_of(ids), gb.index_of(ids))
        bbox = (1000, 1000, 3000, 2500)
        _same(ga.cells_in_bbox(bbox), gb.cells_in_bbox(bbox))
        for kw in [{"cells": ids}, {"bbox": bbox, "date": np.datetime64("2030-01-02")}, {"level": gb.levels}]:
            x, y = fa["v"].read(**kw), fb["v"].read(**kw)
            _same(x.data, y.data)
            _same(x.cells, y.cells)
            _frames(x.to_polars(), y.to_polars())
        with pytest.raises(KeyError):
            gb.index_of([-5])


@pytest.mark.parametrize("how", ["embed", "reference", "subset"])
def test_irregular_writers_agree(tmp_path, grid_file, how):
    grids = None if how == "embed" else [grid_file]
    for k, mod in MODS.items():
        _build_irregular(mod, tmp_path / f"{k}.weft", grid_file, how)
        mod.compact(tmp_path / f"{k}.weft", tmp_path / f"{k}.c.weft", grids=grids)
    _identical(tmp_path / "py.weft", tmp_path / "rs.weft")
    _identical(tmp_path / "py.c.weft", tmp_path / "rs.c.weft")
    with weft.open(tmp_path / "py.weft", grids=grids) as fa, weft_rs.open(tmp_path / "rs.weft", grids=grids) as fb:
        _compare(fa, fb)


def test_append_compaction_writers_agree(tmp_path):
    """Compaction on close of an append session (compact_threshold and merge_full)."""
    for k, mod in MODS.items():
        p = tmp_path / f"{k}.weft"
        _build_regular(mod, p)
        with mod.open(p, "a", compact_threshold=1.01, merge_full=True) as f:
            f["depth"].write(np.full((1, 1, 32, 32), 1.5, np.float32), entry=2, year=0)
    _identical(tmp_path / "py.weft", tmp_path / "rs.weft")


def test_collection(tmp_path, grid_file):
    paths = []
    for i in range(2):
        p = tmp_path / f"m{i}.weft"
        _build_irregular(weft_rs, p, grid_file, "reference")
        paths.append(p)
    with weft.open_collection(paths, grids=[grid_file]) as ca, weft_rs.open_collection(paths, grids=[grid_file]) as cb:
        x, y = ca["v"].read(), cb["v"].read()
        _same(x.data, y.data)
        assert x.catalog.equals(y.catalog)
        _same(ca["v"].read(entries=[3, 0], level=1).data, cb["v"].read(entries=[3, 0], level=1).data)


def test_cell_lookups_read_few_columns(tmp_path, grid_file):
    """Reads by cell ids or bbox decode only the cells-table columns they need, and agree
    with the reference implementation and with the whole table."""
    _build_irregular(weft_rs, tmp_path / "i.weft", grid_file, "reference")
    with weft.open(tmp_path / "i.weft", grids=grid_file) as fa, weft_rs.open(tmp_path / "i.weft", grids=grid_file) as fb:
        ids = fa.grid.ids()[[5, 1, 77]]
        for kw in [{"cells": ids}, {"bbox": (1000, 1000, 3000, 2500)}, {"bbox": (0, 0, 2000, 2000), "level": 1}]:
            _same(fa["v"].read(**kw).data, fb["v"].read(**kw).data)
        g = fb.grid
        assert not g._cells  # the whole table (with the geometry) was never decoded
        assert set(g._cols[0]) == {"id", "xmin", "ymin", "xmax", "ymax"}
        for lv in (0, 1):
            full = g.cells(lv)
            for name in ("id", "xmin", "area"):
                np.testing.assert_array_equal(g.column(name, lv), full[name].to_numpy())


def test_grids(tmp_path, grid_file):
    """``Grids`` takes the reference implementation's sources, reads each grid once, and is
    shared by opens, collections and compaction."""
    d = tmp_path / "grids"
    d.mkdir()
    shutil.copy(grid_file, d / "g.weft")
    for how in ("reference", "subset"):
        _build_irregular(weft_rs, tmp_path / f"{how}.weft", grid_file, how)
    fp = weft.open(grid_file).grid.fingerprint
    with weft.open(tmp_path / "reference.weft", grids=grid_file) as f:
        want = f["v"].read().data
    with pytest.raises(weft_rs.GridNotFound):
        weft_rs.open(tmp_path / "reference.weft")
    with weft_rs.open(grid_file) as gf:
        calls = []
        for src in [grid_file, str(d), {fp: grid_file}, {fp: gf.grid}, gf, gf.grid, lambda k: calls.append(k) or grid_file,
                    weft_rs.Grids(tmp_path, d), [tmp_path / "subset.weft", d]]:
            with weft_rs.open(tmp_path / "reference.weft", grids=src) as f:
                assert f.grid.fingerprint == fp
                _same(f["v"].read().data, want)
        assert calls == [fp]

    calls = []
    grids = weft_rs.Grids(lambda k: calls.append(k) or grid_file)
    for name in ["reference", "subset", "reference"]:
        with weft_rs.open(tmp_path / f"{name}.weft", grids=grids) as f:
            f["v"].read()
    with weft_rs.open_collection([tmp_path / "reference.weft"], grids=grids) as c:
        _same(c["v"].read().data, want)
    weft_rs.compact(tmp_path / "reference.weft", tmp_path / "c.weft", grids=grids)
    assert calls == [fp] and grids.cached == [fp]
    g = grids.resolve(fp)
    assert g.fingerprint == fp and np.array_equal(g.ids(), weft.open(grid_file).grid.ids())
    weft_rs.create(tmp_path / "new.weft", grid_file=g).close()  # a resolved grid can be referenced
    with weft_rs.open(tmp_path / "new.weft", grids=grids) as f:
        assert f.grid.fingerprint == fp

    added = weft_rs.Grids()
    with weft_rs.open(tmp_path / "subset.weft", grids=grids) as f:
        added.add(f)  # a file on a subset adds its full grid
    with weft_rs.open(tmp_path / "reference.weft", grids=added) as f:
        _same(f["v"].read().data, want)

    # another grid: skipped when given by path, an error when named for the fingerprint
    weft_rs.write_grid(tmp_path / "other.weft", _regular_grid(weft_rs)).close()
    with pytest.raises(weft_rs.GridNotFound):
        weft_rs.open(tmp_path / "reference.weft", grids=tmp_path / "other.weft")
    for src in [{fp: tmp_path / "other.weft"}, lambda k: tmp_path / "other.weft", {fp: weft_rs.open(tmp_path / "other.weft").grid}]:
        with pytest.raises(weft_rs.FormatError):
            weft_rs.open(tmp_path / "reference.weft", grids=src)

    def fails(k):
        raise KeyError(k)

    with pytest.raises(KeyError):  # a lookup's own exception comes through
        weft_rs.open(tmp_path / "reference.weft", grids=fails)
    with pytest.raises(TypeError):
        weft_rs.Grids(42)


def test_create_on_referenced_grid(tmp_path, grid_file):
    """``grid_file=`` an open file's grid that the file itself references: the grid resolved
    when the file was opened is used, as when serving a subset of a stored array."""
    for k, mod in MODS.items():
        _build_irregular(mod, tmp_path / f"{k}.src.weft", grid_file, "reference")
        with mod.open(tmp_path / f"{k}.src.weft", grids=[grid_file]) as f:
            g = f["v"].grid
            mod.create(tmp_path / f"{k}.ref.weft", grid_file=g).close()
            mod.create(tmp_path / f"{k}.sub.weft", grid_file=g, cells=g.ids()[:5]).close()
    _identical(tmp_path / "py.ref.weft", tmp_path / "rs.ref.weft")
    _identical(tmp_path / "py.sub.weft", tmp_path / "rs.sub.weft")


def test_workers_do_not_change_output(tmp_path, monkeypatch):
    """Chunks are encoded and decoded on threads; the bytes and the values don't depend on
    how many."""
    real = weft_rs.create
    for n in (1, 3, 8):
        monkeypatch.setattr(weft_rs, "create", lambda *a, n=n, **k: real(*a, **k, workers=n))
        p = tmp_path / f"w{n}.weft"
        _build_regular(weft_rs, p)
        weft_rs.compact(p, tmp_path / f"w{n}.c.weft", workers=n)
    for n in (3, 8):
        _identical(tmp_path / "w1.weft", tmp_path / f"w{n}.weft")
        _identical(tmp_path / "w1.c.weft", tmp_path / f"w{n}.c.weft")
    with weft_rs.open(tmp_path / "w1.weft", workers=1) as fa, weft_rs.open(tmp_path / "w1.weft", workers=8) as fb:
        for name in fa.arrays:
            np.testing.assert_array_equal(fa[name].read().data, fb[name].read().data)


# --- remote ------------------------------------------------------------------------------------


@pytest.fixture
def http_dir(tmp_path):
    """A local server for ``tmp_path`` that honours Range requests, and its request log."""
    import importlib.util
    import pathlib
    spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parents[3] / "tests" / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    log = []
    srv, url = mod.serve(str(tmp_path), log=log)
    yield tmp_path, url, log
    srv.shutdown()


def test_http(http_dir, grid_file):
    """Files, external grids, libraries and collection indexes read over HTTP as locally."""
    d, url, log = http_dir
    _build_regular(weft_rs, d / "r.weft")
    log.clear()
    with weft.open(d / "r.weft") as fa, weft_rs.open(url + "r.weft") as fb:
        assert len(log) == 1  # the tail read on open holds the metadata
        assert fb.path == url + "r.weft"
        _compare(fa, fb)
        want = fa["depth"].read().data
    # small requests: the footer, catalog and pages are read separately, chunks one at a time
    log.clear()
    opts = {"tail": 64, "gap": 0, "max_request": 4096, "workers": 1, "cache": 0}
    with weft_rs.open(url + "r.weft", reader_options=opts) as f:
        _same(f["depth"].read().data, want)
        _same(f["depth"].read(window=(5, 40, 10, 50), year=2040).data, weft.open(d / "r.weft")["depth"].read(window=(5, 40, 10, 50), year=2040).data)
    small = len(log)
    assert all(r is not None and r.startswith("bytes=") for _, r in log)
    # merged and cached: one read takes fewer requests, and reading again takes none
    with weft_rs.open(url + "r.weft") as f:
        log.clear()
        _same(f["depth"].read().data, want)
        merged = len(log)
        _same(f["depth"].read().data, want)
        assert len(log) == merged < small
    with pytest.raises(ValueError):
        weft_rs.open(url + "r.weft", "a")
    with pytest.raises(ValueError):
        weft_rs.open(url + "r.weft", reader_options={"tial": 1})
    with pytest.raises(FileNotFoundError):
        weft_rs.open(url + "missing.weft")

    # a stream, and one cut off after its last commit (SPEC §7)
    g = weft.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 40.0], (40, 40))
    d1 = RNG.integers(0, 100, (2, 40, 40)).astype("int16")
    with weft.create(d / "s.weft", g, stream=True) as f:
        a = f.create_array("v", "int16", chunks=(1, 16, 16), fill_value=-1)
        a.append({"k": [1, 2]}, d1)
        f.flush()
        n = (d / "s.weft").stat().st_size
        a.append({"k": [3]}, d1[:1])
    (d / "cut.weft").write_bytes((d / "s.weft").read_bytes()[: n + 40])
    with weft_rs.open(url + "s.weft") as f:
        assert f["v"].catalog["k"].to_list() == [1, 2, 3]
    with weft_rs.open(url + "cut.weft") as f:
        _same(f["v"].read().data, d1)

    # an external grid at a URL, in a library, and a collection index whose members it names
    (d / "lib").mkdir()
    shutil.copy(grid_file, d / "lib" / "g.weft")
    fp = weft.open(grid_file).grid.fingerprint
    (d / "lib" / "weft-library.json").write_text(json.dumps({"weft_library": 1, "grids": [{"fingerprint": fp, "href": "g.weft"}]}))
    for i in range(2):
        _build_irregular(weft_rs, d / f"m{i}.weft", grid_file, "reference")
    with weft.open(d / "m0.weft", grids=grid_file) as f:
        want = f["v"].read().data
    for grids in [url + "lib/g.weft", url + "lib/", url + "lib/weft-library.json", weft_rs.Grids(url + "lib/")]:
        with weft_rs.open(url + "m0.weft", grids=grids) as f:
            _same(f["v"].read().data, want)
    weft.write_collection_index(d / "c.weftc", [d / "m0.weft", d / "m1.weft"], grids=grid_file)
    with weft.open_collection(d / "c.weftc", grids=grid_file) as ca, weft_rs.open_collection(url + "c.weftc", grids=url + "lib/") as cb:
        assert cb.members == [url + "m0.weft", url + "m1.weft"]
        _same(ca["v"].read().data, cb["v"].read().data)


def test_http_without_ranges(tmp_path):
    """A server that ignores Range sends the whole file, which is then read from memory."""
    import functools
    import http.server
    import threading

    _build_regular(weft_rs, tmp_path / "r.weft")
    handler = type("H", (http.server.SimpleHTTPRequestHandler,), {"log_message": lambda *a: None})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(handler, directory=str(tmp_path)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        with weft.open(tmp_path / "r.weft") as fa, weft_rs.open(f"http://127.0.0.1:{srv.server_address[1]}/r.weft") as fb:
            _compare(fa, fb)
    finally:
        srv.shutdown()


# --- crosswalks --------------------------------------------------------------------------------


def _boxes(x0, y0, size, nx, ny):
    return np.array([shapely.box(x0 + i * size, y0 + j * size, x0 + (i + 1) * size, y0 + (j + 1) * size)
                     for j in range(ny) for i in range(nx)], dtype=object)


def _grid_of(tmp_path, name, grid):
    p = tmp_path / f"{name}.weft"
    weft.write_grid(p, grid).close()
    return p


def _irregular_of(tmp_path, name, geoms):
    return _grid_of(tmp_path, name, weft.IrregularGrid.from_geometries(np.arange(len(geoms)) + 100, geoms, "EPSG:26915", min_cells=4))


def _projections(xa, xb, values, fill=None, reverse=False):
    """Every method gives the same bits in both implementations."""
    for method in weft.crosswalk.METHODS:
        _same(xa.project(values, method, fill=fill, reverse=reverse), xb.project(values, method, fill=fill, reverse=reverse))


@pytest.mark.parametrize("block", [None, 7])
def test_crosswalk_overlay(tmp_path, monkeypatch, block):
    if block:
        monkeypatch.setattr(weft.crosswalk, "PAIR_BLOCK", block)
    src = _boxes(0, 0, 100, 10, 8)
    src[[3, 17]] = None  # cells without geometry have no pairs
    sp, tp = _irregular_of(tmp_path, "src", src), _irregular_of(tmp_path, "tgt", _boxes(-40, 30, 330, 3, 3))
    xp = weft.write_crosswalk(tmp_path / "xw.weft", sp, tp)
    with weft.open_crosswalk(xp, grids=[sp, tp]) as xa:
        xb = weft_rs.Crosswalk(weft_rs._weft.open_crosswalk(str(xp), weft_rs.Grids(sp, tp)._native, block))
        assert xb.kind == "overlay" and xb.pixels is None
        assert xb.source.fingerprint == xa.source.fingerprint and xb.target.fingerprint == xa.target.fingerprint
        ta, tb = xa.table(), xb.table()
        assert tb.columns == ta.column_names
        for c in ta.column_names:
            _same(ta.column(c).to_numpy(), tb[c].to_numpy())
        n_src, n_tgt = xa.source.counts[0], xa.target.counts[0]
        values = RNG.integers(0, 5, (2, 3, n_src)).astype(float)
        values[0, 1, :20] = np.nan
        values[1, 0, 5:9] = -9
        _projections(xa, xb, values, fill=-9.0)
        _projections(xa, xb, values[0, 0])
        _projections(xa, xb, RNG.random((2, n_tgt)) * 7, reverse=True)
        _projections(xa, xb, RNG.integers(0, 4, (2, n_tgt)).astype("int32"), reverse=True)
        ints = RNG.integers(0, 4, n_src).astype("int16")
        _projections(xa, xb, ints)
        _projections(xa, xb, ints, fill=-1)
        with pytest.raises(ValueError):
            xb.project(np.ones(5))
        with pytest.raises(ValueError):
            xb.project(np.ones(n_src), "median")
    with pytest.raises(weft_rs.GridNotFound):
        weft_rs.open_crosswalk(xp, grids=[sp])
    with pytest.raises(weft_rs.FormatError):
        weft_rs.open_crosswalk(sp)


def test_crosswalk_zones(tmp_path):
    mask = np.ones((30, 40), bool)
    mask[:3, :5] = False
    sp = _grid_of(tmp_path, "r", weft.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40), mask=mask, levels=1))
    geoms = np.array([shapely.box(-20, 95, 105, 260), shapely.box(105, 95, 250, 260),
                      shapely.Polygon([(150, 20), (390, 20), (390, 200)]), shapely.box(0, 0, 60, 60), None], dtype=object)
    tp = _irregular_of(tmp_path, "zones", geoms)
    xp = weft.write_crosswalk(tmp_path / "z.weft", sp, tp, chunks=(8, 16))  # several blocks of chunk rows
    with weft.open_crosswalk(xp, grids=[sp, tp]) as xa, weft_rs.open_crosswalk(xp, grids=[sp, tp]) as xb:
        assert xb.kind == "zones"
        _same(xa.pixels, xb.pixels)
        values = RNG.integers(0, 6, (3, 30, 40)).astype("float32")
        values[1, 10:20] = np.nan
        _projections(xa, xb, values)
        _projections(xa, xb, np.nan_to_num(values).astype("uint8"), fill=3)
        _projections(xa, xb, RNG.integers(1, 9, (2, len(geoms))).astype(float), reverse=True)
        _projections(xa, xb, RNG.random(len(geoms)), reverse=True)
        with pytest.raises(ValueError):
            xb.table()
        # a selection of all level-0 cells
        with weft_rs.open(sp) as f:
            f2 = weft_rs.create(tmp_path / "v.weft", grid_file=f)
            with f2:
                f2.create_array("v", "float32", chunks=(1, 30, 40), fill_value=-1.0).append({"k": [1]}, values[:1])
        with weft_rs.open(tmp_path / "v.weft", grids=[sp]) as f, weft.open(tmp_path / "v.weft", grids=[sp]) as g:
            _same(xa.project(g["v"].read(), "max"), xb.project(f["v"].read(), "max"))
            with pytest.raises(ValueError):
                xb.project(f["v"].read(window=(1, 5, 0, 40)))


@pytest.mark.parametrize("target", [([40, 0, 0, 0, -40, 240], (6, 3)), ([25, 0, 5, 0, -25, 233], (9, 5))])
@pytest.mark.parametrize("block", [None, 7])
def test_crosswalk_resample(tmp_path, monkeypatch, target, block):
    if block:
        monkeypatch.setattr(weft.crosswalk, "PAIR_BLOCK", block)
    mask = np.ones((24, 12), bool)
    mask[5:9, 2:7] = False
    sp = _grid_of(tmp_path, "s", weft.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 240], (24, 12), mask=mask, levels=1))
    tmask = np.ones(target[1], bool)
    tmask[0, 0] = False
    tp = _grid_of(tmp_path, "t", weft.RegularGrid("EPSG:26915", *target, mask=tmask, levels=0))
    with weft.open(sp) as sa, weft.open(tp) as ta, weft_rs.open(sp) as sb, weft_rs.open(tp) as tb:
        xa = weft.Crosswalk.resample(sa.grid, ta.grid)
        xb = weft_rs.Crosswalk(weft_rs._weft.resample(sb._native, tb._native, True, block))
        assert weft_rs.Crosswalk.resample(sb.grid, tb).kind == "resample"
        values = RNG.random((2, 24, 12)) * 4
        values[0, 0, :] = -1
        _projections(xa, xb, values, fill=-1)
        _projections(xa, xb, RNG.integers(0, 4, (2, *target[1])).astype("int64"), reverse=True)
        other = weft_rs.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (2, 2))
        with weft_rs.create(tmp_path / "w.weft", other) as w, pytest.raises(ValueError):
            weft_rs.Crosswalk.resample(sb, w)


# --- libraries ---------------------------------------------------------------------------------


def _drop_updated(v):
    if isinstance(v, dict):
        return {k: _drop_updated(x) for k, x in v.items() if k != "updated"}
    if isinstance(v, list):
        return [_drop_updated(x) for x in v]
    return v


def _library_dir(d, grid_file):
    """A directory with each kind of thing a library lists."""
    shutil.copy(grid_file, d / "g.grid.weft")
    _build_regular(weft, d / "regular.weft")
    for how in ("embed", "reference", "subset"):
        _build_irregular(weft, d / f"{how}.weft", d / "g.grid.weft", how)
    (d / "coll").mkdir()
    for i in range(2):
        _build_irregular(weft, d / "coll" / f"m{i}.weft", d / "g.grid.weft", "reference")
    weft.write_collection_index(d / "coll" / "v.weftc", sorted((d / "coll").glob("m*.weft")), grids=d / "g.grid.weft")
    tgt = _boxes(0, 0, 2500, 2, 2)
    weft.write_grid(d / "zones.weft", weft.IrregularGrid.from_geometries(np.arange(4), tgt, "EPSG:26915")).close()
    weft.write_crosswalk(d / "xw.weft", d / "g.grid.weft", d / "zones.weft", attrs={"title": "to zones"})
    (d / "junk.weft").write_bytes(b"not a weft file")
    (d / "kid").mkdir()
    weft.write_grid(d / "kid" / "r.weft", weft.RegularGrid("EPSG:26915", [5, 0, 0, 0, -5, 100], (20, 20))).close()
    weft.write_library(d / "kid", title="Kid")


def test_library_build(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    kw = {"title": "Lib", "description": "Everything", "attrs": {"owner": "x"}}
    a, b = weft.build_library(tmp_path, **kw), weft_rs.build_library(tmp_path, **kw)
    ea, eb = a.pop("skipped"), b.pop("skipped")
    assert [s["href"] for s in ea] == [s["href"] for s in eb] == ["junk.weft"]
    assert _drop_updated(a) == _drop_updated(b)
    assert {d["href"] for d in b["datasets"]} == {"regular.weft", "embed.weft", "reference.weft", "subset.weft", "coll/v.weftc"}
    assert all(g["bbox_wgs84"] for g in b["grids"])
    a1, b1 = weft.build_library(tmp_path, max_distinct=1), weft_rs.build_library(tmp_path, max_distinct=1)
    a1.pop("skipped"), b1.pop("skipped")
    assert _drop_updated(a1) == _drop_updated(b1)


def test_library_read(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    path = weft_rs.write_library(tmp_path, title="Lib")
    assert path == str(tmp_path / "weft-library.json")
    text = (tmp_path / "weft-library.json").read_text()
    assert text.startswith('{\n "weft_library": 1,\n "updated": "') and text.endswith("}\n")
    la, lb = weft.open_library(tmp_path), weft_rs.open_library(tmp_path)
    assert lb.location == la.location and lb.title == "Lib"
    assert lb.datasets == la.datasets and lb.grids == la.grids and lb.crosswalks == la.crosswalks and lb.children == la.children
    fp = lb.dataset("reference.weft")["grid"]
    assert lb.crosswalks_for(fp) == la.crosswalks_for(fp) and len(lb.crosswalks_for(fp)) == 1
    kid_fp = lb.children[0]["grids"][0]
    assert lb.grid_href(kid_fp) == la.grid_href(kid_fp) == str(tmp_path / "kid" / "r.weft")
    assert lb.grid_href("sha256:none") is None
    assert [x.title for x in lb.walk()] == [x.title for x in la.walk()] == ["Lib", "Kid"]
    with lb.open("reference.weft") as f:
        assert f.grid.fingerprint == fp
    with lb.open_collection("coll/v.weftc") as c:
        assert c["v"].read().data.shape[0] == 4
    with lb.open_crosswalk(lb.crosswalks[0]) as x:
        assert x.kind == "overlay"
    with weft_rs.open(tmp_path / "reference.weft", grids=lb) as f:
        assert f.grid.fingerprint == fp
    assert lb.stale() == la.stale() == []
    with weft.open(tmp_path / "regular.weft", "a") as f:
        f["cls"].append({"run": [9]})
    (tmp_path / "embed.weft").unlink()
    assert [r["href"] for r in lb.stale()] == [r["href"] for r in la.stale()] == ["embed.weft", "regular.weft", "regular.weft"]
    with pytest.raises(weft_rs.FormatError):
        (tmp_path / "x.json").write_text('{"title": "no"}')
        weft_rs.open_library(tmp_path / "x.json")


def test_library_http(http_dir, grid_file):
    d, url, _ = http_dir
    _library_dir(d, grid_file)
    weft_rs.write_library(d, title="Lib")
    lb, la = weft_rs.open_library(url + "/"), weft.open_library(url + "/")
    assert lb.location == la.location == url + "/weft-library.json"
    assert [x.title for x in lb.walk()] == ["Lib", "Kid"]
    assert lb.grid_href(lb.children[0]["grids"][0]) == url + "/kid/r.weft"
    with lb.open("subset.weft") as f, weft.open(d / "subset.weft", grids=grid_file) as g:
        _same(g["v"].read().data, f["v"].read().data)
    assert lb.stale() == la.stale() == []
