"""Slices: writes that fill part of a chunk (SPEC §2.3, §4.2)."""

import numpy as np
import pytest

import weft
from weft.stream import read_stream

RNG = np.random.default_rng(7)
YEARS = np.arange(2025, 2035)  # 10 years; chunks of 4 leave a partial last block (8, 9)


def grid():
    mask = np.zeros((70, 90), bool)
    mask[10:60, 5:85] = True
    return weft.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), mask=mask, levels=2), mask


def data(dtype):
    a = RNG.integers(-5000, 5000, (1, len(YEARS), 70, 90)).cumsum(1)
    return (a / 100).astype(dtype) if dtype.startswith("float") else a.astype(dtype)


def new_file(p, dtype, overview="mean"):
    g, _ = grid()
    with weft.create(p, g) as f:
        f.create_array("v", dtype, axes={"year": YEARS}, chunks=(1, 4, 64, 64), overview=overview,
                       fill_value=-9999 if dtype.startswith("int") else None).append({"k": [1]})


def reference(tmp_path, d, dtype):
    """The same data written in one call: whole chunks only, no slices."""
    p = tmp_path / "ref.weft"
    new_file(p, dtype)
    with weft.open(p, "a") as f:
        f["v"].write(d, entry=0)
    return p


def levels(p):
    with weft.open(p) as f:
        return [f["v"].read(level=lv).data for lv in range(f["v"].levels + 1)]


def n_slices(f):
    a = f["v"]
    return sum(len(v) for lv in range(a.levels + 1) for v in a.slices(lv).values())


def same(xs, ys):
    return all(np.array_equal(x, y, equal_nan=True) for x, y in zip(xs, ys, strict=True))


@pytest.mark.parametrize("dtype", ["int32", "float32"])
def test_year_by_year_slices_until_compaction(tmp_path, dtype):
    d = data(dtype)
    ref = levels(reference(tmp_path, d, dtype))
    p = tmp_path / "a.weft"
    new_file(p, dtype)
    for y in range(len(YEARS)):
        with weft.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
            # readable within the session, before the slices are committed
            assert np.array_equal(f["v"].read(year=slice(y, y + 1)).data, ref[0][:, y : y + 1], equal_nan=True)
        with weft.open(p) as f:
            a = f["v"]
            # every year stays a slice until compaction, even once a block is covered
            for lv in range(a.levels + 1):
                assert {c[1] for c in a.slices(lv)} == set(range(y // 4 + 1))
            got = a.read(year=slice(0, y + 1)).data
            assert np.array_equal(got, ref[0][:, : y + 1], equal_nan=True)
    assert same(levels(p), ref)  # unmerged slices read correctly at every level
    _, res = read_stream(open(p, "rb"))  # stream readers apply CHNK and SLCE in order
    assert same([res["v"]["levels"][lv] for lv in range(3)], ref)
    weft.compact(p)
    with weft.open(p) as f:
        assert n_slices(f) == 0
        assert f.space()["dead"] < 0.05 * p.stat().st_size
    assert same(levels(p), ref)
    # merged chunks are encoded exactly as whole-chunk writes would be
    with weft.open(p) as f, weft.open(tmp_path / "ref.weft") as r:
        for lv in range(3):
            for c in zip(*np.nonzero(r["v"].index(lv)[..., 1])):
                assert np.array_equal(f["v"].read_chunk(c, lv), r["v"].read_chunk(c, lv), equal_nan=True)
                assert f._read_record(*map(int, f["v"].index(lv)[c])) == r._read_record(*map(int, r["v"].index(lv)[c]))


def test_out_of_order_overwrite_and_partial_windows(tmp_path):
    d = data("int32")
    p = tmp_path / "a.weft"
    new_file(p, "int32")
    junk = d[:, 3:4] + 7
    with weft.open(p, "a") as f:
        f["v"].write(junk, entry=0, year=3)
        f["v"].write(d[:, 1:2], entry=0, year=1)
    with weft.open(p, "a") as f:
        f["v"].write(d[:, 3:4], entry=0, year=3)  # overwrites: the later slice wins
        f["v"].write(d[:, 0:1, :, :40], entry=0, year=0)  # a window: half of year 0
        assert np.array_equal(f["v"].read(year=slice(3, 4)).data, levels(reference(tmp_path, d, "int32"))[0][:, 3:4])
    with weft.open(p) as f:
        assert {c[1] for c in f["v"].slices(0)} == {0}
    with weft.open(p, "a") as f:
        f["v"].write(d[:, 0:1, :, 40:], entry=0, year=0, window_origin=(0, 40))
        f["v"].write(d[:, 2:3], entry=0, year=2)  # block 0 now covered: still slices
        assert {c[1] for c in f["v"].slices(0)} == {0}
    weft.compact(p)
    with weft.open(p) as f:
        assert not any(f["v"].slices(lv) for lv in range(3))
        ref = levels(reference(tmp_path, d, "int32"))
        assert np.array_equal(f["v"].read(year=slice(0, 4)).data, ref[0][:, :4])
        assert np.array_equal(f["v"].read(year=slice(0, 4), level=1).data, ref[1][:, :4])


def test_whole_chunk_write_drops_slices_and_fill_slices_are_skipped(tmp_path):
    d = data("int32")
    p = tmp_path / "a.weft"
    new_file(p, "int32")
    with weft.open(p, "a") as f:
        f["v"].write(d[:, 1:2], entry=0, year=1)
        assert f["v"].slices(0)
        f["v"].write(d[:, 0:4], entry=0, year=0)  # whole block 0
        assert not f["v"].slices(0)
        f["v"].write(np.full((1, 1, 70, 90), -9999, "int32"), entry=0, year=5)  # all fill, nothing stored yet
        assert not f["v"].slices(0)
    with weft.open(p) as f:
        assert np.array_equal(f["v"].read(year=slice(0, 4)).data, levels(reference(tmp_path, d, "int32"))[0][:, :4])


def test_compact_without_merge_keeps_slices_then_base_plus_slices(tmp_path):
    d = data("int32")
    ref = levels(reference(tmp_path, d, "int32"))
    p = tmp_path / "a.weft"
    new_file(p, "int32")
    for y in range(6):
        with weft.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
    weft.compact(p, merge=False)  # mid-run: every year stays a slice
    with weft.open(p) as f:
        assert {c[1] for c in f["v"].slices(0)} == {0, 1}
        assert np.array_equal(f["v"].read(year=slice(0, 6)).data, ref[0][:, :6])
    _, res = read_stream(open(p, "rb"))
    assert np.array_equal(res["v"]["levels"][0][:, :6], ref[0][:, :6])
    weft.compact(p)  # merges block 0 and the partly filled block 1 into a chunk (years 6, 7 are fill)
    with weft.open(p) as f:
        assert not f["v"].slices(0)
        assert np.array_equal(f["v"].read(year=slice(0, 6)).data, ref[0][:, :6])
    for y in range(6, 10):  # later years on top of a merged partial chunk: base + slices
        with weft.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
    assert same(levels(p), ref)
    weft.compact(p, tmp_path / "copy.weft")  # copy compaction merges too
    assert same(levels(tmp_path / "copy.weft"), ref)
    with weft.open(tmp_path / "copy.weft") as f:
        assert n_slices(f) == 0


def test_threaded_encoding_matches_serial(tmp_path):
    """Records are written in the same order whatever the number of encoding threads."""
    d = data("int32")
    out = {}
    for workers in (1, 4):
        p = tmp_path / f"w{workers}.weft"
        g, _ = grid()
        with weft.create(p, g, workers=workers) as f:
            f.create_array("v", "int32", axes={"year": YEARS}, chunks=(1, 4, 64, 64), overview="mean",
                           fill_value=-9999).append({"k": [1, 2]})
        for y in range(len(YEARS)):
            with weft.open(p, "a", workers=workers) as f:
                f["v"].write(d[:, y : y + 1], entry=1, year=y)
        with weft.open(p, "a", workers=workers) as f:
            f["v"].write(np.concatenate([d, d]), entry=0)
        weft.compact(p, workers=workers)
        out[workers] = p.read_bytes()
    assert out[1] == out[4]


def test_reads_place_overlapping_slices_directly(tmp_path):
    """Reads of any sub-region match the chunks built in full (base + slices in write order)."""
    d = data("int32")
    p = tmp_path / "a.weft"
    new_file(p, "int32")
    with weft.open(p, "a") as f:
        f["v"].write(d[:, 0:4], entry=0, year=0)  # block 0 whole: a base, then slices on top
    with weft.open(p, "a") as f:
        f["v"].write(d[:, 1:2, 20:50, 10:70] + 3, entry=0, year=1, window_origin=(20, 10))
        f["v"].write(d[:, 5:7], entry=0, year=5)
        f["v"].write(d[:, 6:7, 30:40, 30:80] - 5, entry=0, year=6, window_origin=(30, 30))  # later wins
    with weft.open(p) as f:
        a = f["v"]
        full = np.full(a.shape(), -9999, "int32")
        for c in zip(*np.nonzero(np.ones(a.index(0).shape[:-1], bool))):
            sl = tuple(slice(lo, min(hi, n)) for (lo, hi), n in zip(a.chunk_bounds(c, 0), full.shape))
            full[sl] = a.read_chunk(c, 0)[tuple(slice(0, s.stop - s.start) for s in sl)]
        assert np.array_equal(a.read().data, full)
        rng = np.random.default_rng(3)
        for _ in range(20):
            y0 = int(rng.integers(0, 9)); y1 = int(rng.integers(y0 + 1, 11))
            r0, c0 = map(int, rng.integers(0, 60, 2)); h, w = map(int, rng.integers(1, 40, 2))
            r1, c1 = min(r0 + h, 70), min(c0 + w, 90)
            got = a.read(year=slice(y0, y1), window=(r0, r1, c0, c1)).data
            assert np.array_equal(got, full[:, y0:y1, r0:r1, c0:c1])
