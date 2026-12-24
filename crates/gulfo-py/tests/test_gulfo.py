"""gulfo writes, and the independent reader (``gulfo_reference``) checks: every file the Rust
writer produces must pass ``gulfo_reference.check`` and read the same with both readers. The
rest of the Python API (selections, grids, crosswalks, libraries, streams, the command) is
tested against full reads and properties of its results."""

import datetime as dt
import io
import json
import math
import os
import pathlib
import shutil
import sys

import gulfo
import gulfo.stream
import gulfo_reference
import numpy as np
import polars as pl
import pytest
import shapely

RNG = np.random.default_rng(7)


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


# awkward JSON: non-ASCII text, floats in exponent form, key order
ATTRS = {"title": "synthetic", "note": "café ✓ \U0001f30a \"q\"\n", "z": 1e-05, "a": 1e16, "m": [0.1, -2.5e-7, 3]}


def _ref_grids(grids):
    """``grids`` as the reference reader takes it: a path or a list of paths."""
    if grids is None or isinstance(grids, (str, os.PathLike)):
        return grids
    return list(grids)


def _compare_ref(fa, fb):
    """An open reference file ``fa`` and gulfo file ``fb`` hold the same arrays and data."""
    assert fa.manifest["grid"]["fingerprint"] == fb.grid.fingerprint
    assert sorted(fa.names) == sorted(fb.arrays)
    assert fa.manifest.get("attrs", {}) == fb.attrs
    for name in fa.names:
        a, b = fa[name], fb[name]
        assert a.dtype == b.dtype and a.dims == list(b.dims) and a.levels == b.levels
        assert a.coverage().tolist() == b.coverage_rows().tolist()
        assert a.n_entries == len(b.catalog)
        for lv in range(a.levels + 1):
            assert a.shape(lv) == tuple(b.shape(lv))
            _same(a.read(level=lv).data, b.read(level=lv).data)


def _against_reference(path, grids=None):
    """``path`` passes the reference checker and reads the same with both readers."""
    r = gulfo_reference.check(path, grids=_ref_grids(grids))
    assert r.errors == [], r.errors
    with gulfo_reference.open(path, _ref_grids(grids)) as fa, gulfo.open(path, grids=grids) as fb:
        _compare_ref(fa, fb)
    return r


def _ref_read(path, name, grids=None, level=0):
    with gulfo_reference.open(path, _ref_grids(grids)) as f:
        return f[name].read(level=level).data


# --- regular -----------------------------------------------------------------------------------


def _regular_grid():
    mask = np.zeros((70, 90), bool)
    mask[10:60, 5:85] = True
    return gulfo.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), mask=mask, levels=2)


def _build_regular(path):
    rng = np.random.default_rng(1)
    years = np.array([2030, 2040, 2050], np.int32)
    with gulfo.create(path, _regular_grid(), attrs=ATTRS) as f:
        a = f.create_array("depth", "float32", axes={"year": years}, chunks=(1, 2, 32, 32), fill_value=float("nan"),
                           overview="mean", attrs={"units": "m"})
        b = f.create_array("cls", "uint8", axes={"kind": gulfo.Axis(np.array(["b", "a"]), sorted=False)}, chunks=(2, 1, 64, 64),
                           fill_value=255, overview="mode")
        d = np.round(rng.random((2, 3, 70, 90)) * 10, 2).astype(np.float32)
        d[:, :, ::7, ::5] = np.nan
        a.append(_catalog([1, 2], 0), d)
        a.append(_catalog([3], 2))
        a.write(d[:1, 1:, 20:40, 30:60], entry=2, window_origin=(20, 30), year=1)
        b.append({"run": [1, 2, 3]}, rng.integers(0, 5, (3, 2, 70, 90), dtype=np.uint8))
        c = f.create_array("total", "float64", chunks=(1, 70, 90), overview="sum", overview_decimals=None, codec_selection="smallest")
        c.append({"run": [1]}, rng.random((1, 70, 90)) * 1e3)
    with gulfo.open(path, "a") as f:
        f["depth"].extend_axis("year", [2060])
        f["depth"].write(np.full((1, 1, 70, 90), 4.25, np.float32), entry=1, year=3)
        f["cls"].append({"run": [4]})
        f.attrs["edited"] = True


def test_regular(tmp_path):
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    _against_reference(p)
    with gulfo.open(p) as f:
        assert f["depth"].attrs == {"units": "m"} and f.attrs == {**ATTRS, "edited": True}
        want = np.full((4, 70, 90), np.nan, np.float32)
        want[1] = 4.25
        want[1][~_regular_grid().mask(0)] = np.nan
        _same(f["depth"].read(entries=[1], year=2060).data.reshape(-1, 70, 90)[0], want[1])


@pytest.mark.parametrize("stream", [False, True])
@pytest.mark.parametrize("core_only", [False, True])
def test_new_file(tmp_path, stream, core_only):
    """One session, grid-only files, streams and core-only files."""
    gulfo.write_grid(tmp_path / "g.grid.gulfo", _regular_grid()).close()
    _against_reference(tmp_path / "g.grid.gulfo")
    p = tmp_path / "f.gulfo"
    with gulfo.create(p, _regular_grid(), attrs=ATTRS, stream=stream, core_only=core_only) as f:
        a = f.create_array("v", "int16", chunks=(1, 32, 32), fill_value=-1, overview="max")
        a.append({"run": [1, 2]}, np.arange(2 * 70 * 90, dtype=np.int16).reshape(2, 70, 90))
    _against_reference(p)
    with gulfo_reference.open(p) as f:
        if core_only:
            assert "pcodec" not in json.dumps(f["v"].pipelines), f["v"].pipelines


def _positions(values, sel):
    """Positions of axis ``values`` that a value selection picks."""
    values = np.asarray(values)
    if isinstance(sel, slice):
        return np.arange(len(values))[sel]
    if isinstance(sel, tuple):
        return np.nonzero((values >= sel[0]) & (values <= sel[1]))[0]
    return np.nonzero(np.isin(values, np.atleast_1d(sel)))[0]


def test_selections(tmp_path):
    """Selections read the same as slices of full reads by the reference reader."""
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    full = {lv: _ref_read(p, "depth", level=lv) for lv in range(3)}
    with gulfo.open(p) as f:
        a = f["depth"]
        years, cat = a.axis("year"), a.catalog
        cases = [
            ({}, None, None),
            ({"entries": [2, 0], "year": (2035, 2060)}, [2, 0], (2035, 2060)),
            ({"run": [1, 3], "bbox": (1000, 2000, 4000, 5000)}, np.nonzero(cat["run"].is_in([1, 3]).to_numpy())[0], None),
            ({"entries": pl.col("name").is_null(), "window": (1, 5, 2, 9), "level": 1},
             np.nonzero(cat["name"].is_null().to_numpy())[0], None),
            ({"year": slice(1, None, 2), "level": 2}, None, slice(1, None, 2)),
        ]
        for kw, ents, ysel in cases:
            x = a.read(**kw)
            lv = kw.get("level", 0)
            want = full[lv]
            if ents is not None:
                want = want[np.asarray(ents)]
            if ysel is not None:
                want = want[:, _positions(years, ysel)]
            r0, r1, c0, c1 = x.window
            want = want[..., r0:r1, c0:c1]
            _same(x.data, want)
            assert x.level == lv
            if "bbox" in kw:
                assert x.window == f.grid.window(kw["bbox"], 0)
            if "window" in kw:
                assert x.window == kw["window"]
        x = f["cls"].read(kind="a")
        _same(x.data.reshape(4, 70, 90), _ref_read(p, "cls")[:, 1])
        out = np.empty_like(x.data)
        assert f["cls"].read(kind="a", out=out).data is out
        # into out's memory, overwriting what it held, fill included (entry 3 has no chunks)
        for kw in [{}, {"entries": [2, 0], "year": (2035, 2060)}, {"window": (3, 4, 5, 7)}, {"level": 1}]:
            want = a.read(**kw).data
            for out in (np.full(want.shape, 7, np.float32), np.full(want.shape[::-1], 7, np.float32).T):
                assert a.read(**kw, out=out).data is out
                _same(want, out)
        with pytest.raises(ValueError, match="out must have"):
            a.read(out=np.empty(3, np.float32))
        with gulfo_reference.open(p) as fr:
            _same(fr["depth"].read_chunk((0, 1, 1, 2), level=0), a.read_chunk((0, 1, 1, 2), level=0))
            assert fr["depth"].coverage().tolist() == a.coverage_rows().tolist()
        cov = a.coverage(expand=True)
        assert len(cov) == sum(int(np.prod([r[i + 1] - r[i] for i in range(0, len(r), 2)])) for r in a.coverage_rows().tolist())
        _same(f.grid.mask(1), gulfo_reference.open(p).grid.mask(1))
        with pytest.raises(KeyError):
            a.read(year=2031)
        with pytest.raises(KeyError):
            a.read(nope=1)


def test_random_windows(tmp_path):
    """Reads decode only the part of each chunk (and slice) they need: compare many with slices
    of the reference reader's full reads."""
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    rng = np.random.default_rng(7)
    with gulfo.open(p) as f:
        for name in ["depth", "cls", "total"]:
            for lv in range(f[name].levels + 1):
                full = _ref_read(p, name, level=lv)
                h, w = full.shape[-2:]
                for _ in range(15):
                    r0, c0 = int(rng.integers(0, h)), int(rng.integers(0, w))
                    r1, c1 = int(rng.integers(r0 + 1, h + 1)), int(rng.integers(c0 + 1, w + 1))
                    kw = {"window": (r0, r1, c0, c1), "level": lv}
                    want = full[..., r0:r1, c0:c1]
                    if name == "depth":
                        kw["year"] = sorted(rng.choice([2030, 2040, 2050, 2060], int(rng.integers(1, 4)), replace=False).tolist())
                        want = want[:, _positions([2030, 2040, 2050, 2060], kw["year"])]
                    _same(f[name].read(**kw).data, want)


@pytest.mark.parametrize("kw", [{"merge": True}, {"merge": "full"}, {"merge": False},
                                {"spatial_major": True}, {"spatial_major": True, "share_chunks": True}])
def test_compact(tmp_path, kw):
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    with gulfo_reference.open(p) as f:
        before = {n: [f[n].read(level=lv).data for lv in range(f[n].levels + 1)] for n in f.names}
    r = gulfo.compact(p, tmp_path / "c.gulfo", **kw)
    assert set(r) == {"size_before", "size_after", "rewritten"}
    outs = [tmp_path / "c.gulfo"]
    if "spatial_major" not in kw:  # (copies only)
        gulfo.compact(p, **kw)
        outs.append(p)
    for q in outs:
        _against_reference(q)
        with gulfo_reference.open(q) as f:
            for n, levels in before.items():
                for lv, x in enumerate(levels):
                    _same(f[n].read(level=lv).data, x)
            if kw.get("share_chunks"):
                assert any(f[n].shared for n in f.names)


def test_errors(tmp_path):
    with pytest.raises(gulfo.FormatError):
        (tmp_path / "x.gulfo").write_bytes(b"not a Gulfo file at all" * 10)
        gulfo.open(tmp_path / "x.gulfo")
    with pytest.raises(ValueError):
        gulfo.create(tmp_path / "y.gulfo")
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    with gulfo.open(p) as f, pytest.raises(OSError):
        f.create_array("z", "int8", chunks=(1, 8, 8))
    f = gulfo.open(p)
    f.close()
    f.close()


# --- irregular ---------------------------------------------------------------------------------


@pytest.fixture(scope="module")
def grid_file(tmp_path_factory):
    """Overlapping circles (so the polygons encoding), three without geometry."""
    n = 400
    pts = RNG.random((n, 2)) * 5000
    geoms = shapely.buffer(shapely.points(pts), 30, quad_segs=2)
    geoms[:3] = None
    ids = RNG.permutation(np.arange(1000, 1000 + 2 * n))[:n]
    p = tmp_path_factory.mktemp("grid") / "g.grid.gulfo"
    g = gulfo.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=16, geometry_encoding="polygons")
    gulfo.write_grid(p, g).close()
    return p


def _build_irregular(path, grid_file, how):
    if how == "embed":
        f = gulfo.create(path, grid_file)
    elif how == "reference":
        f = gulfo.create(path, grid_file=grid_file)
    else:
        f = gulfo.create(path, grid_file=grid_file, cells=gulfo.open(grid_file).grid.ids()[::3])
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


def test_grid_file(grid_file):
    r = _against_reference(grid_file)
    with gulfo_reference.open(grid_file) as fa, gulfo.open(grid_file) as fb:
        ga, gb = fa.grid, fb.grid
        assert ga.compute_fingerprint() == gb.fingerprint and ga.levels == gb.levels > 0
        for lv in range(ga.levels + 1):
            _same(ga.ids(lv).astype(np.int64), np.asarray(gb.ids(lv), np.int64))
        for lv in range(1, ga.levels + 1):
            _same(ga.parent(lv).astype(np.int64), np.asarray(gb.parent(lv), np.int64))
    assert r.ok


@pytest.mark.parametrize("how", ["embed", "reference", "subset"])
def test_irregular(tmp_path, grid_file, how):
    p = tmp_path / "i.gulfo"
    _build_irregular(p, grid_file, how)
    grids = None if how == "embed" else [grid_file]
    _against_reference(p, grids)
    with gulfo_reference.open(p, _ref_grids(grids)) as fa, gulfo.open(p, grids=grids) as fb:
        ga, gb = fa.grid, fb.grid
        assert ga.levels == gb.levels and ga.spatial_shape(0) == gb.spatial_shape(0)
        full_ids = (ga.grid if how == "subset" else ga).ids(0)
        ids_a = full_ids[ga.indexes] if how == "subset" else full_ids
        _same(ids_a.astype(np.int64), np.asarray(gb.ids(), np.int64))
        ids = ids_a[[5, 0, 9]]
        _same(np.asarray(gb.index_of(ids), np.int64), np.array([5, 0, 9]))
        bbox = (1000, 1000, 3000, 2500)
        base = ga.grid if how == "subset" else ga
        xmin, ymin, xmax, ymax = (base.column(c, 0) for c in ("xmin", "ymin", "xmax", "ymax"))
        hit = ~np.isnan(xmin.astype(float)) & (xmin <= bbox[2]) & (xmax >= bbox[0]) & (ymin <= bbox[3]) & (ymax >= bbox[1])
        if how == "subset":
            hit = hit[ga.indexes]
        _same(np.sort(np.asarray(gb.cells_in_bbox(bbox), np.int64)), np.nonzero(hit)[0].astype(np.int64))
        full = fa["v"].read().data
        x = fb["v"].read(cells=ids)
        _same(x.data, full[..., [5, 0, 9]])
        _same(np.asarray(x.cells, np.int64), ids.astype(np.int64))
        x = fb["v"].read(bbox=bbox, date=np.datetime64("2030-01-02"))
        at = gb.index_of(x.cells)
        _same(x.data, full[:, 1:2][..., at])
        assert sorted(at.tolist()) == np.nonzero(hit)[0].tolist()
        assert len(fb["v"].read(cells=ids).to_polars()) > 0
        with pytest.raises(KeyError):
            gb.index_of([-5])


@pytest.mark.parametrize("how", ["embed", "reference", "subset"])
def test_irregular_compact(tmp_path, grid_file, how):
    grids = None if how == "embed" else [grid_file]
    _build_irregular(tmp_path / "i.gulfo", grid_file, how)
    gulfo.compact(tmp_path / "i.gulfo", tmp_path / "c.gulfo", grids=grids)
    _against_reference(tmp_path / "c.gulfo", grids)
    _same(_ref_read(tmp_path / "c.gulfo", "v", grids), _ref_read(tmp_path / "i.gulfo", "v", grids))


def test_append_compaction(tmp_path):
    """Compaction on close of an append session (compact_threshold and merge_full)."""
    p = tmp_path / "r.gulfo"
    _build_regular(p)
    with gulfo.open(p, "a", compact_threshold=1.01, merge_full=True) as f:
        f["depth"].write(np.full((1, 1, 32, 32), 1.5, np.float32), entry=2, year=0)
    _against_reference(p)
    d = _ref_read(p, "depth")[2, 0, :32, :32]
    m = _regular_grid().mask(0)[:32, :32]
    assert (d[m] == 1.5).all()


def test_collection(tmp_path, grid_file):
    paths = []
    for i in range(2):
        p = tmp_path / f"m{i}.gulfo"
        _build_irregular(p, grid_file, "reference")
        paths.append(p)
    want = {lv: np.concatenate([_ref_read(p, "v", [grid_file], lv) for p in paths]) for lv in (0, 1)}
    with gulfo.open_collection(paths, grids=[grid_file]) as c:
        x = c["v"].read()
        _same(x.data, want[0])
        assert len(x.catalog) == 4
        _same(c["v"].read(entries=[3, 0], level=1).data, want[1][[3, 0]])
        m = c["v"].members([3, 0])
        assert m["entry"].to_list() == [3, 0] and m["member_entry"].to_list() == [1, 0]


@pytest.mark.parametrize("build", ["regular", "irregular"])
def test_collection_index(tmp_path, grid_file, build):
    """A collection index, from a member list or glob pattern, reads the same with both readers;
    members outside the index's directory are refused."""
    (tmp_path / "m").mkdir()
    paths = [tmp_path / "m" / f"m{i}.gulfo" for i in range(3)]
    for p in paths:
        if build == "regular":
            _build_regular(p)
        else:
            _build_irregular(p, grid_file, "reference")
    grids = None if build == "regular" else [grid_file]
    idx = tmp_path / "c.gulfoc"
    man = gulfo.write_collection_index(idx, paths, grids=grids)
    assert [m["path"] for m in man["collection"]["members"]] == ["m/m0.gulfo", "m/m1.gulfo", "m/m2.gulfo"]
    pattern = str(tmp_path / "m" / "m*.gulfo")
    with gulfo_reference.open_collection(idx, grids=_ref_grids(grids)) as ca:
        names = sorted(ca.arrays)
        for src in [idx, pattern, paths]:
            with gulfo.open_collection(src, grids=grids) as cb:
                assert sorted(cb.arrays) == names
                for name in names:
                    x, y = ca[name], cb[name]
                    assert x.n_entries == len(y.catalog)
                    for lv in range(x.levels + 1):
                        _same(x.read(level=lv).data, y.read(level=lv).data)
                    mb = y.members()
                    _same(x.member[mb["entry"].to_numpy()], np.repeat(np.arange(3), x.n_entries // 3))
                    _same(x.entry, mb["member_entry"].to_numpy().astype(x.entry.dtype))
    with pytest.raises(FileNotFoundError):
        gulfo.open_collection(str(tmp_path / "m" / "none*.gulfo"))
    (tmp_path / "i").mkdir()
    with pytest.raises(ValueError):
        gulfo.write_collection_index(tmp_path / "i" / "c.gulfoc", paths, grids=grids)


def test_collection_index_attrs(tmp_path):
    """An index's attrs are the given ones, or else those all members share; a library lists
    them, with the collection's id."""
    paths = [tmp_path / f"m{i}.gulfo" for i in range(3)]
    for i, p in enumerate(paths):
        _build_regular(p)
        with gulfo.open(p, "a") as f:
            f.attrs["dataset"] = {"variable": "depth", "grid": "g", "run": i, "deep": {"a": 1, "b": i}}
            f.attrs["solo"] = i
    man = gulfo.write_collection_index(tmp_path / "c.gulfoc", paths)
    want = {k: v for k, v in ATTRS.items()} | {"edited": True, "dataset": {"variable": "depth", "grid": "g", "deep": {"a": 1}}}
    assert man["attrs"] == want
    with gulfo.open_collection(tmp_path / "c.gulfoc"):
        pass
    man = gulfo.write_collection_index(tmp_path / "d.gulfoc", paths, attrs={"id": "depth/all", "title": "Depth"})
    assert man["attrs"] == {"id": "depth/all", "title": "Depth"}
    lib = gulfo.build_library(tmp_path)
    recs = {d["href"]: d for d in lib["datasets"]}
    assert recs["c.gulfoc"]["id"] == "c" and recs["c.gulfoc"]["attrs"] == want
    assert recs["d.gulfoc"]["id"] == "depth/all" and recs["d.gulfoc"]["title"] == "Depth"


def test_library_ids(tmp_path):
    """Dataset ids come from attrs or the href; a duplicate id is skipped; lookups search
    children too."""
    (tmp_path / "a").mkdir()
    _build_regular(tmp_path / "a" / "x.gulfo")
    _build_regular(tmp_path / "y.gulfo")
    _build_regular(tmp_path / "z.gulfo")
    with gulfo.open(tmp_path / "z.gulfo", "a") as f:
        f.attrs["id"] = "y"
    (tmp_path / "kid").mkdir()
    _build_regular(tmp_path / "kid" / "k.gulfo")
    gulfo.write_library(tmp_path / "kid")
    gulfo.write_library(tmp_path)
    lib = gulfo.open_library(tmp_path)
    assert sorted(d["id"] for d in lib.datasets) == ["a/x", "y"]
    assert [s["href"] for s in lib.data["skipped"]] == ["z.gulfo"]
    found, rec = lib.find("k")
    assert rec["href"] == "k.gulfo" and found.href(rec) == str(tmp_path / "kid" / "k.gulfo")
    assert lib.find("nope") is None


def test_library_display_metadata(tmp_path):
    """Library records carry array and axis attrs (SPEC §2.8) and the facets that classify
    datasets (§8.3): declared ones first, undeclared names appended, kept on rewrite."""
    for name, facets in [("a", {"variable": "stage", "period": "annual"}), ("b", {"variable": "salinity", "model": "x"}), ("c", None)]:
        _build_regular(tmp_path / f"{name}.gulfo")
        with gulfo.open(tmp_path / f"{name}.gulfo", "a") as f:
            if facets:
                f.attrs["facets"] = facets
            dims = [{"name": "run", "long_name": "Run", "labels": [{"value": 2, "label": "Two"}]}, "year"]
            f["depth"].attrs = {**f["depth"].attrs, "dimensions": dims, "style": {"type": "ramp", "stops": [[0, "#000000"], [10, "#ffffff"]]}}
        with gulfo.open(tmp_path / f"{name}.gulfo") as f:
            assert f["depth"].attrs["dimensions"] == dims and f["depth"].attrs["units"] == "m"
    declared = [{"name": "variable", "long_name": "Variable", "labels": [{"value": "stage", "label": "Water level"}]}]
    gulfo.write_library(tmp_path, facets=declared)
    lib = gulfo.open_library(tmp_path)
    assert lib.data["facets"] == [*declared, {"name": "period"}, {"name": "model"}]
    assert list(lib.data).index("facets") < list(lib.data).index("grids")
    rec = lib.record("a.gulfo")
    assert rec["attrs"]["facets"] == {"variable": "stage", "period": "annual"}
    depth = rec["arrays"]["depth"]
    assert depth["attrs"]["dimensions"][0]["long_name"] == "Run" and depth["attrs"]["style"]["type"] == "ramp"
    assert "attrs" not in depth["axes"][0]
    gulfo.write_library(tmp_path)  # keeps the declarations of the library it replaces
    assert gulfo.open_library(tmp_path).data["facets"][0] == declared[0]
    (tmp_path / "a.gulfo").unlink()
    (tmp_path / "b.gulfo").unlink()
    gulfo.write_library(tmp_path, facets=[])
    assert "facets" not in gulfo.open_library(tmp_path).data
    with pytest.raises(ValueError, match="declared twice"):
        gulfo.build_library(tmp_path, facets=[{"name": "x"}, {"name": "x"}])


def test_cell_lookups_read_few_columns(tmp_path, grid_file):
    """Reads by cell ids or bbox decode only the cells-table columns they need, and agree
    with whole reads and with the whole table."""
    _build_irregular(tmp_path / "i.gulfo", grid_file, "reference")
    with gulfo.open(tmp_path / "i.gulfo", grids=grid_file) as f:
        g = f.grid
        ids = g.ids()[[5, 1, 77]]
        full = {lv: _ref_read(tmp_path / "i.gulfo", "v", grid_file, lv) for lv in (0, 1)}
        for kw in [{"cells": ids}, {"bbox": (1000, 1000, 3000, 2500)}, {"bbox": (0, 0, 2000, 2000), "level": 1}]:
            x = f["v"].read(**kw)
            lv = kw.get("level", 0)
            _same(x.data, full[lv][..., g.index_of(x.cells, lv)])
        assert not g._cells  # the whole table (with the geometry) was never decoded
        assert set(g._cols[0]) == {"id", "xmin", "ymin", "xmax", "ymax"}
        for lv in (0, 1):
            whole = g.cells(lv)
            for name in ("id", "xmin", "area"):
                np.testing.assert_array_equal(g.column(name, lv), whole[name].to_numpy())


def test_grids(tmp_path, grid_file):
    """``Grids`` takes many kinds of source, reads each grid once, and is shared by opens,
    collections and compaction."""
    d = tmp_path / "grids"
    d.mkdir()
    shutil.copy(grid_file, d / "g.gulfo")
    for how in ("reference", "subset"):
        _build_irregular(tmp_path / f"{how}.gulfo", grid_file, how)
    with gulfo_reference.open(grid_file) as f:
        fp = f.grid.definition["fingerprint"]
        ref_ids = f.grid.ids()
    want = _ref_read(tmp_path / "reference.gulfo", "v", grid_file)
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
    assert g.fingerprint == fp and np.array_equal(g.ids(), ref_ids)
    gulfo.create(tmp_path / "new.gulfo", grid_file=g).close()  # a resolved grid can be referenced
    with gulfo.open(tmp_path / "new.gulfo", grids=grids) as f:
        assert f.grid.fingerprint == fp
    _against_reference(tmp_path / "new.gulfo", [grid_file])

    added = gulfo.Grids()
    with gulfo.open(tmp_path / "subset.gulfo", grids=grids) as f:
        added.add(f)  # a file on a subset adds its full grid
    with gulfo.open(tmp_path / "reference.gulfo", grids=added) as f:
        _same(f["v"].read().data, want)

    # another grid: skipped when given by path, an error when named for the fingerprint
    gulfo.write_grid(tmp_path / "other.gulfo", _regular_grid()).close()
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
    _build_irregular(tmp_path / "src.gulfo", grid_file, "reference")
    with gulfo.open(tmp_path / "src.gulfo", grids=[grid_file]) as f:
        g = f["v"].grid
        gulfo.create(tmp_path / "ref.gulfo", grid_file=g).close()
        gulfo.create(tmp_path / "sub.gulfo", grid_file=g, cells=g.ids()[:5]).close()
        fp = g.fingerprint
    for name in ("ref", "sub"):
        _against_reference(tmp_path / f"{name}.gulfo", [grid_file])
        with gulfo_reference.open(tmp_path / f"{name}.gulfo", [grid_file]) as r:
            assert r.manifest["grid"]["fingerprint"] == fp
            assert r.grid.count(0) == (5 if name == "sub" else 400)


def test_workers_do_not_change_output(tmp_path, monkeypatch):
    """Chunks are encoded and decoded on threads; the bytes and the values don't depend on
    how many, or on the memory budget (``max_memory=1``: one chunk at a time)."""
    real = gulfo.create
    runs = {"w1": (1, None), "w3": (3, None), "w8": (8, None), "m1": (8, 1), "m200k": (8, 200_000)}
    for k, (n, mm) in runs.items():
        gulfo.set_uuid_seed(1)
        monkeypatch.setattr(gulfo, "create", lambda *a, n=n, mm=mm, **kw: real(*a, **kw, workers=n, max_memory=mm))
        p = tmp_path / f"{k}.gulfo"
        _build_regular(p)
        gulfo.compact(p, tmp_path / f"{k}.c.gulfo", workers=n, max_memory=mm)
    monkeypatch.undo()
    gulfo.set_uuid_seed(None)
    for k in runs:
        for suffix in ("", ".c"):
            assert (tmp_path / f"w1{suffix}.gulfo").read_bytes() == (tmp_path / f"{k}{suffix}.gulfo").read_bytes(), (k, suffix)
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
    spec = importlib.util.spec_from_file_location("range_server", pathlib.Path(__file__).parent / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    log = []
    srv, url = mod.serve(str(tmp_path), log=log)
    yield tmp_path, url, log
    srv.shutdown()


def test_http(http_dir, grid_file):
    """Files, external grids, libraries and collection indexes read over HTTP as locally."""
    d, url, log = http_dir
    _build_regular(d / "r.gulfo")
    log.clear()
    with gulfo_reference.open(d / "r.gulfo") as fa, gulfo.open(url + "r.gulfo") as fb:
        assert len(log) == 1  # the tail read on open holds the metadata
        assert fb.path == url + "r.gulfo"
        _compare_ref(fa, fb)
        want = fa["depth"].read().data
    # small requests: the footer, catalog and pages are read separately, chunks one at a time
    log.clear()
    opts = {"tail": 64, "gap": 0, "max_request": 4096, "workers": 1, "cache": 0}
    with gulfo.open(url + "r.gulfo", reader_options=opts) as f:
        _same(f["depth"].read().data, want)
        _same(f["depth"].read(window=(5, 40, 10, 50), year=2040).data, want[:, 1:2, 5:40, 10:50])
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
    g = gulfo.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 40.0], (40, 40))
    with gulfo.create(d / "b.gulfo", g) as f:
        a = f.create_array("v", "int16", chunks=(1, 32, 32), fill_value=-1)
        a.append({"k": [1]}, RNG.integers(0, 100, (1, 40, 40)).astype("int16"))
        a.write(np.full((1, 4, 6), 7, np.int16), entry=0, window_origin=(3, 5))
        a.write(np.full((1, 5, 2), 9, np.int16), entry=0, window_origin=(5, 8))
    _against_reference(d / "b.gulfo")
    full = _ref_read(d / "b.gulfo", "v")
    with gulfo.open(url + "b.gulfo", reader_options={"tail": 64, "cache": 0}) as fb:
        _same(fb["v"].read(window=(35, 40, 35, 40)).data, full[:, 35:40, 35:40])  # reads the pages
        for w in ((2, 12, 4, 14), (6, 7, 8, 9), (0, 32, 0, 32)):
            log.clear()
            _same(fb["v"].read(window=w).data, full[:, w[0]:w[1], w[2]:w[3]])
            assert len(log) == 1, log
    with pytest.raises(ValueError):
        gulfo.open(url + "r.gulfo", "a")
    with pytest.raises(ValueError):
        gulfo.open(url + "r.gulfo", reader_options={"tial": 1})
    with pytest.raises(FileNotFoundError):
        gulfo.open(url + "missing.gulfo")

    # a stream, and one cut off after its last commit (SPEC §7)
    d1 = RNG.integers(0, 100, (2, 40, 40)).astype("int16")
    with gulfo.create(d / "s.gulfo", g, stream=True) as f:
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
    _same(_ref_read(d / "cut.gulfo", "v"), d1)

    # an external grid at a URL, in a library, and a collection index whose members it names
    (d / "lib").mkdir()
    shutil.copy(grid_file, d / "lib" / "g.gulfo")
    fp = gulfo.open(grid_file).grid.fingerprint
    (d / "lib" / "gulfo-library.json").write_text(json.dumps({"gulfo_library": 1, "grids": [{"fingerprint": fp, "href": "g.gulfo"}]}), encoding="utf-8")
    for i in range(2):
        _build_irregular(d / f"m{i}.gulfo", grid_file, "reference")
    want = _ref_read(d / "m0.gulfo", "v", grid_file)
    for grids in [url + "lib/g.gulfo", url + "lib/", url + "lib/gulfo-library.json", gulfo.Grids(url + "lib/")]:
        with gulfo.open(url + "m0.gulfo", grids=grids) as f:
            _same(f["v"].read().data, want)
    gulfo.write_collection_index(d / "c.gulfoc", [d / "m0.gulfo", d / "m1.gulfo"], grids=grid_file)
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


def _urllib_fetch(calls):
    """A ``fetch`` reader option on urllib, making each batch's requests concurrently."""
    import concurrent.futures
    import urllib.error
    import urllib.request

    def one(req):
        url, rng = req
        r = urllib.request.Request(url, headers={"Range": rng} if rng else {})
        try:
            with urllib.request.urlopen(r, timeout=10) as resp:
                return resp.status, resp.headers.get("Content-Range"), resp.read()
        except urllib.error.HTTPError as e:
            return e.code, None, b""
        except OSError as e:
            return e

    def fetch(batch):
        calls.append(batch)
        with concurrent.futures.ThreadPoolExecutor(8) as ex:
            return list(ex.map(one, batch))

    return fetch


def test_http_fetch(http_dir, grid_file):
    """``fetch`` hands requests to another client: files, grids and libraries read the same."""
    d, url, log = http_dir
    _build_regular(d / "r.gulfo")
    calls = []
    fetch = _urllib_fetch(calls)
    opts = {"fetch": fetch, "tail": 64, "gap": 0, "cache": 0}
    with gulfo_reference.open(d / "r.gulfo") as fa, gulfo.open(url + "r.gulfo", reader_options=opts) as fb:
        _compare_ref(fa, fb)
    assert calls[0] == [(url + "r.gulfo", "bytes=-64")]
    assert any(len(b) > 1 for b in calls)  # a read's ranges come in one batch
    assert sum(map(len, calls)) == len(log)  # every request went through fetch
    with pytest.raises(FileNotFoundError):
        gulfo.open(url + "missing.gulfo", reader_options=opts)

    # grids and libraries at URLs take reader options of their own
    (d / "lib").mkdir()
    shutil.copy(grid_file, d / "lib" / "g.gulfo")
    fp = gulfo.open(grid_file).grid.fingerprint
    (d / "lib" / "gulfo-library.json").write_text(json.dumps({"gulfo_library": 1, "grids": [{"fingerprint": fp, "href": "g.gulfo"}]}), encoding="utf-8")
    _build_irregular(d / "m0.gulfo", grid_file, "reference")
    calls.clear()
    grids = gulfo.Grids(url + "lib/", reader_options={"fetch": fetch})
    with gulfo.open(url + "m0.gulfo", grids=grids, reader_options={"fetch": fetch}) as f:
        _same(f["v"].read().data, _ref_read(d / "m0.gulfo", "v", grid_file))
    urls = {u for b in calls for u, _ in b}
    assert {url + "lib/gulfo-library.json", url + "lib/g.gulfo", url + "m0.gulfo"} <= urls

    # errors: returned per request, raised for the batch, or a malformed answer
    class Down(Exception):
        pass

    def returns(batch):
        return [Down("no route") for _ in batch]

    def raises(batch):
        raise Down("unplugged")

    for f in (returns, raises):
        with pytest.raises(Down):
            gulfo.open(url + "r.gulfo", reader_options={"fetch": f})
    with pytest.raises(ValueError, match="0 responses to 1 requests"):
        gulfo.open(url + "r.gulfo", reader_options={"fetch": lambda b: []})
    with pytest.raises(TypeError, match="content_range"):
        gulfo.open(url + "r.gulfo", reader_options={"fetch": lambda b: [(206, None, "text")]})
    with pytest.raises(TypeError, match="callable"):
        gulfo.open(url + "r.gulfo", reader_options={"fetch": 1})


def test_io_stats_local(tmp_path):
    _build_regular(tmp_path / "r.gulfo")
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

    _build_regular(tmp_path / "r.gulfo")
    handler = type("H", (http.server.SimpleHTTPRequestHandler,), {"log_message": lambda *a: None})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(handler, directory=str(tmp_path)))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        with gulfo_reference.open(tmp_path / "r.gulfo") as fa, gulfo.open(f"http://127.0.0.1:{srv.server_address[1]}/r.gulfo") as fb:
            _compare_ref(fa, fb)
    finally:
        srv.shutdown()


# --- crosswalks --------------------------------------------------------------------------------


def _boxes(x0, y0, size, nx, ny):
    return np.array([shapely.box(x0 + i * size, y0 + j * size, x0 + (i + 1) * size, y0 + (j + 1) * size)
                     for j in range(ny) for i in range(nx)], dtype=object)


def _grid_of(tmp_path, name, grid):
    p = tmp_path / f"{name}.gulfo"
    gulfo.write_grid(p, grid).close()
    return p


def _irregular_of(tmp_path, name, geoms, **kw):
    return _grid_of(tmp_path, name, gulfo.IrregularGrid.from_geometries(np.arange(len(geoms)) + 100, geoms, "EPSG:26915",
                                                                         min_cells=4, **kw))


def _blocking_agrees(xa, xb, values, fill=None, reverse=False):
    """Every method gives the same result (up to summation order) whether pairs are processed in
    blocks or not."""
    for method in gulfo.METHODS:
        a, b = xa.project(values, method, fill=fill, reverse=reverse), xb.project(values, method, fill=fill, reverse=reverse)
        assert a.shape == b.shape and a.dtype == b.dtype
        np.testing.assert_allclose(a, b, rtol=1e-12, equal_nan=True)


def test_crosswalk_overlay(tmp_path):
    src = _boxes(0, 0, 100, 10, 8)
    src[[3, 17]] = None  # cells without geometry have no pairs
    sp, tp = _irregular_of(tmp_path, "src", src), _irregular_of(tmp_path, "tgt", _boxes(-40, 30, 330, 3, 3))
    xp = gulfo.write_crosswalk(tmp_path / "xw.gulfo", sp, tp)
    assert gulfo_reference.check(xp, grids=[sp, tp]).errors == []
    with gulfo.open_crosswalk(xp, grids=[sp, tp]) as xa:
        xb = gulfo.Crosswalk(gulfo._gulfo.open_crosswalk(str(xp), gulfo.Grids(sp, tp)._native, 7))
        assert xa.kind == "overlay" and xa.pixels is None
        with gulfo.open(sp) as s, gulfo.open(tp) as t:
            assert xa.source.fingerprint == s.grid.fingerprint and xa.target.fingerprint == t.grid.fingerprint
            src_geoms, tgt_geoms = s.grid.geometries(), t.grid.geometries()
        ta, tb = xa.table(), xb.table()
        assert ta.equals(tb) and len(ta) > 0
        n_src, n_tgt = xa.source.count, xa.target.count
        assert n_src == 80 and n_tgt == 9
        values = RNG.integers(0, 5, (2, 3, n_src)).astype(float)
        values[0, 1, :20] = np.nan
        values[1, 0, 5:9] = -9
        _blocking_agrees(xa, xb, values, fill=-9.0)
        _blocking_agrees(xa, xb, values[0, 0])
        _blocking_agrees(xa, xb, RNG.random((2, n_tgt)) * 7, reverse=True)
        _blocking_agrees(xa, xb, RNG.integers(0, 4, (2, n_tgt)).astype("int32"), reverse=True)
        ints = RNG.integers(0, 4, n_src).astype("int16")
        _blocking_agrees(xa, xb, ints)
        _blocking_agrees(xa, xb, ints, fill=-1)
        # a constant's mean is the constant wherever a target overlaps a source cell
        m = xa.project(np.full(n_src, 2.5), "mean")
        covered = np.array([any(g is not None and t.intersection(g).area > 0 for g in src_geoms) for t in tgt_geoms])
        assert np.allclose(m[covered], 2.5) and covered.any()
        # target cells inside the sources take each overlapping source in proportion: a sum of
        # area densities is the area of the target
        dens = np.array([0.0 if g is None else g.area for g in src_geoms])
        s_ = xa.project(dens, "sum")
        inside = [i for i, t in enumerate(tgt_geoms) if shapely.box(0, 0, 1000, 800).contains(t) and not t.intersects(shapely.union_all(_boxes(0, 0, 100, 10, 8)[[3, 17]]))]
        assert inside
        for i in inside:
            assert math.isclose(s_[i], tgt_geoms[i].area, rel_tol=1e-9)
        with pytest.raises(ValueError):
            xa.project(np.ones(5))
        with pytest.raises(ValueError):
            xa.project(np.ones(n_src), "median")
    with pytest.raises(gulfo.GridNotFound):
        gulfo.open_crosswalk(xp, grids=[sp])
    with pytest.raises(gulfo.FormatError):
        gulfo.open_crosswalk(sp)


def _zones(tmp_path):
    mask = np.ones((30, 40), bool)
    mask[:3, :5] = False
    sp = _grid_of(tmp_path, "r", gulfo.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40), mask=mask, levels=1))
    geoms = np.array([shapely.box(-20, 95, 105, 260), shapely.box(105, 95, 250, 260),
                      shapely.Polygon([(150, 20), (390, 20), (390, 200)]), shapely.box(0, 0, 60, 60), None], dtype=object)
    return sp, _irregular_of(tmp_path, "zones", geoms, geometry_encoding="polygons"), mask, geoms


def test_crosswalk_zones(tmp_path):
    sp, tp, mask, geoms = _zones(tmp_path)
    xp = gulfo.write_crosswalk(tmp_path / "z.gulfo", sp, tp, chunks=(8, 16))  # several blocks of chunk rows
    assert gulfo_reference.check(xp, grids=[sp, tp]).errors == []
    with gulfo.open_crosswalk(xp, grids=[sp, tp]) as x, gulfo.open(tp) as t:
        assert x.kind == "zones"
        # the zone of each pixel (NaN for none) covers the pixel's centre
        zone = x.project(np.arange(len(geoms), dtype=float), "mean", reverse=True)
        assert zone.shape == (30, 40)
        rows, cols = np.mgrid[0:30, 0:40]
        cx, cy = cols * 10 + 5, 300 - rows * 10 - 5
        tg = t.grid.geometries()
        for r in range(30):
            for c in range(40):
                hit = [i for i, g in enumerate(tg) if g is not None and g.covers(shapely.Point(cx[r, c], cy[r, c]))]
                if not mask[r, c] or not hit:
                    assert np.isnan(zone[r, c]), (r, c)
                else:
                    assert int(zone[r, c]) in hit, (r, c, zone[r, c], hit)
        zi = np.full((30, 40), -1)
        ok = ~np.isnan(zone)
        zi[ok] = zone[ok].astype(np.int64)
        assert np.array_equal(np.asarray(x.pixels), np.bincount(zi[ok], minlength=len(tg)))
        values = RNG.integers(0, 6, (3, 30, 40)).astype("float32")
        values[1, 10:20] = np.nan
        mx = x.project(values, "max")
        n = x.project(values, "count")
        for z in range(len(tg)):
            for e in range(3):
                v = values[e][zi == z]
                v = v[~np.isnan(v)]
                assert n[e, z] == len(v)
                if len(v):
                    assert mx[e, z] == v.max()
        with pytest.raises(ValueError):
            x.table()
        # a selection of all level-0 cells
        with gulfo.open(sp) as f, gulfo.create(tmp_path / "v.gulfo", grid_file=f) as f2:
            f2.create_array("v", "float32", chunks=(1, 30, 40), fill_value=-1.0).append({"k": [1]}, values[:1])
        with gulfo.open(tmp_path / "v.gulfo", grids=[sp]) as f:
            got, want = x.project(f["v"].read(), "max"), x.project(f["v"].read().data, "max")
            has = np.asarray(x.pixels) > 0  # (a zone without pixels gets the array's fill value)
            _same(got[:, has], want[:, has])
            assert (got[:, ~has] == -1).all()
            with pytest.raises(ValueError):
                x.project(f["v"].read(window=(1, 5, 0, 40)))


@pytest.mark.parametrize("target", [([40, 0, 0, 0, -40, 240], (6, 3)), ([25, 0, 5, 0, -25, 233], (9, 5))])
def test_crosswalk_resample(tmp_path, target):
    mask = np.ones((24, 12), bool)
    mask[5:9, 2:7] = False
    sp = _grid_of(tmp_path, "s", gulfo.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 240], (24, 12), mask=mask, levels=1))
    tmask = np.ones(target[1], bool)
    tmask[0, 0] = False
    tp = _grid_of(tmp_path, "t", gulfo.RegularGrid("EPSG:26915", *target, mask=tmask, levels=0))
    with gulfo.open(sp) as sb, gulfo.open(tp) as tb:
        xa = gulfo.Crosswalk(gulfo._gulfo.resample(sb._native, tb._native, True, None))
        xb = gulfo.Crosswalk(gulfo._gulfo.resample(sb._native, tb._native, True, 7))
        assert gulfo.Crosswalk.resample(sb.grid, tb).kind == "resample"
        values = RNG.random((2, 24, 12)) * 4
        values[0, 0, :] = -1
        _blocking_agrees(xa, xb, values, fill=-1)
        _blocking_agrees(xa, xb, RNG.integers(0, 4, (2, *target[1])).astype("int64"), reverse=True)
        m = xa.project(np.full((24, 12), 3.0), "mean")
        assert np.allclose(m[~np.isnan(m)], 3.0) and (~np.isnan(m)).any()
        other = gulfo.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (2, 2))
        with gulfo.create(tmp_path / "w.gulfo", other) as w, pytest.raises(ValueError):
            gulfo.Crosswalk.resample(sb, w)


def _coverage_with_multipart():
    """A topology grid's cells: boxes, one of them in two parts, one without geometry."""
    g = _boxes(0, 0, 100, 6, 5)
    g[7] = shapely.union(g[7], g[29])
    g[29] = None
    return g


def _norm(geoms):
    return [None if g is None else shapely.to_wkb(shapely.normalize(g)) for g in geoms]


def _same_shapes(a, b):
    """Geometries equal as point sets (a vertex in a straight run may be dropped), None alike."""
    a, b = list(a), list(b)
    assert len(a) == len(b)
    for i, (x, y) in enumerate(zip(a, b)):
        assert (x is None) == (y is None), i
        if x is not None:
            assert shapely.equals(x, y), i


@pytest.mark.parametrize("encoding", ["topology", "polygons"])
def test_geometries(tmp_path, encoding):
    """Geometries and parents read as the reference reader decodes them; points fall in their
    cells."""
    src = _coverage_with_multipart()
    p = _grid_of(tmp_path, "g", gulfo.IrregularGrid.from_geometries(np.arange(30), src, "EPSG:26915", min_cells=4,
                                                                     geometry_encoding=encoding))
    _against_reference(p)
    with gulfo_reference.open(p) as a, gulfo.open(p) as b:
        assert b.grid.levels == a.grid.levels > 0
        for level in range(a.grid.levels + 1):
            assert _norm(b.grid.geometries(level)) == _norm(a.grid.geometries(level))
        assert _norm(b.grid.geometries(0)) == _norm(src[np.asarray(b.grid.ids())])
        assert sum(g is None for g in b.grid.geometries(0)) == 1
        assert {shapely.get_type_id(g) for g in b.grid.geometries(0) if g is not None} == {3, 6}
        for level in range(1, a.grid.levels + 1):
            _same(a.grid.parent(level).astype(np.int64), np.asarray(b.grid.parent(level), np.int64))
        with pytest.raises(ValueError):
            b.grid.parent(0)
        for level in range(a.grid.levels + 1):
            gs = b.grid.geometries(level)
            for i, g in enumerate(gs):
                if g is not None:
                    x, y = shapely.get_coordinates(shapely.point_on_surface(g))[0]
                    assert b.grid.cell_at(x, y, level) == i
            assert b.grid.cell_at(-1e6, -1e6, level) is None
        with gulfo.create(tmp_path / "s.gulfo", grid_file=b, cells=b.grid.ids()[::4]) as s:
            keep = np.sort(b.grid.index_of(b.grid.ids()[::4]))
            assert _norm(s.grid.geometries()) == _norm([b.grid.geometries()[i] for i in keep])
            with pytest.raises(ValueError):
                s.grid.geometries(1)
            with pytest.raises(ValueError):
                s.grid.parent(1)
            for j, i in enumerate(keep):
                g = b.grid.geometries()[i]
                if g is not None:
                    x, y = shapely.get_coordinates(shapely.point_on_surface(g))[0]
                    assert s.grid.cell_at(x, y) == j
    with gulfo.open(_grid_of(tmp_path, "r", gulfo.RegularGrid("EPSG:26915", [1, 0, 0, 0, -1, 0], (2, 2)))) as r, pytest.raises(ValueError):
        r.grid.geometries()


def test_write_crosswalk_overlay(tmp_path, grid_file):
    sp = _irregular_of(tmp_path, "src", _coverage_with_multipart())
    tp = _irregular_of(tmp_path, "tgt", _boxes(-40, 30, 230, 3, 3))
    shutil.copy(grid_file, tmp_path / "poly.gulfo")  # polygons encoding, cells without geometry
    for name, s, t in [("a", sp, tp), ("b", tp, sp), ("c", tmp_path / "poly.gulfo", tp)]:
        pa_, pb = tmp_path / f"{name}-path.gulfo", tmp_path / f"{name}-obj.gulfo"
        gulfo.write_crosswalk(pa_, s, t, attrs={"title": name})
        with gulfo.open(s) as f:  # a path, a File and a Grid all work, and write the same
            assert gulfo.write_crosswalk(pb, f if name == "a" else s, t if name != "b" else gulfo.open(t).grid,
                                         attrs={"title": name}) == str(pb)
        with gulfo.open_crosswalk(pa_, grids=[s, t]) as x, gulfo.open_crosswalk(pb, grids=[s, t]) as y:
            assert x.kind == "overlay" and len(x.table()) > 0 and x.table().equals(y.table())
        assert gulfo_reference.check(pb, grids=[s, t]).errors == []


def test_write_crosswalk_zones(tmp_path):
    sp, tp, _, _ = _zones(tmp_path)
    pixels = []
    for chunks in [(8, 16), (512, 512)]:
        p = tmp_path / f"z{chunks[0]}.gulfo"
        gulfo.write_crosswalk(p, sp, tp, chunks=chunks)
        assert gulfo_reference.check(p, grids=[sp, tp]).errors == []
        with gulfo.open_crosswalk(p, grids=[sp, tp]) as x:
            pixels.append(np.asarray(x.pixels))
    _same(pixels[0], pixels[1])


def test_write_crosswalk_errors(tmp_path, grid_file, monkeypatch):
    r = _grid_of(tmp_path, "r", gulfo.RegularGrid("EPSG:26915", [10, 0, 0, 0, -10, 300], (30, 40)))
    r4326 = _grid_of(tmp_path, "r4326", gulfo.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (3, 4)))
    rot = _grid_of(tmp_path, "rot", gulfo.RegularGrid("EPSG:26915", [10, 1, 0, 0, -10, 300], (30, 40)))
    out = tmp_path / "x.gulfo"
    with pytest.raises(TypeError, match="resample"):
        gulfo.write_crosswalk(out, grid_file, r)
    with pytest.raises(ValueError, match="different CRSs"):
        gulfo.write_crosswalk(out, r4326, grid_file)
    with monkeypatch.context() as m:
        m.setitem(sys.modules, "pyproj", None)  # without pyproj, different CRS strings can't be compared
        with pytest.raises(ValueError, match="install pyproj"):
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


def _library_dir(d, grid_file):
    """A directory with each kind of thing a library lists."""
    shutil.copy(grid_file, d / "g.grid.gulfo")
    _build_regular(d / "regular.gulfo")
    for how in ("embed", "reference", "subset"):
        _build_irregular(d / f"{how}.gulfo", d / "g.grid.gulfo", how)
    (d / "coll").mkdir()
    for i in range(2):
        _build_irregular(d / "coll" / f"m{i}.gulfo", d / "g.grid.gulfo", "reference")
    gulfo.write_collection_index(d / "coll" / "v.gulfoc", sorted((d / "coll").glob("m*.gulfo")), grids=d / "g.grid.gulfo")
    gulfo.write_grid(d / "zones.gulfo", gulfo.IrregularGrid.from_geometries(np.arange(4), _boxes(0, 0, 2500, 2, 2), "EPSG:26915")).close()
    gulfo.write_crosswalk(d / "xw.gulfo", d / "g.grid.gulfo", d / "zones.gulfo", attrs={"title": "to zones"})
    (d / "junk.gulfo").write_bytes(b"not a Gulfo file")
    (d / "kid").mkdir()
    gulfo.write_grid(d / "kid" / "r.gulfo", gulfo.RegularGrid("EPSG:26915", [5, 0, 0, 0, -5, 100], (20, 20))).close()
    gulfo.write_library(d / "kid", title="Kid")


def test_library_build(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    kw = {"title": "Lib", "description": "Everything", "attrs": {"owner": "x"}}
    b = gulfo.build_library(tmp_path, **kw)
    assert [s["href"] for s in b.pop("skipped")] == ["junk.gulfo"]
    assert b["title"] == "Lib" and b["description"] == "Everything"
    assert {d["href"] for d in b["datasets"]} == {"regular.gulfo", "embed.gulfo", "reference.gulfo", "subset.gulfo", "coll/v.gulfoc"}
    assert all(g["proj:bbox"] for g in b["grids"]) and all("bbox" in g for g in b["grids"])
    with gulfo.open(grid_file) as f:
        assert f.grid.fingerprint in {g["fingerprint"] for g in b["grids"]}
    assert len(b["crosswalks"]) == 1
    b1 = gulfo.build_library(tmp_path, max_distinct=1)
    b1.pop("skipped")
    assert {d["href"] for d in b1["datasets"]} == {d["href"] for d in b["datasets"]}


def test_library_read(tmp_path, grid_file):
    _library_dir(tmp_path, grid_file)
    path = gulfo.write_library(tmp_path, title="Lib")
    assert path == str(tmp_path / "gulfo-library.json")
    text = (tmp_path / "gulfo-library.json").read_text(encoding="utf-8")
    assert text.startswith('{\n "gulfo_library": 1,\n "updated": "') and text.endswith("}\n")
    lb = gulfo.open_library(tmp_path)
    assert lb.location == str(tmp_path / "gulfo-library.json") and lb.title == "Lib"
    fp = lb.record("reference.gulfo")["grid"]
    assert len(lb.crosswalks_for(fp)) == 1
    kid_fp = lb.children[0]["grids"][0]
    assert lb.grid_href(kid_fp) == str(tmp_path / "kid" / "r.gulfo")
    assert lb.grid_href("sha256:none") is None
    assert [x.title for x in lb.walk()] == ["Lib", "Kid"]
    with lb.open("reference.gulfo") as f:
        assert f.grid.fingerprint == fp
    with lb.open_collection("coll/v.gulfoc") as c:
        assert c["v"].read().data.shape[0] == 4
    with lb.open_crosswalk(lb.crosswalks[0]) as x:
        assert x.kind == "overlay"
    with gulfo.open(tmp_path / "reference.gulfo", grids=lb) as f:
        assert f.grid.fingerprint == fp
    assert lb.stale() == []
    with gulfo.open(tmp_path / "regular.gulfo", "a") as f:
        f["cls"].append({"run": [9]})
    (tmp_path / "embed.gulfo").unlink()
    assert [r["href"] for r in lb.stale()] == ["embed.gulfo", "regular.gulfo", "regular.gulfo"]
    with pytest.raises(gulfo.FormatError):
        (tmp_path / "x.json").write_text('{"title": "no"}', encoding="utf-8")
        gulfo.open_library(tmp_path / "x.json")


def test_library_http(http_dir, grid_file):
    d, url, _ = http_dir
    _library_dir(d, grid_file)
    gulfo.write_library(d, title="Lib")
    lb = gulfo.open_library(url + "/")
    assert lb.location == url + "/gulfo-library.json"
    assert [x.title for x in lb.walk()] == ["Lib", "Kid"]
    assert lb.grid_href(lb.children[0]["grids"][0]) == url + "/kid/r.gulfo"
    with lb.open("subset.gulfo") as f:
        _same(_ref_read(d / "subset.gulfo", "v", grid_file), f["v"].read().data)
    assert lb.stale() == []


# --- the command ---------------------------------------------------------------------------------


def test_cli(tmp_path, grid_file, capsys):
    from gulfo import cli

    _library_dir(tmp_path, grid_file)

    def run(*argv):
        code = cli.main(list(argv))
        out, err = capsys.readouterr()
        return code, out, err

    b = run("library", str(tmp_path), "--title", "Lib")
    assert b[0] == 0 and b[1].startswith(f"{tmp_path / 'gulfo-library.json'}: 5 datasets, ") and "skipped junk.gulfo" in b[2]
    assert run("stale", str(tmp_path)) == (0, "", "")
    (tmp_path / "embed.gulfo").unlink()
    assert run("stale", str(tmp_path)) == (1, "embed.gulfo\n", "")
    code, out, err = run("stale", str(tmp_path / "none"))
    assert code == 2 and out == "" and err.startswith("gulfo: ")
    (tmp_path / "bad.json").write_text("{}", encoding="utf-8")
    code, _, err = run("stale", str(tmp_path / "bad.json"))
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


def test_clean_coverage():
    v = _voronoi(300)
    for q in (0.01, 0.5):
        c = gulfo.clean_coverage(v, quantum=q)
        assert len(c) == len(v)
        assert shapely.coverage_is_valid(c)
        xy = shapely.get_coordinates(c)
        assert np.allclose(np.round(xy / q) * q, xy, atol=1e-9)
        assert np.allclose(shapely.area(c), shapely.area(v), atol=q * 1000 * 4)
        assert math.isclose(shapely.area(c).sum(), 1e6, rel_tol=1e-6)
    assert gulfo.detect_quantum(gulfo.clean_coverage(v, quantum=0.01)) == 0.01
    assert gulfo.detect_quantum(_boxes(0.5, 0, 1, 2, 2)) == 0.1
    s = gulfo.snap(v, 0.01)
    xy = shapely.get_coordinates(s)
    assert np.allclose(np.round(xy / 0.01) * 0.01, xy, atol=1e-9) and len(s) == len(v)


@pytest.mark.parametrize("encoding", ["topology", "polygons"])
@pytest.mark.parametrize("group_rows", [8192, 40])
@pytest.mark.parametrize("stream", [False, True])
def test_build_irregular(tmp_path, encoding, group_rows, stream):
    """New grids pass the reference checker (fingerprints recomputed, statistics, parents) and
    decode to the geometries given."""
    geoms = gulfo.clean_coverage(_voronoi(500), quantum=0.01)
    geoms[[4, 77]] = None
    ids = RNG.permutation(len(geoms)) + 10
    g = gulfo.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=8, geometry_encoding=encoding, group_rows=group_rows)
    assert g.levels >= 3 and g.geometry_encoding == encoding
    gulfo.write_grid(tmp_path / "g.grid.gulfo", g).close()
    with gulfo.create(tmp_path / "f.gulfo", g, attrs=ATTRS, stream=stream) as f:
        a = f.create_array("v", "float32", chunks=(1, 64), fill_value=math.nan, overview="mean")
        a.append(_catalog([1, 2], 0), np.arange(2 * len(geoms), dtype=np.float32).reshape(2, -1))
    _against_reference(tmp_path / "g.grid.gulfo")
    _against_reference(tmp_path / "f.gulfo")
    with gulfo_reference.open(tmp_path / "g.grid.gulfo") as r, gulfo.open(tmp_path / "g.grid.gulfo") as f:
        assert r.grid.counts == list(g.counts)
        if group_rows == 40:
            assert r.grid.group_bounds(0) is not None
        order = np.argsort(ids)
        by_id = dict(zip(ids[order].tolist(), geoms[order]))
        _same_shapes(f.grid.geometries(0), [by_id[i] for i in f.grid.ids(0).tolist()])
        for level in range(g.levels + 1):
            assert _norm(f.grid.geometries(level)) == _norm(g.geometries(level)) == _norm(r.grid.geometries(level))
            assert (f.grid.ids(level) == g.ids(level)).all() and (r.grid.ids(level) == g.ids(level)).all()
        for level in range(1, g.levels + 1):
            assert (r.grid.parent(level) == g.parent(level)).all()


@pytest.mark.parametrize("kw", [{"min_cells": 4}, {"min_cells": 4, "quantum": 1}, {"min_cells": 4, "levels": 1, "simplify": False},
                                {"levels": 0}, {"min_cells": 4, "geometry_encoding": "polygons", "simplify": False}])
def test_build_irregular_edge_cases(tmp_path, kw):
    """Holes, isolated rings, multipart cells and cells without geometry."""
    geoms = _holed_coverage()
    g = gulfo.IrregularGrid.from_geometries(np.arange(len(geoms)) * 3, geoms, "EPSG:26915", **kw)
    with gulfo.write_grid(tmp_path / "g.gulfo", g) as f:
        assert f.grid.levels == g.levels
    _against_reference(tmp_path / "g.gulfo")
    with gulfo_reference.open(tmp_path / "g.gulfo") as r:
        assert _norm(r.grid.geometries(0)) == _norm(geoms[np.asarray(r.grid.ids(0)) // 3])


def test_new_irregular_grid_is_usable(tmp_path):
    """The file ``create`` returns reads its new grid back before it is closed."""
    geoms = _holed_coverage()
    g = gulfo.IrregularGrid.from_geometries(np.arange(len(geoms)) + 1, geoms, "EPSG:26915", min_cells=4)
    assert g.geometry_encoding == "topology" and g.topology["quantum"] == 10.0 and g.spatial_shape(1) == (16,)
    with gulfo.create(tmp_path / "f.gulfo", g) as f:
        assert f.grid.type == "irregular" and f.grid.levels == g.levels
        assert _norm(f.grid.geometries(1)) == _norm(g.geometries(1))
        # by bounding box: the cell in the hole, the ring around it, and the two-part cell
        assert set(f.grid.ids()[f.grid.cells_in_bbox((24, 24, 26, 26))]) == {1, 10, 19}
        a = f.create_array("v", "int32", chunks=(1, 16), fill_value=-1, overview="max")
        a.append(_catalog([1], 0), np.arange(len(geoms), dtype=np.int32)[None])
        fp = f.grid.fingerprint
    _against_reference(tmp_path / "f.gulfo")
    with gulfo_reference.open(tmp_path / "f.gulfo") as r:
        assert r.grid.compute_fingerprint() == fp
        assert (r["v"].read().data.ravel() == np.arange(len(geoms))).all()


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


def _event_keys(events):
    out = []
    for e in events:
        k = type(e).__name__
        if k in ("GridEvent", "EndEvent"):
            out.append((k,))
        elif k == "SchemaEvent":
            out.append((k, e.name))
        elif k == "CatalogEvent":
            out.append((k, e.name, e.start, len(e.rows)))
        else:
            out.append((k, e.name, e.level, tuple(e.coords), e.start))
    return out


@pytest.mark.parametrize("build", ["regular", "irregular", "subset", "stream"])
def test_stream_read(tmp_path, grid_file, build):
    """Sequential reading, from a file object that can't seek, assembles the arrays that
    random-access reads give."""
    p = tmp_path / "s.gulfo"
    grids = None
    if build == "regular":
        _build_regular(p)
    elif build == "stream":
        with gulfo.create(p, _regular_grid(), stream=True) as f:
            a = f.create_array("v", "float32", axes={"t": [0, 1]}, chunks=(1, 2, 32, 32), overview="max")
            a.append({"k": [1, 2]}, np.round(RNG.random((2, 2, 70, 90)), 2).astype("float32"))
            f.flush()
            a.append({"k": [3]}, np.round(RNG.random((1, 2, 70, 90)), 2).astype("float32"))
    else:
        _build_irregular(p, grid_file, "reference" if build == "irregular" else "subset")
        grids = [grid_file]
    _against_reference(p, grids)
    b = p.read_bytes()
    full = list(gulfo.stream.iter_stream(io.BufferedReader(_NoSeek(b)), grids=grids, decode=True))
    lazy = list(gulfo.stream.iter_stream(io.BytesIO(b), grids=grids, decode=False))
    assert _event_keys(full) == _event_keys(lazy)
    assert all(e.data is None for e in lazy if type(e).__name__ == "ChunkEvent")
    assert full[-1].manifest is not None and (build != "regular" or len([e for e in full if type(e).__name__ == "SchemaEvent"]) > 3)
    with gulfo.open(p, grids=grids) as f:
        assert full[0].grid.fingerprint == f.grid.fingerprint
    gb, rb = gulfo.stream.read_stream(io.BytesIO(b), grids=grids)
    with gulfo.open(p, grids=grids) as f:
        assert gb.fingerprint == f.grid.fingerprint and gb.spatial_shape(0) == f.grid.spatial_shape(0)
        assert sorted(rb) == sorted(f.arrays)
        for name in rb:
            _frames(rb[name]["catalog"], f[name].catalog)
            assert sorted(rb[name]["levels"]) == list(range(f[name].levels + 1))
            if build != "regular":  # (the regular build overwrites chunks after an axis grows)
                for lv, x in rb[name]["levels"].items():
                    _same(x, f[name].read(level=lv).data)
    # a cut-off stream fails or ends early, after a prefix of the events
    keys = _event_keys(full)
    for n in (len(b) // 2, len(b) - 3, len(b) - 30):
        out = []
        try:
            out.extend(gulfo.stream.iter_stream(io.BytesIO(b[:n]), grids=grids))
        except gulfo.FormatError:
            pass
        got = _event_keys(out)
        assert got == keys[: len(got)], n
        if n < len(b) - 32:  # (without just the trailer, every event can still be read)
            assert len(got) < len(keys), n
    bad = bytearray(b)
    bad[200] ^= 0xFF
    with pytest.raises(gulfo.FormatError):
        list(gulfo.stream.iter_stream(io.BytesIO(bytes(bad)), grids=grids))


def test_stream_read_keeps_catalog_types():
    """Every column type of the corpus's catalogs comes back from a stream as stored."""
    path = pathlib.Path(__file__).parents[3] / "conformance" / "files" / "regular.gulfo"
    _, rb = gulfo.stream.read_stream(io.BytesIO(path.read_bytes()))
    with gulfo.open(path) as f:
        for name in f.arrays:
            _frames(rb[name]["catalog"], f[name].catalog)


def test_stream_catalog_pieces():
    """A later piece's rows replace an earlier one's; rows come back in order."""
    a = pl.DataFrame({"k": pl.Series([1, 2, 3], dtype=pl.UInt8), "s": ["a", "b", "c"]})
    b = pl.DataFrame({"k": pl.Series([9], dtype=pl.UInt8), "s": ["z"]})
    got = gulfo.stream._catalog([(0, a), (3, a.head(1)), (1, b)])
    _frames(got, pl.DataFrame({"k": pl.Series([1, 9, 3, 1], dtype=pl.UInt8), "s": ["a", "z", "c", "a"]}))
    assert gulfo.stream._catalog([]).is_empty()


def test_stream_read_errors_pass_through(tmp_path):
    """An exception from the file object's read reaches the caller unchanged."""
    p = tmp_path / "s.gulfo"
    _build_regular(p)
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


def test_chunk_cache(tmp_path):
    path = tmp_path / "cache.gulfo"
    _build_regular(path)
    with gulfo.open(path) as f:
        plain = f["depth"].read().data
        series = f["depth"].read(0, window=(35, 36, 45, 46)).data
    old = gulfo.set_chunk_cache(64 << 20)
    try:
        assert old == 0
        before = gulfo.chunk_cache_stats()
        with gulfo.open(path) as f:
            np.testing.assert_array_equal(f["depth"].read().data, plain)
            mid = gulfo.chunk_cache_stats()
            assert mid["misses"] > before["misses"] and mid["chunks"] > 0
            np.testing.assert_array_equal(f["depth"].read(0, window=(35, 36, 45, 46)).data, series)
            np.testing.assert_array_equal(f["depth"].read().data, plain)
        after = gulfo.chunk_cache_stats()
        assert after["misses"] == mid["misses"] and after["hits"] > mid["hits"]
        assert after["capacity"] == 64 << 20
    finally:
        assert gulfo.set_chunk_cache(old) == 64 << 20
    assert gulfo.chunk_cache_stats()["bytes"] == 0


def test_set_limits(tmp_path):
    path = tmp_path / "limits.gulfo"
    _build_regular(path)
    old = gulfo.set_limits(chunk_bytes=1000)  # under the 8 kB chunks of "depth"
    try:
        assert old == {"json_bytes": 256 << 20, "table_bytes": 2 << 30, "chunk_bytes": 1 << 30}
        with pytest.raises(gulfo.FormatError, match="exceed the limit"), gulfo.open(path) as f:
            f["depth"].read()
        gulfo.set_limits(chunk_bytes=old["chunk_bytes"], json_bytes=64)
        with pytest.raises(gulfo.FormatError):
            gulfo.open(path)
    finally:
        assert gulfo.set_limits(**old)["json_bytes"] == 64
    with gulfo.open(path) as f:
        assert f["depth"].read().data.shape == (3, 4, 70, 90)
