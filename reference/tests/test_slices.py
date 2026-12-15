"""Slices: writes that fill part of a chunk (SPEC §2.3, §4.2)."""

import os

import numpy as np
import pytest

import gulfo_reference
from gulfo_reference.stream import read_stream

RNG = np.random.default_rng(7)
YEARS = np.arange(2025, 2035)  # 10 years; chunks of 4 leave a partial last block (8, 9)


def grid():
    mask = np.zeros((70, 90), bool)
    mask[10:60, 5:85] = True
    return gulfo_reference.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90), mask=mask, levels=2), mask


def data(dtype):
    a = RNG.integers(-5000, 5000, (1, len(YEARS), 70, 90)).cumsum(1)
    return (a / 100).astype(dtype) if dtype.startswith("float") else a.astype(dtype)


def new_file(p, dtype, overview="mean"):
    g, _ = grid()
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", dtype, axes={"year": YEARS}, chunks=(1, 4, 64, 64), overview=overview,
                       fill_value=-9999 if dtype.startswith("int") else None).append({"k": [1]})


def reference(tmp_path, d, dtype):
    """The same data written in one call: whole chunks only, no slices."""
    p = tmp_path / "ref.gulfo"
    new_file(p, dtype)
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d, entry=0)
    return p


def levels(p):
    with gulfo_reference.open(p) as f:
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
    p = tmp_path / "a.gulfo"
    new_file(p, dtype)
    for y in range(len(YEARS)):
        with gulfo_reference.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
            # readable within the session, before the slices are committed
            assert np.array_equal(f["v"].read(year=slice(y, y + 1)).data, ref[0][:, y : y + 1], equal_nan=True)
        with gulfo_reference.open(p) as f:
            a = f["v"]
            # every year stays a slice until compaction, even once a block is covered
            for lv in range(a.levels + 1):
                assert {c[1] for c in a.slices(lv)} == set(range(y // 4 + 1))
            got = a.read(year=slice(0, y + 1)).data
            assert np.array_equal(got, ref[0][:, : y + 1], equal_nan=True)
    assert same(levels(p), ref)  # unmerged slices read correctly at every level
    with open(p, "rb") as fh:  # stream readers apply CHNK and SLCE in order
        _, res = read_stream(fh)
    assert same([res["v"]["levels"][lv] for lv in range(3)], ref)
    gulfo_reference.compact(p)
    with gulfo_reference.open(p) as f:
        assert n_slices(f) == 0
        assert f.space()["dead"] < 0.05 * p.stat().st_size
    assert same(levels(p), ref)
    # merged chunks are encoded exactly as whole-chunk writes would be
    with gulfo_reference.open(p) as f, gulfo_reference.open(tmp_path / "ref.gulfo") as r:
        for lv in range(3):
            for c in zip(*np.nonzero(r["v"].index(lv)[..., 1])):
                assert np.array_equal(f["v"].read_chunk(c, lv), r["v"].read_chunk(c, lv), equal_nan=True)
                assert f._read_record(*map(int, f["v"].index(lv)[c])) == r._read_record(*map(int, r["v"].index(lv)[c]))


def test_out_of_order_overwrite_and_partial_windows(tmp_path):
    d = data("int32")
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    junk = d[:, 3:4] + 7
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(junk, entry=0, year=3)
        f["v"].write(d[:, 1:2], entry=0, year=1)
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 3:4], entry=0, year=3)  # overwrites: the later slice wins
        f["v"].write(d[:, 0:1, :, :40], entry=0, year=0)  # a window: half of year 0
        assert np.array_equal(f["v"].read(year=slice(3, 4)).data, levels(reference(tmp_path, d, "int32"))[0][:, 3:4])
    with gulfo_reference.open(p) as f:
        assert {c[1] for c in f["v"].slices(0)} == {0}
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 0:1, :, 40:], entry=0, year=0, window_origin=(0, 40))
        f["v"].write(d[:, 2:3], entry=0, year=2)  # block 0 now covered: still slices
        assert {c[1] for c in f["v"].slices(0)} == {0}
    gulfo_reference.compact(p)
    with gulfo_reference.open(p) as f:
        assert not any(f["v"].slices(lv) for lv in range(3))
        ref = levels(reference(tmp_path, d, "int32"))
        assert np.array_equal(f["v"].read(year=slice(0, 4)).data, ref[0][:, :4])
        assert np.array_equal(f["v"].read(year=slice(0, 4), level=1).data, ref[1][:, :4])


def test_whole_chunk_write_drops_slices_and_fill_slices_are_skipped(tmp_path):
    d = data("int32")
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 1:2], entry=0, year=1)
        assert f["v"].slices(0)
        f["v"].write(d[:, 0:4], entry=0, year=0)  # whole block 0
        assert not f["v"].slices(0)
        f["v"].write(np.full((1, 1, 70, 90), -9999, "int32"), entry=0, year=5)  # all fill, nothing stored yet
        assert not f["v"].slices(0)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read(year=slice(0, 4)).data, levels(reference(tmp_path, d, "int32"))[0][:, :4])


def test_compact_without_merge_keeps_slices_then_base_plus_slices(tmp_path):
    d = data("int32")
    ref = levels(reference(tmp_path, d, "int32"))
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    for y in range(6):
        with gulfo_reference.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
    gulfo_reference.compact(p, merge=False)  # mid-run: every year stays a slice
    with gulfo_reference.open(p) as f:
        assert {c[1] for c in f["v"].slices(0)} == {0, 1}
        assert np.array_equal(f["v"].read(year=slice(0, 6)).data, ref[0][:, :6])
    with open(p, "rb") as fh:
        _, res = read_stream(fh)
    assert np.array_equal(res["v"]["levels"][0][:, :6], ref[0][:, :6])
    gulfo_reference.compact(p)  # merges block 0 and the partly filled block 1 into a chunk (years 6, 7 are fill)
    with gulfo_reference.open(p) as f:
        assert not f["v"].slices(0)
        assert np.array_equal(f["v"].read(year=slice(0, 6)).data, ref[0][:, :6])
    for y in range(6, 10):  # later years on top of a merged partial chunk: base + slices
        with gulfo_reference.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
    assert same(levels(p), ref)
    gulfo_reference.compact(p, tmp_path / "copy.gulfo")  # copy compaction merges too
    assert same(levels(tmp_path / "copy.gulfo"), ref)
    with gulfo_reference.open(tmp_path / "copy.gulfo") as f:
        assert n_slices(f) == 0


def test_covers():
    from gulfo_reference.file import _covers

    s = lambda *r: np.array(r, np.int64).reshape(len(r), -1)
    assert _covers(s((0, 0)), s((4, 64)), (4, 64))
    assert _covers(s((0, 0), (2, 0)), s((3, 64), (2, 64)), (4, 64))  # overlapping
    assert not _covers(s((0, 0), (3, 0)), s((2, 64), (1, 64)), (4, 64))  # year 2 missing
    assert not _covers(s((0, 0), (1, 0)), s((1, 64), (3, 63)), (4, 64))  # a column missing
    assert _covers(s((0, 0), (0, 30)), s((4, 30), (4, 40)), (4, 64))  # past the edge
    assert _covers(s(*[(y, 0) for y in range(4)]), s(*[(1, 64)] * 4), (4, 64))


def test_compact_merging_full_chunks_only(tmp_path):
    """merge="full" merges the chunks whose slices cover them (here, year blocks whose four
    years are written), at every level, and leaves chunks still filling as slices. A later
    compaction leaves the chunks it merged where they are."""
    d = data("int32")
    ref = levels(reference(tmp_path, d, "int32"))
    with gulfo_reference.open(tmp_path / "ref.gulfo") as f:  # which chunks hold data (not just fill)
        stored = [f["v"].index(lv)[..., 1] > 0 for lv in range(3)]
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")

    def years(ys):
        for y in ys:
            with gulfo_reference.open(p, "a") as f:
                f["v"].write(d[:, y : y + 1], entry=0, year=y)

    def pending(f):
        a = f["v"]
        return {lv: {c[1] for c in a.slices(lv)} for lv in range(a.levels + 1)}

    years(range(6))
    gulfo_reference.compact(p, merge="full")
    with gulfo_reference.open(p) as f:
        assert pending(f) == {0: {1}, 1: {1}, 2: {1}}
        idx0 = [f["v"].index(lv)[:, 0].copy() for lv in range(3)]
        assert all(np.array_equal(ix[..., 1] > 0, st[:, 0]) for ix, st in zip(idx0, stored))  # merged
        assert np.array_equal(f["v"].read(year=slice(0, 6)).data, ref[0][:, :6])
    years(range(6, 10))
    gulfo_reference.compact(p, merge="full")
    with gulfo_reference.open(p) as f:
        assert pending(f) == {0: {2}, 1: {2}, 2: {2}}
        assert all(np.array_equal(f["v"].index(lv)[:, 0], idx0[lv]) for lv in range(3))
        assert all(np.array_equal(f["v"].index(lv)[:, 1][..., 1] > 0, stored[lv][:, 1]) for lv in range(3))
    assert same(levels(p), ref)
    gulfo_reference.compact(p)
    with gulfo_reference.open(p) as f:
        assert n_slices(f) == 0
    assert same(levels(p), ref)


def test_merge_full_compacts_on_close_when_a_chunk_fills(tmp_path):
    d = data("int32")
    ref = levels(reference(tmp_path, d, "int32"))
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    blocks = []
    for y in range(len(YEARS)):
        with gulfo_reference.open(p, "a", merge_full=True) as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
        with gulfo_reference.open(p) as f:
            blocks.append({c[1] for c in f["v"].slices(0)})
            assert f.space()["dead"] < 0.05 * f.space()["size"] or y % 4 != 3
    # year blocks of 4: each merged by the session that wrote its last year
    assert blocks == [{0}, {0}, {0}, set(), {1}, {1}, {1}, set(), {2}, {2}]
    assert same(levels(p), ref)


@pytest.mark.parametrize("slack", [None, 0.0])
def test_merges_reuse_the_previous_time_blocks_pipeline(tmp_path, monkeypatch, slack):
    """A chunk merged after the one before it along time takes that chunk's pipeline without
    ranking, unless the result is much larger per value (here forced with HINT_SLACK=0)."""
    from gulfo_reference import codecs
    from gulfo_reference import container as C
    from gulfo_reference import file as F

    d = data("int32")
    ref = levels(reference(tmp_path, d, "int32"))
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    for y in range(8):
        with gulfo_reference.open(p, "a") as f:
            f["v"].write(d[:, y : y + 1], entry=0, year=y)
        if y == 3:
            gulfo_reference.compact(p, merge="full")
    if slack is not None:
        monkeypatch.setattr(F, "HINT_SLACK", slack)
    calls = []
    real = codecs.encode_best
    monkeypatch.setattr(codecs, "encode_best", lambda *a, **k: calls.append(1) or real(*a, **k))
    gulfo_reference.compact(p, merge="full")  # merges year block 1 after block 0
    monkeypatch.undo()
    with gulfo_reference.open(p) as f:
        a = f["v"]
        n = 0
        for lv in range(a.levels + 1):
            ix = a.index(lv)
            for k in np.argwhere(ix[:, 1, ..., 1] > 0):
                pid = [C.parse_chunk_payload(f._read_record(*map(int, ix[k[0], b, *k[1:]])))[3] for b in (0, 1)]
                n += 1
                if slack is None:
                    assert pid[1] == pid[0]
    assert len(calls) == (0 if slack is None else n) and n > 0
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read(year=slice(0, 8)).data, ref[0][:, :8])
        assert np.array_equal(f["v"].read(year=slice(0, 8), level=1).data, ref[1][:, :8])


def test_threaded_encoding_matches_serial(tmp_path):
    """Records are written in the same order whatever the number of encoding threads."""
    d = data("int32")
    out = {}
    for workers in (1, 4):
        p = tmp_path / f"w{workers}.gulfo"
        g, _ = grid()
        with gulfo_reference.create(p, g, workers=workers) as f:
            f.create_array("v", "int32", axes={"year": YEARS}, chunks=(1, 4, 64, 64), overview="mean",
                           fill_value=-9999).append({"k": [1, 2]})
        for y in range(len(YEARS)):
            with gulfo_reference.open(p, "a", workers=workers) as f:
                f["v"].write(d[:, y : y + 1], entry=1, year=y)
        with gulfo_reference.open(p, "a", workers=workers) as f:
            f["v"].write(np.concatenate([d, d]), entry=0)
        gulfo_reference.compact(p, workers=workers)
        out[workers] = p.read_bytes()
    assert out[1] == out[4]


def test_max_memory_changes_speed_not_output(tmp_path):
    """A memory budget only narrows the work in flight: the file and reads are the same."""
    d = data("int32")
    out = {}
    for mm in (None, 1):  # 1 byte: one chunk at a time, one chunk's records per read batch
        p = tmp_path / f"m{mm}.gulfo"
        g, _ = grid()
        with gulfo_reference.create(p, g, workers=4, max_memory=mm) as f:
            f.create_array("v", "int32", axes={"year": YEARS}, chunks=(1, 4, 64, 64), overview="mean",
                           fill_value=-9999).append({"k": [1, 2]})
            assert f._lanes(1 << 20) == ((4, 16) if mm is None else (1, 1))
        for y in range(len(YEARS)):
            with gulfo_reference.open(p, "a", workers=4, max_memory=mm) as f:
                f["v"].write(d[:, y : y + 1], entry=1, year=y)
        gulfo_reference.compact(p, workers=4, max_memory=mm)
        with gulfo_reference.open(p, max_memory=mm) as f:
            out[mm] = p.read_bytes(), f["v"].read().data, f["v"].read(level=1, year=slice(2, 9)).data
    assert out[None][0] == out[1][0]
    assert all(np.array_equal(a, b) for a, b in zip(out[None][1:], out[1][1:]))


def test_read_into_out(tmp_path):
    """``out=`` receives the selection (here a memmap); a mismatched one is refused."""
    d = data("int32")
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 2:6, 10:60, 5:70], entry=0, year=2, window_origin=(10, 5))
    with gulfo_reference.open(p) as f:
        a = f["v"]
        ref = a.read(year=slice(1, 7), window=(0, 64, 0, 80)).data
        mm = np.memmap(tmp_path / "out.bin", dtype="int32", mode="w+", shape=ref.shape)
        mm[:] = 7  # stale contents are overwritten with fill
        sel = a.read(year=slice(1, 7), window=(0, 64, 0, 80), out=mm)
        assert sel.data is mm and np.array_equal(mm, ref)
        with pytest.raises(ValueError, match="out must have shape"):
            a.read(year=slice(1, 7), window=(0, 64, 0, 80), out=np.zeros(ref.shape, "int64"))


def test_reads_place_overlapping_slices_directly(tmp_path):
    """Reads of any sub-region match the chunks built in full (base + slices in write order)."""
    d = data("int32")
    p = tmp_path / "a.gulfo"
    new_file(p, "int32")
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 0:4], entry=0, year=0)  # block 0 whole: a base, then slices on top
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 1:2, 20:50, 10:70] + 3, entry=0, year=1, window_origin=(20, 10))
        f["v"].write(d[:, 5:7], entry=0, year=5)
        f["v"].write(d[:, 6:7, 30:40, 30:80] - 5, entry=0, year=6, window_origin=(30, 30))  # later wins
    with gulfo_reference.open(p) as f:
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


def _dirs(p):
    with gulfo_reference.open(p) as f:
        a = f["v"]
        return [a._level(lv).directory().copy() for lv in range(a.levels + 1)]


def test_index_pages_commit_only_what_changed_and_load_on_demand(tmp_path):
    """One page per entry chunk (SPEC §4.6): a session that writes one entry rewrites only its
    page; a read loads only the pages of the entries it asks for."""
    g, mask = grid()
    d = np.where(mask, data("int32"), -9999)
    p = tmp_path / "a.gulfo"
    with gulfo_reference.create(p, g) as f:
        f.create_array("v", "int32", axes={"year": YEARS[:6]}, chunks=(1, 4, 64, 64), overview="mean",
                       fill_value=-9999).append({"k": [1, 2, 3]})
    for e in range(3):
        with gulfo_reference.open(p, "a") as f:
            f["v"].write(d[:, :6], entry=e)
    before = _dirs(p)
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(d[:, 1:2] + 7, entry=1, year=1)  # a slice in entry 1's chunks
    after = _dirs(p)
    for b, a in zip(before, after):
        assert np.array_equal(b[[0, 2]], a[[0, 2]])  # entries 0 and 2: same pages
        assert a[1, 2] > b[1, 2] and np.array_equal(a[1, :2], b[1, :2])  # entry 1: new slice page only
    with gulfo_reference.open(p) as f:
        a = f["v"]
        got = a.read(entries=[2]).data
        assert set(a._level(0).pages) == {2}
        assert np.array_equal(got[0], d[0, :6])
        assert np.array_equal(a.read(entries=[1], year=slice(1, 2)).data[0], np.where(mask, d[0, 1:2] + 7, -9999))
    # a named axis that grows: old pages keep their shape until rewritten
    with gulfo_reference.open(p, "a") as f:
        f["v"].extend_axis("year", YEARS[6:])
        f["v"].write(d[:, 6:8], entry=2, year=6)  # a slice only: entry 2's chunk page is kept
        f["v"].write(d[:, 6:], entry=0, year=6)
        f["v"].write(d[:, :4], entry=0)  # a whole chunk: entry 0's page is rewritten, longer
    with gulfo_reference.open(p) as f:
        dirs = [f["v"]._level(lv).directory() for lv in range(3)]
        assert dirs[0][0, 4] == 3 and dirs[0][2, 4] == 2  # year chunks per page
        got = f["v"].read().data
    exp = np.full(got.shape, -9999, "int32")
    exp[:, :6] = d[0, :6]
    exp[1, 1] = np.where(mask, exp[1, 1] + 7, -9999)
    exp[0, 6:] = d[0, 6:]
    exp[2, 6:8] = d[0, 6:8]
    assert np.array_equal(got, exp)
    gulfo_reference.compact(p)
    with gulfo_reference.open(p) as f:
        assert np.array_equal(f["v"].read().data, exp)
        assert n_slices(f) == 0


def test_random_write_sequences_match_a_model(tmp_path):
    """Whole-chunk, partial and fill writes in any order, within and across sessions, read
    back like a plain array, before and after compaction."""
    rng = np.random.default_rng(11)
    g, mask = grid()
    for trial in range(4):
        p = tmp_path / f"r{trial}.gulfo"
        with gulfo_reference.create(p, g) as f:
            f.create_array("v", "int32", axes={"year": YEARS}, chunks=(2, 4, 32, 32), overview=None,
                           fill_value=-9999).append({"k": [1, 2, 3]})
        model = np.full((3, len(YEARS), 70, 90), -9999, "int32")
        for session in range(4):
            with gulfo_reference.open(p, "a") as f:
                for _ in range(int(rng.integers(1, 6))):
                    e0 = int(rng.integers(0, 3)); e1 = int(rng.integers(e0 + 1, 4))
                    y0 = int(rng.integers(0, 10)); y1 = int(rng.integers(y0 + 1, 11))
                    r0, c0 = int(rng.integers(0, 70)), int(rng.integers(0, 90))
                    r1, c1 = int(rng.integers(r0 + 1, 71)), int(rng.integers(c0 + 1, 91))
                    if rng.random() < 0.3:
                        y0, y1, r0, r1, c0, c1 = 0, 10, 0, 70, 0, 90  # whole chunks
                    shp = (e1 - e0, y1 - y0, r1 - r0, c1 - c0)
                    blk = rng.integers(-100, 100, shp).astype("int32")
                    if rng.random() < 0.2:
                        blk[:] = -9999  # all fill
                    f["v"].write(blk, entry=e0, year=y0, window_origin=(r0, c0))
                    model[e0:e1, y0:y1, r0:r1, c0:c1] = blk
                    exp = np.where(mask, model, -9999)
                    assert np.array_equal(f["v"].read().data, exp)
            with gulfo_reference.open(p) as f:
                assert np.array_equal(f["v"].read().data, exp)
            if session == 1:
                gulfo_reference.compact(p, merge="full")
            if session == 2:
                gulfo_reference.compact(p, merge=False)
        gulfo_reference.compact(p)
        with gulfo_reference.open(p) as f:
            assert np.array_equal(f["v"].read().data, exp)
            assert n_slices(f) == 0


@pytest.mark.parametrize("dtype", ["int32", "float32"])
def test_writes_reaching_the_axis_end_are_whole_chunks(tmp_path, dtype):
    """A region that reaches the end of the entry axis or a named axis is padded with fill and
    written as whole chunks: writing all the data at once leaves no slices to compact."""
    g, mask = grid()
    d = data(dtype)
    p = tmp_path / "a.gulfo"
    with gulfo_reference.create(p, g) as f:
        a = f.create_array("v", dtype, axes={"year": YEARS}, chunks=(2, 4, 64, 64), overview="mean",
                           fill_value=-9999 if dtype == "int32" else None)
        a.append({"k": [1, 2, 3]}, np.concatenate([d, d + 1, d + 2]))  # 3 entries, entry chunk 2
    with gulfo_reference.open(p) as f:
        a = f["v"]
        assert all(len(a.slice_rows(lv)) == 0 for lv in range(a.levels + 1))
        got = a.read().data
    fill = -9999 if dtype == "int32" else np.nan
    exp = np.where(mask, np.concatenate([d, d + 1, d + 2]), fill)
    assert np.array_equal(got, exp, equal_nan=True)
    size = os.path.getsize(p)
    assert gulfo_reference.compact(p)["rewritten"] == 0 and os.path.getsize(p) == size
    with gulfo_reference.open(p, "a") as f:  # positions past the old end read as fill and can be written later
        f["v"].extend_axis("year", [2035])
        f["v"].write(d[:, :1], entry=2, year=10)
    with gulfo_reference.open(p) as f:
        got = f["v"].read(entries=[2]).data[0]
    assert np.array_equal(got[:10], exp[2], equal_nan=True)
    assert np.array_equal(got[10], np.where(mask, d[0, 0], fill), equal_nan=True)
