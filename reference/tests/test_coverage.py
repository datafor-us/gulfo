"""Coverage: which axis positions of each entry hold data (SPEC §2.4)."""

import numpy as np
import pytest

import gulfo_reference
from gulfo_reference import coverage as cov

RNG = np.random.default_rng(7)


def _paint(boxes, shape):
    m = np.zeros(shape, bool)
    for b in boxes:
        m[tuple(slice(lo, hi) for lo, hi in b)] = True
    return m


@pytest.mark.parametrize("shape", [(), (13,), (6, 9), (4, 5, 6)])
def test_boxes_canonical(shape):
    k = len(shape)
    for _ in range(40):
        final = np.zeros(shape, bool)
        boxes = []
        for _ in range(6):  # random writes: whole (replace) or partial (add)
            lo = [int(RNG.integers(0, n)) for n in shape]
            hi = [int(RNG.integers(a + 1, n + 1)) for a, n in zip(lo, shape)]
            region = tuple(zip(lo, hi))
            has = RNG.random([b - a for a, b in region]) < 0.6
            whole = bool(RNG.random() < 0.5)
            sl = tuple(slice(a, b) for a, b in region)
            if whole:
                final[sl] = has
            else:
                final[sl] |= has
            boxes = cov.update(boxes, region if whole else None, cov.boxes_of(has, lo), k)
        assert boxes == cov.boxes_of(final)  # canonical whatever the order of writes
        assert np.array_equal(_paint(boxes, shape), final)
        # boxes don't overlap
        assert sum(int(np.prod([hi - lo for lo, hi in b])) for b in boxes) == final.sum()


def test_encode_groups_entries():
    c = [[((0, 5),), ((8, 30),)], [((0, 30),)], [((0, 30),)], [], [((0, 30),)]]
    rows = cov.encode(c, 1)
    assert rows.tolist() == [[0, 1, 0, 5], [0, 1, 8, 30], [1, 3, 0, 30], [4, 5, 0, 30]]
    assert cov.decode(rows.ravel(), 5, [30]) == c
    with pytest.raises(ValueError):
        cov.decode(rows.ravel(), 5, [20])
    assert cov.encode([[()], [], [()]], 0).tolist() == [[0, 1], [2, 3]]


def _grid():
    return gulfo_reference.RegularGrid("EPSG:32615", [100, 0, 0, 0, -100, 400], (4, 6), levels=0)


def test_array_coverage(tmp_path):
    p = tmp_path / "c.gulfo"
    years = np.arange(2019, 2031, dtype=np.int32)
    band = lambda v: np.full((4, 6), v, np.float32)
    with gulfo_reference.create(p, _grid()) as f:
        a = f.create_array("value", "float32", axes={"calendar_year": years}, chunks=(1, 4, 4, 4))
        # the whole axis in one append, all-NaN bands for years without data
        a.append({"scenario_id": [1]}, np.stack([band(np.nan) if y in (2024, 2025) else band(y) for y in years])[None])
        a.append({"scenario_id": [2, 3]})
        a.write(np.stack([band(1)] * 3)[None], entry=1, calendar_year=0)  # writes that don't touch
        a.write(np.stack([band(2)] * 2)[None], entry=1, calendar_year=8)
    with gulfo_reference.open(p, "a") as f:
        a = f["value"]
        # a partial window of fill can't remove coverage; a whole band of fill does
        a.write(np.full((1, 1, 2, 6), np.nan, np.float32), entry=1, calendar_year=0)
        a.write(np.full((1, 1, 4, 6), np.nan, np.float32), entry=1, calendar_year=2)
        a.write(np.where(np.arange(6) == 5, 1, np.nan).astype(np.float32)[None, None, None].repeat(4, 2),
                entry=2, calendar_year=11)  # one column with data counts
    with gulfo_reference.open(p) as f:
        a = f["value"]
        c = a.coverage()
        assert c.rows() == [(1, 2019, 2023), (1, 2026, 2030), (2, 2019, 2020), (2, 2027, 2028), (3, 2030, 2030)]
        assert c.columns == ["scenario_id", "calendar_year_first", "calendar_year_last"]
        x = a.coverage(expand=True)
        assert x.filter(scenario_id=2)["calendar_year"].to_list() == [2019, 2020, 2027, 2028]
        assert len(x) == 10 + 4 + 1
        ext = a.extent()  # the hull
        assert ext.rows() == [(1, 2019, 2030), (2, 2019, 2028), (3, 2030, 2030)]
    q = tmp_path / "q.gulfo"
    gulfo_reference.compact(p, q)
    with gulfo_reference.open(q) as f:
        assert f["value"].coverage().equals(c)


def test_two_axes_and_none(tmp_path):
    p = tmp_path / "t.gulfo"
    with gulfo_reference.create(p, _grid()) as f:
        a = f.create_array("dmg", "int16", axes={"asset": gulfo_reference.Axis(["A", "B"], sorted=False),
                                                 "year": np.arange(2019, 2031)},
                           chunks=(1, 2, 6, 4, 6), fill_value=-1)
        a.append({"run": [7]})
        a.write(np.ones((1, 1, 12, 4, 6), "int16"), asset=0)
        a.write(np.ones((1, 1, 6, 4, 6), "int16"), asset=1, year=6)
        b = f.create_array("cls", "uint8", chunks=(1, 4, 6), fill_value=255)
        d = np.full((3, 4, 6), 255, "uint8")
        d[[0, 2], 1, 1] = 3
        b.append({"run": [1, 2, 3]}, d)
        n = f.create_array("n", "int32", chunks=(1, 4, 6))  # no fill: every value is data
        n.append({"run": [1]}, np.zeros((1, 4, 6), "int32"))
    with gulfo_reference.open(p) as f:
        assert f["dmg"].coverage().rows() == [(7, "A", "A", 2019, 2030), (7, "B", "B", 2025, 2030)]
        assert f["dmg"].extent().rows() == [(7, "A", "B", 2019, 2030)]
        assert f["cls"].coverage()["run"].to_list() == [1, 3]
        assert f["cls"].extent()["written"].to_list() == [True, False, True]
        assert f["n"].coverage()["run"].to_list() == [1]


def test_collection_coverage(tmp_path):
    paths = []
    for i, gap in enumerate([False, True]):
        p = tmp_path / f"m{i}.gulfo"
        d = np.ones((1, 5, 4, 6), np.float32)
        if gap:
            d[0, 2] = np.nan
        with gulfo_reference.create(p, _grid()) as f:
            f.create_array("v", "float32", axes={"year": np.arange(2020, 2025)}, chunks=(1, 5, 4, 6)).append(
                {"run": [i]}, d)
        paths.append(str(p))
    with gulfo_reference.open_collection(paths) as c:
        got = c["v"].coverage().select("run", "year_first", "year_last").rows()
    assert got == [(0, 2020, 2024), (1, 2020, 2021), (1, 2023, 2024)]


def test_nan_first_write_stores_nothing(tmp_path):
    """An all-NaN first write stores no chunks and covers nothing, so the float pipelines are
    still chosen from the first real data (SPEC §7)."""
    p = tmp_path / "n.gulfo"
    with gulfo_reference.create(p, _grid()) as f:
        a = f.create_array("v", "float32", axes={"year": [1, 2]}, chunks=(1, 1, 4, 6))
        a.append({"run": [1]})
        a.write(np.full((1, 1, 4, 6), np.nan, np.float32), year=0)
        assert not a._has_data()
    with gulfo_reference.open(p, "a") as f:
        f["v"].write(np.full((1, 1, 4, 6), 1.25, np.float32), year=1)
        assert f["v"].pipelines[0][0] == {"name": "decimal", "exponent": 2, "mask": True}
    with gulfo_reference.open(p) as f:
        assert f["v"].coverage()["year_first"].to_list() == [2]
        assert (f["v"].read().data[0, 1] == 1.25).all()
