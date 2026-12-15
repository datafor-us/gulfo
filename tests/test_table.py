import datetime as dt

import numpy as np
import polars as pl
import pyarrow as pa
import pytest

from gulfo_reference import container as C
from gulfo_reference import table as T


def _sample():
    return pa.table({
        "b": pa.array([True, None, False, True]),
        "i8": pa.array([1, -2, None, 4], pa.int8()),
        "u16": pa.array([1, 2, 3, 65535], pa.uint16()),
        "i64": pa.array([2**62, -2**63, 0, None], pa.int64()),
        "f32": pa.array([1.5, float("nan"), None, -0.0], pa.float32()),
        "f64": pa.array([0.1, 0.25, 3.0, None]),
        "s": pa.array(["a", None, "", "héllo"]),
        "bin": pa.array([b"\x00", b"", None, b"abc"]),
        "d": pa.array([dt.date(2020, 1, 1), None, dt.date(1960, 5, 5), dt.date(2100, 1, 1)]),
        "ts": pa.array([1, 2, None, 4], pa.timestamp("ms", "UTC")),
        "du": pa.array([1, None, 3, 4], pa.duration("us")),
        "l": pa.array([[1, 2], [], None, [3]], pa.list_(pa.int32())),
        "ll": pa.array([[[1], [2, 3]], [[]], [], None], pa.list_(pa.list_(pa.int64()))),
        "n": pa.nulls(4),
    })


def _same(a: pa.ChunkedArray, b: pa.ChunkedArray):
    assert a.type == b.type
    assert a.is_null().equals(b.is_null())
    if pa.types.is_floating(a.type):  # bitwise, so NaN and -0.0 count
        u = np.uint32 if a.type == pa.float32() else np.uint64
        assert np.array_equal(a.fill_null(0).to_numpy().view(u), b.fill_null(0).to_numpy().view(u))
    else:
        assert a.to_pylist() == b.to_pylist()


def test_roundtrip_all_types():
    t = _sample()
    r = T.decode(T.encode(t))
    assert r.column_names == t.column_names and r.num_rows == 4
    for name in t.column_names:
        _same(r[name], t[name])


def test_normalized_types():
    t = pa.table({"ls": pa.array(["x", None], pa.large_string()),
                  "dict": pa.array(["a", "b"]).dictionary_encode(),
                  "ll": pa.array([[1], None], pa.large_list(pa.int16()))})
    r = T.decode(T.encode(t))
    assert r.schema.types == [pa.string(), pa.string(), pa.list_(pa.int16())]
    assert r.to_pylist() == t.to_pylist()


def test_polars_slices_and_empty():
    df = pl.DataFrame({"run": [1, 2, 3], "name": ["a", "b", None], "x": [0.5, None, 1.25]})
    assert pl.from_arrow(T.decode(T.encode(df))).equals(df)
    t = _sample().slice(1, 2)
    r = T.decode(T.encode(t))
    for name in t.column_names:
        _same(r[name], t[name])
    e = T.decode(T.encode(_sample().slice(0, 0)))
    assert e.num_rows == 0 and e.schema.types == _sample().schema.types


def test_nested_nulls_rejected():
    with pytest.raises(TypeError):
        T.encode(pa.table({"l": pa.array([[1, None]])}))


def test_column_subset_and_partial_read(tmp_path):
    n = 50_000
    rng = np.random.default_rng(0)
    t = pa.table({"id": np.arange(n), "v": rng.random(n).round(3), "s": [f"c{i}" for i in range(n)]})
    payload = T.encode(t)
    assert T.decode(payload, ["s", "id"]).equals(t.select(["s", "id"]))
    path = str(tmp_path / "t.bin")
    w = C.Writer(path)
    ref = w.write_record(b"BLOB", payload)
    w.close()
    r = C.open_reader(path)
    calls = []
    orig = r.read_many
    r.read_many = lambda ranges: (calls.append(list(ranges)), orig(ranges))[1]
    assert T.read(r, ref, ["v"]).equals(t.select(["v"]))
    calls.clear()
    assert T.read(r, ref, ["id"]).equals(t.select(["id"]))
    assert sum(length for _, length in calls[0]) < len(payload) // 100  # id is delta-coded to almost nothing
    assert T.read(r, ref).equals(t)
    with pytest.raises(KeyError):
        T.read(r, ref, ["nope"])


def test_null_slots_with_hidden_values():
    # Arrow lets a null list or string slot cover a non-empty range; it must be stored empty
    offs = pa.array([0, 2, 5, 6], pa.int32())
    lst = pa.ListArray.from_arrays(offs, pa.array([1, 2, 3, 4, 5, 6], pa.int64()), mask=pa.array([False, True, False]))
    s = pa.Array.from_buffers(pa.string(), 3, [pa.py_buffer(np.packbits([1, 0, 1], bitorder="little")),
                                                pa.py_buffer(np.array([0, 1, 3, 4], np.int32)), pa.py_buffer(b"abcd")])
    t = pa.table({"l": lst, "s": s})
    r = T.decode(T.encode(t))
    assert r.to_pylist() == t.to_pylist()
    assert r["l"].chunk(0).offsets.to_pylist() == [0, 2, 2, 3]


@pytest.mark.parametrize("group_rows", [1, 2, 3, 4, 10])
def test_row_groups_round_trip(group_rows):
    t = _sample()
    payload = T.encode(t, group_rows)
    h = T.Header(*T._parse_header(payload))
    assert h.n_groups == (-(-4 // group_rows) if group_rows < 4 else 1)
    assert ("group_rows" in T._parse_header(payload)[0]) == (h.n_groups > 1)
    got = T.decode(payload)
    for name in t.column_names:  # nulls in only some groups still give every group a validity part
        _same(got.column(name), t.column(name))


def test_row_group_partial_read(tmp_path):
    n = 10_000
    rng = np.random.default_rng(1)
    t = pa.table({"id": np.arange(n), "v": rng.random(n).round(3),
                  "s": [None if i % 777 == 0 else f"c{i}" for i in range(n)],
                  "l": [[i] * (i % 3) for i in range(n)]})
    payload = T.encode(t, 1000)
    path = str(tmp_path / "t.bin")
    w = C.Writer(path)
    ref = w.write_record(b"BLOB", payload)
    w.close()
    r = C.open_reader(path)
    calls = []
    orig = r.read_many
    r.read_many = lambda ranges: (calls.append(list(ranges)), orig(ranges))[1]
    got = T.read(r, ref, ["v", "s", "l"], groups=[2, 7])
    want = pa.concat_tables([t.slice(2000, 1000), t.slice(7000, 1000)]).select(["v", "s", "l"])
    assert got.equals(want)
    assert len(calls[0]) == 6  # one range per column and group
    assert T.read(r, ref, groups=[9]).equals(t.slice(9000))
    assert T.read(r, ref, ["id"], groups=[]).num_rows == 0
    assert T.read(r, ref).equals(t)


def test_digest_is_content_only():
    t = _sample()
    d = T.digest(t)
    assert T.digest(T.decode(T.encode(t))) == d  # through an encode, whatever pipelines it chose
    assert T.digest(T.decode(T.encode(t, group_rows=3))) == d  # row groups don't count
    assert T.digest(t.cast(pa.schema([pa.field("s", pa.large_string()) if f.name == "s" else f for f in t.schema]))) == d
    assert T.digest(t.rename_columns(["x", *t.column_names[1:]])) != d
    v = pa.array([1.5, float("nan"), None, 0.0], pa.float32())  # -0.0 -> 0.0
    assert T.digest(t.set_column(4, "f32", v)) != d
