"""Unit checks of the reader: canonical JSON and fingerprints (§3.6), bounded decoding (§6.3),
fill values (§2.4) and collection member paths (§8.2)."""

import math
import os

import numpy as np
import pytest
import zstandard

from gulfo_reference import FormatError, Unsupported
from gulfo_reference.collection import CollectionError, member_path
from gulfo_reference.container import canonical_json, unzstd
from gulfo_reference.file import parse_scalar
from gulfo_reference.grid import RegularGrid, _canonical_ring, to_float


def test_canonical_json_examples():
    assert canonical_json([1e21, 1e-7, -0.0, 0.1, 500000.0]) == b"[1e+21,1e-7,0,0.1,500000]"
    assert canonical_json({"ﬀ": 1, "\U0001F600": 2, "é": 3}) == '{"é":3,"😀":2,"ﬀ":1}'.encode()
    assert canonical_json([math.nan, math.inf, -math.inf]) == b'["NaN","Infinity","-Infinity"]'


def test_spec_example_fingerprint():
    d = {"type": "regular", "crs": "EPSG:32615", "transform": [100.0, 0.0, 500000.0, 0.0, -100.0, 3260000.0],
         "shape": [600, 1000], "mask": None}
    assert canonical_json(d) == (b'{"crs":"EPSG:32615","mask":null,"shape":[600,1000],'
                                 b'"transform":[100,0,500000,0,-100,3260000],"type":"regular"}')
    assert RegularGrid(d, None).compute_fingerprint() == \
        "gulfo1-sha256:d03b987efa4021befd6fffc6214a414ad08e57c59f87a935d454c1805e76ce22"


def test_canonical_ring():
    sq = np.array([[1, 0], [1, 1], [0, 1], [0, 0], [0, 0], [1, 0]], float)  # closed, a repeat, CCW
    want = [(0, 0), (1, 0), (1, 1), (0, 1)]
    assert _canonical_ring(sq, True) == want
    assert _canonical_ring(sq[::-1], True) == want  # CW in: reversed
    assert _canonical_ring(sq, False) == [(0, 0), (0, 1), (1, 1), (1, 0)]  # holes CW
    assert str(_canonical_ring(np.array([[-0.0, 0], [1, 0], [0, 1]]), True)[0][0]) == "0.0"


def test_to_float_divides_by_an_integer_inverse():
    assert to_float(np.array([1]), 0.0, 0.1)[0] == 0.1  # 1/10, not 1*0.1 (which is the same here)
    assert to_float(np.array([3]), 0.0, 0.1)[0] == 3 / 10  # 3*0.1 would be 0.30000000000000004


def test_unzstd_is_bounded():
    frame = zstandard.ZstdCompressor(write_content_size=False).compress(b" " * (1 << 20))
    with pytest.raises(FormatError):
        unzstd(frame, limit=1000)
    assert len(unzstd(frame)) == 1 << 20
    with pytest.raises(FormatError):
        unzstd(frame + frame)
    with pytest.raises(FormatError):
        unzstd(frame, size=10)


def test_fill_values():
    assert parse_scalar(None, "int32") is None
    assert math.isnan(parse_scalar("NaN", "float32"))
    assert parse_scalar("-9223372036854775807", "int64") == -(2**63) + 1
    assert parse_scalar("18446744073709551615", "uint64") == 2**64 - 1
    with pytest.raises(Unsupported):
        parse_scalar("-1", "int32")  # digit strings only for 64-bit integers
    with pytest.raises(FormatError):
        parse_scalar(1, "bool")
    with pytest.raises(FormatError):
        parse_scalar(1e300, "float32")


def test_member_paths(tmp_path):
    idx = str(tmp_path / "sub" / "c.gulfoc")
    os.makedirs(tmp_path / "sub" / "m")
    assert member_path(idx, "m/a.gulfo") == str(tmp_path / "sub" / "m" / "a.gulfo")
    for bad in ["../a.gulfo", "/etc/passwd", "https://example.com/a.gulfo", "m/../../a.gulfo", ""]:
        with pytest.raises(CollectionError):
            member_path(idx, bad)
    os.symlink(tmp_path, tmp_path / "sub" / "m" / "up")
    with pytest.raises(CollectionError):
        member_path(idx, "m/up/a.gulfo")  # through a link that leaves the directory
    assert member_path(idx, "../a.gulfo", allow_outside=True) == str(tmp_path / "a.gulfo")
