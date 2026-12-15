import io
import math
import os
import pathlib
import struct

import numpy as np
import pytest
import shapely

import gulfo_reference
from gulfo_reference import codecs
from gulfo_reference import container as C
from gulfo_reference.grid import compute_fingerprint
from gulfo_reference.stream import read_stream

RNG = np.random.default_rng(42)


# ---------------------------------------------------------------- codecs
@pytest.mark.parametrize("dtype", ["float32", "float64", "int16", "int32", "uint8"])
def test_codecs_roundtrip(dtype):
    a = RNG.random((3, 20, 50)) * 100
    if np.dtype(dtype).kind == "f":
        a = np.round(a, 2).astype(dtype)
        a[0, 0, :5] = np.nan
    else:
        a = a.astype(dtype)
    pipes = codecs.default_pipelines(np.dtype(dtype), axis=1, sample=a.ravel())
    for p in pipes:
        try:
            b = codecs.encode(a, p)
        except codecs.NotApplicable:
            continue
        back = codecs.decode(b, p, a.dtype, a.shape)
        assert back.tobytes() == a.tobytes(), p  # bit-exact, including NaN payloads
    i, b = codecs.encode_best(a, pipes)
    assert codecs.decode(b, pipes[i], a.dtype, a.shape).tobytes() == a.tobytes()


def test_decode_box_matches_full_decode():
    rng = np.random.default_rng(1)
    shape = (2, 6, 9, 11)
    ints = rng.integers(-2**31, 2**31, shape, dtype=np.int32)  # wraps on purpose
    floats = np.round(rng.normal(size=shape) * 100, 2) + 0.0  # no -0.0
    nan = floats.copy()
    nan[0, 1, 2, :4] = np.nan
    cases = [(ints, [{"name": "delta", "axis": ax}, {"name": "pcodec", "level": 8}]) for ax in range(4)]
    cases += [
        (ints, [{"name": "delta", "axis": 1}, {"name": "delta", "axis": 3}, {"name": "bytes"},
                {"name": "shuffle", "element_size": 4}, {"name": "zstd", "level": 1}]),
        (ints, [{"name": "bytes"}, {"name": "zstd", "level": 1}]),
        (floats, [{"name": "xor", "axis": 1}, {"name": "bytes"}, {"name": "zstd", "level": 1}]),
        (floats, [{"name": "decimal", "exponent": 2}, {"name": "delta", "axis": 1}, {"name": "pcodec"}]),
        (nan, [{"name": "decimal", "exponent": 2, "mask": True}, {"name": "delta", "axis": 1},
               {"name": "pcodec"}]),  # side data: decoded in full, then cut
    ]
    for a, p in cases:
        b = codecs.encode(a, p)
        for _ in range(20):
            lo = [int(rng.integers(n)) for n in shape]
            box = [(o, int(rng.integers(o + 1, n + 1))) for o, n in zip(lo, shape)]
            if rng.random() < 0.3:  # a single position along the delta axis: the reduction path
                box[1] = (box[1][0], box[1][0] + 1)
            want = a[tuple(slice(*r) for r in box)]
            got = codecs.decode(b, p, a.dtype, a.shape, box)
            assert got.shape == want.shape and got.tobytes() == want.tobytes(), (p, box)


@pytest.mark.parametrize("shape", [(3, 5, 7), (1, 4, 6), (4, 1, 3), (2, 0, 3)])
def test_delta_and_xor_round_trip_on_every_axis(shape):
    rng = np.random.default_rng(0)
    ints = rng.integers(-2**31, 2**31, shape, dtype=np.int32)  # wraps on purpose
    floats = rng.normal(size=shape).astype(np.float64)
    for ax in range(len(shape)):
        for a, step in ((ints, "delta"), (floats, "xor")):
            p = [{"name": step, "axis": ax}, {"name": "bytes"}, {"name": "zstd", "level": 1}]
            assert np.array_equal(codecs.decode(codecs.encode(a, p), p, a.dtype, a.shape), a)
            if step == "delta":  # the stored values are the first slab, then differences
                d = codecs.encode(a, [{"name": "delta", "axis": ax}, {"name": "bytes"}])
                ref = np.concatenate([a.take(range(min(1, a.shape[ax])), axis=ax), np.diff(a, axis=ax)], axis=ax)
                assert d == ref.astype("<i4").tobytes()


def test_shared_steps_are_cached_without_changing_results():
    a = np.random.default_rng(1).integers(0, 50, (2, 6, 300)).cumsum(1).astype(np.int32)
    pipes = codecs.default_pipelines(a.dtype, axis=1)
    cache = {}
    for p in pipes:
        assert codecs.encode(a, p, cache) == codecs.encode(a, p)
    assert codecs.default_pipelines("int32", axis=1)[0] == [{"name": "delta", "axis": 1}, {"name": "pcodec", "level": 8}]


@pytest.mark.parametrize("dtype", ["float32", "int32", "uint8"])
def test_ranked_selection(dtype):
    """``ranked`` encodes only the likely winners, and stays close to an exhaustive search."""
    a = RNG.integers(-50, 50, (6, 64, 64)).cumsum(0) + 1000
    a = (a / 100).astype(dtype) if dtype.startswith("float") else a.astype(dtype)
    pipes = codecs.default_pipelines(a.dtype, axis=0, sample=a.ravel())
    i, b = codecs.encode_best(a, pipes, "ranked")
    assert codecs.decode(b, pipes[i], a.dtype, a.shape).tobytes() == a.tobytes()
    _, best = codecs.encode_best(a, pipes, "smallest")
    assert len(b) <= 1.01 * len(best)
    if len(pipes) > 1:
        assert i < len(pipes) - 1  # the fallback only when nothing else applies
    # nothing else applies: the fallback
    refuse = [[{"name": "decimal", "exponent": 0}, {"name": "pcodec"}], [{"name": "bytes"}, {"name": "zstd"}]]
    x = np.array([0.5, 1.25], np.float32)
    assert codecs.encode_best(x, refuse, "ranked")[0] == 1


def test_decimal_refuses_inexact():
    a = np.array([0.1, 0.2, 1 / 3], np.float64)
    with pytest.raises(codecs.NotApplicable):
        codecs.encode(a, [{"name": "decimal", "exponent": 2}, {"name": "pcodec", "level": 8}])


@pytest.mark.parametrize("dtype", ["float32", "float64"])
def test_decimal_nan_mask(dtype):
    pipe = [{"name": "decimal", "exponent": 2, "mask": True}, {"name": "delta", "axis": 1},
            {"name": "pcodec", "level": 8}]
    a = np.round(RNG.random((2, 40, 30)) * 100, 2).astype(dtype)
    a[0, 5:9] = np.nan
    a[1, :, 3] = np.nan
    b = codecs.encode(a, pipe)
    assert codecs.decode(b, pipe, a.dtype, a.shape).tobytes() == a.tobytes()
    (n,) = struct.unpack_from("<I", b)
    assert n > 0
    # no NaN: an empty mask (4 bytes of length) and the same values
    clean = np.nan_to_num(a)
    b2 = codecs.encode(clean, pipe)
    assert struct.unpack_from("<I", b2)[0] == 0
    assert codecs.decode(b2, pipe, a.dtype, a.shape).tobytes() == clean.tobytes()
    # without the mask, NaN is still refused
    with pytest.raises(codecs.NotApplicable):
        codecs.encode(a, [{"name": "decimal", "exponent": 2}, {"name": "pcodec", "level": 8}])
    # -0.0 goes under the mask too, stored as 1 where NaN is stored as 0
    z = a.copy()
    z[1, 5:7, 10] = -0.0
    bz = codecs.encode(z, pipe)
    assert codecs.decode(bz, pipe, z.dtype, z.shape).tobytes() == z.tobytes()
    only_z = np.where(np.isnan(a), -0.0, a).astype(dtype)
    assert codecs.decode(codecs.encode(only_z, pipe), pipe, a.dtype, a.shape).tobytes() == only_z.tobytes()
    # the decoder rejects any other stored value under the mask
    ints, side = codecs._decimal_enc(z, pipe[0])
    ints[np.isnan(z)] = 2
    with pytest.raises(ValueError, match="masked"):
        codecs._decimal_dec(ints, pipe[0], z.dtype, side)
    # refused: a NaN with a non-canonical payload, infinities
    odd = a.copy()
    u = odd.view("u4" if dtype == "float32" else "u8")
    u[0, 0, 0] = 0x7FC00001 if dtype == "float32" else 0x7FF8000000000001
    for bad in (odd, np.where(np.isnan(a), np.inf, a)):
        with pytest.raises(codecs.NotApplicable):
            codecs.encode(bad, pipe)
    # the default pipelines still store all of these losslessly via another pipeline
    for x in (a, odd):
        pipes = codecs.default_pipelines(x.dtype, axis=1, sample=a.ravel())
        i, b = codecs.encode_best(x, pipes)
        assert codecs.decode(b, pipes[i], x.dtype, x.shape).tobytes() == x.tobytes()
    assert codecs.default_pipelines(a.dtype, axis=1, sample=a.ravel())[0][0] == \
        {"name": "decimal", "exponent": 2, "mask": True}


def test_decimal_refuses_negative_zero():
    # without the mask, -0.0 is refused: it survives a float round trip but not the int64 stored
    with pytest.raises(codecs.NotApplicable):
        codecs.encode(np.array([1.5, -0.0], np.float32), [{"name": "decimal", "exponent": 2}, {"name": "pcodec"}])


def test_negative_zero_and_specials_lossless():
    a = np.array([[0.0, -0.0, np.inf, -np.inf, np.nan, 1.5]], np.float32)
    pipes = codecs.default_pipelines(a.dtype, axis=1, sample=a.ravel())
    i, b = codecs.encode_best(a, pipes)
    assert codecs.decode(b, pipes[i], a.dtype, a.shape).tobytes() == a.tobytes()


# ---------------------------------------------------------------- fixtures
def assert_rounded_mean(got, exact, decimals):
    """Overview values are the exact mean rounded to ``decimals`` places (SPEC §1.6): on that
    grid of values and within half a unit of the exact mean (float32 rounding aside)."""
    got, exact = np.asarray(got, np.float64), np.asarray(exact, np.float64)
    assert np.array_equal(np.isnan(got), np.isnan(exact))
    ok = ~np.isnan(got)
    g, x = got[ok], exact[ok]
    assert np.allclose(g, np.round(g, decimals), rtol=0, atol=1e-6 * np.abs(g).max(initial=1))
    assert (np.abs(g - x) <= 0.5 * 10.0**-decimals + 1e-6 * np.abs(x).max(initial=1)).all()


def regular_grid():
    mask = np.zeros((70, 90), bool)
    mask[10:60, 5:85] = True
    return gulfo_reference.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), mask=mask, levels=2), mask


def irregular_grid(n=800, missing=5):
    pts = RNG.random((n, 2)) * 5000
    geoms = shapely.buffer(shapely.points(pts), 30, quad_segs=2)
    geoms[:missing] = None
    ids = RNG.permutation(np.arange(1000, 1000 + 2 * n))[:n]
    return gulfo_reference.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=16), ids, geoms


@pytest.mark.parametrize("encoding", ["polygons", "topology"])
def test_row_groups_and_bbox_index(tmp_path, encoding):
    n = 800
    side = int(math.sqrt(n * 1.25))
    boxes = [shapely.box(i % side * 10, i // side * 10, i % side * 10 + 10, i // side * 10 + 10) for i in range(n)]
    geoms = np.array(boxes, dtype=object)
    geoms[:3] = None
    ids = RNG.permutation(np.arange(n)) + 50
    kw = {"crs": "EPSG:26915", "min_cells": 16, "geometry_encoding": encoding}
    p, q = tmp_path / "g.gulfo", tmp_path / "one.gulfo"
    gulfo_reference.write_grid(p, gulfo_reference.IrregularGrid.from_geometries(ids, geoms, group_rows=100, **kw)).close()
    gulfo_reference.write_grid(q, gulfo_reference.IrregularGrid.from_geometries(ids, geoms, group_rows=10**6, **kw)).close()
    with gulfo_reference.open(p) as f, gulfo_reference.open(q) as f1:
        g, g1 = f.grid, f1.grid
        assert "index" in g._def and "index" not in g1._def and "index" not in g._def["levels"][-1]
        assert g.fingerprint == g1.fingerprint  # row groups are layout, not content (§3.6)
        assert compute_fingerprint(g._def, f._reader.record) == g.fingerprint
        assert g._header(0).n_groups == 8 and g1._header(0).n_groups == 1
        gb = g.group_bounds(0)
        assert gb.shape == (8, 4) and not np.isnan(gb[:7]).any()
        r = g._reader
        calls = []
        orig = r.read_many
        r.read_many = lambda ranges: (calls.append(list(ranges)), orig(ranges))[1]
        for bbox in [(0, 0, 25, 25), (100, 50, 180, 130), (-50, -50, -1, -1), (0, 0, 1e4, 1e4)]:
            calls.clear()
            hit = g.cells_in_bbox(bbox)
            assert np.array_equal(hit, g1.cells_in_bbox(bbox))
            if bbox[2] < 1000:  # small boxes read only the groups they hit
                assert all(len(c) < 4 * 8 for c in calls)
        sel = g.cells_in_bbox((100, 50, 180, 130))
        assert np.array_equal(g.column_at("id", sel), g1.ids(0)[sel])
        assert (0, "xmin") not in g._cols  # nothing above read whole columns
        assert np.array_equal(g.ids(0), g1.ids(0))
        assert shapely.equals(g.geometries(0)[:-3], g1.geometries(0)[:-3]).all()  # no-geometry cells go last
        for lv in range(g.levels + 1):
            for c in ("id", "area", "x", "y", "xmin", "ymax"):
                assert np.array_equal(g.column(c, lv), g1.column(c, lv), equal_nan=True)


# ---------------------------------------------------------------- regular
def test_regular_roundtrip_overviews_append_compact(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "r.gulfo"
    data = np.round(RNG.random((5, 4, 70, 90)), 3).astype("float32")
    with gulfo_reference.create(p, g) as f:
        a = f.create_array("v", "float32", axes={"year": [2020, 2021, 2022, 2023]}, chunks=(2, 4, 32, 32),
                           overview="mean")
        a.append({"run": [1, 2, 3, 4, 5]}, data)
    masked = np.where(mask, data, np.nan)
    with gulfo_reference.open(p) as f:
        a = f["v"]
        assert a.shape() == (5, 4, 70, 90)
        assert np.array_equal(a.read().data, masked, equal_nan=True)
        s = a.read(run=[2, 5], year=(2021, 2022), window=(12, 20, 3, 9))
        assert np.array_equal(s.data, masked[[1, 4], 1:3, 12:20, 3:9], equal_nan=True)
        assert s.catalog["run"].to_list() == [2, 5]
        # level 1 = nanmean over 2x2 blocks (70x90 divides evenly)
        with np.errstate(all="ignore"), pytest.warns(RuntimeWarning):
            ref = np.nanmean(masked.reshape(5, 4, 35, 2, 45, 2), axis=(3, 5))
        assert a.overview["decimals"] == 3  # from the data
        assert_rounded_mean(a.read(level=1).data, ref, 3)
        assert a.read(level=2).data.shape == (5, 4, 18, 23)
        # bbox
        s = a.read(bbox=(500, 5000, 900, 5500))
        assert s.window == (15, 20, 5, 9)
    # append
    more = np.round(RNG.random((3, 4, 70, 90)), 3).astype("float32")
    with gulfo_reference.open(p, "a") as f:
        f["v"].append({"run": [6, 7, 8]}, more)
    with gulfo_reference.open(p) as f:
        a = f["v"]
        full = np.concatenate([masked, np.where(mask, more, np.nan)])
        assert np.array_equal(a.read().data, full, equal_nan=True)
        assert a.catalog["run"].to_list() == list(range(1, 9))
        lv2 = a.read(level=2).data
    q = tmp_path / "c.gulfo"
    gulfo_reference.compact(p, q)
    assert q.stat().st_size < p.stat().st_size
    with gulfo_reference.open(q) as f:
        assert np.array_equal(f["v"].read(level=2).data, lv2, equal_nan=True)
        assert np.array_equal(f["v"].read().data, full, equal_nan=True)


def test_int_array_no_axes_mode_overview(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "i.gulfo"
    data = RNG.integers(0, 4, (3, 70, 90)).astype("int16")
    with gulfo_reference.create(p, g) as f:
        f.create_array("cls", "int16", chunks=(3, 64, 64), fill_value=-1, overview="mode").append(
            {"scenario": ["a", "b", "c"]}, data)
    with gulfo_reference.open(p) as f:
        a = f["cls"]
        assert a.axes == [] and a.dims == ("entry", "y", "x")
        got = a.read(scenario="b").data
        assert np.array_equal(got[0], np.where(mask, data[1], -1))
        ov = a.read(level=1).data
        assert set(np.unique(ov)) <= {-1, 0, 1, 2, 3}


def test_region_writes(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "w.gulfo"
    data = RNG.random((2, 3, 70, 90)).astype("float64")
    with gulfo_reference.create(p, g) as f:
        a = f.create_array("v", "float64", axes={"t": [1, 2, 3]}, chunks=(1, 3, 40, 40))
        a.append({"k": [0, 1]})
        a.write(data[:, :, :35, :], window_origin=(0, 0))
        a.write(data[:, :, 35:, :50], window_origin=(35, 0))
        a.write(data[:, :, 35:, 50:], window_origin=(35, 50))
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, np.where(mask, data, np.nan), equal_nan=True)


def test_crash_after_uncommitted_append_is_ignored(tmp_path):
    g, _mask = regular_grid()
    p = tmp_path / "x.gulfo"
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", chunks=(1, 64, 64)).append({"k": [1]}, np.ones((1, 70, 90), "float32"))
    size = p.stat().st_size
    with open(p, "ab") as fh:  # simulate a writer that died mid-append
        fh.write(C.pack_record(b"CHNK", b"\0" * 100))
    with gulfo_reference.open(p) as f:
        assert f["v"].shape() == (1, 70, 90)
    with gulfo_reference.open(p, "a") as f:  # resuming truncates the garbage
        assert p.stat().st_size == size
        f["v"].append({"k": [2]}, np.full((1, 70, 90), 2, "float32"))
    with gulfo_reference.open(p) as f:
        assert np.nanmax(f["v"].read(k=2).data) == 2


# ---------------------------------------------------------------- irregular
def test_irregular_hierarchy_and_overviews(tmp_path):
    g, ids, _geoms = irregular_grid()
    assert g.levels >= 2
    p = tmp_path / "irr.gulfo"
    T = 10
    vals = np.round(RNG.random((3, T, 800)) * 30, 4).astype("float32")
    with gulfo_reference.create(p, g) as f:
        stored = f.grid.ids(0)
        a = f.create_array("sal", "float32", axes={"day": np.arange("2020-01-01", T, dtype="datetime64[D]")},
                           chunks=(2, 5, 128), overview="mean")
        a.append({"run": ["a", "b", "c"]}, vals)
    with gulfo_reference.open(p) as f:
        gr = f.grid
        assert np.array_equal(gr.ids(0), stored)
        assert sorted(stored.tolist()) == sorted(ids.tolist())
        # cells without geometry sort last and have no parent
        nogeo = set(ids[:5].tolist())
        assert set(stored[-5:].tolist()) == nogeo
        assert (gr.parent(1)[-5:] == -1).all()
        a = f["sal"]
        pick = stored[[0, 17, 400]]
        s = a.read(run="c", cells=pick)
        assert np.array_equal(s.data[0], vals[2][:, [0, 17, 400]])
        assert s.cells.tolist() == pick.tolist()
        # level 1 area-weighted mean
        par, area = gr.parent(1), gr.area(0)
        lv1 = a.read(level=1).data
        j = 3
        ch = np.flatnonzero(par == j)
        exp = (vals[..., ch] * area[ch]).sum(-1) / area[ch].sum()
        assert_rounded_mean(lv1[..., j], exp, a.overview["decimals"])
        # parent maps chain: every level-1 cell has a level-2 parent
        assert (gr.parent(2) >= 0).all() and len(gr.parent(2)) == gr.counts[1]
        # bbox
        sel = a.read(bbox=(0, 0, 1000, 1000), day=np.datetime64("2020-01-03"))
        assert sel.data.shape[1] == 1 and 0 < sel.data.shape[2] < 800
        df = sel.to_polars()
        assert set(df.columns) == {"run", "day", "grid_cell", "value"}


def test_topology_encoding(tmp_path):
    from gulfo_reference import topology as TP
    from gulfo_reference.grid import clean_coverage
    pts = shapely.points(RNG.random((600, 2)) * 5000)
    vor = shapely.get_parts(shapely.voronoi_polygons(shapely.multipoints(pts), extend_to=shapely.box(0, 0, 5000, 5000)))
    vor = shapely.intersection(vor, shapely.box(0, 0, 5000, 5000))
    # overlap two cells and punch a hole + island to exercise cleaning and multi-ring faces
    vor[0] = shapely.buffer(vor[0], 20)
    vor[1] = vor[1].difference(shapely.buffer(vor[1].centroid, 5))
    geoms = np.r_[vor, shapely.buffer(vor[1].centroid, 5), None]
    assert not shapely.coverage_is_valid(geoms[:-1])
    with pytest.raises(ValueError):
        gulfo_reference.IrregularGrid.from_geometries(np.arange(len(geoms)), geoms, "EPSG:26915", geometry_encoding="topology")
    clean = clean_coverage(geoms, quantum=0.01)
    assert shapely.coverage_is_valid(clean[~shapely.is_missing(clean)])
    g = gulfo_reference.IrregularGrid.from_geometries(np.arange(len(geoms)), clean, "EPSG:26915", min_cells=16)
    assert g.geometry_encoding == "topology" and g.levels >= 2
    p = tmp_path / "t.gulfo"
    gulfo_reference.write_grid(p, g).close()
    with gulfo_reference.open(p) as f:
        gr = f.grid
        assert gr.geometry_encoding == "topology"
        stored = gr.geometries(0)
        by_id = dict(zip(gr.ids(0).tolist(), stored))
        for i, c in enumerate(clean):
            if c is None:
                assert by_id[i] is None
            else:
                assert shapely.equals_exact(shapely.normalize(by_id[i]), shapely.normalize(c), tolerance=0.005)
        for lv in range(1, gr.levels + 1):
            geo = gr.geometries(lv)
            ok = ~shapely.is_missing(geo)
            assert shapely.coverage_is_valid(geo[ok]), lv
            # overview cells tile the base coverage (up to dropped slivers)
            assert abs(shapely.area(geo[ok]).sum() - gr.area(0).sum()) < 1e-3 * gr.area(0).sum()
        for lv in range(gr.levels + 1):  # representative points: inside, and on the quantum grid
            geo, x, y = gr.geometries(lv), gr.column("x", lv), gr.column("y", lv)
            ok = ~shapely.is_missing(geo)
            assert np.isnan(x[~ok]).all() and shapely.contains_xy(geo[ok], x[ok], y[ok]).all(), lv
            assert (np.rint(x[ok] * 100) / 100 == x[ok]).all() and (np.rint(y[ok] * 100) / 100 == y[ok]).all(), lv
    # encode/decode is exact on an integer grid
    arcs, faces, o = TP.encode(clean, 0.01, (0.0, 0.0))
    dec = TP.decode(TP.faces_array(faces), TP.arcs_blob(arcs), o, 0.01)
    have = ~shapely.is_missing(clean)
    assert shapely.equals_exact(shapely.normalize(dec[have]), shapely.normalize(clean[have]), tolerance=1e-6).all()


@pytest.mark.parametrize("bits, text", [
    ("0000000000000000", "0"), ("8000000000000000", "0"), ("0000000000000001", "5e-324"),
    ("7fefffffffffffff", "1.7976931348623157e+308"), ("4340000000000000", "9007199254740992"),
    ("4430000000000000", "295147905179352830000"), ("44b52d02c7e14af6", "1e+23"),
    ("444b1ae4d6e2ef50", "1e+21"), ("444b1ae4d6e2ef4e", "999999999999999700000"),
    ("3eb0c6f7a0b5ed8d", "0.000001"), ("3eb0c6f7a0b5ed8c", "9.999999999999997e-7"),
    ("41b3de4355555553", "333333333.3333332"),
])
def test_canonical_json_numbers(bits, text):
    """RFC 8785 numbers, as ECMAScript writes them (checked against Node)."""
    v = struct.unpack(">d", bytes.fromhex(bits))[0]
    assert C.canonical_json(v) == C.canonical_json(np.float64(v)) == text.encode()


def test_canonical_json():
    obj = {"b": [1e-07, 500000.0, -0.25, 3, "é\n\x01\"\\"], "a": math.nan, "～": 1, "\U0001f600": 2,
           "z": None, "t": True}
    # keys by UTF-16 code units: U+1F600 (a surrogate pair, D83D) sorts before U+FF5E
    assert C.canonical_json(obj) == ('{"a":"NaN","b":[1e-7,500000,-0.25,3,"é\\n\\u0001\\"\\\\"],"t":true,'
                                     '"z":null,"\U0001f600":2,"～":1}').encode()
    with pytest.raises(ValueError):
        C.canonical_json(2**53 + 1)


def test_external_grid_and_fingerprint(tmp_path):
    g, _ids, _ = irregular_grid(300)
    gp = tmp_path / "grids" / "grid.gulfo"
    gp.parent.mkdir()
    gulfo_reference.write_grid(gp, g).close()
    p = tmp_path / "d.gulfo"
    with gulfo_reference.create(p, grid_file=gp) as f:
        f.create_array("v", "int32", chunks=(1, 300), fill_value=-9999).append(
            {"k": [1]}, np.arange(300, dtype="int32").reshape(1, 300))
    # the reference is the fingerprint alone; the reader says where grids are
    with pytest.raises(gulfo_reference.GridNotFound):
        gulfo_reference.open(p)
    with gulfo_reference.open(gp) as gf:
        sources = [gp, str(gp.parent), {g.fingerprint: gp}, gf.grid, lambda fp: gp, gulfo_reference.Grids(tmp_path, gp.parent)]
        for src in sources:
            with gulfo_reference.open(p, grids=src) as f:
                assert f.grid.fingerprint == g.fingerprint
                assert f.grid_def == {"fingerprint": g.fingerprint}
                assert f["v"].read().data.ravel().tolist() == list(range(300))
    # data file is much smaller than the grid file
    assert p.stat().st_size < gp.stat().st_size / 5
    # a different grid: skipped when found by path or directory scan, an error when named for the fingerprint
    g2, _, _ = irregular_grid(300)
    gulfo_reference.write_grid(gp, g2).close()
    with pytest.raises(gulfo_reference.GridNotFound):
        gulfo_reference.open(p, grids=gp)
    with pytest.raises(gulfo_reference.GridNotFound):
        gulfo_reference.open(p, grids=gp.parent)
    with pytest.raises(C.FormatError):
        gulfo_reference.open(p, grids={g.fingerprint: gp})
    with pytest.raises(ValueError):
        gulfo_reference.create(tmp_path / "x.gulfo", grid_file=p)  # p references its grid; it doesn't embed one


def test_cell_subset(tmp_path):
    g, _ids, _geoms = irregular_grid(300)
    gp = tmp_path / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    with gulfo_reference.open(gp) as gf:
        full = gf.grid
        store = full.ids()
        pick = np.sort(RNG.choice(300, 40, replace=False))  # storage indexes
        sub_ids = store[pick]
        p = tmp_path / "s.gulfo"
        with pytest.raises(ValueError):
            gulfo_reference.create(p, grid_file=gp, cells=sub_ids[::-1])  # not in storage order
        with pytest.raises(KeyError):
            gulfo_reference.create(p, grid_file=gp, cells=[-5])
        data = RNG.integers(0, 100, (3, 2, 40)).astype("int32")
        with gulfo_reference.create(p, grid_file=full, cells=sub_ids) as f:
            a = f.create_array("v", "int32", axes={"t": [0, 1]}, chunks=(2, 2, 16), fill_value=-1, overview="mean")
            a.append({"k": [1, 2, 3]}, data)
            assert a.levels == 0 and a.shape() == (3, 2, 40)
        with pytest.raises(gulfo_reference.GridNotFound):
            gulfo_reference.open(p)
        with gulfo_reference.open(p, grids=full) as f:
            assert f.grid_def["fingerprint"] == full.fingerprint and f.grid_def["count"] == 40
            sg = f.grid
            assert isinstance(sg, gulfo_reference.SubsetGrid) and np.array_equal(sg.indexes, pick)
            assert np.array_equal(sg.ids(), sub_ids) and np.array_equal(sg.area(), full.area()[pick])
            a = f["v"]
            assert np.array_equal(a.read().data, data)
            s = a.read(cells=sub_ids[[7, 3]], t=1)
            assert np.array_equal(s.data[:, 0], data[:, 1][:, [7, 3]])
            with pytest.raises(KeyError):
                a.read(cells=[store[np.setdiff1d(np.arange(300), pick)[0]]])
            bbox = (1000, 1000, 3000, 3000)
            hit = sg.cells_in_bbox(bbox)
            assert np.array_equal(pick[hit], np.intersect1d(full.cells_in_bbox(bbox), pick))
            x, y = shapely.get_coordinates(shapely.point_on_surface(sg.geometries()[5]))[0]
            assert sg.cell_at(x, y) == 5
        # sequential reading resolves the reference the same way
        with open(p, "rb") as fh:
            grid, res = read_stream(fh, grids=gp)
        assert isinstance(grid, gulfo_reference.SubsetGrid) and np.array_equal(res["v"]["levels"][0], data)
        # compaction keeps the subset's cells BLOB
        with gulfo_reference.open(p, "a", grids=gp) as f:
            f["v"].append({"k": [4]}, data[:1])
        gulfo_reference.compact(p, grids=gp)
        with gulfo_reference.open(p, grids=gp) as f:
            assert np.array_equal(f.grid.indexes, pick)
            assert np.array_equal(f["v"].read().data, np.concatenate([data, data[:1]]))
        # a subset is not a collection member
        with gulfo_reference.create(tmp_path / "w.gulfo", grid_file=gp) as f:
            f.create_array("v", "int32", axes={"t": [0, 1]}, chunks=(2, 2, 16), fill_value=-1).append(
                {"k": [9]}, np.zeros((1, 2, 300), "int32"))
        with pytest.raises(gulfo_reference.CollectionError):
            gulfo_reference.open_collection([tmp_path / "w.gulfo", p], grids=gp)


# ---------------------------------------------------------------- streaming
def test_stream_read_matches_random_access(tmp_path):
    g, _mask = regular_grid()
    p = tmp_path / "s.gulfo"
    d1 = np.round(RNG.random((3, 2, 70, 90)), 2).astype("float32")
    d2 = np.round(RNG.random((2, 2, 70, 90)), 2).astype("float32")
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", axes={"t": [0, 1]}, chunks=(2, 2, 32, 32), overview="max").append(
            {"k": [1, 2, 3]}, d1)
    with gulfo_reference.open(p, "a") as f:
        f["v"].append({"k": [4, 5]}, d2)

    class NoSeek(io.RawIOBase):  # forbid seeking to prove sequential access
        def __init__(self, b):
            self.b = io.BytesIO(b)
        def readable(self):
            return True
        def readinto(self, buf):
            data = self.b.read(len(buf))
            buf[: len(data)] = data
            return len(data)

    _grid, res = read_stream(io.BufferedReader(NoSeek(p.read_bytes())))
    with gulfo_reference.open(p) as f:
        a = f["v"]
        assert res["v"]["catalog"]["k"].to_list() == [1, 2, 3, 4, 5]
        for lv in range(3):
            assert np.array_equal(res["v"]["levels"][lv], a.read(level=lv).data, equal_nan=True), lv


# ---------------------------------------------------------------- axis growth
def test_write_as_stream(tmp_path):
    """stream=True never rewrites a byte: the footer pointer stays zero, the trailer locates the
    footer, a cut-off copy opens at its last commit point, and appending commits normally."""
    g, mask = regular_grid()
    p = tmp_path / "s.gulfo"
    d1 = np.round(RNG.random((2, 2, 70, 90)), 2).astype("float32")
    d2 = np.round(RNG.random((1, 2, 70, 90)), 2).astype("float32")
    m1, m2 = (np.where(mask, d, np.nan).astype("float32") for d in (d1, d2))
    seen = []
    with gulfo_reference.create(p, g, stream=True) as f:
        a = f.create_array("v", "float32", axes={"t": [0, 1]}, chunks=(1, 2, 32, 32), overview="max")
        a.append({"k": [1, 2]}, d1)
        f.flush()
        first = p.read_bytes()
        a.append({"k": [3]}, d2)
        f.flush()
        seen.append(p.read_bytes())
    full = p.read_bytes()
    assert seen[0] == full[: len(seen[0])] and first == full[: len(first)]  # append-only
    assert full[16:36] == bytes(20)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, np.concatenate([m1, m2]), equal_nan=True)
    _grid, res = read_stream(io.BytesIO(full))
    assert res["v"]["catalog"]["k"].to_list() == [1, 2, 3]

    cut = tmp_path / "cut.gulfo"
    for n in (len(first) + 100, len(seen[0]) - 5):  # inside a record; inside a trailer
        cut.write_bytes(full[:n])
        with gulfo_reference.open(cut) as f:
            assert np.array_equal(f["v"].read().data, m1, equal_nan=True)
    cut.write_bytes(full[: len(first) - 30])
    with pytest.raises(C.FormatError, match="no committed footer"):
        gulfo_reference.open(cut)

    cut.write_bytes(full[: len(first) + 100])
    with gulfo_reference.open(cut, "a") as f:
        f["v"].append({"k": [9]}, d2)
    assert C.unpack_header(cut.read_bytes()[:64])["footer_offset"] > 0
    with gulfo_reference.open(cut) as f:
        assert f["v"].catalog["k"].to_list() == [1, 2, 9]


def test_runs_fill_time_incrementally(tmp_path):
    """Fixed plan period declared up front; runs write later years over several sessions."""
    g, _ids, _ = irregular_grid(300)
    p = tmp_path / "t.gulfo"
    years = np.arange(2019, 2071)
    full = np.round(RNG.random((3, len(years), 300)) * 10, 2).astype("float32")
    with gulfo_reference.create(p, g) as f:
        a = f.create_array("v", "float32", axes={"year": years}, chunks=(2, 8, 128), overview="mean")
        a.append({"run": [1, 2, 3]})
        a.write(full[:, :10], year=0)  # first decade for all runs
    for t0 in range(10, len(years), 7):  # later sessions add a few years at a time
        with gulfo_reference.open(p, "a") as f:
            a = f["v"]
            a.write(full[:2, t0 : t0 + 7], year=t0)  # run 3 stalls after the first decade
    with gulfo_reference.open(p) as f:
        a = f["v"]
        got = a.read().data
        assert np.array_equal(got[:2], full[:2])
        assert np.array_equal(got[2, :10], full[2, :10]) and np.isnan(got[2, 10:]).all()
        ext = a.extent()
        assert ext["year_first"].to_list() == [2019, 2019, 2019]
        assert ext["year_last"].to_list() == [2070, 2070, 2028]
        # overviews were refreshed for every slab touched
        par, area = f.grid.parent(1), f.grid.area(0)
        ch = np.flatnonzero(par == 0)
        exp = (full[0, :, ch].T * area[ch]).sum(-1) / area[ch].sum()
        assert a.overview["decimals"] == 2  # from the first data, after the catalog
        assert_rounded_mean(a.read(entries=0, level=1).data[0, :, 0], exp, 2)
    # dead space from rewritten partial chunks is reclaimed by compact
    q = tmp_path / "tc.gulfo"
    gulfo_reference.compact(p, q)
    assert q.stat().st_size < p.stat().st_size
    with gulfo_reference.open(q) as f:
        assert np.array_equal(f["v"].read().data, got, equal_nan=True)
        assert f["v"].extent()["year_last"].to_list() == [2070, 2070, 2028]


def test_extend_sorted_axis(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "e.gulfo"
    d = np.round(RNG.random((2, 5, 70, 90)), 2).astype("float32")
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", axes={"year": np.arange(2020, 2025)}, chunks=(2, 4, 32, 32),
                       overview="max").append({"k": [1, 2]}, d)
    more = np.round(RNG.random((2, 3, 70, 90)), 2).astype("float32")
    with gulfo_reference.open(p, "a") as f:
        a = f["v"]
        with pytest.raises(ValueError):
            a.extend_axis("year", [2023])
        a.extend_axis("year", [2025, 2026, 2027])
        assert a.shape() == (2, 8, 70, 90)
        assert np.isnan(a.read(year=2026).data).all()  # new steps read as fill until written
        a.write(more, year=5)
    exp = np.where(mask, np.concatenate([d, more], axis=1), np.nan)
    with gulfo_reference.open(p) as f:
        a = f["v"]
        assert a.axis("year").tolist() == list(range(2020, 2028))
        assert np.array_equal(a.read().data, exp, equal_nan=True)
        lv1 = a.read(level=1).data
    with open(p, "rb") as fh:
        _grid, res = read_stream(fh)
    assert res["v"]["axes"]["year"].tolist() == list(range(2020, 2028))
    assert np.array_equal(res["v"]["levels"][0], exp, equal_nan=True)
    assert np.array_equal(res["v"]["levels"][1], lv1, equal_nan=True)


def test_multiple_axes_categorical(tmp_path):
    """One catalog row per run, a categorical asset_type axis and a year axis."""
    g, _ids, _ = irregular_grid(300)
    p = tmp_path / "m.gulfo"
    types, years = [3, 1, 2], np.arange(2020, 2080, 10)
    d = np.round(RNG.random((2, 3, 6, 300)) * 100, 1).astype("float32")
    with gulfo_reference.create(p, g) as f:
        a = f.create_array("dmg", "float32", axes={"asset_type": gulfo_reference.Axis(types, sorted=False), "year": years},
                           chunks=(1, 3, 6, 128), overview="sum")
        assert a.dims == ("entry", "asset_type", "year", "cell")
        with pytest.raises(ValueError):  # catalog columns and axes must not overlap
            a.append({"year": [1]})
        a.append({"scenario": ["low", "high"]}, d)
    with gulfo_reference.open(p, "a") as f:
        a = f["dmg"]
        s = a.read(scenario="high", asset_type=[2, 3], year=(2040, 2050))
        assert np.array_equal(s.data[0], d[1][[2, 0]][:, 2:4])
        assert s.axes["asset_type"].tolist() == [2, 3] and s.axes["year"].tolist() == [2040, 2050]
        df = a.read(entries=0, asset_type=1, year=2070, cells=a.grid.ids(0)[:4]).to_polars()
        assert df.columns == ["scenario", "asset_type", "year", "grid_cell", "value"]
        assert df["value"].to_list() == d[0, 1, 5, :4].tolist()
        with pytest.raises(KeyError):
            a.read(asset_type=9)
        a.extend_axis("asset_type", [0])  # categorical: any new unique value
        a.write(np.ones((2, 1, 6, 300), "float32"), asset_type=3)
        with pytest.raises(ValueError):
            a.extend_axis("asset_type", [1])
    with gulfo_reference.open(p) as f:
        a = f["dmg"]
        assert a.axis("asset_type").tolist() == [3, 1, 2, 0]
        assert (a.read(asset_type=0).data == 1).all()
        ext = a.extent()
        assert ext["asset_type_first"].to_list() == [3, 3] and ext["asset_type_last"].to_list() == [0, 0]
    with open(p, "rb") as fh:
        _, res = read_stream(fh)
    assert res["dmg"]["axes"]["asset_type"].tolist() == [3, 1, 2, 0]
    with gulfo_reference.open(p) as f:
        assert np.array_equal(res["dmg"]["levels"][1], f["dmg"].read(level=1).data)


def _session_writes(p, d, years, runs, per_session=1):
    """Each session writes one year for one run."""
    for r in runs:
        for y in range(0, len(years), per_session):
            with gulfo_reference.open(p, "a") as f:
                f["v"].write(d[r : r + 1, y : y + per_session], entry=r, year=y)


def test_space_and_explicit_compaction(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "a.gulfo"
    years = np.arange(20)
    d = np.round(RNG.random((3, 20, 70, 90)), 2).astype("float32")
    exp = np.where(mask, d, np.nan)
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", axes={"year": years}, chunks=(1, 20, 64, 64), overview="mean").append(
            {"k": [1, 2, 3]})
    _session_writes(p, d, years, [0])  # run 1, year by year: no automatic compaction
    with gulfo_reference.open(p) as f:
        sp = f.space()
        # year slices stay live until compaction; only per-session metadata is dead
        assert sp["size"] == p.stat().st_size and 0 < sp["dead"] < sp["live"]
        assert f["v"].slices(0)
    gulfo_reference.compact(p)  # run 1 finished
    head = p.read_bytes()
    with gulfo_reference.open(p) as f:
        sp = f.space()
        assert sp["dead"] < 0.05 * sp["size"], sp
        assert np.array_equal(f["v"].read(entries=0).data, exp[:1], equal_nan=True)
        frozen = max(int(f["v"].index(lv)[0, ..., :].sum(-1).max()) for lv in range(3))  # end of run 1
    _session_writes(p, d, years, [1])
    st = gulfo_reference.compact(p)  # only the tail written since the last compaction is rewritten
    assert st["size_after"] - st["rewritten"] >= frozen  # run 1 stays where it is
    assert p.read_bytes()[64:frozen] == head[64:frozen]  # (the header holds the footer pointer)
    _session_writes(p, d, years, [2], per_session=5)
    with gulfo_reference.open(p) as f:
        lv1 = f["v"].read(level=1).data
    gulfo_reference.compact(p)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, exp, equal_nan=True)
        assert np.array_equal(f["v"].read(level=1).data, lv1, equal_nan=True)
        assert f.space()["dead"] < 0.05 * p.stat().st_size
    with open(p, "rb") as fh:  # stream order survives in-place compaction
        _, res = read_stream(fh)
    assert np.array_equal(res["v"]["levels"][0], exp, equal_nan=True)
    assert np.array_equal(res["v"]["levels"][1], lv1, equal_nan=True)
    with gulfo_reference.open(p, "a", compact_threshold=1.01) as f:  # opt-in compaction on close
        for y in range(20):
            f["v"].write(d[:1, y : y + 1], entry=0, year=y)
            f.flush()
    with gulfo_reference.open(p) as f:
        assert f.space()["dead"] < 0.05 * p.stat().st_size


def test_interrupted_compaction_is_replayed(tmp_path):
    g, mask = regular_grid()
    p = tmp_path / "j.gulfo"
    d = np.round(RNG.random((2, 6, 70, 90)), 2).astype("float32")
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", axes={"year": np.arange(6)}, chunks=(2, 6, 64, 64)).append({"k": [1, 2]})
    _session_writes(p, d, np.arange(6), [0, 1])
    orig = p.read_bytes()
    # a crash before the journal is complete leaves the file untouched
    jp = C.journal_path(p)
    pathlib.Path(jp).write_bytes(b"GULFJRNL" + b"\0" * 20)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, np.where(mask, d, np.nan), equal_nan=True)
    assert p.read_bytes() == orig and not (tmp_path / "j.gulfo.gulfo-journal").exists()
    # a crash after the journal is complete but mid-copy is finished on the next open
    real = C.replay_journal
    C.replay_journal = lambda path, verify=True: False
    try:
        import gulfo_reference.file as WF
        WF.C.replay_journal = C.replay_journal
        gulfo_reference.compact(p)
    finally:
        C.replay_journal = real
    assert (tmp_path / "j.gulfo.gulfo-journal").exists()
    with open(p, "r+b") as fh:  # simulate a partial copy over the tail
        fh.seek(len(orig) // 2)
        fh.write(b"\xff" * 1000)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, np.where(mask, d, np.nan), equal_nan=True)
    assert not (tmp_path / "j.gulfo.gulfo-journal").exists() and p.stat().st_size < len(orig)



def test_journal_tail_is_block_aligned_and_checked(tmp_path, monkeypatch):
    """The journal's tail starts at the cut's offset within a 4096-byte block, so it can be
    copied into place by reference; replay checks its CRC, survives a crash right after the
    truncate, and falls back to a buffered copy without copy_file_range."""
    g, mask = regular_grid()
    d = np.round(RNG.random((2, 6, 70, 90)), 2).astype("float32")
    exp = np.where(mask, d, np.nan)

    def journaled(name):
        p = tmp_path / name
        with gulfo_reference.create(p, g) as f:
            f.create_array("v", "float32", axes={"year": np.arange(6)}, chunks=(2, 6, 64, 64)).append({"k": [1, 2]})
        _session_writes(p, d, np.arange(6), [0, 1])
        orig = p.read_bytes()
        monkeypatch.setattr(C, "replay_journal", lambda path, verify=True: False)
        gulfo_reference.compact(p)
        monkeypatch.undo()
        jb = pathlib.Path(C.journal_path(p)).read_bytes()
        _, cut, n, *_ = C.JOURNAL_HEADER.unpack(jb[: C.JOURNAL_HEADER.size])
        off = C.journal_data_offset(cut)
        assert off % 4096 == cut % 4096 and len(jb) == off + n
        return p, orig, cut

    p, orig, cut = journaled("a.gulfo")
    with open(p, "r+b") as fh:  # crashed after truncating, before the copy
        fh.truncate(cut)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, exp, equal_nan=True)
    assert not os.path.exists(C.journal_path(p))

    p, orig, cut = journaled("b.gulfo")
    monkeypatch.delattr(os, "copy_file_range", raising=False)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, exp, equal_nan=True)
    monkeypatch.undo()

    p, orig, cut = journaled("c.gulfo")
    jp = C.journal_path(p)
    jb = bytearray(pathlib.Path(jp).read_bytes())
    jb[-100] ^= 0xFF  # a journal that doesn't check is discarded, the file untouched
    pathlib.Path(jp).write_bytes(jb)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, exp, equal_nan=True)
    assert p.read_bytes() == orig and not os.path.exists(jp)


# ---------------------------------------------------------------- collections
def _member(p, gp, runs, years, data):
    with gulfo_reference.create(p, grid_file=gp) as f:
        f.create_array("elev", "int32", axes={"year": years}, chunks=(1, 2, 32, 32), fill_value=-1,
                       overview="mean").append({"run": runs}, data)


def test_collection_union_read_and_index(tmp_path):
    g, mask = regular_grid()
    gp = tmp_path / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    yrs = np.arange(2020, 2026)
    d = RNG.integers(0, 1000, (5, 6, 70, 90)).astype("int32")
    _member(tmp_path / "m0.gulfo", gp, [10, 11], yrs, d[:2])
    _member(tmp_path / "m1.gulfo", gp, [12], yrs, d[2:3])
    _member(tmp_path / "m2.gulfo", gp, [13, 14], yrs[:4], d[3:, :4])  # runs still in progress
    exp = np.where(mask, d, -1)
    exp[3:, 4:] = -1
    members = sorted(tmp_path.glob("m*.gulfo"))

    with gulfo_reference.open_collection(str(tmp_path / "m*.gulfo"), grids=gp) as c:
        a = c["elev"]
        assert a.shape() == (5, 6, 70, 90) and a.catalog["run"].to_list() == [10, 11, 12, 13, 14]
        assert np.array_equal(a.read().data, exp)
        s = a.read(run=[14, 11], year=(2023, 2025), window=(10, 20, 30, 45))
        assert np.array_equal(s.data, exp[[1, 4]][:, 3:6, 10:20, 30:45])
        assert a.members(run=13)["member_entry"].to_list() == [0]
        with gulfo_reference.open(members[0], grids=gp) as f:
            assert np.array_equal(a.read(run=[10, 11], level=2).data, f["elev"].read(level=2).data)
        ext = a.extent()
        assert ext["year_last"].to_list() == [2025, 2025, 2025, 2023, 2023]

    idx = tmp_path / "elev.gulfoc"
    gulfo_reference.write_collection_index(idx, members, grids=gp)
    h = C.read_manifest(C.open_reader(str(idx)))
    sig = h["manifest"]["collection"]["arrays"]["elev"]["signature"]
    assert sig["catalog"] == [["run", "int64"]] and sig["axes"] == [["year", "int64", True]]  # table types
    with gulfo_reference.open_collection(idx, grids=tmp_path, max_memory=1) as c:
        a = c["elev"]
        assert c.io_stats["files_open"] == 0  # the catalog comes from the index alone
        s = a.read(run=12, year=2021)
        assert c.io_stats["files_open"] == 1
        assert np.array_equal(s.data[0, 0], exp[2, 1])
        assert c.members[2].file.max_memory == 1  # options reach the members
        buf = np.full(exp.shape, 7, "int32")
        assert a.read(out=buf).data is buf and np.array_equal(buf, exp)  # members gathered straight into out
        s = a.read(run=[14, 11], year=(2023, 2025), out=np.empty((2, 3, 70, 90), "int32"))
        assert np.array_equal(s.data, exp[[1, 4]][:, 3:6])

    # a member that only gained years since the index was written is still fine ...
    with gulfo_reference.open(members[2], "a", grids=gp) as f:
        f["elev"].extend_axis("year", yrs[4:])
        f["elev"].write(d[3:, 4:], year=4)
    exp[3:, 4:] = np.where(mask, d[3:, 4:], -1)
    with gulfo_reference.open_collection(idx, grids=gp) as c:
        assert np.array_equal(c["elev"].read().data, exp)
    # ... one that gained entries makes the index stale
    with gulfo_reference.open(members[1], "a", grids=gp) as f:
        f["elev"].append({"run": [15]}, d[:1])
    with gulfo_reference.open_collection(idx, grids=gp) as c, pytest.raises(gulfo_reference.CollectionError):
        c["elev"].read(run=12)


def test_collection_of_members_on_irregular_grid(tmp_path):
    g, _, _ = irregular_grid(n=200)
    gp = tmp_path / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    d = RNG.random((3, 200)).astype("float32")
    for i, rows in enumerate([[0, 1], [2]]):
        with gulfo_reference.create(tmp_path / f"m{i}.gulfo", grid_file=gp) as f:
            f.create_array("v", "float32", chunks=(1, 64)).append({"run": rows}, d[rows])
    with gulfo_reference.open_collection(str(tmp_path / "m*.gulfo"), grids=gp) as c:
        s = c["v"].read()  # level-0 reads need the grid's cell ids after the members were scanned
        assert np.array_equal(s.data, d) and np.array_equal(s.cells, g.ids())


def test_collection_rejects_mismatches(tmp_path):
    g, _ = regular_grid()
    gp = tmp_path / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    d = np.zeros((1, 2, 70, 90), "int32")
    _member(tmp_path / "a.gulfo", gp, [1], [2020, 2021], d)
    _member(tmp_path / "b.gulfo", gp, [2], [2020, 2022], d)  # not a prefix
    with pytest.raises(gulfo_reference.CollectionError):
        gulfo_reference.open_collection([tmp_path / "a.gulfo", tmp_path / "b.gulfo"], grids=gp)
    with gulfo_reference.create(tmp_path / "c.gulfo", grid_file=gp) as f:  # different catalog schema
        f.create_array("elev", "int32", axes={"year": [2020, 2021]}, chunks=(1, 2, 32, 32), fill_value=-1,
                       overview="mean").append({"run": ["x"]}, d)
    with pytest.raises(gulfo_reference.CollectionError):
        gulfo_reference.open_collection([tmp_path / "a.gulfo", tmp_path / "c.gulfo"], grids=gp)
    g2 = gulfo_reference.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), levels=2)
    gulfo_reference.create(tmp_path / "d.gulfo", g2).close()
    with pytest.raises(gulfo_reference.CollectionError):
        gulfo_reference.open_collection([tmp_path / "a.gulfo", tmp_path / "d.gulfo"], grids=gp)


# ---------------------------------------------------------------- HTTP
@pytest.fixture
def http_dir(tmp_path):
    import importlib.util
    import pathlib
    spec = importlib.util.spec_from_file_location(
        "range_server", pathlib.Path(__file__).parent / "range_server.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    log = []
    srv, url = mod.serve(str(tmp_path), log=log)
    yield tmp_path, url, log
    srv.shutdown()


def test_http_reader_matches_local(http_dir):
    d, url, log = http_dir
    g, _mask = regular_grid()
    gp = d / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    data = RNG.integers(0, 1000, (3, 6, 70, 90)).astype("int32")
    _member(d / "m0.gulfo", gp, [10, 11, 12], np.arange(2020, 2026), data)
    with gulfo_reference.open(d / "m0.gulfo", grids=gp) as f:
        local = f["elev"].read().data
        lv2 = f["elev"].read(level=2, year=2021).data
    log.clear()
    grids = url + "grid.gulfo"
    with gulfo_reference.open(url + "m0.gulfo", grids=grids, reader_options={"tail": 1 << 20}) as f:
        opened = len(log)
        assert opened == 1 + 1  # one tail request for the member, one for the external grid
        a = f["elev"]
        assert np.array_equal(a.read().data, local)
        assert np.array_equal(a.read(level=2, year=2021).data, lv2)
        with pytest.raises(ValueError):
            gulfo_reference.open(url + "m0.gulfo", "a", grids=grids)
    # a small tail forces separate requests for the footer and the catalog/index blobs
    log.clear()
    with gulfo_reference.open(url + "m0.gulfo", grids=grids, reader_options={"tail": 64, "gap": 0, "workers": 1}) as f:
        s = f["elev"].read(run=11, year=2023, window=(0, 32, 0, 32))
        assert np.array_equal(s.data[0, 0], local[1, 3, :32, :32])
    assert all(r is not None and r.startswith("bytes=") for _, r in log)
    # collection index over HTTP
    gulfo_reference.write_collection_index(d / "c.gulfoc", [d / "m0.gulfo"], grids=gp)
    with gulfo_reference.open_collection(url + "c.gulfoc", grids={g.fingerprint: grids}) as c:
        assert np.array_equal(c["elev"].read(run=12).data[0], local[2])


def test_coalesce():
    groups = C.coalesce([(100, 10), (0, 10), (12, 5), (500, 1)], gap=2)
    assert [(o, n, sorted(m)) for o, n, m in groups] == [(0, 17, [1, 2]), (100, 10, [0]), (500, 1, [3])]
    # max_len splits a run of adjacent ranges; a single range larger than max_len stays whole
    groups = C.coalesce([(0, 10), (10, 10), (20, 10), (30, 50), (80, 5)], gap=0, max_len=20)
    assert [(o, n, sorted(m)) for o, n, m in groups] == [(0, 20, [0, 1]), (20, 10, [2]), (30, 50, [3]),
                                                         (80, 5, [4])]


def test_http_reader_caches_and_splits_requests(http_dir):
    d, url, log = http_dir
    g, _ = regular_grid()
    gp = d / "grid.gulfo"
    gulfo_reference.write_grid(gp, g).close()
    data = RNG.integers(0, 1000, (3, 6, 70, 90)).astype("int32")
    _member(d / "m0.gulfo", gp, [10, 11, 12], np.arange(2020, 2026), data)
    with gulfo_reference.open(d / "m0.gulfo", grids=gp) as f:
        local = f["elev"].read().data
    opts = {"tail": 64, "gap": 1 << 16, "max_request": 4096}
    with gulfo_reference.open(url + "m0.gulfo", grids=gp, reader_options=opts) as f:
        log.clear()
        assert np.array_equal(f["elev"].read().data, local)
        n = len(log)
        assert n > 1  # a whole read is split into requests of at most max_request bytes
        assert np.array_equal(f["elev"].read().data, local)
        assert len(log) == n  # and read again from the cache
    with gulfo_reference.open(url + "m0.gulfo", grids=gp, reader_options={**opts, "cache": 0}) as f:
        f["elev"].read()  # loads the index pages, which are kept regardless
        log.clear()
        f["elev"].read()
        assert len(log) > 0
    with gulfo_reference.open(url + "m0.gulfo", grids=gp, max_memory=16 << 20, reader_options={"max_request": 4096}) as f:
        assert f._reader.cache == 4 << 20 and f._reader.max_request == 4096  # options given win
        assert np.array_equal(f["elev"].read().data, local)


@pytest.mark.parametrize("size", [2, 4, 8])
def test_shuffle_roundtrip(size):
    from gulfo_reference import codecs
    rng = np.random.default_rng(size)
    step = {"name": "shuffle", "element_size": size}
    for n in (0, 1, 7, 8, 9, 63, 1000, 1003):  # includes lengths that aren't whole elements
        b = rng.integers(0, 256, n, dtype=np.uint8).tobytes()
        enc = codecs._shuffle_enc(b, step)
        assert len(enc) == len(b)
        assert codecs._shuffle_dec(enc, step) == b


def test_shuffle_layout():
    from gulfo_reference import codecs
    b = np.array([0x0201, 0x0403], "<u2").tobytes() + b"\x09"
    assert codecs._shuffle_enc(b, {"element_size": 2}) == bytes([1, 3, 2, 4, 9])


@pytest.mark.parametrize("dtype,fill", [("int32", -9999), ("float32", math.nan), ("uint8", 255)])
@pytest.mark.parametrize("shape", [(2, 6, 8), (1, 7, 9), (1, 1)])
def test_regular_aggregation_matches_reference(dtype, fill, shape):
    from gulfo_reference.grid import _finish, aggregate_regular
    rng = np.random.default_rng(2)
    v = rng.integers(0, 200, shape).astype(dtype)
    ok = rng.random(shape) > 0.3
    out_shape = ((shape[-2] + 1) // 2, (shape[-1] + 1) // 2)
    H2, W2 = out_shape
    pad = [(0, 0)] * (len(shape) - 2) + [(0, 2 * H2 - shape[-2]), (0, 2 * W2 - shape[-1])]
    four = lambda x: np.pad(x, pad).reshape(*shape[:-2], H2, 2, W2, 2).swapaxes(-3, -2).reshape(*shape[:-2], H2, W2, 4)
    v4, ok4 = four(v).astype(np.float64), four(ok)
    ref = {"mean": np.where(ok4, v4, 0).sum(-1) / np.maximum(ok4.sum(-1), 1),
           "sum": np.where(ok4, v4, 0).sum(-1),
           "min": np.where(ok4, v4, np.inf).min(-1),
           "max": np.where(ok4, v4, -np.inf).max(-1),
           "nearest": np.take_along_axis(v4, ok4.argmax(-1)[..., None], -1)[..., 0]}
    for method, r in ref.items():
        out, has = aggregate_regular(v, ok, method, fill, out_shape)
        assert np.array_equal(has, ok4.any(-1))
        assert np.array_equal(out, _finish(r, ok4.any(-1), fill, v.dtype), equal_nan=True), method


def test_http_reads_cut_off_stream(http_dir):
    d, url, _log = http_dir
    g = gulfo_reference.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 40.0], (40, 40))
    d1 = RNG.integers(0, 100, (2, 40, 40)).astype("int16")
    p = d / "s.gulfo"
    with gulfo_reference.create(p, g, stream=True) as f:
        a = f.create_array("v", "int16", chunks=(1, 16, 16), fill_value=-1)
        a.append({"k": [1, 2]}, d1)
        f.flush()
        n = p.stat().st_size
        a.append({"k": [3]}, d1[:1])
    (d / "cut.gulfo").write_bytes(p.read_bytes()[: n + 40])
    with gulfo_reference.open(url + "s.gulfo") as f:
        assert f["v"].catalog["k"].to_list() == [1, 2, 3]
    with gulfo_reference.open(url + "cut.gulfo") as f:
        assert np.array_equal(f["v"].read().data, d1)


def test_clean_coverage_drops_vanished_cell_on_reclean(monkeypatch):
    # GEOS snaps an empty polygon to LINEARRING EMPTY, which a second coverage_clean rejects
    from gulfo_reference.grid import clean_coverage
    geoms = np.array([shapely.box(0, 0, 10, 10), shapely.box(10, 0, 20, 10),
                      shapely.Polygon([(5, 5), (5.5, 5), (5, 5.5)])], dtype=object)
    real, calls = shapely.coverage_is_valid, []
    monkeypatch.setattr(shapely, "coverage_is_valid", lambda g: bool(calls.append(1)) or (len(calls) > 1 and real(g)))
    out = clean_coverage(geoms, quantum=0.01)
    assert len(calls) == 2 and out[2] is None
    assert real(out[:2]) and shapely.area(out[:2]).sum() == 200


def test_pipelines_chosen_from_first_data_after_catalog(tmp_path):
    """Catalog rows appended before any data fix no pipelines: the first data re-chooses them
    (decimal for 2-decimal floats) in a new SCHM, which stream readers follow (SPEC §7)."""
    from gulfo_reference.stream import SchemaEvent, iter_stream
    g, mask = regular_grid()
    d = np.round(RNG.random((2, 3, 70, 90)) * 50, 2).astype("float32")
    p = tmp_path / "s.gulfo"
    with gulfo_reference.create(p, g, stream=True) as f:
        a = f.create_array("v", "float32", axes={"t": [0, 1, 2]}, chunks=(1, 3, 32, 32), overview="mean")
        a.append({"k": [1, 2]})
        f.flush()  # a commit before any data lists the provisional pipelines
        assert a.pipelines[0][0]["name"] != "decimal"
        a.write(d)
        assert a.pipelines[0][0] == {"name": "decimal", "exponent": 2, "mask": True}
        a.write(d[:1], entry=0)  # data already written: pipelines stay as they are
    with open(p, "rb") as fh:
        schemas = [ev.meta["pipelines"] for ev in iter_stream(fh, decode=False) if isinstance(ev, SchemaEvent)]
    assert len(schemas) == 2 and schemas[1][0][0]["name"] == "decimal"
    _grid, res = read_stream(io.BytesIO(p.read_bytes()))
    with gulfo_reference.open(p) as f:
        assert f["v"].pipelines == schemas[1]
        assert np.array_equal(f["v"].read().data, np.where(mask, d, np.nan), equal_nan=True)
        for lv in range(f["v"].levels + 1):
            assert np.array_equal(res["v"]["levels"][lv], f["v"].read(level=lv).data, equal_nan=True), lv


def test_pipelines_chosen_from_first_data_after_reopen(tmp_path):
    g, mask = regular_grid()
    d = np.round(RNG.random((1, 2, 70, 90)), 3).astype("float64")
    p, q = tmp_path / "a.gulfo", tmp_path / "b.gulfo"
    explicit = [[{"name": "bytes"}, {"name": "zstd", "level": 5}]]
    for path, pipes in ((p, None), (q, explicit)):
        with gulfo_reference.create(path, g) as f:
            f.create_array("v", "float64", axes={"t": [0, 1]}, chunks=(1, 2, 32, 32), pipelines=pipes).append({"k": [1]})
        with gulfo_reference.open(path, "a") as f:
            f["v"].write(d)
    with gulfo_reference.open(p) as f:
        assert f["v"].pipelines[0][0] == {"name": "decimal", "exponent": 3, "mask": True}
        assert np.array_equal(f["v"].read().data, np.where(mask, d, np.nan), equal_nan=True)
    with gulfo_reference.open(q) as f:  # pipelines given by the caller are kept
        assert f["v"].pipelines == explicit


def test_compact_cut_reclaims_dead_records_before_it(tmp_path):
    """Dead records right before the rewritten tail cost nothing to reclaim, so in-place
    compaction starts the tail at them instead of keeping them under its slack."""
    from gulfo_reference import file as F
    g = gulfo_reference.RegularGrid("EPSG:32615", [100, 0, 500000, 0, -100, 3260000], (64, 64))
    rng = np.random.default_rng(0)
    p = tmp_path / "c.gulfo"
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "int32", axes={"year": list(range(8))}, chunks=(1, 8, 32, 32)).append({"run": [0, 1, 2]})
    for r in range(3):
        for y in range(8):  # one year per session: slices, merged by the compaction after each run
            with gulfo_reference.open(p, "a") as f:
                f["v"].write(rng.integers(0, 1000, (1, 1, 64, 64)).astype("int32"), entry=r, year=y)
        st = gulfo_reference.compact(p)
        cut = st["size_after"] - st["rewritten"]
        s = F.open_file(p)
        try:
            plan = F._plan(s, False)
        finally:
            s.close()
        before = [live for (off, ln, _), live in zip(plan["recs"], plan["live"]) if off + ln <= cut]
        assert not before or before[-1], r


def test_writer_avoids_negative_zero(tmp_path):
    """Values the writer computes are +0.0, so `decimal` needs no mask for them, and a -0.0 in
    the user's first data doesn't stop the step from being chosen."""
    from gulfo_reference.grid import _rep_points
    cells = np.array([shapely.box(-0.02, 0, 0.01, 0.03), shapely.box(1, 1, 1.05, 1.07)], dtype=object)
    pts = _rep_points(cells, 0.01)  # the first point snaps from -0.005 to 0
    assert pts[0, 0] == 0 and not np.signbit(pts).any()
    g = gulfo_reference.RegularGrid("EPSG:32615", [100, 0, 500000, 0, -100, 3260000], (8, 8), levels=1)
    d = np.round(RNG.random((2, 8, 8)) * 10, 2).astype("float32")
    d[0, 0, 0] = -0.0
    p = tmp_path / "z.gulfo"
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "float32", chunks=(1, 8, 8), overview="mean").append({"k": [1, 2]}, d)
    with gulfo_reference.open(p) as f:
        a = f["v"]
        assert a.pipelines[0][0] == {"name": "decimal", "exponent": 2, "mask": True}
        assert a.overview["decimals"] == 2
        assert np.array_equal(a.read().data.view(np.uint32), d.view(np.uint32))  # -0.0 kept


def test_overview_decimals(tmp_path):
    """Float mean and sum overviews are rounded to the overview's decimals (SPEC §1.6):
    detected from the first data by default, given explicitly, or None for exact results."""
    g = gulfo_reference.RegularGrid("EPSG:32615", [100, 0, 500000, 0, -100, 3260000], (8, 8), levels=1)
    d = np.round(RNG.random((1, 8, 8)) * 10, 2).astype("float32")
    d[0, 0, :2] = -9.5  # one parent whose children are all fill: it stays -9.5, unrounded
    d[0, 1, :2] = -9.5
    d[0, 2:4, 2:4] = [[-0.01, 0], [0, 0]]  # mean -0.0025 rounds to -0.0, stored as +0.0
    blocks = d.astype(np.float64).reshape(1, 4, 2, 4, 2)
    mean, total = blocks.mean(axis=(2, 4)), blocks.sum(axis=(2, 4))
    valid = d != -9.5
    mean[0, 0, 0] = total[0, 0, 0] = -9.5
    p = tmp_path / "o.gulfo"
    with gulfo_reference.create(p, g) as f:
        f.create_array("auto", "float32", chunks=(1, 8, 8), overview="mean", fill_value=-9.5).append({"k": [1]}, d)
        f.create_array("one", "float32", chunks=(1, 8, 8), overview="mean", fill_value=-9.5,
                       overview_decimals=1).append({"k": [1]}, d)
        f.create_array("exact", "float32", chunks=(1, 8, 8), overview="mean", fill_value=-9.5,
                       overview_decimals=None).append({"k": [1]}, d)
        f.create_array("sum", "float32", chunks=(1, 8, 8), overview="sum", fill_value=-9.5).append({"k": [1]}, d)
        f.create_array("max", "float32", chunks=(1, 8, 8), overview="max", fill_value=-9.5).append({"k": [1]}, d)
        f.create_array("int", "int32", chunks=(1, 8, 8), overview="mean").append({"k": [1]}, (d * 100).astype("int32"))
    assert valid[0, 2:].all()
    with gulfo_reference.open(p) as f:
        assert f["auto"].overview["decimals"] == 2 and f["one"].overview["decimals"] == 1
        assert f["sum"].overview["decimals"] == 2
        assert f["exact"].overview["decimals"] is None  # stored as null: exact, not "still to detect"
        for name in ("max", "int"):
            assert "decimals" not in f[name].overview, name
        assert_rounded_mean(f["auto"].read(level=1).data, mean, 2)
        assert_rounded_mean(f["one"].read(level=1).data, mean, 1)
        assert_rounded_mean(f["sum"].read(level=1).data, total, 2)
        assert np.array_equal(f["exact"].read(level=1).data, mean.astype("float32"))
        assert f["auto"].read(level=1).data[0, 0, 0] == -9.5
        assert not np.signbit(f["auto"].read(level=1).data[0, 1, 1])  # so `decimal` can store the chunk
    # the choice survives a reopen before any data is written; "auto" still detects then
    q = tmp_path / "later.gulfo"
    with gulfo_reference.create(q, g) as f:
        f.create_array("exact", "float32", chunks=(1, 8, 8), overview="mean", fill_value=-9.5,
                       overview_decimals=None).append({"k": [1]})
        f.create_array("auto", "float32", chunks=(1, 8, 8), overview="mean", fill_value=-9.5).append({"k": [1]})
    with gulfo_reference.open(q, "a") as f:
        f["exact"].write(d, entry=0)
        f["auto"].write(d, entry=0)
    with gulfo_reference.open(q) as f:
        assert f["exact"].overview["decimals"] is None and f["auto"].overview["decimals"] == 2
        assert np.array_equal(f["exact"].read(level=1).data, mean.astype("float32"))
    with gulfo_reference.create(tmp_path / "bad.gulfo", g) as f:
        for bad in ("yes", -1, 1.5, True):
            with pytest.raises(ValueError, match="overview_decimals"):
                f.create_array(f"b{bad}", "float32", chunks=(1, 8, 8), overview="mean", overview_decimals=bad)
