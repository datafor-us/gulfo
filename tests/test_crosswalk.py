import math

import numpy as np
import pytest
import shapely

import gulfo_reference
from gulfo_reference import container as C

RNG = np.random.default_rng(7)
CRS = "EPSG:26915"


def _boxes(x0, y0, size, nx, ny):
    return np.array([shapely.box(x0 + i * size, y0 + j * size, x0 + (i + 1) * size, y0 + (j + 1) * size)
                     for j in range(ny) for i in range(nx)], dtype=object)


def _irregular(tmp_path, name, geoms):
    g = gulfo_reference.IrregularGrid.from_geometries(np.arange(len(geoms)) + 100, geoms, CRS, min_cells=4)
    p = tmp_path / f"{name}.gulfo"
    gulfo_reference.write_grid(p, g).close()
    return p


def _regular(tmp_path, name, transform, shape, mask=None):
    p = tmp_path / f"{name}.gulfo"
    gulfo_reference.write_grid(p, gulfo_reference.RegularGrid(CRS, transform, shape, mask=mask, levels=1)).close()
    return p


def _pixel_boxes(g):
    a, _, c, _, e, f = g.transform
    h, w = g.shape
    return np.array([shapely.box(c + a * j, f + e * (i + 1), c + a * (j + 1), f + e * i)
                     for i in range(h) for j in range(w)], dtype=object)


def _reference(pairs, src_area, v, fill, method, n_out):
    """Projection straight from SPEC §3.9, pair by pair."""
    out = []
    for row in v:
        res = []
        for t in range(n_out):
            got = [(row[s], a, a / src_area[s]) for s, tt, a in pairs if tt == t
                   and not (isinstance(row[s], float) and math.isnan(row[s])) and row[s] != fill]
            if method == "count":
                res.append(len(got))
            elif not got:
                res.append(np.nan)
            elif method == "mean":
                res.append(sum(x * a for x, a, _ in got) / sum(a for _, a, _ in got))
            elif method == "sum":
                res.append(sum(x * fr for x, _, fr in got))
            elif method == "min":
                res.append(min(x for x, _, _ in got))
            elif method == "max":
                res.append(max(x for x, _, _ in got))
            else:
                w = {}
                for x, a, _ in got:
                    w[x] = w.get(x, 0) + a
                best = max(w.values())
                res.append(min(x for x, a in w.items() if a == best))
        out.append(res)
    return np.array(out, dtype=float)


def _brute_pairs(sg, tg):
    pairs = []
    for s, a in enumerate(sg):
        for t, b in enumerate(tg):
            if a is not None and b is not None:
                area = shapely.intersection(a, b).area
                if area > 0:
                    pairs.append((s, t, area))
    return pairs


def _check(xw, pairs, src_area, values, fill, reverse=False):
    src, dst = (xw.target, xw.source) if reverse else (xw.source, xw.target)
    n_out = int(np.prod(dst.spatial_shape(0)))
    flat = values.reshape(-1, int(np.prod(src.spatial_shape(0)))).astype(float)
    if isinstance(src, gulfo_reference.RegularGrid) and src.mask(0) is not None:
        flat[:, ~src.mask(0).ravel()] = np.nan  # masked pixels are missing
    for method in gulfo_reference.crosswalk.METHODS:
        got = xw.project(values, method, fill=fill, reverse=reverse)
        exp = _reference(pairs, src_area, flat.tolist(), fill, method, n_out)
        got = np.asarray(got, float).reshape(len(flat), -1)
        if isinstance(dst, gulfo_reference.RegularGrid) and dst.mask(0) is not None:
            exp[:, ~dst.mask(0).ravel()] = 0 if method == "count" else np.nan
        if fill is not None and method in ("min", "max", "mode"):
            exp = np.where(np.isnan(exp), fill, exp)
        np.testing.assert_allclose(got, exp, rtol=1e-9, atol=1e-9, err_msg=method)


def test_overlay(tmp_path):
    src = _boxes(0, 0, 100, 10, 8)
    src[[3, 17]] = None  # cells without geometry have no pairs
    tgt = _boxes(-40, 30, 330, 3, 3)
    sp, tp = _irregular(tmp_path, "src", src), _irregular(tmp_path, "tgt", tgt)
    xp = gulfo_reference.write_crosswalk(tmp_path / "xw.gulfo", sp, tp)
    with gulfo_reference.open(sp) as sf, gulfo_reference.open(tp) as tf:
        sg, tg = sf.grid, tf.grid
        with gulfo_reference.open_crosswalk(xp, grids=[sp, tp]) as xw:
            assert xw.kind == "overlay" and xw.source.fingerprint == sg.fingerprint
            pairs = _brute_pairs(sg.geometries(), tg.geometries())
            s, t, area = xw._pairs
            assert sorted(pairs) == sorted(zip(s.tolist(), t.tolist(), area.tolist()))
            assert np.array_equal(np.lexsort((t, s)), np.arange(len(s)))
            tab = xw.table()
            frac = tab.group_by("source_id").aggregate([("source_fraction", "sum")])
            assert (frac.column("source_fraction_sum").to_numpy() <= 1 + 1e-12).all()
            values = RNG.integers(0, 5, (2, 3, sg.counts[0])).astype(float)
            values[0, 1, :20] = np.nan
            values[1, 0, 5:9] = -9
            _check(xw, pairs, sg.area(), values, -9.0)
            rev = [(t_, s_, a) for s_, t_, a in pairs]
            _check(xw, rev, tg.area(), RNG.integers(0, 4, (2, tg.counts[0])).astype("int32"), None, reverse=True)
            # sum allocates a source's total by area: a fully covered grid keeps the total
            one = np.ones(sg.counts[0])
            assert xw.project(one, "sum").sum() == pytest.approx(sum(a / sg.area()[s_] for s_, _, a in pairs))
            # integers without a fill value: min/max/mode come back as float with NaN
            ints = RNG.integers(0, 4, sg.counts[0]).astype("int16")
            assert xw.project(ints, "mode").dtype == np.float64
            assert xw.project(ints, "max", fill=-1).dtype == np.int16
            with pytest.raises(ValueError):
                xw.project(np.ones(5))
            with pytest.raises(ValueError):
                xw.project(one, "median")
    # the crosswalk references both grids by fingerprint
    with pytest.raises(gulfo_reference.GridNotFound):
        gulfo_reference.open_crosswalk(xp, grids=[sp])
    with pytest.raises(C.FormatError):
        gulfo_reference.open_crosswalk(sp)


def test_zones(tmp_path):
    mask = np.ones((30, 40), bool)
    mask[:3, :5] = False
    sp = _regular(tmp_path, "r", [10, 0, 0, 0, -10, 300], (30, 40), mask=mask)
    geoms = np.array([shapely.box(-20, 95, 105, 260), shapely.box(105, 95, 250, 260),  # shared edge on pixel centres
                      shapely.Polygon([(150, 20), (390, 20), (390, 200)]), shapely.box(0, 0, 60, 60)], dtype=object)
    tp = _irregular(tmp_path, "zones", geoms)
    xp = gulfo_reference.write_crosswalk(tmp_path / "z.gulfo", sp, tp, chunks=(8, 16))
    with gulfo_reference.open(sp) as sf, gulfo_reference.open(tp) as tf:
        rg, ig = sf.grid, tf.grid
        tg = ig.geometries()
        a, _, c, _, e, f = rg.transform
        # brute force: the lowest-indexed cell whose polygon (with its boundary) holds the pixel centre
        exp = np.full(rg.shape, -1)
        for i in range(30):
            for j in range(40):
                if mask[i, j]:
                    hit = [t for t in range(len(tg)) if shapely.intersects_xy(tg[t], c + a * (j + .5), f + e * (i + .5))]
                    exp[i, j] = min(hit, default=-1)
        assert ((exp[None] == -1) | (exp[None] >= 0)).all() and len(np.unique(exp)) == 5
        with gulfo_reference.open_crosswalk(xp, grids=[sp, tp]) as xw:
            assert xw.kind == "zones" and tuple(xw._zone.chunks) == (1, 8, 16)
            assert np.array_equal(xw._zone.read().data[0], exp)
            assert np.array_equal(xw.pixels, np.bincount(exp[exp >= 0], minlength=len(tg)))
            px = np.flatnonzero(exp.ravel() >= 0)
            zone = exp.ravel()[px]
            pa = abs(a * e)
            pairs = [(int(p), int(z), pa) for p, z in zip(px, zone)]
            values = RNG.integers(0, 6, (3, 30, 40)).astype("float32")
            values[1, 10:20] = np.nan
            _check(xw, pairs, np.full(1200, pa), values, None)
            # reverse: each pixel gets its zone's value; sum splits a zone's total over its pixels
            zv = RNG.integers(1, 9, (2, len(tg))).astype(float)
            rev = [(z, p, pa) for p, z, _ in pairs]
            _check(xw, rev, xw.pixels * pa, zv, None, reverse=True)
            back = xw.project(zv, "sum", reverse=True)
            assert np.nansum(back, axis=(1, 2)) == pytest.approx((zv * (xw.pixels > 0)).sum(1))
    # compaction keeps the crosswalk's BLOBs
    gulfo_reference.compact(xp, grids=sp)
    with gulfo_reference.open_crosswalk(xp, grids=[sp, tp]) as xw:
        assert np.array_equal(xw._zone.read().data[0], exp)
    with pytest.raises(TypeError):
        gulfo_reference.write_crosswalk(tmp_path / "bad.gulfo", tp, sp)  # irregular -> regular: use reverse


@pytest.mark.parametrize("target", [([40, 0, 0, 0, -40, 240], (6, 3)),  # whole 4x4 blocks
                                    ([25, 0, 5, 0, -25, 233], (9, 5))])  # misaligned
def test_resample(tmp_path, target):
    mask = np.ones((24, 12), bool)
    mask[5:9, 2:7] = False
    sp = _regular(tmp_path, "s", [10, 0, 0, 0, -10, 240], (24, 12), mask=mask)
    tp = _regular(tmp_path, "t", *target)
    with gulfo_reference.open(sp) as sf, gulfo_reference.open(tp) as tf:
        sg, tg = sf.grid, tf.grid
        xw = gulfo_reference.Crosswalk.resample(sg, tg)
        pairs = _brute_pairs(_pixel_boxes(sg), _pixel_boxes(tg))
        values = RNG.integers(0, 4, (2, 24, 12)).astype("float64")
        values[0, 0, :] = -1
        _check(xw, pairs, np.full(288, 100.0), values, -1)
        rev = [(t, s, a) for s, t, a in pairs]
        tv = RNG.integers(0, 4, (2, *tg.shape)).astype("float64")
        _check(xw, rev, np.full(tg.shape[0] * tg.shape[1], abs(tg.transform[0] * tg.transform[4])), tv, None, reverse=True)
        if target[1] == (6, 3):  # aligned blocks: a plain block mean
            m = xw.project(values[1], "mean")
            blocks = np.where(mask, values[1], np.nan).reshape(6, 4, 3, 4)
            np.testing.assert_allclose(m, np.nanmean(blocks, axis=(1, 3)))
    with pytest.raises(ValueError):
        gulfo_reference.Crosswalk.resample(sg, gulfo_reference.RegularGrid("EPSG:4326", [1, 0, 0, 0, -1, 0], (2, 2)))
    with pytest.raises(TypeError):
        gulfo_reference.write_crosswalk(tmp_path / "rr.gulfo", sp, tp)
