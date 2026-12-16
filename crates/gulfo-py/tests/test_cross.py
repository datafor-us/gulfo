"""gulfo against the reference implementation (``gulfo_reference``): files written by either must read
the same with both, and the Python API must behave the same."""

import datetime as dt
import io
import json
import math
import os
import shutil

import gulfo
import gulfo.stream
import gulfo_reference
import numpy as np
import polars as pl
import pytest
import shapely

RNG = np.random.default_rng(7)
MODS = {"py": gulfo_reference, "rs": gulfo}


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
    p = tmp_path / "r.gulfo"
    _build_regular(MODS[writer], p)
    with gulfo_reference.open(p) as fa, gulfo.open(p) as fb:
        _compare(fa, fb)
        assert fb["depth"].attrs == {"units": "m"} and fb.attrs == {**ATTRS, "edited": True}


def _identical(a, b):
    """The Rust writer writes the same bytes as the reference implementation."""
    ba, bb = a.read_bytes(), b.read_bytes()
    assert len(ba) == len(bb) and ba == bb, f"{a.name} and {b.name} differ from byte {next(i for i, (x, y) in enumerate(zip(ba, bb)) if x != y) if len(ba) == len(bb) else min(len(ba), len(bb))}"


def test_regular_writers_agree(tmp_path):
    for k, mod in MODS.items():
        _build_regular(mod, tmp_path / f"{k}.gulfo")
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")
    with gulfo_reference.open(tmp_path / "py.gulfo") as fa, gulfo.open(tmp_path / "rs.gulfo") as fb:
        _compare(fa, fb)


@pytest.mark.parametrize("stream", [False, True])
def test_new_file_writers_agree(tmp_path, stream):
    """One session, grid-only files and streams."""
    for k, mod in MODS.items():
        mod.write_grid(tmp_path / f"{k}.grid.gulfo", _regular_grid(mod)).close()
        with mod.create(tmp_path / f"{k}.gulfo", _regular_grid(mod), attrs=ATTRS, stream=stream) as f:
            a = f.create_array("v", "int16", chunks=(1, 32, 32), fill_value=-1, overview="max")
            a.append({"run": [1, 2]}, np.arange(2 * 70 * 90, dtype=np.int16).reshape(2, 70, 90))
    _identical(tmp_path / "py.grid.gulfo", tmp_path / "rs.grid.gulfo")
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")


def test_selections(tmp_path):
    p = tmp_path / "r.gulfo"
    _build_regular(gulfo_reference, p)
    with gulfo_reference.open(p) as fa, gulfo.open(p) as fb:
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
        # into out's memory, overwriting what it held, fill included (entry 3 has no chunks)
        for kw in [{}, {"entries": [2, 0], "year": (2035, 2060)}, {"window": (3, 4, 5, 7)}, {"level": 1}]:
            want = fa["depth"].read(**kw).data
            for out in (np.full(want.shape, 7, np.float32), np.full(want.shape[::-1], 7, np.float32).T):
                assert fb["depth"].read(**kw, out=out).data is out
                _same(want, out)
        with pytest.raises(ValueError, match="out must have"):
            fb["depth"].read(out=np.empty(3, np.float32))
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
    p = tmp_path / "r.gulfo"
    _build_regular(gulfo_reference, p)
    rng = np.random.default_rng(7)
    with gulfo_reference.open(p) as fa, gulfo.open(p) as fb:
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
        _build_regular(gulfo_reference, tmp_path / f"{k}.gulfo")
        r = mod.compact(tmp_path / f"{k}.gulfo", tmp_path / f"{k}.c.gulfo", merge=merge)
        assert set(r) == {"size_before", "size_after", "rewritten"}
    _identical(tmp_path / "py.c.gulfo", tmp_path / "rs.c.gulfo")
    for k, mod in MODS.items():  # in place
        mod.compact(tmp_path / f"{k}.gulfo", merge=merge)
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")
    with gulfo_reference.open(tmp_path / "py.c.gulfo") as fa, gulfo.open(tmp_path / "rs.c.gulfo") as fb:
        _compare(fa, fb)
    with gulfo_reference.open(tmp_path / "rs.c.gulfo") as fa, gulfo.open(tmp_path / "py.gulfo") as fb:
        _compare(fa, fb)


def test_errors(tmp_path):
    with pytest.raises(gulfo.FormatError):
        (tmp_path / "x.gulfo").write_bytes(b"not a Gulfo file at all" * 10)
        gulfo.open(tmp_path / "x.gulfo")
    with pytest.raises(ValueError):
        gulfo.create(tmp_path / "y.gulfo")
    p = tmp_path / "r.gulfo"
    _build_regular(gulfo, p)
    with gulfo.open(p) as f, pytest.raises(OSError):
        f.create_array("z", "int8", chunks=(1, 8, 8))
    f = gulfo.open(p)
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
    p = tmp_path_factory.mktemp("grid") / "g.grid.gulfo"
    gulfo_reference.write_grid(p, gulfo_reference.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=16)).close()
    return p


def _build_irregular(mod, path, grid_file, how):
    g = gulfo_reference.open(grid_file).grid
    if how == "embed":
        f = mod.create(path, g if mod is gulfo_reference else grid_file)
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
    p = tmp_path / "i.gulfo"
    _build_irregular(MODS[writer], p, grid_file, how)
    grids = None if how == "embed" else [grid_file]
    with gulfo_reference.open(p, grids=grids) as fa, gulfo.open(p, grids=grids) as fb:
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
        _build_irregular(mod, tmp_path / f"{k}.gulfo", grid_file, how)
        mod.compact(tmp_path / f"{k}.gulfo", tmp_path / f"{k}.c.gulfo", grids=grids)
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")
    _identical(tmp_path / "py.c.gulfo", tmp_path / "rs.c.gulfo")
    with gulfo_reference.open(tmp_path / "py.gulfo", grids=grids) as fa, gulfo.open(tmp_path / "rs.gulfo", grids=grids) as fb:
        _compare(fa, fb)


def test_append_compaction_writers_agree(tmp_path):
    """Compaction on close of an append session (compact_threshold and merge_full)."""
    for k, mod in MODS.items():
        p = tmp_path / f"{k}.gulfo"
        _build_regular(mod, p)
        with mod.open(p, "a", compact_threshold=1.01, merge_full=True) as f:
            f["depth"].write(np.full((1, 1, 32, 32), 1.5, np.float32), entry=2, year=0)
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")


def test_collection(tmp_path, grid_file):
    paths = []
    for i in range(2):
        p = tmp_path / f"m{i}.gulfo"
        _build_irregular(gulfo, p, grid_file, "reference")
        paths.append(p)
    with gulfo_reference.open_collection(paths, grids=[grid_file]) as ca, gulfo.open_collection(paths, grids=[grid_file]) as cb:
        x, y = ca["v"].read(), cb["v"].read()
        _same(x.data, y.data)
        assert x.catalog.equals(y.catalog)
        _same(ca["v"].read(entries=[3, 0], level=1).data, cb["v"].read(entries=[3, 0], level=1).data)
        _frames(ca["v"].members(), cb["v"].members())
        _frames(ca["v"].members([3, 0]), cb["v"].members([3, 0]))


@pytest.mark.parametrize("build", ["regular", "irregular"])
def test_collection_index(tmp_path, grid_file, build):
    """Both write the same collection index, from a member list or glob pattern."""
    (tmp_path / "m").mkdir()
    (tmp_path / "i").mkdir()
    paths = [tmp_path / "m" / f"m{i}.gulfo" for i in range(3)]
    for p in paths:
        if build == "regular":
            _build_regular(gulfo, p)
        else:
            _build_irregular(gulfo, p, grid_file, "reference")
    grids = None if build == "regular" else [grid_file]
    pattern = str(tmp_path / "m" / "m*.gulfo")
    for k, mod in MODS.items():
        man = mod.write_collection_index(tmp_path / "i" / f"{k}.gulfoc", paths, grids=grids)
        assert man["collection"]["members"][0]["path"] == "../m/m0.gulfo"
    assert gulfo.write_collection_index(tmp_path / "i" / "x.gulfoc", paths, grids=grids) == \
        gulfo_reference.write_collection_index(tmp_path / "i" / "y.gulfoc", paths, grids=grids)
    _identical(tmp_path / "i" / "py.gulfoc", tmp_path / "i" / "rs.gulfoc")
    for src in [tmp_path / "i" / "rs.gulfoc", pattern, paths]:
        with gulfo_reference.open_collection(src, grids=grids) as ca, gulfo.open_collection(src, grids=grids) as cb:
            assert sorted(ca.arrays) == sorted(cb.arrays)
            for name in ca.arrays:
                x, y = ca[name], cb[name]
                assert x.catalog.equals(y.catalog)
                _same(x.read().data, y.read().data)
                ma, mb = x.members(), y.members()
                _same(ma["entry"].to_numpy(), mb["entry"].to_numpy())
                _same(ma["member_entry"].to_numpy(), mb["member_entry"].to_numpy())
                assert [os.path.normpath(p) for p in ma["path"]] == [os.path.normpath(p) for p in mb["path"]]
    with pytest.raises(FileNotFoundError):
        gulfo.open_collection(str(tmp_path / "m" / "none*.gulfo"))


def test_cell_lookups_read_few_columns(tmp_path, grid_file):
    """Reads by cell ids or bbox decode only the cells-table columns they need, and agree
    with the reference implementation and with the whole table."""
    _build_irregular(gulfo, tmp_path / "i.gulfo", grid_file, "reference")
    with gulfo_reference.open(tmp_path / "i.gulfo", grids=grid_file) as fa, gulfo.open(tmp_path / "i.gulfo", grids=grid_file) as fb:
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
    shutil.copy(grid_file, d / "g.gulfo")
    for how in ("reference", "subset"):
        _build_irregular(gulfo, tmp_path / f"{how}.gulfo", grid_file, how)
    fp = gulfo_reference.open(grid_file).grid.fingerprint
    with gulfo_reference.open(tmp_path / "reference.gulfo", grids=grid_file) as f:
        want = f["v"].read().data
    with pytest.raises(gulfo.GridNotFound):
        gulfo.open(tmp_path / "reference.gulfo")
    with gulfo.open(grid_file) as gf:
        calls = []
        for src in [grid_file, str(d), {fp: grid_file}, {fp: gf.grid}, gf, gf.grid, lambda k: calls.append(k) or grid_file,
                    gulfo.Grids(tmp_path, d), [tmp_path / "subset.gulfo", d]]:
            with gulfo.open(tmp_path / "reference.gulfo", grids=src) as f:
                assert f.grid.fingerprint == fp
                _same(f["v"].read().data, want)
        assert calls == [fp]

    calls = []
    grids = gulfo.Grids(lambda k: calls.append(k) or grid_file)
    for name in ["reference", "subset", "reference"]:
        with gulfo.open(tmp_path / f"{name}.gulfo", grids=grids) as f:
            f["v"].read()
    with gulfo.open_collection([tmp_path / "reference.gulfo"], grids=grids) as c:
        _same(c["v"].read().data, want)
    gulfo.compact(tmp_path / "reference.gulfo", tmp_path / "c.gulfo", grids=grids)
    assert calls == [fp] and grids.cached == [fp]
    g = grids.resolve(fp)
    assert g.fingerprint == fp and np.array_equal(g.ids(), gulfo_reference.open(grid_file).grid.ids())
    gulfo.create(tmp_path / "new.gulfo", grid_file=g).close()  # a resolved grid can be referenced
    with gulfo.open(tmp_path / "new.gulfo", grids=grids) as f:
        assert f.grid.fingerprint == fp

    added = gulfo.Grids()
    with gulfo.open(tmp_path / "subset.gulfo", grids=grids) as f:
        added.add(f)  # a file on a subset adds its full grid
    with gulfo.open(tmp_path / "reference.gulfo", grids=added) as f:
        _same(f["v"].read().data, want)

    # another grid: skipped when given by path, an error when named for the fingerprint
    gulfo.write_grid(tmp_path / "other.gulfo", _regular_grid(gulfo)).close()
    with pytest.raises(gulfo.GridNotFound):
        gulfo.open(tmp_path / "reference.gulfo", grids=tmp_path / "other.gulfo")
    for src in [{fp: tmp_path / "other.gulfo"}, lambda k: tmp_path / "other.gulfo", {fp: gulfo.open(tmp_path / "other.gulfo").grid}]:
        with pytest.raises(gulfo.FormatError):
            gulfo.open(tmp_path / "reference.gulfo", grids=src)

    def fails(k):
        raise KeyError(k)

    with pytest.raises(KeyError):  # a lookup's own exception comes through
        gulfo.open(tmp_path / "reference.gulfo", grids=fails)
    with pytest.raises(TypeError):
        gulfo.Grids(42)


def test_create_on_referenced_grid(tmp_path, grid_file):
    """``grid_file=`` an open file's grid that the file itself references: the grid resolved
    when the file was opened is used, as when serving a subset of a stored array."""
    for k, mod in MODS.items():
        _build_irregular(mod, tmp_path / f"{k}.src.gulfo", grid_file, "reference")
        with mod.open(tmp_path / f"{k}.src.gulfo", grids=[grid_file]) as f:
            g = f["v"].grid
            mod.create(tmp_path / f"{k}.ref.gulfo", grid_file=g).close()
            mod.create(tmp_path / f"{k}.sub.gulfo", grid_file=g, cells=g.ids()[:5]).close()
    _identical(tmp_path / "py.ref.gulfo", tmp_path / "rs.ref.gulfo")
    _identical(tmp_path / "py.sub.gulfo", tmp_path / "rs.sub.gulfo")


def test_workers_do_not_change_output(tmp_path, monkeypatch):
    """Chunks are encoded and decoded on threads; the bytes and the values don't depend on
    how many, or on the memory budget (``max_memory=1``: one chunk at a time)."""
    real = gulfo.create
    runs = {"w1": (1, None), "w3": (3, None), "w8": (8, None), "m1": (8, 1), "m200k": (8, 200_000)}
    for k, (n, mm) in runs.items():
        monkeypatch.setattr(gulfo, "create", lambda *a, n=n, mm=mm, **kw: real(*a, **kw, workers=n, max_memory=mm))
        p = tmp_path / f"{k}.gulfo"
        _build_regular(gulfo, p)
        gulfo.compact(p, tmp_path / f"{k}.c.gulfo", workers=n, max_memory=mm)
    for k in list(runs)[1:]:
        _identical(tmp_path / "w1.gulfo", tmp_path / f"{k}.gulfo")
        _identical(tmp_path / "w1.c.gulfo", tmp_path / f"{k}.c.gulfo")
    with gulfo.open(tmp_path / "w1.gulfo", workers=1) as fa, gulfo.open(tmp_path / "w1.gulfo", workers=8) as fb, \
            gulfo.open(tmp_path / "w1.gulfo", max_memory=1) as fc:
        assert fc.max_memory == 1 and fb.workers == 8
        for name in fa.arrays:
            np.testing.assert_array_equal(fa[name].read().data, fb[name].read().data)
            np.testing.assert_array_equal(fa[name].read().data, fc[name].read().data)


# --- remote ------------------------------------------------------------------------------------


@pytest.fixture
def http_dir(tmp_path):
    """A local server for ``tmp_path`` that honours Range requests, and its request log."""
    import importlib.util
    import pathlib
    spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parents[3] / "reference" / "tests" / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    log = []
    srv, url = mod.serve(str(tmp_path), log=log)
    yield tmp_path, url, log
    srv.shutdown()


def test_http(http_dir, grid_file):
    """Files, external grids, libraries and collection indexes read over HTTP as locally."""
    d, url, log = http_dir
    _build_regular(gulfo, d / "r.gulfo")
    log.clear()
    with gulfo_reference.open(d / "r.gulfo") as fa, gulfo.open(url + "r.gulfo") as fb:
        assert len(log) == 1  # the tail read on open holds the metadata
        assert fb.path == url + "r.gulfo"
        _compare(fa, fb)
        want = fa["depth"].read().data
    # small requests: the footer, catalog and pages are read separately, chunks one at a time
    log.clear()
    opts = {"tail": 64, "gap": 0, "max_request": 4096, "workers": 1, "cache": 0}
    with gulfo.open(url + "r.gulfo", reader_options=opts) as f:
        _same(f["depth"].read().data, want)
        _same(f["depth"].read(window=(5, 40, 10, 50), year=2040).data, gulfo_reference.open(d / "r.gulfo")["depth"].read(window=(5, 40, 10, 50), year=2040).data)
        st = f.io_stats
    small = len(log)
    assert st["requests"] == small and st["reads"] >= small and st["bytes"] > 0
    assert f.io_stats == {}  # closed
    assert all(r is not None and r.startswith("bytes=") for _, r in log)
    # merged and cached: one read takes fewer requests, and reading again takes none
    with gulfo.open(url + "r.gulfo") as f:
        log.clear()
        _same(f["depth"].read().data, want)
        merged = len(log)
        _same(f["depth"].read().data, want)
        assert len(log) == merged < small
        assert f.io_stats["requests"] == merged + 1  # and the tail read on open
    # a memory budget shrinks the cache (here to nothing): reading again requests again
    with gulfo.open(url + "r.gulfo", max_memory=1) as f:
        _same(f["depth"].read().data, want)
        log.clear()
        _same(f["depth"].read().data, want)
        assert len(log) >= merged
    # a box inside one chunk with a chunk record and slice records: one merged read for them
    g = gulfo_reference.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 40.0], (40, 40))
    with gulfo_reference.create(d / "b.gulfo", g) as f:
        a = f.create_array("v", "int16", chunks=(1, 32, 32), fill_value=-1)
        a.append({"k": [1]}, RNG.integers(0, 100, (1, 40, 40)).astype("int16"))
        a.write(np.full((1, 4, 6), 7, np.int16), entry=0, window_origin=(3, 5))
        a.write(np.full((1, 5, 2), 9, np.int16), entry=0, window_origin=(5, 8))
    with gulfo_reference.open(d / "b.gulfo") as fa, gulfo.open(url + "b.gulfo", reader_options={"tail": 64, "cache": 0}) as fb:
        _same(fb["v"].read(window=(35, 40, 35, 40)).data, fa["v"].read(window=(35, 40, 35, 40)).data)  # reads the pages
        for w in ((2, 12, 4, 14), (6, 7, 8, 9), (0, 32, 0, 32)):
            log.clear()
            _same(fb["v"].read(window=w).data, fa["v"].read(window=w).data)
            assert len(log) == 1, log
    with pytest.raises(ValueError):
        gulfo.open(url + "r.gulfo", "a")
    with pytest.raises(ValueError):
        gulfo.open(url + "r.gulfo", reader_options={"tial": 1})
    with pytest.raises(FileNotFoundError):
        gulfo.open(url + "missing.gulfo")

    # a stream, and one cut off after its last commit (SPEC §7)
    g = gulfo_reference.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 40.0], (40, 40))
    d1 = RNG.integers(0, 100, (2, 40, 40)).astype("int16")
    with gulfo_reference.create(d / "s.gulfo", g, stream=True) as f:
        a = f.create_array("v", "int16", chunks=(1, 16, 16), fill_value=-1)
        a.append({"k": [1, 2]}, d1)
        f.flush()
        n = (d / "s.gulfo").stat().st_size
        a.append({"k": [3]}, d1[:1])
    (d / "cut.gulfo").write_bytes((d / "s.gulfo").read_bytes()[: n + 40])
    with gulfo.open(url + "s.gulfo") as f:
        assert f["v"].catalog["k"].to_list() == [1, 2, 3]
    with gulfo.open(url + "cut.gulfo") as f:
        _same(f["v"].read().data, d1)

    # an external grid at a URL, in a library, and a collection index whose members it names
    (d / "lib").mkdir()
    shutil.copy(grid_file, d / "lib" / "g.gulfo")
    fp = gulfo_reference.open(grid_file).grid.fingerprint
    (d / "lib" / "gulfo-library.json").write_text(json.dumps({"gulfo_library": 1, "grids": [{"fingerprint": fp, "href": "g.gulfo"}]}))
    for i in range(2):
        _build_irregular(gulfo, d / f"m{i}.gulfo", grid_file, "reference")
    with gulfo_reference.open(d / "m0.gulfo", grids=grid_file) as f:
        want = f["v"].read().data
    for grids in [url + "lib/g.gulfo", url + "lib/", url + "lib/gulfo-library.json", gulfo.Grids(url + "lib/")]:
        with gulfo.open(url + "m0.gulfo", grids=grids) as f:
            _same(f["v"].read().data, want)
    gulfo_reference.write_collection_index(d / "c.gulfoc", [d / "m0.gulfo", d / "m1.gulfo"], grids=grid_file)
    with gulfo_reference.open_collection(d / "c.gulfoc", grids=grid_file) as ca, gulfo.open_collection(url + "c.gulfoc", grids=url + "lib/") as cb:
        assert cb.members == [url + "m0.gulfo", url + "m1.gulfo"]
        assert cb.io_stats == {"files_open": 0, "reads": 0, "requests": 0, "bytes": 0}
        log.clear()
        _same(ca["v"].read().data, cb["v"].read().data)
        default = sum(p.startswith("/m") for p, _ in log)
        st = cb.io_stats
        assert st["files_open"] == 2 and st["requests"] == default and st["bytes"] > 0

    # reader_options reach the index and each member: with a tiny tail, opens take more requests
    def member_requests(c):  # requests to read the members, opens included
        n = sum(p.startswith("/m") for p, _ in log)
        assert c.io_stats["requests"] == n  # members given directly were opened already
        c["v"].read()
        assert c.io_stats["requests"] == sum(p.startswith("/m") for p, _ in log)
        return c.io_stats["requests"]

    for members in [url + "c.gulfoc", [url + "m0.gulfo", url + "m1.gulfo"]]:
        log.clear()
        with gulfo.open_collection(members, grids=url + "lib/", reader_options=opts) as c:
            if isinstance(members, str):
                assert sum(p == "/c.gulfoc" for p, _ in log) > 1  # the index too
            small = member_requests(c)
        log.clear()
        with gulfo.open_collection(members, grids=url + "lib/") as c:
            assert member_requests(c) < small
    with pytest.raises(ValueError):
        gulfo.open_collection(url + "c.gulfoc", reader_options={"tial": 1})


def test_io_stats_local(tmp_path):
    _build_regular(gulfo, tmp_path / "r.gulfo")
    with gulfo.open(tmp_path / "r.gulfo") as f:
        before = f.io_stats
        f["depth"].read()
        after = f.io_stats
    assert 0 < before["requests"] < after["requests"] == after["reads"]
    assert after["bytes"] <= (tmp_path / "r.gulfo").stat().st_size * 2
    with gulfo.open_collection([tmp_path / "r.gulfo"]) as c:
        assert c.io_stats["files_open"] == 1  # members are opened to check them


def test_http_without_ranges(tmp_path):
    """A server that ignores Range sends the whole file, which is then read from memory."""
    import functools
    import http.server
    import threading

    _build_regular(gulfo, tmp_path / "r.gulfo")
    handler = type("H", (http.server.SimpleHTTPRequestHandler,), {"log_message": lambda *a: None})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(handler, directory=str(tmp_path)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        with gulfo_reference.open(tmp_path / "r.gulfo") as fa, gulfo.open(f"http://127.0.0.1:{srv.server_address[1]}/r.gulfo") as fb:
            _compare(fa, fb)
    finally:
        srv.shutdown()


# --- crosswalks --------------------------------------------------------------------------------


def _boxes(x0, y0, size, nx, ny):
    return np.array([shapely.box(x0 + i * size, y0 + j * size, x0 + (i + 1) * size, y0 + (j + 1) * size)
                     for j in range(ny) for i in range(nx)], dtype=object)


def _grid_of(tmp_path, name, grid):
    p = tmp_path / f"{name}.gulfo"
    gulfo_reference.write_grid(p, grid).close()
    return p


def _irregular_of(tmp_path, name, geoms):
    return _grid_of(tmp_path, name, gulfo_reference.IrregularGrid.from_geometries(np.arange(len(geoms)) + 100, geoms, "EPSG:26915", min_cells=4))


def _projections(xa, xb, values, fill=None, reverse=False):
    """Every method gives the same bits in both implementations."""
    for method in gulfo_reference.crosswalk.METHODS:
        _same(xa.project(values, method, fill=fill, reverse=reverse), xb.project(values, method, fill=fill, reverse=reverse))


@pytest.mark.parametrize("block", [None, 7])
def test_crosswalk_overlay(tmp_path, monkeypatch, block):
    if block:
        monkeypatch.setattr(gulfo_reference.crosswalk, "PAIR_BLOCK", block)
    src = _boxes(0, 0, 100, 10, 8)
    src[[3, 17]] = None  # cells without geometry have no pairs
    sp, tp = _irregular_of(tmp_path, "src", src), _irregular_of(tmp_path, "tgt", _boxes(-40, 30, 330, 3, 3))
    xp = gulfo_reference.write_crosswalk(tmp_path / "xw.gulfo", sp, tp)
    with gulfo_reference.open_crosswalk(xp, grids=[sp, tp]) as xa:
        xb = gulfo.Crosswalk(gulfo._gulfo.open_crosswalk(str(xp), gulfo.Grids(sp, tp)._native, block))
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
    with pytest.raises(gulfo.GridNotFound):
        gulfo.open_crosswalk(xp, grids=[sp])
    with pytest.raises(gulfo.FormatError):
        gulfo.open_crosswalk(sp)


def test_crosswalk_zones(tmp_path):
    mask = np.ones((30, 40), bool)
    mask[:3, :5] = False
    sp = _grid_of(tmp_path, "r", gulfo_reference.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40), mask=mask, levels=1))
    geoms = np.array([shapely.box(-20, 95, 105, 260), shapely.box(105, 95, 250, 260),
                      shapely.Polygon([(150, 20), (390, 20), (390, 200)]), shapely.box(0, 0, 60, 60), None], dtype=object)
    tp = _irregular_of(tmp_path, "zones", geoms)
    xp = gulfo_reference.write_crosswalk(tmp_path / "z.gulfo", sp, tp, chunks=(8, 16))  # several blocks of chunk rows
    with gulfo_reference.open_crosswalk(xp, grids=[sp, tp]) as xa, gulfo.open_crosswalk(xp, grids=[sp, tp]) as xb:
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
        with gulfo.open(sp) as f:
            f2 = gulfo.create(tmp_path / "v.gulfo", grid_file=f)
            with f2:
                f2.create_array("v", "float32", chunks=(1, 30, 40), fill_value=-1.0).append({"k": [1]}, values[:1])
        with gulfo.open(tmp_path / "v.gulfo", grids=[sp]) as f, gulfo_reference.open(tmp_path / "v.gulfo", grids=[sp]) as g:
            _same(xa.project(g["v"].read(), "max"), xb.project(f["v"].read(), "max"))
            with pytest.raises(ValueError):
                xb.project(f["v"].read(window=(1, 5, 0, 40)))


@pytest.mark.parametrize("target", [([40, 0, 0, 0, -40, 240], (6, 3)), ([25, 0, 5, 0, -25, 233], (9, 5))])
@pytest.mark.parametrize("block", [None, 7])
def test_crosswalk_resample(tmp_path, monkeypatch, target, block):
    if block:
        monkeypatch.setattr(gulfo_reference.crosswalk, "PAIR_BLOCK", block)
    mask = np.ones((24, 12), bool)
    mask[5:9, 2:7] = False
    sp = _grid_of(tmp_path, "s", gulfo_reference.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 240], (24, 12), mask=mask, levels=1))
    tmask = np.ones(target[1], bool)
    tmask[0, 0] = False
    tp = _grid_of(tmp_path, "t", gulfo_reference.RegularGrid("EPSG:26915", *target, mask=tmask, levels=0))
    with gulfo_reference.open(sp) as sa, gulfo_reference.open(tp) as ta, gulfo.open(sp) as sb, gulfo.open(tp) as tb:
        xa = gulfo_reference.Crosswalk.resample(sa.grid, ta.grid)
        xb = gulfo.Crosswalk(gulfo._gulfo.resample(sb._native, tb._native, True, block))
        assert gulfo.Crosswalk.resample(sb.grid, tb).kind == "resample"
        values = RNG.random((2, 24, 12)) * 4
        values[0, 0, :] = -1
        _projections(xa, xb, values, fill=-1)
        _projections(xa, xb, RNG.integers(0, 4, (2, *target[1])).astype("int64"), reverse=True)
        other = gulfo.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (2, 2))
        with gulfo.create(tmp_path / "w.gulfo", other) as w, pytest.raises(ValueError):
            gulfo.Crosswalk.resample(sb, w)


def _coverage_with_multipart():
    """A topology grid's cells: boxes, one of them in two parts, one without geometry."""
    g = _boxes(0, 0, 100, 6, 5)
    g[7] = shapely.union(g[7], g[29])
    g[29] = None
    return g


def _wkb(geoms):
    return [None if g is None else shapely.to_wkb(g) for g in geoms]


@pytest.mark.parametrize("encoding", ["topology", "polygons"])
def test_geometries(tmp_path, encoding):
    p = _grid_of(tmp_path, "g", gulfo_reference.IrregularGrid.from_geometries(
        np.arange(30), _coverage_with_multipart(), "EPSG:26915", min_cells=4, geometry_encoding=encoding))
    with gulfo_reference.open(p) as a, gulfo.open(p) as b:
        assert b.grid.levels == a.grid.levels > 0
        for level in range(a.grid.levels + 1):
            assert _wkb(b.grid.geometries(level)) == _wkb(a.grid.geometries(level))
        assert sum(g is None for g in b.grid.geometries(0)) == 1
        assert {shapely.get_type_id(g) for g in b.grid.geometries(0) if g is not None} == {3, 6}
        for level in range(1, a.grid.levels + 1):
            _same(a.grid.parent(level), b.grid.parent(level))
        with pytest.raises(ValueError):
            b.grid.parent(0)
        pts = [tuple(shapely.get_coordinates(shapely.point_on_surface(g))[0]) for g in a.grid.geometries(0) if g is not None]
        pts += [(-1e6, -1e6), (pts[0][0] + 0.25, pts[0][1])]
        for level in range(a.grid.levels + 1):
            for x, y in pts:
                assert b.grid.cell_at(x, y, level) == a.grid.cell_at(x, y, level)
        with gulfo.create(tmp_path / "s.gulfo", grid_file=b, cells=b.grid.ids()[::4]) as s:
            assert _wkb(s.grid.geometries()) == _wkb(a.grid.geometries()[a.grid.index_of(b.grid.ids()[::4])])
            with pytest.raises(ValueError):
                s.grid.geometries(1)
            with pytest.raises(ValueError):
                s.grid.parent(1)
            sub = gulfo_reference.SubsetGrid(a.grid, np.sort(a.grid.index_of(b.grid.ids()[::4])))
            for x, y in pts:
                assert s.grid.cell_at(x, y) == sub.cell_at(x, y)
    with gulfo.open(_grid_of(tmp_path, "r", gulfo_reference.RegularGrid("EPSG:26915", [1, 0, 0, 0, -1, 0], (2, 2)))) as r, pytest.raises(ValueError):
        r.grid.geometries()


def test_write_crosswalk_overlay(tmp_path, grid_file):
    sp = _irregular_of(tmp_path, "src", _coverage_with_multipart())
    tp = _irregular_of(tmp_path, "tgt", _boxes(-40, 30, 230, 3, 3))
    shutil.copy(grid_file, tmp_path / "poly.gulfo")  # polygons encoding, cells without geometry
    for name, s, t in [("a", sp, tp), ("b", tp, sp), ("c", tmp_path / "poly.gulfo", tp)]:
        pa_, pb = tmp_path / f"{name}-py.gulfo", tmp_path / f"{name}-rs.gulfo"
        gulfo_reference.write_crosswalk(pa_, s, t, attrs={"title": name})
        with gulfo.open(s) as f:  # a path, a File and a Grid all work
            assert gulfo.write_crosswalk(pb, f if name == "a" else s, t if name != "b" else gulfo.open(t).grid,
                                         attrs={"title": name}) == str(pb)
        _identical(pa_, pb)
        with gulfo.open_crosswalk(pb, grids=[s, t]) as x:
            assert x.kind == "overlay" and len(x.table()) > 0


def test_write_crosswalk_zones(tmp_path):
    mask = np.ones((30, 40), bool)
    mask[:3, :5] = False
    sp = _grid_of(tmp_path, "r", gulfo_reference.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40), mask=mask, levels=1))
    geoms = np.array([shapely.box(-20, 95, 105, 260), shapely.box(105, 95, 250, 260),
                      shapely.Polygon([(150, 20), (390, 20), (390, 200)]), shapely.box(0, 0, 60, 60), None], dtype=object)
    tp = _irregular_of(tmp_path, "zones", geoms)
    for chunks in [(8, 16), (512, 512)]:
        pa_, pb = tmp_path / "z-py.gulfo", tmp_path / "z-rs.gulfo"
        gulfo_reference.write_crosswalk(pa_, sp, tp, chunks=chunks)
        gulfo.write_crosswalk(pb, sp, tp, chunks=chunks)
        _identical(pa_, pb)


def test_write_crosswalk_errors(tmp_path, grid_file):
    r = _grid_of(tmp_path, "r", gulfo_reference.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40)))
    r4326 = _grid_of(tmp_path, "r4326", gulfo_reference.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (3, 4)))
    rot = _grid_of(tmp_path, "rot", gulfo_reference.RegularGrid("EPSG:26915", [10, 1, 0, 0, -10, 300], (30, 40)))
    out = tmp_path / "x.gulfo"
    with pytest.raises(TypeError, match="resample"):
        gulfo.write_crosswalk(out, grid_file, r)
    with pytest.raises(ValueError, match="different CRSs"):
        gulfo.write_crosswalk(out, r4326, grid_file)
    with pytest.raises(NotImplementedError):
        gulfo.write_crosswalk(out, rot, grid_file)
    with gulfo.create(tmp_path / "s.gulfo", grid_file=grid_file, cells=gulfo.open(grid_file).grid.ids()[:5]) as s, \
            pytest.raises(ValueError, match="whole grids"):
        gulfo.write_crosswalk(out, s, grid_file)
    with gulfo.create(tmp_path / "n.gulfo", gulfo.RegularGrid("EPSG:26915", [1, 0, 0, 0, -1, 0], (2, 2))) as f:
        with pytest.raises(ValueError, match="irregular"):
            f._native.set_overlay_crosswalk("sha256:x", np.zeros(1, np.int32), np.zeros(1, np.int32), np.ones(1))
        with pytest.raises(ValueError, match="no array"):
            f._native.set_zones_crosswalk("sha256:x", "zone", np.zeros(1, np.int64))
    with gulfo.create(tmp_path / "m.gulfo", grid_file=grid_file) as f:
        with pytest.raises(ValueError, match="length"):
            f._native.set_overlay_crosswalk("sha256:x", np.zeros(2, np.int32), np.zeros(1, np.int32), np.ones(1))
        with pytest.raises(ValueError, match="range"):
            f._native.set_overlay_crosswalk("sha256:x", np.full(1, 10**6, np.int32), np.zeros(1, np.int32), np.ones(1))


# --- libraries ---------------------------------------------------------------------------------


def _drop_updated(v):
    if isinstance(v, dict):
        return {k: _drop_updated(x) for k, x in v.items() if k != "updated"}
    if isinstance(v, list):
        return [_drop_updated(x) for x in v]
    return v


def _library_dir(d, grid_file):
    """A directory with each kind of thing a library lists."""
    shutil.copy(grid_file, d / "g.grid.gulfo")
    _build_regular(gulfo_reference, d / "regular.gulfo")
    for how in ("embed", "reference", "subset"):
        _build_irregular(gulfo_reference, d / f"{how}.gulfo", d / "g.grid.gulfo", how)
    (d / "coll").mkdir()
    for i in range(2):
        _build_irregular(gulfo_reference, d / "coll" / f"m{i}.gulfo", d / "g.grid.gulfo", "reference")
    gulfo_reference.write_collection_index(d / "coll" / "v.gulfoc", sorted((d / "coll").glob("m*.gulfo")), grids=d / "g.grid.gulfo")
    tgt = _boxes(0, 0, 2500, 2, 2)
    gulfo_reference.write_grid(d / "zones.gulfo", gulfo_reference.IrregularGrid.from_geometries(np.arange(4), tgt, "EPSG:26915")).close()
    gulfo_reference.write_crosswalk(d / "xw.gulfo", d / "g.grid.gulfo", d / "zones.gulfo", attrs={"title": "to zones"})
    (d / "junk.gulfo").write_bytes(b"not a Gulfo file")
    (d / "kid").mkdir()
    gulfo_reference.write_grid(d / "kid" / "r.gulfo", gulfo_reference.RegularGrid("EPSG:26915", [5, 0, 0, 0, -5, 100], (20, 20))).close()
    gulfo_reference.write_library(d / "kid", title="Kid")


def test_library_build(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    kw = {"title": "Lib", "description": "Everything", "attrs": {"owner": "x"}}
    a, b = gulfo_reference.build_library(tmp_path, **kw), gulfo.build_library(tmp_path, **kw)
    ea, eb = a.pop("skipped"), b.pop("skipped")
    assert [s["href"] for s in ea] == [s["href"] for s in eb] == ["junk.gulfo"]
    assert _drop_updated(a) == _drop_updated(b)
    assert {d["href"] for d in b["datasets"]} == {"regular.gulfo", "embed.gulfo", "reference.gulfo", "subset.gulfo", "coll/v.gulfoc"}
    assert all(g["bbox_wgs84"] for g in b["grids"])
    a1, b1 = gulfo_reference.build_library(tmp_path, max_distinct=1), gulfo.build_library(tmp_path, max_distinct=1)
    a1.pop("skipped"), b1.pop("skipped")
    assert _drop_updated(a1) == _drop_updated(b1)


def test_library_read(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    path = gulfo.write_library(tmp_path, title="Lib")
    assert path == str(tmp_path / "gulfo-library.json")
    text = (tmp_path / "gulfo-library.json").read_text()
    assert text.startswith('{\n "gulfo_library": 1,\n "updated": "') and text.endswith("}\n")
    la, lb = gulfo_reference.open_library(tmp_path), gulfo.open_library(tmp_path)
    assert lb.location == la.location and lb.title == "Lib"
    assert lb.datasets == la.datasets and lb.grids == la.grids and lb.crosswalks == la.crosswalks and lb.children == la.children
    fp = lb.dataset("reference.gulfo")["grid"]
    assert lb.crosswalks_for(fp) == la.crosswalks_for(fp) and len(lb.crosswalks_for(fp)) == 1
    kid_fp = lb.children[0]["grids"][0]
    assert lb.grid_href(kid_fp) == la.grid_href(kid_fp) == str(tmp_path / "kid" / "r.gulfo")
    assert lb.grid_href("sha256:none") is None
    assert [x.title for x in lb.walk()] == [x.title for x in la.walk()] == ["Lib", "Kid"]
    with lb.open("reference.gulfo") as f:
        assert f.grid.fingerprint == fp
    with lb.open_collection("coll/v.gulfoc") as c:
        assert c["v"].read().data.shape[0] == 4
    with lb.open_crosswalk(lb.crosswalks[0]) as x:
        assert x.kind == "overlay"
    with gulfo.open(tmp_path / "reference.gulfo", grids=lb) as f:
        assert f.grid.fingerprint == fp
    assert lb.stale() == la.stale() == []
    with gulfo_reference.open(tmp_path / "regular.gulfo", "a") as f:
        f["cls"].append({"run": [9]})
    (tmp_path / "embed.gulfo").unlink()
    assert [r["href"] for r in lb.stale()] == [r["href"] for r in la.stale()] == ["embed.gulfo", "regular.gulfo", "regular.gulfo"]
    with pytest.raises(gulfo.FormatError):
        (tmp_path / "x.json").write_text('{"title": "no"}')
        gulfo.open_library(tmp_path / "x.json")


def test_library_http(http_dir, grid_file):
    d, url, _ = http_dir
    _library_dir(d, grid_file)
    gulfo.write_library(d, title="Lib")
    lb, la = gulfo.open_library(url + "/"), gulfo_reference.open_library(url + "/")
    assert lb.location == la.location == url + "/gulfo-library.json"
    assert [x.title for x in lb.walk()] == ["Lib", "Kid"]
    assert lb.grid_href(lb.children[0]["grids"][0]) == url + "/kid/r.gulfo"
    with lb.open("subset.gulfo") as f, gulfo_reference.open(d / "subset.gulfo", grids=grid_file) as g:
        _same(g["v"].read().data, f["v"].read().data)
    assert lb.stale() == la.stale() == []


# --- the command ---------------------------------------------------------------------------------


def test_cli(tmp_path, grid_file, capsys):
    from gulfo import cli
    from gulfo_reference import cli as ref_cli

    _library_dir(tmp_path, grid_file)

    def run(main, *argv):
        code = main(list(argv))
        out, err = capsys.readouterr()
        return code, out, err.replace("gulfo-reference:", "gulfo:")

    a = run(ref_cli.main, "library", str(tmp_path), "--title", "Lib")
    b = run(cli.main, "library", str(tmp_path), "--title", "Lib")
    assert a == b
    assert b[0] == 0 and b[1].startswith(f"{tmp_path / 'gulfo-library.json'}: 5 datasets, ") and "skipped junk.gulfo" in b[2]
    assert run(cli.main, "stale", str(tmp_path)) == run(ref_cli.main, "stale", str(tmp_path)) == (0, "", "")
    (tmp_path / "embed.gulfo").unlink()
    assert run(cli.main, "stale", str(tmp_path)) == run(ref_cli.main, "stale", str(tmp_path)) == (1, "embed.gulfo\n", "")
    code, out, err = run(cli.main, "stale", str(tmp_path / "none"))
    assert code == 2 and out == "" and err.startswith("gulfo: ")
    (tmp_path / "bad.json").write_text("{}")
    code, _, err = run(cli.main, "stale", str(tmp_path / "bad.json"))
    assert code == 2 and err.startswith("gulfo: ")
    with pytest.raises(SystemExit):
        cli.main([])


def test_cli_entry_points(tmp_path):
    import subprocess
    import sys

    r = subprocess.run([sys.executable, "-m", "gulfo", "stale", str(tmp_path / "none")], check=False, capture_output=True, text=True)
    assert r.returncode == 2 and r.stderr.startswith("gulfo: ")
    r = subprocess.run([shutil.which("gulfo") or "gulfo", "--help"], check=False, capture_output=True, text=True)
    assert r.returncode == 0 and r.stdout.startswith("usage: gulfo")


# --- building irregular grids ----------------------------------------------------------------


def _voronoi(n, seed=3):
    """A coverage of ``n`` cells with arbitrary coordinates (to be cleaned)."""
    rng = np.random.default_rng(seed)
    box = shapely.box(0, 0, 1000, 1000)
    cells = shapely.get_parts(shapely.voronoi_polygons(shapely.multipoints(rng.random((n, 2)) * 1000), extend_to=box))
    return shapely.intersection(cells, box)


def _holed_coverage():
    """Boxes; one cell is a ring holding another (an isolated ring), one is in two parts, and
    some have no geometry."""
    g = _boxes(0, 0, 10, 8, 8)
    g[9] = shapely.coverage_union_all(g[[9, 10, 11, 17, 19, 25, 26, 27]])
    g[[10, 11, 17, 19, 25, 26, 27]] = None
    g[0] = shapely.union(g[0], g[63])
    g[63] = None
    return g


def test_clean_coverage_agrees():
    v = _voronoi(300)
    for kw in ({"quantum": 0.01}, {"quantum": 0.5}):
        a, b = gulfo_reference.grid.clean_coverage(v, **kw), gulfo.clean_coverage(v, **kw)
        assert _wkb(a) == _wkb(b)
    assert gulfo.detect_quantum(gulfo.clean_coverage(v, quantum=0.01)) == 0.01
    assert gulfo.detect_quantum(_boxes(0.5, 0, 1, 2, 2)) == 0.1
    assert _wkb(gulfo.snap(v, 0.01)) == _wkb(gulfo_reference.grid.snap(v, 0.01))


@pytest.mark.parametrize("encoding", ["topology", "polygons"])
@pytest.mark.parametrize("group_rows", [8192, 40])
@pytest.mark.parametrize("stream", [False, True])
def test_build_irregular_writers_agree(tmp_path, encoding, group_rows, stream):
    geoms = gulfo.clean_coverage(_voronoi(500), quantum=0.01)
    geoms[[4, 77]] = None
    ids = RNG.permutation(len(geoms)) + 10
    grids = {}
    for k, mod in MODS.items():
        g = grids[k] = mod.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=8, geometry_encoding=encoding,
                                                         group_rows=group_rows)
        mod.write_grid(tmp_path / f"{k}.grid.gulfo", g).close()
        with mod.create(tmp_path / f"{k}.gulfo", g, attrs=ATTRS, stream=stream) as f:
            a = f.create_array("v", "float32", chunks=(1, 64), fill_value=math.nan, overview="mean")
            a.append(_catalog([1, 2], 0), np.arange(2 * len(geoms), dtype=np.float32).reshape(2, -1))
    assert grids["rs"].counts == grids["py"].counts and grids["rs"].levels >= 3
    assert grids["rs"].geometry_encoding == encoding
    _identical(tmp_path / "py.grid.gulfo", tmp_path / "rs.grid.gulfo")
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")
    with gulfo.open(tmp_path / "rs.grid.gulfo") as f:
        g = grids["rs"]
        for level in range(g.levels + 1):
            assert _wkb(f.grid.geometries(level)) == _wkb(g.geometries(level))
            assert (f.grid.ids(level) == g.ids(level)).all()
    with gulfo_reference.open(tmp_path / "rs.grid.gulfo") as f:
        for level in range(1, g.levels + 1):
            assert (f.grid.parent(level) == g.parent(level)).all()


@pytest.mark.parametrize("kw", [{"min_cells": 4}, {"min_cells": 4, "quantum": 1}, {"min_cells": 4, "levels": 1, "simplify": False},
                                {"levels": 0}, {"min_cells": 4, "geometry_encoding": "polygons", "simplify": False}])
def test_build_irregular_edge_cases(tmp_path, kw):
    """Holes, isolated rings, multipart cells and cells without geometry."""
    geoms = _holed_coverage()
    for k, mod in MODS.items():
        g = mod.IrregularGrid.from_geometries(np.arange(len(geoms)) * 3, geoms, "EPSG:26915", **kw)
        with mod.write_grid(tmp_path / f"{k}.gulfo", g) as f:
            assert f.grid.levels == g.levels
    _identical(tmp_path / "py.gulfo", tmp_path / "rs.gulfo")


def test_new_irregular_grid_is_usable(tmp_path):
    """The file ``create`` returns reads its new grid back before it is closed."""
    geoms = _holed_coverage()
    g = gulfo.IrregularGrid.from_geometries(np.arange(len(geoms)) + 1, geoms, "EPSG:26915", min_cells=4)
    assert g.geometry_encoding == "topology" and g.topology["quantum"] == 10.0 and g.spatial_shape(1) == (16,)
    with gulfo.create(tmp_path / "f.gulfo", g) as f:
        assert f.grid.type == "irregular" and f.grid.levels == g.levels
        assert _wkb(f.grid.geometries(1)) == _wkb(g.geometries(1))
        # by bounding box: the cell in the hole, the ring around it, and the two-part cell
        assert set(f.grid.ids()[f.grid.cells_in_bbox((24, 24, 26, 26))]) == {1, 10, 19}
        a = f.create_array("v", "int32", chunks=(1, 16), fill_value=-1, overview="max")
        a.append(_catalog([1], 0), np.arange(len(geoms), dtype=np.int32)[None])
        fp = f.grid.fingerprint
    with gulfo_reference.open(tmp_path / "f.gulfo") as r:
        assert r.grid.fingerprint == fp
        assert (r["v"].read(0).data.ravel() == np.arange(len(geoms))).all()


def test_build_irregular_errors():
    geoms = _boxes(0, 0, 1, 3, 3)
    with pytest.raises(ValueError, match="unique"):
        gulfo.IrregularGrid.from_geometries([1] * 9, geoms, "EPSG:26915")
    with pytest.raises(ValueError, match="valid coverage"):
        gulfo.IrregularGrid.from_geometries(np.arange(9), shapely.buffer(geoms, 0.1), "EPSG:26915", geometry_encoding="topology")
    with pytest.raises(ValueError, match="not on a"):
        gulfo.IrregularGrid.from_geometries(np.arange(9), geoms, "EPSG:26915", quantum=0.3, geometry_encoding="topology")
    with pytest.raises(ValueError, match="geometry_encoding"):
        gulfo.IrregularGrid.from_geometries(np.arange(9), geoms, "EPSG:26915", geometry_encoding="wkb")
    with pytest.raises(ValueError, match="no cell"):
        gulfo.IrregularGrid.from_geometries(np.arange(2), [None, None], "EPSG:26915")
    with pytest.raises(ValueError, match="same length"):
        gulfo.IrregularGrid.from_geometries(np.arange(3), geoms, "EPSG:26915")


# --- streams -----------------------------------------------------------------------------------


class _NoSeek(io.RawIOBase):
    """A file object that can only be read in order."""

    def __init__(self, b):
        self.b = io.BytesIO(b)

    def readable(self):
        return True

    def readinto(self, buf):
        data = self.b.read(len(buf))
        buf[: len(data)] = data
        return len(data)


def _same_events(ea, eb):
    assert [type(e).__name__ for e in ea] == [type(e).__name__ for e in eb]
    for x, y in zip(ea, eb, strict=True):
        if type(x).__name__ == "GridEvent":
            assert x.grid.fingerprint == y.grid.fingerprint and x.grid.type == y.grid.type
        elif type(x).__name__ == "SchemaEvent":
            assert x.name == y.name and json.dumps(x.meta, default=str) == json.dumps(y.meta, default=str)
            assert list(x.axes) == list(y.axes)
            for k in x.axes:
                _same(x.axes[k], y.axes[k])
        elif type(x).__name__ == "CatalogEvent":
            assert (x.name, x.start) == (y.name, y.start)
            _frames(x.rows, y.rows)
        elif type(x).__name__ == "EndEvent":
            assert x.manifest == y.manifest
        else:
            assert (x.name, x.level, x.coords, x.start) == (y.name, y.level, y.coords, y.start)
            assert (x.data is None) == (y.data is None)
            if x.data is not None:
                _same(x.data, y.data)


@pytest.mark.parametrize("build", ["regular", "irregular", "subset", "stream"])
def test_stream_read(tmp_path, grid_file, build):
    """Sequential reading yields the reference implementation's events, from a file object
    that can't seek, and assembles the same arrays."""
    from gulfo_reference import stream as ref_stream
    p = tmp_path / "s.gulfo"
    grids = None
    if build == "regular":
        _build_regular(gulfo, p)
    elif build == "stream":
        with gulfo.create(p, _regular_grid(gulfo), stream=True) as f:
            a = f.create_array("v", "float32", axes={"t": [0, 1]}, chunks=(1, 2, 32, 32), overview="max")
            a.append({"k": [1, 2]}, np.round(RNG.random((2, 2, 70, 90)), 2).astype("float32"))
            f.flush()
            a.append({"k": [3]}, np.round(RNG.random((1, 2, 70, 90)), 2).astype("float32"))
    else:
        _build_irregular(gulfo, p, grid_file, "reference" if build == "irregular" else "subset")
        grids = [grid_file]
    b = p.read_bytes()
    for decode in (True, False):
        ea = list(ref_stream.iter_stream(io.BytesIO(b), grids=grids, decode=decode))
        eb = list(gulfo.stream.iter_stream(io.BufferedReader(_NoSeek(b)), grids=grids, decode=decode))
        _same_events(ea, eb)
    assert eb[-1].manifest is not None and (build != "regular" or len([e for e in eb if type(e).__name__ == "SchemaEvent"]) > 3)
    ga, ra = ref_stream.read_stream(io.BytesIO(b), grids=grids)
    gb, rb = gulfo.stream.read_stream(io.BytesIO(b), grids=grids)
    assert ga.fingerprint == gb.fingerprint and gb.spatial_shape(0) == ga.spatial_shape(0)
    assert list(ra) == list(rb)
    with gulfo.open(p, grids=grids) as f:
        for name in ra:
            _frames(ra[name]["catalog"], rb[name]["catalog"])
            assert sorted(ra[name]["levels"]) == sorted(rb[name]["levels"])
            for lv, x in ra[name]["levels"].items():
                _same(x, rb[name]["levels"][lv])
            if build != "regular":  # (the regular build overwrites chunks after an axis grows)
                _same(rb[name]["levels"][0], f[name].read().data)
    # a cut-off or corrupt stream fails, after the same events
    for n in (len(b) // 2, len(b) - 3, len(b) - 30):
        def events(mod, err, n=n):
            out = []
            try:
                out.extend(mod.iter_stream(io.BytesIO(b[:n]), grids=grids))
            except err:
                out.append("error")
            return out
        ea, eb = events(ref_stream, gulfo_reference.FormatError), events(gulfo.stream, gulfo.FormatError)
        assert (ea[-1] == "error") == (eb[-1] == "error"), n
        _same_events([e for e in ea if e != "error"], [e for e in eb if e != "error"])
    bad = bytearray(b)
    bad[200] ^= 0xFF
    with pytest.raises(gulfo.FormatError):
        list(gulfo.stream.iter_stream(io.BytesIO(bytes(bad)), grids=grids))


def test_stream_read_errors_pass_through(tmp_path):
    """An exception from the file object's read reaches the caller unchanged."""
    p = tmp_path / "s.gulfo"
    _build_regular(gulfo, p)
    b = p.read_bytes()

    class Flaky(io.RawIOBase):
        def __init__(self):
            self.n = 0

        def readable(self):
            return True

        def readinto(self, buf):
            if self.n > len(b) // 2:
                raise ConnectionResetError("gone")
            k = min(len(buf), len(b) - self.n)
            buf[:k] = b[self.n:self.n + k]
            self.n += k
            return k

    with pytest.raises(ConnectionResetError, match="gone"):
        list(gulfo.stream.iter_stream(Flaky()))
