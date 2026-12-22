"""Build or check the Gulfo conformance corpus (see README.md).

  uv run --project crates/gulfo-py python conformance/generate.py            # rebuild conformance/ in place
  uv run --project crates/gulfo-py python conformance/generate.py --out DIR  # build elsewhere
  uv run --project reference python conformance/generate.py --check        # check the reference reader against the committed corpus

The files are written with the Rust implementation (the `gulfo` module), and the expected values
come from the independent reader in reference/ (`gulfo_reference`), which never writes. Everything
is synthetic and seeded, and the writer is deterministic, so a rebuild reproduces the committed
files byte for byte unless the format or the writer changed. Checking needs only the reader.
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import math
import os
import shutil
import struct
import sys
import tempfile
import zlib

import numpy as np
import pyarrow as pa
import shapely

import gulfo_reference
from gulfo_reference import container as C
from gulfo_reference import table as T
from gulfo_reference.check import check as validate

gulfo = pl = None  # the writer, imported by build() only: checking needs just the reader

HERE = os.path.dirname(os.path.abspath(__file__))


# --- expected values as JSON --------------------------------------------------------------------


def jv(x):
    """A value as JSON: non-finite floats as strings, bytes as hex."""
    if isinstance(x, float) and not math.isfinite(x):
        return "NaN" if math.isnan(x) else ("Infinity" if x > 0 else "-Infinity")
    if isinstance(x, (bytes, bytearray)):
        return bytes(x).hex()
    if isinstance(x, (list, tuple)):
        return [jv(v) for v in x]
    if isinstance(x, dict):
        return {k: jv(v) for k, v in x.items()}
    if isinstance(x, np.generic):
        return jv(x.item())
    return x


def column_json(arr: pa.Array, tname: str) -> list:
    if tname == "date32":
        arr = arr.cast(pa.int32())
    elif tname.startswith(("timestamp[", "duration[")):
        arr = arr.cast(pa.int64())
    return jv(arr.to_pylist())


def table_json(payload: bytes) -> dict:
    t = T.decode(payload)
    return {name: {"type": t.type(name), "values": column_json(t[name], t.type(name))} for name in t.names}


def pack_record(rtype: bytes, payload: bytes) -> bytes:
    return C.RECORD_HEADER.pack(rtype, len(payload), zlib.crc32(payload)) + payload


def grids_of(root, case):
    """A case's grids, {fingerprint: path relative to the corpus}, as {fingerprint: path}."""
    return {fp: os.path.join(root, rel) for fp, rel in case.get("grids", {}).items()}


class Out:
    """Where a corpus is written: files/, expected/ and the case list."""

    def __init__(self, root):
        self.root = root
        self.cases = []
        for d in ("files", "expected"):
            os.makedirs(os.path.join(root, d), exist_ok=True)

    def file(self, name):
        return os.path.join(self.root, "files", name)

    def npy(self, name, a) -> str:
        np.save(os.path.join(self.root, "expected", name), np.ascontiguousarray(a), allow_pickle=False)
        return f"expected/{name}"

    def json(self, name, obj) -> str:
        with open(os.path.join(self.root, "expected", name), "w", encoding="utf-8") as fh:
            json.dump(obj, fh, indent=1, ensure_ascii=False, allow_nan=False)
            fh.write("\n")
        return f"expected/{name}"

    def case(self, **kw):
        self.cases.append(kw)

    def finish(self):
        doc = {"format": "gulfo", "version": list(C.VERSION), "cases": self.cases}
        with open(os.path.join(self.root, "cases.json"), "w", encoding="utf-8") as fh:
            json.dump(doc, fh, indent=1, ensure_ascii=False)
            fh.write("\n")


def grid_json(out: Out, stem: str, src, gdef: dict, g) -> dict:
    if "type" not in gdef:  # a reference (§1.5): the grid itself is checked through its own file
        exp = {"fingerprint": gdef["fingerprint"]}
        if "cells" in gdef:
            exp["cells"] = g.indexes.tolist()
        return exp
    exp = {"type": gdef["type"], "fingerprint": gdef["fingerprint"], "levels": []}
    for lv in range(g.levels + 1):
        if gdef["type"] == "regular":
            m = g.mask(lv)
            exp["levels"].append({"shape": list(g.spatial_shape(lv)),
                                  "mask": None if m is None else out.npy(f"{stem}.mask.L{lv}.npy", m)})
            continue
        d = gdef if lv == 0 else gdef["levels"][lv - 1]
        e = {"count": d["count"], "cells": table_json(C.read_record(src, d["cells"], b"BLOB"))}
        if lv:
            e["parent"] = g.parent(lv).tolist()
        gb = g.group_bounds(lv)
        if gb is not None:
            e["group_bounds"] = gb
        if gdef["geometry_encoding"] == "topology":
            e["geometry"] = [None if c is None else [[r.tolist() for r in p] for p in c] for c in g.rings(lv)]
        exp["levels"].append(e)
    return exp


def file_json(out: Out, stem: str, path: str, grids=None) -> dict:
    """Everything a reader must decode from a file."""
    exp = {"arrays": {}}
    with gulfo_reference.open(path, grids=grids) as f:
        man, src = f.manifest, f.src
        exp["grid"] = grid_json(out, stem, src, man["grid"], f.grid)
        for name, m in man["arrays"].items():
            a = f[name]
            exp["arrays"][name] = {
                "dtype": m["dtype"], "dims": m["dims"], "fill_value": m["fill_value"],
                "shape": [list(a.shape(lv)) for lv in range(a.levels + 1)],
                "catalog": table_json(C.read_record(src, m["catalog"], b"BLOB")) if m.get("catalog") else {},
                "axes": {ax["name"]: table_json(C.read_record(src, ax["values"], b"BLOB"))[ax["name"]] for ax in m["axes"]},
                "coverage": a.coverage().tolist(),
                "data": [out.npy(f"{stem}.{name}.L{lv}.npy", a.read(level=lv).data) for lv in range(a.levels + 1)],
            }
    return exp


def collection_json(out: Out, stem: str, path: str, grids=None) -> dict:
    src = C.Source(path)
    ci = C.read_manifest(src)[0]["collection"]
    exp = {"members": [m["path"] for m in ci["members"]], "arrays": {}}
    with gulfo_reference.open_collection(path, grids=grids) as c:
        for name, d in ci["arrays"].items():
            a = c[name]
            exp["arrays"][name] = {
                "levels": d["levels"],
                "catalog": table_json(C.read_record(src, d["catalog"], b"BLOB")),
                "axes": {ax["name"]: table_json(C.read_record(src, ax["values"], b"BLOB"))[ax["name"]] for ax in d["axes"]},
                "data": [out.npy(f"{stem}.{name}.L{lv}.npy", a.read(level=lv).data) for lv in range(d["levels"] + 1)],
            }
    src.close()
    return exp


def sha256(path):
    return hashlib.sha256(read_bytes(path)).hexdigest()


# --- raw edits -------------------------------------------------------------------------------


def header_footer(b: bytes):
    return struct.unpack_from("<QQI", b, 16)


def set_footer(b: bytearray, off, ln, crc):
    struct.pack_into("<QQI", b, 16, off, ln, crc)


def with_footer_payload(b: bytes, payload: bytes, extra: bytes = b"") -> bytearray:
    """``b`` plus ``extra`` and a new FOOT with the given payload, committed by the header."""
    _, _, open_offset, _ = C.TRAILER.unpack_from(b, len(b) - C.TRAILER.size)
    out = bytearray(b) + extra
    new = len(out)
    rec = pack_record(b"FOOT", payload)
    out += rec + C.TRAILER.pack(new, len(rec), open_offset, C.TRAILER_MAGIC)
    set_footer(out, new, len(rec), zlib.crc32(payload))
    return out


def with_manifest(b: bytes, edit, extra: bytes = b"") -> bytearray:
    """``b`` with its manifest changed by ``edit(manifest, offset of extra)``."""
    import zstandard
    m = C.read_manifest(C.BytesSource(bytes(b)))[0]
    edit(m, len(b))
    return with_footer_payload(b, zstandard.ZstdCompressor().compress(C.canonical_json(m)), extra)


def records(b: bytes):
    """(offset, type, payload length) of each record after the header, up to the footer's trailer."""
    off = 64
    end = sum(header_footer(b)[:2]) or len(b)  # a stream: to EOF
    while off < end:
        rtype, n, _ = C.RECORD_HEADER.unpack_from(b, off)
        yield off, rtype, n
        off += 16 + n
        if rtype == b"FOOT":
            off += C.TRAILER.size


def with_footer_copy(b: bytes, extra: bytes) -> bytearray:
    """Append ``extra`` records and a copy of the committed footer, and point the header at it."""
    fo, fl, crc = header_footer(b)
    _, _, open_offset, _ = C.TRAILER.unpack_from(b, len(b) - C.TRAILER.size)
    out = bytearray(b) + extra
    new = len(out)
    out += b[fo : fo + fl] + C.TRAILER.pack(new, fl, open_offset, C.TRAILER_MAGIC)
    set_footer(out, new, fl, crc)
    return out


# --- fixtures ----------------------------------------------------------------------------------


def fingerprint(path) -> str:
    with gulfo.open(path) as f:
        return f.grid.fingerprint


def read_bytes(path) -> bytes:
    with open(path, "rb") as fh:
        return fh.read()


def write_bytes(path, b):
    with open(path, "wb") as fh:
        fh.write(b)


def regular(out: Out, rng):
    """Embedded masked regular grid; four arrays covering integer, categorical, boolean and float
    data with NaN and -0.0; writes in windows over two sessions, so chunks carry slices."""
    H, W = 40, 56
    mask = np.zeros((H, W), bool)
    mask[3:37, 2:53] = True
    mask[15:22, 20:30] = False
    g = gulfo.RegularGrid("EPSG:26915", [30.0, 0.0, 500000.0, 0.0, -30.0, 3300000.0], (H, W), mask=mask, levels=2)
    yrs = np.arange(2000, 2006, dtype="int16")
    i16 = (rng.integers(-500, 500, (3, 1, H, W)) + np.arange(6)[None, :, None, None] * 7).astype("int16")
    cls = rng.integers(0, 7, (3, H, W)).astype("uint8")
    flag = rng.random((2, 4, H, W)) > 0.6
    f64 = np.round(rng.random((2, H, W)) * 1000, 2)
    f64[0, 5:9, 5:20] = np.nan
    f64[0, 10, 6:9] = -0.0  # in a chunk with NaN: both under decimal's mask
    f64[1, 4, 5] = -0.0  # in a slice in regular.gulfo, in a merged chunk once compacted
    cat = pl.DataFrame({
        "id": pl.Series([10, 2**40], dtype=pl.Int64),
        "u": pl.Series([0, 255], dtype=pl.UInt8),
        "x": [1.5, -0.0],
        "ok": [True, False],
        "label": ["plain", None],
        "note": ["naïve ☃", "日本語"],
        "blob": pl.Series([b"\x00\xff", b""], dtype=pl.Binary),
        "day": [dt.date(1969, 12, 31), dt.date(2024, 2, 29)],
        "at": pl.Series([dt.datetime(2020, 1, 1, 12), dt.datetime(1970, 1, 1)], dtype=pl.Datetime("us", "UTC")),
        "dur": pl.Series([dt.timedelta(milliseconds=1500), dt.timedelta(days=-1)], dtype=pl.Duration("ms")),
        "tags": pl.Series([[1, 2, 3], []], dtype=pl.List(pl.Int32)),
        "nested": pl.Series([[["a"], []], [["b", "c"]]], dtype=pl.List(pl.List(pl.String))),
    })
    p = out.file("regular.gulfo")
    with gulfo.create(p, g) as f:
        a = f.create_array("i16", "int16", axes={"year": yrs}, chunks=(2, 3, 16, 16), fill_value=-32768,
                           overview="mean", attrs={"units": "cm"})
        a.append({"run": [1, 2, 3], "name": ["x", "y", "z"]})
        a.write(i16[:, :, :20, :], window_origin=(0, 0))
        a.write(i16[:, :4, 20:, :30], window_origin=(20, 0))
        a.write(i16[:, :, 20:, 30:], window_origin=(20, 30))
        f.create_array("cls", "uint8", chunks=(1, 16, 16), fill_value=255, overview="mode").append(
            {"run": [1, 2, 3]}, cls)
        f.create_array("flag", "bool", axes={"k": gulfo.Axis(["d", "a", "c", "b"], sorted=False)},
                       chunks=(1, 4, 20, 20), overview="max").append({"run": [1, 2]}, flag)
        b = f.create_array("f64", "float64", chunks=(1, 16, 16), fill_value=float("nan"), overview="mean")
        b.append(cat)
        b.write(f64[:1], entry=0)
        b.write(f64[1:, 2:20, 3:40], entry=1, window_origin=(2, 3))
    with gulfo.open(p, "a") as f:
        f["i16"].write(i16[:, 4:, 20:, :30], window_origin=(20, 0), year=4)
        f["f64"].write(f64[1:, 25:30, 10:14], entry=1, window_origin=(25, 10))
    with gulfo.open(p) as f:  # level 0 is what was written
        exp = np.where(mask, i16, -32768)
        assert np.array_equal(f["i16"].read().data, exp)
        assert np.array_equal(f["cls"].read().data, np.where(mask, cls, 255))
        assert np.array_equal(f["flag"].read().data, flag)
        e1 = np.full((H, W), np.nan)
        e1[2:20, 3:40] = f64[1, 2:20, 3:40]
        e1[25:30, 10:14] = f64[1, 25:30, 10:14]
        assert np.array_equal(f["f64"].read().data, np.where(mask, [f64[0], e1], np.nan), equal_nan=True)
        assert f["f64"].catalog.equals(cat)
    out.case(name="regular", kind="file", path="files/regular.gulfo",
             about="embedded masked regular grid; int16/uint8/bool/float64 arrays (NaN and -0.0 under decimal's mask); slices from windowed "
                   "writes over two sessions; a catalog with every table type",
             expect=out.json("regular.json", file_json(out, "regular", p)))
    q = out.file("regular_compacted.gulfo")
    gulfo.compact(p, q)
    out.case(name="regular_compacted", kind="file", path="files/regular_compacted.gulfo",
             about="regular.gulfo compacted: slices merged into chunks",
             expect=out.json("regular_compacted.json", file_json(out, "regular_compacted", q)))


def features(out: Out, rng):
    """Core-only pipelines, axis bounds and attributes, an int64 fill beyond 2^53, a masked grid
    with an array without a fill value, constant chunks; then a copy compacted spatial-major with
    identical chunks stored once."""
    H, W = 24, 24
    mask = np.ones((H, W), bool)
    mask[:5, :7] = False
    g = gulfo.RegularGrid("EPSG:26915", [10.0, 0.0, 0.0, 0.0, -10.0, 240.0], (H, W), mask=mask, levels=1)
    yrs = np.array([2001, 2002, 2003], "int16")
    big = rng.integers(-2**62, 2**62, (2, 3, H, W), dtype="int64")
    nofill = rng.integers(0, 9, (2, H, W)).astype("uint16")
    const = np.full((3, H, W), 4.25, "float32")
    p = out.file("features.gulfo")
    with gulfo.create(p, g, core_only=True) as f:
        f.create_array("big", "int64", chunks=(1, 3, 12, 12), fill_value=-(2**63) + 1,
                       axes={"year": gulfo.Axis(yrs, bounds=(yrs * 10, yrs * 10 + 9), attrs={"units": "decayear"})},
                       overview="nearest").append({"run": [1, 2]}, big)
        f.create_array("nofill", "uint16", chunks=(1, 12, 12), overview="max").append({"run": [1, 2]}, nofill)
        f.create_array("const", "float32", chunks=(1, 12, 12), fill_value=float("nan"), overview="mean").append(
            {"run": [1, 2, 3]}, const)
    with gulfo.open(p) as f:
        assert np.array_equal(f["big"].read().data, np.where(mask, big, -(2**63) + 1))
    m = C.read_manifest(C.Source(p))[0]
    assert isinstance(m["arrays"]["big"]["fill_value"], str) and m["arrays"]["nofill"]["fill_value"] is None
    assert not any(s["name"] == "pcodec" for a in m["arrays"].values() for pl_ in a["pipelines"] for s in pl_)
    out.case(name="features", kind="file", path="files/features.gulfo",
             about="core steps only (no pcodec, §5); an int64 fill written as a string (§2.4); an axis with "
                   "bounds and attributes; a masked grid with a uint16 array without a fill value, which "
                   "reads 0 at masked cells (§4.4); an array of constant chunks",
             expect=out.json("features.json", file_json(out, "features", p)))
    q = out.file("features_spatial.gulfo")
    gulfo.compact(p, q, spatial_major=True, share_chunks=True)
    mq = C.read_manifest(C.Source(q))[0]
    assert mq["arrays"]["const"].get("shared_chunks") is True
    out.case(name="features_spatial", kind="file", path="files/features_spatial.gulfo",
             about="features.gulfo compacted spatial-major, with identical chunks stored once and shared "
                   "between index entries (§4.3, §4.6)",
             expect=out.json("features_spatial.json", file_json(out, "features_spatial", q)))


def topology(out: Out, rng):
    """External topology grid, and float data on it with a date axis, filled over sessions."""
    pts = shapely.points(rng.random((150, 2)) * 5000)
    vor = shapely.get_parts(shapely.voronoi_polygons(shapely.multipoints(pts), extend_to=shapely.box(0, 0, 5000, 5000)))
    vor = shapely.intersection(vor, shapely.box(0, 0, 5000, 5000))
    vor[1] = vor[1].difference(shapely.buffer(vor[1].centroid, 40))  # a hole, filled by an island
    geoms = np.r_[vor, shapely.buffer(vor[1].centroid, 40), None]
    geoms[5] = shapely.union(geoms[5], geoms[7]) if shapely.intersects(geoms[5], geoms[7]) else geoms[5]
    clean = gulfo.clean_coverage(geoms, quantum=0.01)
    ids = rng.permutation(np.arange(100, 100 + 3 * len(clean)))[: len(clean)]
    g = gulfo.IrregularGrid.from_geometries(ids, clean, "EPSG:26915", min_cells=12, geometry_encoding="topology",
                                           group_rows=64)  # row groups and a bbox index at level 0
    gp = out.file("topo.grid.gulfo")
    gulfo.write_grid(gp, g).close()
    fp = fingerprint(gp)
    out.case(name="topology_grid", kind="file", path="files/topo.grid.gulfo",
             about="grid-only file: irregular grid with arc-node topology, holes, islands, a cell without "
                   "geometry, and overview levels; cells tables in row groups of 64 with a bbox index",
             expect=out.json("topo.grid.json", file_json(out, "topo.grid", gp)))

    days = np.arange("2021-01-01", "2021-01-31", dtype="datetime64[D]")
    n = g.counts[0]
    base = np.round(rng.random(n) * 30, 2)
    v = np.stack([base + np.round(np.sin(np.arange(30) / 5)[:, None] * k, 2) for k in (1, 2, 3)]).astype("float32")
    v[1, :, :10] = rng.random((30, 10)).astype("float32")  # noise: not decimal
    v[2, 12:15, 20:25] = np.nan
    v[0, 5:8] = np.nan  # days with no data: a gap in entry 0's coverage
    grids = {fp: gp}
    case_grids = {fp: "files/topo.grid.gulfo"}
    p = out.file("topo.gulfo")
    with gulfo.create(p, grid_file=gp) as f:
        a = f.create_array("v", "float32", axes={"day": days}, chunks=(1, 10, 64), overview="mean")
        a.append({"scenario": ["low", "mid", "high"], "n": [1, 2, 3]}, None)
        a.write(v[:2], entry=0)
    for s in range(0, 30, 10):
        with gulfo.open(p, "a", grids=grids) as f:
            f["v"].write(v[2:, s : s + 10], entry=2, day=s)
    with gulfo.open(p, grids=grids) as f:
        assert np.array_equal(f["v"].read().data, v, equal_nan=True)
    out.case(name="topology_data", kind="file", path="files/topo.gulfo", grids=case_grids,
             about="float32 data on an external topology grid, referenced by fingerprint; date32 axis; one "
                   "entry filled over three sessions (slices); NaN values, and days without data that split an "
                   "entry's coverage",
             expect=out.json("topo.json", file_json(out, "topo", p, grids)))

    with gulfo.open(gp) as gf:
        pick = np.arange(3, n, 5)[:25]  # no draws from rng: the later cases stay as they were
        q = out.file("topo_subset.gulfo")
        with gulfo.create(q, grid_file=gf.grid, cells=gf.grid.ids()[pick]) as f:
            f.create_array("v", "float32", axes={"day": days[:7]}, chunks=(2, 7, 16), overview="mean").append(
                {"scenario": ["low", "mid", "high"]}, v[:, :7, pick])
    out.case(name="topology_subset", kind="file", path="files/topo_subset.gulfo", grids=case_grids,
             about="float32 data on 25 cells of the external topology grid (a cell subset: level 0 only, "
                   "spatial chunks over the subset's cells, the last one partial) (§1.5)",
             expect=out.json("topo_subset.json", file_json(out, "topo_subset", q, grids)))


def polygons(out: Out, rng):
    """Embedded irregular grid with overlapping cells, stored as WKB."""
    pts = rng.random((90, 2)) * 3000
    geoms = shapely.buffer(shapely.points(pts), 150, quad_segs=3)
    geoms[[4, 40]] = None
    ids = np.arange(90) * 3 + 7
    g = gulfo.IrregularGrid.from_geometries(ids, geoms, "EPSG:26915", min_cells=10, geometry_encoding="polygons",
                                           group_rows=32, attributes={"zone": [f"z{i % 4}" for i in range(90)],
                                                                      "elev": np.round(pts[:, 0] / 7, 1)})
    data = rng.integers(0, 100, (2, 90)).astype("int32")
    p = out.file("polygons.gulfo")
    with gulfo.create(p, g) as f:
        f.create_array("count", "int32", chunks=(1, 40), fill_value=-1, overview="sum").append(
            {"site": ["a", "b"]}, data[:, np.argsort(np.argsort(f.grid.index_of(ids)))])
    out.case(name="polygons", kind="file", path="files/polygons.gulfo",
             about="embedded irregular grid with overlapping cells stored as WKB, in row groups of 32 "
                   "with a bbox index, sparse ids with an id index and two attribute columns (§3.2); "
                   "int32 array without axes; sum overviews",
             expect=out.json("polygons.json", file_json(out, "polygons", p)))


def small(out: Out, rng) -> bytes:
    """A small clean file, the base for the raw-edit cases."""
    g = gulfo.RegularGrid("EPSG:4326", [0.5, 0.0, -10.0, 0.0, -0.5, 10.0], (20, 30), levels=1)
    p = out.file("small.gulfo")
    with gulfo.create(p, g) as f:
        f.create_array("v", "int32", axes={"t": [0, 1, 2]}, chunks=(1, 3, 16, 16), fill_value=-1,
                       overview="mean").append({"k": [1, 2]}, rng.integers(0, 50, (2, 3, 20, 30)).astype("int32"))
    exp = out.json("small.json", file_json(out, "small", p))
    out.case(name="small", kind="file", path="files/small.gulfo", about="a small regular file", expect=exp)
    return read_bytes(p), exp


def raw_edits(out: Out, base: bytes, base_exp: str, rng):
    # valid: things readers must skip or ignore
    b = with_footer_copy(base, pack_record(b"XTRA", b"a record type from the future"))
    b[40:64] = bytes(range(1, 25))  # nonzero reserved bytes
    write_bytes(out.file("ignorable.gulfo"), b)
    out.case(name="ignorable", kind="file", path="files/ignorable.gulfo", expect=base_exp,
             about="small.gulfo plus an unknown record type and nonzero reserved header bytes, which "
                   "readers must ignore (§2.2, §6)")

    write_bytes(out.file("uncommitted_tail.gulfo"), base + C.RECORD_HEADER.pack(b"CHNK", 1000, 0) + bytes(100))
    out.case(name="uncommitted_tail", kind="file", path="files/uncommitted_tail.gulfo", expect=base_exp,
             about="small.gulfo followed by a partial record and no trailer, as left by a crashed append; "
                   "the header's footer is still valid (§6)")

    newer = with_footer_copy(base, pack_record(b"BLOB", b"written by an append that never committed"))
    newer[16:36] = base[16:36]  # header still points at the old footer; the trailer at the new one
    write_bytes(out.file("header_wins.gulfo"), newer)
    out.case(name="header_wins", kind="file", path="files/header_wins.gulfo", expect=base_exp,
             about="the trailer points at a newer footer than the header, as after a crash between "
                   "writing the trailer and updating the header; the header wins (§2.1)")

    # invalid
    def bad(name, data, stage, about, **kw):
        write_bytes(out.file(name), data)
        out.case(name=name.removesuffix(".gulfo"), kind="error", path=f"files/{name}", stage=stage, about=about, **kw)

    b = bytearray(base)
    b[3] = ord("X")
    bad("bad_magic.gulfo", b, "open", "wrong magic bytes")
    b = bytearray(base)
    struct.pack_into("<H", b, 8, 1)
    bad("bad_version.gulfo", b, "open", "major version 1 (§6)")
    bad("truncated.gulfo", base[: len(base) // 2], "open", "cut short: the footer lies past the end (§6)")
    b = bytearray(base)
    first = next(records(base))
    set_footer(b, first[0], 16 + first[2], 0)
    write_bytes(out.file("torn_header.gulfo"), b)
    out.case(name="torn_header", kind="file", path="files/torn_header.gulfo", expect=base_exp,
             about="the header's footer pointer locates a record that isn't FOOT, as after a torn header "
                   "write; readers fall back to the trailer (§6)")
    b = bytearray(base)
    fo, fl, _ = header_footer(base)
    b[fo + fl - 5] ^= 0x01
    bad("bad_footer_crc.gulfo", b, "open", "a FOOT payload whose CRC doesn't match (§6)")
    b = bytearray(base)
    struct.pack_into("<I", b, 12, 1 << 31)
    bad("unknown_flag.gulfo", b, "open", "an unknown required flag bit (§2.6)")

    def edited(name, edit, stage, about, extra=b"", **kw):
        bad(name, with_manifest(base, edit, extra), stage, about, **kw)

    edited("unknown_requires.gulfo", lambda m, _: m.update(requires={"read": ["x_future"]}), "open",
           "the file requires an unknown feature for reading (§2.6)")

    def rename_axis(m, _):
        a = m["arrays"]["v"]
        a["axes"][0]["name"] = "cell"
        a["dims"][1] = "cell"
    edited("reserved_axis.gulfo", rename_axis, "open", "an axis named cell, a reserved name (§2.4)")

    def unknown_step(m, _):
        for p in m["arrays"]["v"]["pipelines"]:
            p.append({"name": "x_future"})
    edited("unknown_step.gulfo", unknown_step, "read", "every pipeline ends in an unknown codec step, so "
           "the file opens but no chunk decodes (§2.6, §5)", array="v", level=0)

    blob = next(r for r in records(base) if r[1] == b"BLOB")
    chnk = next(r for r in records(base) if r[1] == b"CHNK")
    edited("ref_type.gulfo", lambda m, _: m["arrays"]["v"].update(catalog={"offset": chnk[0], "length": 16 + chnk[2]}),
           "open", "the catalog reference locates a CHNK record, not a BLOB (§2.2)")
    edited("ref_length.gulfo", lambda m, _: m["arrays"]["v"].update(catalog={"offset": blob[0], "length": 17 + blob[2]}),
           "open", "a reference whose length isn't its record's (§2.2)")
    edited("ref_outside.gulfo", lambda m, _: m["arrays"]["v"].update(catalog={"offset": 1 << 40, "length": 100}),
           "open", "a reference past the end of the file (§2.2)")

    import zstandard
    good = zstandard.ZstdCompressor().compress(C.canonical_json(C.read_manifest(C.BytesSource(base))[0]))
    bad("multi_frame.gulfo", with_footer_payload(base, good + good), "open",
        "a FOOT payload of two zstd frames: payloads hold exactly one (§2)")
    f = zstandard.ZstdCompressor(write_content_size=False, write_checksum=False).compress(C.canonical_json({"format": "gulfo"}))
    assert f[4] == 0  # no content size, no checksum: insert an 8-byte content size of 1 TiB
    f = f[:4] + bytes([0xC0]) + f[5:6] + struct.pack("<Q", 1 << 40) + f[6:]
    bad("zstd_bomb.gulfo", with_footer_payload(base, f), "open",
        "a FOOT frame whose header claims 1 TiB of content: readers must bound what they decode "
        "rather than trust it (§8)")

    b = bytearray(base)
    off, _, n = next(r for r in records(base) if r[1] == b"CHNK")
    b[off + 16 + n // 2] ^= 0x01
    bad("bad_chunk_crc.gulfo", b, "read", "one level-0 CHNK payload whose CRC doesn't match: opening "
        "succeeds, reading level 0 must fail (§6)", array="v", level=0)


def grid_mismatch(out: Out, rng):
    g1 = gulfo.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 8.0], (8, 8))
    g2 = gulfo.RegularGrid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 9.0], (8, 8))
    gp = out.file("mismatch.grid.gulfo")
    gulfo.write_grid(gp, g1).close()
    fp1 = fingerprint(gp)
    with gulfo.create(out.file("mismatch.gulfo"), grid_file=gp) as f:
        f.create_array("v", "uint8", chunks=(1, 8, 8), fill_value=0).append({"k": [1]}, np.ones((1, 8, 8), "uint8"))
    os.remove(gp)
    gulfo.write_grid(gp, g2).close()
    out.case(name="grid_mismatch", kind="error", path="files/mismatch.gulfo", stage="open",
             grids={fp1: "files/mismatch.grid.gulfo"},
             about="the grid file given for the fingerprint the data file references holds another grid (§1.5)")


def collections(out: Out, rng):
    mask = np.ones((24, 32), bool)
    mask[:4, :6] = False
    g = gulfo.RegularGrid("EPSG:26915", [100.0, 0.0, 0.0, 0.0, -100.0, 2400.0], (24, 32), mask=mask, levels=2)
    gp = out.file("cgrid.grid.gulfo")
    gulfo.write_grid(gp, g).close()
    fp = fingerprint(gp)
    yrs = np.arange(2030, 2036, dtype="int16")
    d = rng.integers(0, 1000, (5, 6, 24, 32)).astype("int32")

    def member(name, runs, data, n_years):
        with gulfo.create(out.file(name), grid_file=gp) as f:
            f.create_array("elev", "int32", axes={"year": yrs[:n_years]}, chunks=(1, 3, 16, 16), fill_value=-1,
                           overview="mean", overview_levels=2).append({"run": runs, "tag": [f"r{r}" for r in runs]}, data[:, :n_years])

    member("c0.gulfo", [10, 11], d[:2], 6)
    member("c1.gulfo", [12], d[2:3], 6)
    member("c2.gulfo", [13, 14], d[3:], 4)  # runs still in progress: a shorter sorted axis
    grids = {fp: gp}
    case_grids = {fp: "files/cgrid.grid.gulfo"}
    idx = out.file("c.gulfoc")
    gulfo.write_collection_index(idx, [out.file(f"c{i}.gulfo") for i in range(3)], grids=grids)
    with gulfo.open_collection(idx, grids=grids) as c:
        exp = np.where(mask, d, -1)
        exp[3:, 4:] = -1
        assert np.array_equal(c["elev"].read().data, exp)
    out.case(name="collection", kind="collection", path="files/c.gulfoc", grids=case_grids,
             about="collection index over three members sharing an external grid; one member's sorted "
                   "axis is a prefix of the others' (§8)",
             expect=out.json("c.json", collection_json(out, "c", idx, grids)))

    member("s0.gulfo", [20, 21], d[:2], 6)
    member("s1.gulfo", [22], d[2:3], 6)
    sidx = out.file("stale.gulfoc")
    gulfo.write_collection_index(sidx, [out.file("s0.gulfo"), out.file("s1.gulfo")], grids=grids)
    with gulfo.open(out.file("s0.gulfo"), "a", grids=grids) as f:  # rewritten values: the index stays valid
        f["elev"].write(np.full((1, 2, 5, 5), 7, "int32"), entry=1, window_origin=(10, 10), year=1)
    with gulfo.open(out.file("s1.gulfo"), "a", grids=grids) as f:  # a new entry: the index is stale for s1
        f["elev"].append({"run": [23], "tag": ["r23"]}, d[3:4])
    with gulfo.open(out.file("s0.gulfo"), grids=grids) as f:
        s0 = f["elev"].read().data
    out.case(name="collection_stale", kind="collection_stale", path="files/stale.gulfoc", array="elev",
             grids=case_grids,
             about="after indexing, s0.gulfo had values rewritten (its footer moved but its entries and "
                   "axes didn't, so the index still holds) and s1.gulfo gained an entry (the index is "
                   "stale for it). Collection entries 0-1 must read s0's new values; reading entry 2 "
                   "must fail (§8.2)",
             readable={"entries": [0, 1], "data": out.npy("stale.elev.entries01.npy", s0)},
             rejected={"entries": [2]})

    def outside(m, _):
        m["collection"]["members"][0]["path"] = "../c0.gulfo"
    b = with_manifest(read_bytes(idx), outside)
    write_bytes(out.file("escape.gulfoc"), b)
    out.case(name="collection_escape", kind="error", path="files/escape.gulfoc", stage="read", collection=True,
             array="elev", level=0, grids=case_grids,
             about="a collection whose first member path leads outside the index's directory, which "
                   "readers reject unless told to allow it (§6.3, §8.2)")


def streams(out: Out, rng):
    """A file written as a stream (§7): the header's footer pointer stays zero and each flush
    is a commit point found through its trailer."""
    g = gulfo.RegularGrid("EPSG:4326", [0.25, 0.0, -90.0, 0.0, -0.25, 30.0], (24, 40), levels=1)
    p = out.file("stream.gulfo")
    ends = []
    with gulfo.create(p, g, stream=True) as f:
        a = f.create_array("v", "int16", axes={"t": [1, 2, 3]}, chunks=(1, 2, 16, 16), fill_value=-9,
                           overview="max")
        for runs in ([1, 2], [3], [4, 5]):
            a.append({"run": runs}, rng.integers(-500, 500, (len(runs), 3, 24, 40)).astype("int16"))
            if len(ends) < 2:
                f.flush()
                ends.append(os.path.getsize(p))
    b = read_bytes(p)  # close() made the third commit
    ends.append(len(b))
    assert b[16:36] == bytes(20)
    out.case(name="stream", kind="file", path="files/stream.gulfo",
             about="written as a stream with three commits: the header's footer pointer is zero, so "
                   "readers use the trailer (§2.1)", expect=out.json("stream.json", file_json(out, "stream", p)))

    with tempfile.TemporaryDirectory() as tmp:  # the state at the second commit
        second = os.path.join(tmp, "second.gulfo")
        write_bytes(second, b[: ends[1]])
        exp = out.json("stream_cut.json", file_json(out, "stream_cut", second))
    write_bytes(out.file("stream_cut.gulfo"), b[: ends[2] - 10])
    out.case(name="stream_cut", kind="file", path="files/stream_cut.gulfo", expect=exp,
             about="stream.gulfo cut off inside its last trailer, so its third FOOT has no trailer: "
                   "readers find the second commit point by walking the records (§7)")

    # catalog rows before any data: the first data re-chooses the pipelines in a second SCHM (§7)
    p = out.file("stream_pipelines.gulfo")
    with gulfo.create(p, g, stream=True) as f:
        a = f.create_array("v", "float32", axes={"t": [1, 2, 3]}, chunks=(1, 3, 16, 16), overview="mean")
        a.append({"run": [1, 2]})
        f.flush()
        a.write(np.round(rng.random((2, 3, 24, 40)) * 40, 2).astype("float32"))
    sb = read_bytes(p)
    schm = [json.loads(sb[o + 16 : o + 16 + n]) for o, t, n in records(sb) if t == b"SCHM"]
    assert len(schm) == 2 and schm[0]["pipelines"] != schm[1]["pipelines"]
    out.case(name="stream_pipelines", kind="file", path="files/stream_pipelines.gulfo",
             about="catalog rows committed before any data, then float data: a second SCHM replaces the "
                   "pipelines (adding decimal) before the array's first chunk, so stream readers must decode "
                   "chunks with the latest SCHM (§7)",
             expect=out.json("stream_pipelines.json", file_json(out, "stream_pipelines", p)))

    first_foot = next(o for o, t, _ in records(b) if t == b"FOOT")
    write_bytes(out.file("stream_uncommitted.gulfo"), b[:first_foot])
    out.case(name="stream_uncommitted", kind="error", path="files/stream_uncommitted.gulfo", stage="open",
             about="stream.gulfo cut off before its first FOOT: a zero footer pointer and no commit "
                   "point, so there is nothing to read (§2.1)")


def journals(out: Out, rng):
    """In-place compactions interrupted before the journal was copied back (§4.3)."""
    g = gulfo.RegularGrid("EPSG:26915", [10.0, 0.0, 0.0, 0.0, -10.0, 640.0], (64, 64))
    d = np.round(rng.random((2, 6, 64, 64)) * 100, 1).astype("float32")

    def build(name):
        p = out.file(name)
        with gulfo.create(p, g) as f:
            f.create_array("v", "float32", axes={"year": np.arange(6)}, chunks=(2, 6, 32, 32)).append({"k": [1, 2]})
        for y in range(6):
            with gulfo.open(p, "a") as f:
                f["v"].write(d[:, y : y + 1], year=y)
        return p

    def interrupted(name):
        p = build(name)
        gulfo._gulfo._compact_journal_only(p, None)
        jp = C.journal_path(p)
        assert os.path.exists(jp)
        return p, jp

    # crashed after truncating the file to the cut, before copying the tail back
    p, jp = interrupted("journal_truncated.gulfo")
    with tempfile.TemporaryDirectory() as tmp:
        q = os.path.join(tmp, "x.gulfo")
        shutil.copy(p, q)
        shutil.copy(jp, C.journal_path(q))
        with gulfo_reference.open(q) as f:  # readers read through the journal and change nothing
            assert np.array_equal(f["v"].read().data, d)
        assert os.path.exists(C.journal_path(q))
        gulfo._gulfo._replay_journal(q)  # a writer replays it when it takes the lock
        assert not os.path.exists(C.journal_path(q))
        after = sha256(q)
    _, cut, *_ = C.JOURNAL_HEADER.unpack(read_bytes(jp)[: C.JOURNAL_HEADER.size])
    with open(p, "r+b") as fh:
        fh.truncate(cut)
    out.case(name="journal_truncated", kind="journal", path="files/journal_truncated.gulfo",
             journal="files/journal_truncated.gulfo.gulfo-journal",
             about="an in-place compaction that crashed after truncating the file, before copying the "
                   "journal's tail back. A reader reads the file through the journal and changes neither; "
                   "a writer replays it (work on a copy), after which the journal is gone and the file has "
                   "the given SHA-256 (§4.3)",
             journal_valid=True, sha256_after=after, data=out.npy("journal.v.L0.npy", d))

    # a journal that doesn't check: never applied, so the file is untouched
    p, jp = interrupted("journal_corrupt.gulfo")
    before = sha256(p)
    jb = bytearray(read_bytes(jp))
    jb[-100] ^= 0xFF
    write_bytes(jp, jb)
    out.case(name="journal_corrupt", kind="journal", path="files/journal_corrupt.gulfo",
             journal="files/journal_corrupt.gulfo.gulfo-journal",
             about="a journal whose CRC doesn't check, so the compaction never modified the file. A reader "
                   "ignores it and reads the file as it is; a writer deletes it (§4.3)",
             journal_valid=False, sha256_after=before, data="expected/journal.v.L0.npy")


# --- analyses (ANALYSIS.md) -----------------------------------------------------------------------
#
# Expected values come from NumPy, written out here from the rules of ANALYSIS.md, not from the
# engine. The reference reader implements the format only, so --check skips these cases.

AH, AW, ALEVELS = 21, 27, 2  # odd sizes: partial overview cells at the edges
AYEARS = [2020, 2030, 2040]
ACATALOG = {"scenario": ["a", "a", "b", "b"], "run": [1, 2, 1, 2]}


def _level_masks(mask):
    """Each level's mask: a level-k cell is valid if any of its children is (SPEC §1.6)."""
    out = [mask]
    for _ in range(ALEVELS):
        m = out[-1]
        h, w = -(-m.shape[0] // 2), -(-m.shape[1] // 2)
        p = np.zeros((2 * h, 2 * w), bool)
        p[: m.shape[0], : m.shape[1]] = m
        out.append(p.reshape(h, 2, w, 2).any(axis=(1, 3)))
    return out


def _children(v, valid):
    """The 2 x 2 children of each next-level cell, in row-major order, as (..., h, w, 4) arrays
    of values and validity (cells past the edge are invalid)."""
    *lead, hh, ww = v.shape
    h, w = -(-hh // 2), -(-ww // 2)
    pv = np.zeros((*lead, 2 * h, 2 * w), v.dtype)
    pm = np.zeros((*lead, 2 * h, 2 * w), bool)
    pv[..., :hh, :ww], pm[..., :hh, :ww] = v, valid
    def split(a):
        a = a.reshape(*lead, h, 2, w, 2)
        return np.stack([a[..., :, 0, :, 0], a[..., :, 0, :, 1], a[..., :, 1, :, 0], a[..., :, 1, :, 1]], axis=-1)
    return split(pv), split(pm)


def _levels(v0, valid0, method, fill, masks):
    """The exact levels of a level-0 result, built level by level as a writer builds overviews
    (SPEC §1.6), with missing values as fill."""
    out = [np.where(valid0 & masks[0], v0, fill).astype(v0.dtype)]
    v, valid = v0, valid0 & masks[0]
    for k in range(1, ALEVELS + 1):
        if method == "nearest":
            step = 1 << k
            v, valid = v0[..., ::step, ::step], (valid0 & masks[0])[..., ::step, ::step]
        else:
            cv, cm = _children(v, valid)
            any_valid = cm.any(axis=-1)
            if method == "max":
                big = np.where(cm, cv, -np.inf if v.dtype.kind == "f" else np.iinfo(v.dtype).min)
                v = big.max(axis=-1).astype(v.dtype)
            elif method == "mean":
                total = np.zeros(cv.shape[:-1], np.float64)
                for i in range(4):  # in child order
                    total = total + np.where(cm[..., i], cv[..., i].astype(np.float64), 0.0)
                with np.errstate(invalid="ignore", divide="ignore"):
                    v = (total / cm.sum(axis=-1)).astype(v.dtype)
            else:
                raise ValueError(method)
            valid = any_valid
        valid = valid & masks[k]
        out.append(np.where(valid, v, fill).astype(v0.dtype))
    return out


def _yaml(out: Out, name, text) -> str:
    with open(out.file(name), "w", encoding="utf-8") as fh:
        fh.write(text.lstrip())
    return f"files/{name}"


def analyses(out: Out, rng):
    mask = np.ones((AH, AW), bool)
    mask[:6, :8] = False
    mask[14:, 20:] = False
    mask[9, 3:15] = False
    masks = _level_masks(mask)
    depth = (rng.random((4, 3, AH, AW)) * 3).astype(np.float32)
    depth[rng.random(depth.shape) < 0.1] = np.nan
    cls = rng.integers(0, 6, (4, AH, AW)).astype(np.int16)
    cls[rng.random(cls.shape) < 0.1] = -1
    g = gulfo.RegularGrid("EPSG:32615", [10.0, 0.0, 500.0, 0.0, -10.0, 900.0], (AH, AW), mask=mask, levels=ALEVELS)
    with gulfo.create(out.file("analysis_in.gulfo"), g) as f:
        f.create_array("depth", "float32", axes={"year": AYEARS}, chunks=(1, 3, 16, 16), fill_value=float("nan"),
                       overview="mean").append(ACATALOG, depth)
        f.create_array("cls", "int16", chunks=(2, 16, 16), fill_value=-1, overview="nearest").append(ACATALOG, cls)
    d = depth.astype(np.float64)
    d_ok = ~np.isnan(d) & mask
    c = cls.astype(np.int64)
    c_ok = (cls != -1) & mask

    def col(vals):
        return {"type": "string" if isinstance(vals[0], str) else "int64", "values": vals}

    def output(stem, v0, valid0, method, fill, catalog, axes, dims):
        data = [out.npy(f"{stem}.L{k}.npy", a) for k, a in enumerate(_levels(v0, valid0, method, fill, masks))]
        return {"dtype": str(v0.dtype), "dims": dims, "fill_value": jv(float(fill)) if v0.dtype.kind == "f" else int(fill),
                "overview": method, "levels": len(data) - 1,
                "catalog": {k: col(v) for k, v in catalog.items()},
                "axes": {k: {"type": "int64", "values": v} for k, v in axes.items()}, "data": data}

    def case(name, text, about, outputs, params=None):
        path = _yaml(out, f"{name}.gulfo-analysis.yaml", text)
        exp = out.json(f"{name}.json", {"outputs": outputs})
        kw = {"params": params} if params else {}
        out.case(name=name, kind="analysis", path=path, about=about, expect=exp, **kw)

    full = ["entry", "year", "y", "x"]
    # calculate: alignment on the shared catalog, three-valued where, coalesce, the inferred
    # nearest method, and exact mean and max levels built from level 0
    c4 = c[:, None]
    cond_ok = c_ok[:, None] & np.ones_like(d_ok)
    cond = cond_ok & (c4 >= 3)
    h = np.where(cond, d * 2 - 1, 0.0)
    h_ok = np.where(cond, d_ok, True)
    k = np.where(c_ok, c, 9) * 10 + 1
    case("analysis_calculate", """
gulfo_analysis: 1
inputs:
  d: {href: analysis_in.gulfo, array: depth}
  c: {href: analysis_in.gulfo, array: cls}
steps:
  - calculate: "where(c >= 3, d * 2 - 1, 0)"
    as: h
  - calculate: "coalesce(c, 9) * 10 + 1"
    as: k
outputs:
  h: {from: h, overview: mean}
  m: {from: h, overview: max}
  k: {from: k, dtype: int16, fill: -1}
""", "calculate over two aligned inputs: missing values, where, coalesce, casts, exact overview levels", {
        "h": output("analysis_calculate.h", h, h_ok, "mean", np.nan, ACATALOG, {"year": AYEARS}, full),
        "m": output("analysis_calculate.m", h, h_ok, "max", np.nan, ACATALOG, {"year": AYEARS}, full),
        "k": output("analysis_calculate.k", k.astype(np.int16), np.ones_like(c_ok), "nearest", -1, ACATALOG, {},
                    ["entry", "y", "x"]),
    })

    # reduce: a mean over runs by scenario (in entry order, skipping missing values), then the
    # max along the year axis
    groups = []
    for sc in ("a", "b"):
        idx = [i for i, s in enumerate(ACATALOG["scenario"]) if s == sc]
        total = np.zeros(d.shape[1:])
        n = np.zeros(d.shape[1:])
        for i in idx:
            total = total + np.where(d_ok[i], d[i], 0.0)
            n = n + d_ok[i]
        with np.errstate(invalid="ignore", divide="ignore"):
            groups.append(np.where(n > 0, total / n, np.nan))
    mean = np.stack(groups)
    r = np.where(np.isnan(mean), -np.inf, mean).max(axis=1)
    r_ok = ~np.isnan(mean).all(axis=1)
    r = np.where(r_ok, r, np.nan)
    case("analysis_reduce", """
gulfo_analysis: 1
inputs:
  d: {href: analysis_in.gulfo, array: depth}
steps:
  - reduce: {by: [scenario], aggregate: mean}
  - reduce: {axis: year, aggregate: max}
outputs:
  r: {overview: max}
""", "reduce over entries by a catalog column, then along an axis", {
        "r": output("analysis_reduce.r", r, r_ok, "max", np.nan, {"scenario": ["a", "b"]}, {}, ["entry", "y", "x"]),
    })

    # select with parameters, then mask: a value parameter as a selector, a float parameter in
    # an expression, and a nearest overview built from level 0
    sel = d[2:, 1:]
    sel_ok = d_ok[2:, 1:] & (sel > 1.5)
    case("analysis_params", """
gulfo_analysis: 1
params:
  s: {type: value, of: d.scenario}
  t: {type: float, default: 1.0}
inputs:
  d: {href: analysis_in.gulfo, array: depth}
steps:
  - select: {scenario: $s, year: {min: 2030}}
  - mask: "value > $t"
outputs:
  v: {dtype: float32, overview: nearest}
""", "parameters in a selector and an expression; select and mask", {
        "v": output("analysis_params.v", sel.astype(np.float32), sel_ok, "nearest", np.nan, {"run": [1, 2]},
                    {"year": AYEARS[1:]}, full),
    }, params={"s": "b", "t": 1.5})

    # project to the domain (a 1x1 regular grid): a count of cells, as an int64 sum
    n = np.where(c_ok & (c >= 3), 1, 0).sum(axis=(1, 2)).astype(np.int64)[:, None, None]
    case("analysis_domain", """
gulfo_analysis: 1
inputs:
  c: {href: analysis_in.gulfo, array: cls}
steps:
  - calculate: "where(c >= 3, 1, 0)"
  - project: {to: domain, method: sum}
outputs:
  n: {}
""", "project to the domain: an integer sum over every cell", {
        "n": {"dtype": "int64", "dims": ["entry", "y", "x"], "fill_value": str(np.iinfo(np.int64).min), "overview": "nearest", "levels": 0,
              "catalog": {k: col(v) for k, v in ACATALOG.items()}, "axes": {},
              "data": [out.npy("analysis_domain.n.L0.npy", n)]},
    })

    for name, steps, about in [
        ("analysis_undefined", '  - calculate: "d + nope"', "an undefined name"),
        ("analysis_types", "  - calculate: \"d + 'x'\"", "arithmetic on a string"),
        ("analysis_no_match", "  - select: {scenario: zzz}", "a scalar selector that matches no entry"),
    ]:
        path = _yaml(out, f"{name}.gulfo-analysis.yaml",
                     f"gulfo_analysis: 1\ninputs:\n  d: {{href: analysis_in.gulfo, array: depth}}\nsteps:\n{steps}\n")
        out.case(name=name, kind="analysis_error", path=path, about=f"rejected when built: {about}")


def build(root):
    global gulfo, pl
    import polars as pl

    import gulfo
    if os.path.exists(os.path.join(root, "files")):
        shutil.rmtree(os.path.join(root, "files"))
    if os.path.exists(os.path.join(root, "expected")):
        shutil.rmtree(os.path.join(root, "expected"))
    out = Out(root)
    gulfo.set_uuid_seed(20261213)  # reproducible file UUIDs (SPEC §2.4)
    rng = np.random.default_rng(20261213)
    regular(out, rng)
    features(out, rng)
    topology(out, rng)
    polygons(out, rng)
    base, base_exp = small(out, rng)
    raw_edits(out, base, base_exp, rng)
    grid_mismatch(out, rng)
    collections(out, rng)
    journals(out, rng)
    streams(out, rng)
    analyses(out, rng)
    out.finish()


# --- checking the reference reader against a corpus ----------------------------------------------------------------


def _same(a, b):
    a, b = np.asarray(a), np.asarray(b)
    if a.shape != b.shape or a.dtype != b.dtype:
        return False
    if a.dtype.kind == "f":
        return np.array_equal(a.view(f"u{a.itemsize}"), b.view(f"u{b.itemsize}"))
    return np.array_equal(a, b)


def check(root) -> list[str]:
    """Check the reference reader against a corpus; returns the failures."""
    with open(os.path.join(root, "cases.json"), encoding="utf-8") as fh:
        cases = json.load(fh)["cases"]
    fails = []
    with tempfile.TemporaryDirectory() as tmp:
        scratch = Out(tmp)
        for case in cases:
            path = os.path.join(root, case["path"])
            name, kind = case["name"], case["kind"]
            grids = grids_of(root, case)
            try:
                if kind == "file":
                    with open(os.path.join(root, case["expect"]), encoding="utf-8") as fh:
                        want = json.load(fh)
                    got = file_json(scratch, name, path, grids)
                    rep = validate(path, grids)
                    fails += [f"{name}: check: {e}" for e in rep.errors]
                    for arr, a in got["arrays"].items():
                        for lv, rel in enumerate(a.pop("data")):
                            if not _same(np.load(os.path.join(tmp, rel)), np.load(os.path.join(root, want["arrays"][arr]["data"][lv]))):
                                fails.append(f"{name}: {arr} level {lv} data")
                        want["arrays"][arr].pop("data")
                    for lv in got["grid"].get("levels", []):
                        if lv.get("mask"):
                            lv["mask"] = np.load(os.path.join(tmp, lv["mask"])).tolist()
                    for lv in want["grid"].get("levels", []):
                        if lv.get("mask"):
                            lv["mask"] = np.load(os.path.join(root, lv["mask"])).tolist()
                    if json.loads(json.dumps(got)) != want:
                        fails.append(f"{name}: decoded metadata differs")
                elif kind == "collection":
                    with open(os.path.join(root, case["expect"]), encoding="utf-8") as fh:
                        want = json.load(fh)
                    with gulfo_reference.open_collection(path, grids=grids) as c:
                        for arr, a in want["arrays"].items():
                            for lv, rel in enumerate(a["data"]):
                                if not _same(c[arr].read(level=lv).data, np.load(os.path.join(root, rel))):
                                    fails.append(f"{name}: {arr} level {lv} data")
                elif kind == "collection_stale":
                    with gulfo_reference.open_collection(path, grids=grids) as c:
                        a = c[case["array"]]
                        if not _same(a.read(entries=case["readable"]["entries"]).data,
                                     np.load(os.path.join(root, case["readable"]["data"]))):
                            fails.append(f"{name}: readable entries")
                        try:
                            a.read(entries=case["rejected"]["entries"])
                            fails.append(f"{name}: a stale member was read")
                        except gulfo_reference.CollectionError:
                            pass
                elif kind == "error" and case.get("collection"):
                    try:
                        with gulfo_reference.open_collection(path, grids=grids) as c:
                            c[case["array"]].read(level=case["level"])
                        fails.append(f"{name}: no error")
                    except C.FormatError:
                        pass
                elif kind == "error":
                    try:
                        with gulfo_reference.open(path, grids=grids) as f:
                            if case["stage"] == "read":
                                f[case["array"]].read(level=case["level"])
                        fails.append(f"{name}: no error")
                    except C.FormatError:
                        if case["stage"] == "read":
                            try:
                                gulfo_reference.open(path, grids=grids).close()
                            except C.FormatError:
                                fails.append(f"{name}: failed to open, but only reading should fail")
                elif kind == "journal":
                    q = os.path.join(tmp, os.path.basename(path))
                    shutil.copy(path, q)
                    shutil.copy(os.path.join(root, case["journal"]), C.journal_path(q))
                    before = (sha256(q), sha256(C.journal_path(q)))
                    with gulfo_reference.open(q) as f:
                        if not _same(f["v"].read().data, np.load(os.path.join(root, case["data"]))):
                            fails.append(f"{name}: data")
                    if not os.path.exists(C.journal_path(q)) or before != (sha256(q), sha256(C.journal_path(q))):
                        fails.append(f"{name}: the reader changed the file or the journal")
                elif kind in ("analysis", "analysis_error"):
                    pass  # the reference reader implements the format, not analyses
                else:
                    fails.append(f"{name}: unknown case kind {kind!r}")
            except Exception as e:  # noqa: BLE001
                fails.append(f"{name}: {type(e).__name__}: {e}")
    return fails


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=HERE)
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()
    if args.check:
        fails = check(args.out)
        print("\n".join(fails) or "all cases pass")
        sys.exit(bool(fails))
    build(args.out)
    print(f"built {args.out}")


if __name__ == "__main__":
    main()
