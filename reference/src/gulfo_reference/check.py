"""Validation of a file against the rules of SPEC.md that a reader can check: what opening and
reading already enforce, plus fingerprints, statistics, coverage and grid consistency."""

from __future__ import annotations

import math
import re

import numpy as np

from . import table
from .container import FormatError
from .file import File, RegularGrid
from .grid import IrregularGrid, SubsetGrid

UUID = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[47][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
GRID_STATS = ("xmin", "ymin", "xmax", "ymax")


def canonical_boxes(h: np.ndarray) -> list:
    """The coverage boxes (§2.4) of a boolean array over (entry, *axes), in canonical form."""
    out = []
    n = h.shape[0]
    i = 0
    while i < n:
        if not h[i].any():
            i += 1
            continue
        j = i + 1
        while j < n and np.array_equal(h[j], h[i]):
            j += 1
        if h.ndim == 1:
            out.append([i, j])
        else:
            out.extend([i, j, *r] for r in canonical_boxes(h[i]))
        i = j
    return out


def _bits_eq(a, b) -> np.ndarray:
    if a.dtype.kind == "f":
        return a.view(f"u{a.itemsize}") == np.asarray(b, a.dtype).view(f"u{a.itemsize}")
    return a == b


def valid_mask(a, data: np.ndarray, level: int) -> np.ndarray:
    """Where values are valid (§1.6): not the fill value, not NaN, and not masked out."""
    v = np.ones(data.shape, bool)
    if a.fill is not None:
        if data.dtype.kind == "f" and np.isnan(a.fill):
            pass
        else:
            v &= data != a.fill
    if data.dtype.kind == "f":
        v &= ~np.isnan(data)
    m = a.file.grid.mask(level)
    if m is not None:
        v &= m
    return v


def _within(vals: np.ndarray, lo, hi) -> bool:
    if not len(vals):
        return True
    if vals.dtype.kind == "f":
        return bool(vals.min() >= lo and vals.max() <= hi)
    return bool(vals.min() >= lo and vals.max() <= hi)


def _total_key(v):  # -0 before +0 (§2.5, §4.6)
    return (float(v), not np.signbit(v)) if isinstance(v, (float, np.floating)) else (v,)


def _chunk_stats_ok(vals, st) -> bool:
    lo, hi, n = st
    if n != len(vals):
        return False
    if not len(vals):
        return lo is None and hi is None
    if vals.dtype.kind == "f":
        s = sorted(vals.tolist(), key=_total_key)
        return _total_key(s[0]) == _total_key(lo) and _total_key(s[-1]) == _total_key(hi)
    return vals.min() == lo and vals.max() == hi


class Report:
    def __init__(self):
        self.errors, self.warnings = [], []

    def error(self, msg):
        self.errors.append(msg)

    def warn(self, msg):
        self.warnings.append(msg)

    @property
    def ok(self):
        return not self.errors


def check_grid(g, r: Report):
    if isinstance(g, SubsetGrid):
        return
    fp = g.definition.get("fingerprint")
    if not isinstance(fp, str):
        r.error("the grid has no fingerprint")
    elif not fp.startswith("gulfo1-sha256:"):
        r.warn(f"grid fingerprint scheme {fp.split(':')[0]!r} isn't one this checker knows")
    else:
        got = g.compute_fingerprint()
        if got != fp:
            r.error(f"grid fingerprint {fp} doesn't match the recomputed {got} (§3.6)")
    if isinstance(g, RegularGrid):
        m = g.mask(0)
        if m is not None and m.all():
            r.error("a regular grid mask of all ones (§3.1)")
        return
    _check_irregular(g, r)


def _check_irregular(g: IrregularGrid, r: Report):
    for lv in range(g.levels + 1):
        t = g.cells(lv)
        h = t.header
        if h.group_rows is not None:
            for c in GRID_STATS:
                if "stats" not in h.columns[c]:
                    r.error(f"level {lv} cells table has row groups but no statistics for {c} (§3.2)")
        rings = g.rings(lv)
        empty = np.array([x is None for x in rings])
        if lv:
            p = g.parent(lv)
            used = np.zeros(g.counts[lv], bool)
            used[p[p >= 0]] = True
            if not used.all():
                r.error(f"level {lv} has cells that no cell of level {lv - 1} maps to")
            if lv == 1:
                e0 = np.array([x is None for x in g.rings(0)])
                if ((p == -1) != e0).any():
                    r.error("level 1 parent map: -1 must mark exactly the level-0 cells without geometry (§3.2)")
        if lv == 0:
            ids = g.ids(0)
            if len(np.unique(ids)) != len(ids):
                r.error("level-0 cell ids aren't unique")
            if g.definition.get("id_index") is not None:
                ix = table.aux(g.src, g.definition["id_index"], {"id": "int64", "cell": "int32"})
                order = np.argsort(ids, kind="stable")
                if not (np.array_equal(ix["id"], ids[order]) and np.array_equal(ix["cell"], order)):
                    r.error("the id index doesn't list every level-0 cell sorted by id (§3.2)")
                it = table.read(g.src, g.definition["id_index"], [])
                if it.header.group_rows is not None and "stats" not in it.header.columns["id"]:
                    r.error("a grouped id index without statistics for id (§3.2)")
        boxes = np.column_stack([g.column(c, lv) for c in GRID_STATS])
        bad = (~empty) & ((boxes[:, 0] > boxes[:, 2]) | (boxes[:, 1] > boxes[:, 3]))
        if bad.any():
            r.error(f"level {lv}: cells whose bounding box is inverted")
        _check_column_stats(t, lv, r)
        if lv == 0 and (~empty).any():
            b = boxes[~empty]
            want = [b[:, 0].min(), b[:, 1].min(), b[:, 2].max(), b[:, 3].max()]
            if [float(x) for x in g.definition["bbox"]] != [float(x) for x in want]:
                r.error(f"grid bbox {g.definition['bbox']} isn't the bounds of the level-0 cells {want} (§3.2)")


def _check_column_stats(t, where, r: Report):
    h = t.header
    for name, c in h.columns.items():
        st = c.get("stats")
        if st is None or name in t.unreadable:
            continue
        if not isinstance(st, dict) or len(st.get("min", [])) != len(h.sizes) or len(st.get("max", [])) != len(h.sizes):
            r.error(f"{where}: column {name!r} statistics don't have one value per row group")
            continue
        a = t[name]
        start = 0
        for gi, n in enumerate(h.sizes):
            vals = [v for v in a.slice(start, n).to_pylist() if v is not None and not (isinstance(v, float) and math.isnan(v))]
            start += n
            lo, hi = st["min"][gi], st["max"][gi]
            if isinstance(lo, str) and t.type(name) != "string":
                lo, hi = float(lo), float(hi)
            if not vals:
                if lo is not None or hi is not None:
                    r.error(f"{where}: column {name!r} group {gi} has statistics but no values")
                continue
            if hasattr(vals[0], "toordinal") or t.type(name).startswith(("timestamp", "duration", "date")):
                continue  # compared as counts; the arrow values here are datetimes
            if t.type(name) == "string":
                vals = [v.encode() for v in vals]
                lo, hi = (lo.encode() if lo is not None else None), (hi.encode() if hi is not None else None)
            if lo is None or hi is None or min(vals) != lo or max(vals) != hi:
                r.error(f"{where}: column {name!r} group {gi} statistics [{lo}, {hi}] don't match its values")


def check_array(a, r: Report):
    if a.blocked is not None:
        r.warn(f"array {a.name!r} can't be checked: {a.blocked}")
        return
    where = f"array {a.name!r}"
    lv_data = None
    for lv in range(a.levels + 1):
        data = a.read(level=lv).data
        valid = valid_mask(a, data, lv)
        if lv == 0:
            lv_data = (data, valid)
        # chunk and slice statistics against their records
        nch = a.n_chunks(lv)
        for e in range(nch[0]):
            p = a.page(lv, e)
            for coords, (ref, st) in p["chunks"].items():
                if st is None:
                    continue
                v = a.decode_record(ref, coords, lv)
                vals = v[_valid_raw(a, v, coords, lv)]
                if not _chunk_stats_ok(vals, st):
                    r.error(f"{where} level {lv} chunk {coords}: statistics {st} don't match the record (§4.6)")
            for s in p["slices"]:
                if s["stats"] is None:
                    continue
                v = a.decode_slice(s, lv)
                if not _chunk_stats_ok(v[_valid_raw(a, v, s["coords"], lv, s["start"])], s["stats"]):
                    r.error(f"{where} level {lv} slice of {s['coords']}: statistics don't match the record (§4.6)")
    data, valid = lv_data
    if a.stats is not None:
        lo, hi = a.stats
        vals = data[valid]
        if len(vals) and (lo is None or hi is None or not _within(vals, lo, hi)):
            r.error(f"{where}: stats [{lo}, {hi}] don't bound the level-0 values [{vals.min()}, {vals.max()}] (§2.4)")
    nsp = 2 if isinstance(a.file.grid, RegularGrid) else 1
    has = valid.any(axis=tuple(range(data.ndim - nsp, data.ndim))) if data.size else np.zeros(data.shape[: data.ndim - nsp], bool)
    want = canonical_boxes(has)
    got = a.coverage().tolist()
    stored = np.zeros(has.shape, bool)
    for row in got:
        stored[tuple(slice(row[2 * i], row[2 * i + 1]) for i in range(has.ndim))] = True
    if canonical_boxes(stored) != got:
        r.error(f"{where}: coverage isn't in canonical form (§2.4)")
    if (has & ~stored).any():
        r.error(f"{where}: positions holding data are missing from the coverage (§2.4)")
    elif got != want:
        r.warn(f"{where}: coverage includes positions without data (allowed after partial writes; §2.4)")
    if (has & ~stored).any():
        r.error(f"{where}: coverage misses positions that hold data (§2.4)")
    elif (stored & ~has).any():
        r.warn(f"{where}: coverage lists positions that hold no data (allowed after partial writes, §2.4)")


def _valid_raw(a, v, coords, level, start=None):
    """Valid values (§1.6) of a record of chunk ``coords``, or of a slice box at ``start`` in it:
    not fill, not NaN, and at a cell that isn't masked out."""
    ok = np.ones(v.shape, bool)
    m = a.file.grid.mask(level)
    if m is not None:
        start = start or [0] * v.ndim
        y0 = coords[-2] * a.chunks[-2] + start[-2]
        x0 = coords[-1] * a.chunks[-1] + start[-1]
        ok &= m[y0 : y0 + v.shape[-2], x0 : x0 + v.shape[-1]]
    if v.dtype.kind == "f":
        ok &= ~np.isnan(v)
    if a.fill is not None and not (v.dtype.kind == "f" and np.isnan(a.fill)):
        ok &= v != a.fill
    return ok


def check_manifest(m: dict, r: Report):
    if not isinstance(m.get("uuid"), str) or not UUID.match(m["uuid"]):
        r.error(f"uuid {m.get('uuid')!r} isn't a lowercase version 4 or 7 UUID (§2.4)")
    g = m.get("generation")
    if not isinstance(g, int) or isinstance(g, bool) or g < 1:
        r.error(f"bad generation {g!r} (§2.4)")
    for k in ("created_by", "written_by"):
        if not isinstance(m.get(k), str) or "/" not in m[k]:
            r.error(f"{k} {m.get(k)!r} isn't a product token (§2.4)")


def check(path, grids=None) -> Report:
    """Open, read and validate a file; returns a Report of errors and warnings."""
    r = Report()
    try:
        with File(path, grids) as f:
            check_manifest(f.manifest, r)
            if "type" in f.manifest["grid"]:
                check_grid(f.grid, r)
            for a in f.arrays.values():
                check_array(a, r)
    except FormatError as e:
        r.error(f"{type(e).__name__}: {e}")
    return r
