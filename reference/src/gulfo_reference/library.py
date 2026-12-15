"""Libraries: a JSON index of the Gulfo datasets under a directory or URL prefix (SPEC §8.3).

``write_library(root)`` scans ``root`` for Gulfo files and collection indexes and writes
``root/gulfo-library.json``. It reads only each file's header, footer and the small BLOBs an
open needs (catalog, axis values, coverage), plus the grids. ``open_library`` reads one
back. A ``Library`` is also a grid source: ``gulfo_reference.open(href, grids=library)`` finds grids
by fingerprint through it.
"""

from __future__ import annotations

import datetime as dt
import json
import math
import os
import urllib.request

import numpy as np
import pyarrow as pa
import zstandard

from . import container as C
from . import coverage as cov
from . import table
from .grid import RegularGrid, read_grid

LIBRARY_NAME = "gulfo-library.json"
VERSION = 1
MAX_DISTINCT = 64  # catalog columns with at most this many distinct values list them


class LibraryError(C.FormatError):
    pass


# ---------------------------------------------------------------- JSON values
def _json_value(v):
    if isinstance(v, dt.datetime):
        if v.tzinfo is None:
            return v.isoformat()
        return v.astimezone(dt.UTC).isoformat().replace("+00:00", "Z")
    if isinstance(v, dt.date):
        return v.isoformat()
    if isinstance(v, dt.timedelta):
        return v.total_seconds()
    if isinstance(v, float) and not math.isfinite(v):
        return None
    if isinstance(v, bytes):
        return v.hex()
    if isinstance(v, list):
        return [_json_value(x) for x in v]
    if isinstance(v, np.generic):
        return _json_value(v.item())
    return v


def _values(col: pa.ChunkedArray | pa.Array) -> list:
    return [_json_value(v) for v in col.to_pylist()]


def _type_name(t: pa.DataType) -> str:
    try:
        return table.type_name(t)
    except (KeyError, ValueError, TypeError):
        return str(t)


# ---------------------------------------------------------------- records
def _footer(reader) -> dict:
    fo, fl = C.find_footer(reader)
    return {"offset": fo, "length": fl}


def _file_info(path, reader) -> dict:
    st = os.stat(path)
    return {"size": st.st_size, "footer": _footer(reader),
            "updated": dt.datetime.fromtimestamp(st.st_mtime, dt.UTC).isoformat(timespec="seconds").replace("+00:00", "Z")}


def _unzstd(b: bytes) -> bytes:
    return zstandard.ZstdDecompressor().decompress(b)


def _bbox(grid) -> list[float]:
    if isinstance(grid, RegularGrid):
        a, b, c, d, e, f = grid.transform
        h, w = grid.shape
        xs = [c + a * j + b * i for i, j in ((0, 0), (0, w), (h, 0), (h, w))]
        ys = [f + d * j + e * i for i, j in ((0, 0), (0, w), (h, 0), (h, w))]
        return [min(xs), min(ys), max(xs), max(ys)]
    # cells without geometry have NaN bounds; a grid with no geometry at all has no box
    lo = [grid.column(k) for k in ("xmin", "ymin")]
    hi = [grid.column(k) for k in ("xmax", "ymax")]
    if not len(lo[0]) or np.isnan(lo[0]).all():
        return None
    return [float(np.nanmin(lo[0])), float(np.nanmin(lo[1])), float(np.nanmax(hi[0])), float(np.nanmax(hi[1]))]


def _bbox_wgs84(crs, bbox):
    from pyproj import CRS, Transformer
    if bbox is None:
        return None
    try:
        t = Transformer.from_crs(CRS.from_user_input(crs), CRS.from_epsg(4326), always_xy=True)
        out = t.transform_bounds(*bbox, densify_pts=21)
    except Exception:  # noqa: BLE001 (an unknown or local CRS just has no WGS84 box)
        return None
    if not all(math.isfinite(v) for v in out):
        return None
    return [round(v, 7) for v in out]


def _grid_record(href, grid, info) -> dict:
    regular = isinstance(grid, RegularGrid)
    bbox = _bbox(grid)
    rec = {"href": href, "fingerprint": grid.fingerprint, "type": "regular" if regular else "irregular",
           "crs": grid.crs, "levels": grid.levels}
    if regular:
        rec["shape"] = list(grid.shape)
    else:
        rec["cells"] = len(grid.ids())
    rec["bbox"] = bbox
    rec["bbox_wgs84"] = _bbox_wgs84(grid.crs, bbox)
    return {**rec, **info}


def _catalog_record(cat: pa.Table | None, max_distinct) -> dict:
    if cat is None:
        return {"columns": [], "values": {}}
    out = {"columns": [[f.name, _type_name(f.type)] for f in cat.schema], "values": {}}
    for f in cat.schema:
        col = cat.column(f.name)
        if pa.types.is_list(f.type) or pa.types.is_large_list(f.type):
            continue
        u = col.unique()
        if len(u) <= max_distinct:
            vals = _values(u)
            try:
                vals = sorted(vals, key=lambda v: (v is None, v))
            except TypeError:
                pass
            out["values"][f.name] = vals
    return out


def _axis_record(ax_def, vals: pa.Array, has: np.ndarray | None, max_distinct=MAX_DISTINCT) -> dict:
    rec = {"name": ax_def["name"], "dtype": _type_name(vals.type), "sorted": ax_def["sorted"],
           "count": len(vals)}
    if len(vals):
        rec["first"], rec["last"] = _json_value(vals[0].as_py()), _json_value(vals[-1].as_py())
    if has is not None:
        pos = np.flatnonzero(has)
        rec["data"] = {"count": len(pos)}
        if len(pos):
            rec["data"]["first"] = _json_value(vals[int(pos[0])].as_py())
            rec["data"]["last"] = _json_value(vals[int(pos[-1])].as_py())
            if len(pos) < len(vals) and len(pos) <= max_distinct:  # gaps: list the positions with data
                rec["data"]["values"] = _values(vals.take(pa.array(pos)))
    return rec


def _array_record(reader, m, max_distinct) -> dict:
    n = m["shape"][0]
    cat = table.decode(reader.record(m["catalog"])) if m.get("catalog") else None
    axes = [table.decode(reader.record(a["values"])).column(0).combine_chunks() for a in m["axes"]]
    k = len(axes)
    boxes = [[] for _ in range(n)]
    if m.get("coverage"):
        boxes = cov.decode(np.frombuffer(_unzstd(reader.record(m["coverage"])), "<i8"), n, [len(v) for v in axes])
    has = [np.zeros(len(v), bool) for v in axes]
    for bs in boxes:
        for b in bs:
            for j, (lo, hi) in enumerate(b):
                has[j][lo:hi] = True
    rec = {"dtype": m["dtype"], "fill_value": m["fill_value"], "dims": m["dims"], "entries": n,
           "entries_with_data": sum(1 for b in boxes if b),
           "levels": m.get("overview", {}).get("levels", 0),
           "catalog": _catalog_record(cat, max_distinct),
           "axes": [_axis_record(a, v, h, max_distinct) for a, v, h in zip(m["axes"], axes, has)]}
    if k == 0:
        rec.pop("axes")
    if m.get("attrs"):
        rec["attrs"] = m["attrs"]
    return rec


def _collection_arrays(reader, coll, max_distinct) -> dict:
    out = {}
    for name, d in coll["arrays"].items():
        sig = d["signature"]
        cat = table.decode(reader.record(d["catalog"])) if d.get("catalog") else None
        if cat is not None:
            cat = cat.drop_columns([c for c in ("__member", "__entry") if c in cat.column_names])
        axes = [table.decode(reader.record(a["values"])).column(0).combine_chunks() for a in d["axes"]]
        out[name] = {"dtype": sig["dtype"], "fill_value": json.loads(sig["fill_value"]),
                     "entries": cat.num_rows if cat is not None else 0, "levels": d.get("levels", 0),
                     "catalog": _catalog_record(cat, max_distinct),
                     "axes": [_axis_record(a, v, None) for a, v in zip(d["axes"], axes)]}
        if not out[name]["axes"]:
            out[name].pop("axes")
    return out


def _attrs_text(attrs, key):
    v = (attrs or {}).get(key)
    return v if isinstance(v, str) else None


# ---------------------------------------------------------------- writing
def _scan(root):
    """(files, children): Gulfo files and collection indexes under ``root``, relative paths
    with ``/``; subdirectories with their own library are children, not scanned."""
    files, children = [], []
    for d, dirs, names in os.walk(root):
        dirs.sort()
        rel = os.path.relpath(d, root)
        if rel != "." and LIBRARY_NAME in names:
            children.append(rel.replace(os.sep, "/"))
            dirs[:] = []
            continue
        for n in sorted(names):
            if n.endswith((".gulfo", ".gulfoc")) and os.path.isfile(os.path.join(d, n)):
                files.append(os.path.normpath(os.path.join(rel, n)).replace(os.sep, "/"))
    return files, children


def build_library(root, *, title=None, description=None, attrs=None, max_distinct=MAX_DISTINCT) -> dict:
    """The library record for ``root`` (see ``write_library``), without writing it."""
    root = os.fspath(root)
    if not os.path.isdir(root):
        raise NotADirectoryError(f"{root}: not a directory")
    files, children = _scan(root)
    datasets, crosswalks, grids, skipped = [], [], {}, []
    grid_only, members = set(), set()
    for rel in files:
        p = os.path.join(root, rel)
        try:
            reader = C.open_reader(p)
        except (C.FormatError, OSError) as e:
            skipped.append({"href": rel, "error": str(e)})
            continue
        try:
            man = C.read_manifest(reader)["manifest"]
            info = _file_info(p, reader)
            gdef = man.get("grid") or {}
            fattrs = man.get("attrs") or {}
            embedded = "type" in gdef
            grid = read_grid(gdef, reader) if embedded else None
            fp = grid.fingerprint if embedded else gdef.get("fingerprint")
            if embedded and (not man.get("arrays")) and "collection" not in man and "crosswalk" not in man:
                grids[fp] = _grid_record(rel, grid, info)  # a grid file is the preferred href
                grid_only.add(fp)
                continue
            if embedded and fp not in grids:
                grids[fp] = _grid_record(rel, grid, info)
            if "crosswalk" in man:
                xw = man["crosswalk"]
                crosswalks.append({"href": rel, "kind": xw["kind"], "source": fp, "target": xw["target"],
                                   "title": _attrs_text(fattrs, "title"), **info})
                continue
            rec = {"href": rel, "kind": "collection" if "collection" in man else "file",
                   "title": _attrs_text(fattrs, "title"), "description": _attrs_text(fattrs, "description"),
                   "grid": fp}
            if "cells" in gdef:
                rec["subset_cells"] = gdef.get("count")
            if "collection" in man:
                base = os.path.dirname(rel)
                ms = [os.path.normpath(os.path.join(base, x["path"])).replace(os.sep, "/")
                      for x in man["collection"]["members"]]
                members.update(ms)
                rec["members"] = ms
                rec["arrays"] = _collection_arrays(reader, man["collection"], max_distinct)
            else:
                rec["arrays"] = {name: _array_record(reader, m, max_distinct)
                                 for name, m in man.get("arrays", {}).items()}
            if fattrs:
                rec["attrs"] = fattrs
            datasets.append({**rec, **info})
        except (C.FormatError, KeyError, ValueError) as e:
            skipped.append({"href": rel, "error": str(e)})
        finally:
            reader.close()
    datasets = [d for d in datasets if d["href"] not in members]
    for d in datasets:
        for k in ("title", "description"):
            if d.get(k) is None:
                d.pop(k, None)
    for x in crosswalks:
        if x.get("title") is None:
            x.pop("title")
    kids = []
    for c in children:
        with open(os.path.join(root, c, LIBRARY_NAME), encoding="utf-8") as fh:
            sub = json.load(fh)
        kid = {"href": f"{c}/{LIBRARY_NAME}"}
        for k in ("title", "description"):
            if sub.get(k):
                kid[k] = sub[k]
        # every grid reachable through the child, so a client knows which branch to fetch
        kid["grids"] = sorted({g["fingerprint"] for g in sub.get("grids", [])} |
                              {fp for k in sub.get("children", []) for fp in k.get("grids", [])})
        kids.append(kid)
    lib = {"gulfo_library": VERSION,
           "updated": dt.datetime.now(dt.UTC).isoformat(timespec="seconds").replace("+00:00", "Z")}
    if title:
        lib["title"] = title
    if description:
        lib["description"] = description
    if attrs:
        lib["attrs"] = attrs
    lib["grids"] = sorted(grids.values(), key=lambda g: g["href"])
    lib["datasets"] = datasets
    lib["crosswalks"] = crosswalks
    lib["children"] = kids
    if skipped:
        lib["skipped"] = skipped
    return lib


def write_library(root, *, title=None, description=None, attrs=None, max_distinct=MAX_DISTINCT) -> str:
    """Scan ``root`` and write ``root/gulfo-library.json`` (SPEC §8.3). Returns its path.

    Every ``.gulfo`` and ``.gulfoc`` file below ``root`` is listed as a dataset, grid file or
    crosswalk file, with hrefs relative to ``root``. Members of a listed collection index
    appear under it, not separately. A subdirectory that already has a library is linked as
    a child instead of being scanned, so nested libraries are built from the leaves up.
    Files that aren't readable Gulfo files are listed under ``skipped``."""
    lib = build_library(root, title=title, description=description, attrs=attrs, max_distinct=max_distinct)
    path = os.path.join(os.fspath(root), LIBRARY_NAME)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(lib, fh, indent=1, ensure_ascii=False, allow_nan=False)
        fh.write("\n")
    os.replace(tmp, path)
    return path


# ---------------------------------------------------------------- reading
def _fetch_json(url):
    req = urllib.request.Request(url, headers={"User-Agent": "gulfo-reference"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.loads(r.read())


class Library:
    """A library read from a ``gulfo-library.json`` file or URL. ``datasets``, ``grids``,
    ``crosswalks`` and ``children`` are its records, as in the file; ``href`` makes a
    record's href absolute."""

    def __init__(self, location: str, data: dict):
        if data.get("gulfo_library") != VERSION:
            raise LibraryError(f"{location}: not a Gulfo library (version {data.get('gulfo_library')!r})")
        self.location = location
        self.data = data
        self.title = data.get("title")
        self.description = data.get("description")
        self.datasets = data.get("datasets", [])
        self.grids = data.get("grids", [])
        self.crosswalks = data.get("crosswalks", [])
        self.children = data.get("children", [])
        self._kids: dict[str, Library] = {}

    def __repr__(self):
        return (f"Library({self.location!r}: {len(self.datasets)} datasets, {len(self.grids)} grids, "
                f"{len(self.crosswalks)} crosswalks, {len(self.children)} children)")

    def href(self, rec_or_href) -> str:
        h = rec_or_href["href"] if isinstance(rec_or_href, dict) else rec_or_href
        return C.join(self.location, h)

    def child(self, rec_or_href) -> Library:
        h = rec_or_href["href"] if isinstance(rec_or_href, dict) else rec_or_href
        if h not in self._kids:
            self._kids[h] = open_library(self.href(h))
        return self._kids[h]

    def walk(self):
        """This library and every descendant, depth first (fetching children as needed)."""
        yield self
        for c in self.children:
            yield from self.child(c).walk()

    def dataset(self, href) -> dict:
        for d in self.datasets:
            if d["href"] == href:
                return d
        raise KeyError(href)

    def grid_href(self, fingerprint) -> str | None:
        """Absolute href of a file holding the grid with ``fingerprint``: this library's grid
        records first, then the children that list it."""
        for g in self.grids:
            if g["fingerprint"] == fingerprint:
                return self.href(g)
        for c in self.children:
            if fingerprint in c.get("grids", []):
                got = self.child(c).grid_href(fingerprint)
                if got is not None:
                    return got
        return None

    def crosswalks_for(self, fingerprint) -> list[dict]:
        """Crosswalk records with ``fingerprint`` as source or target; each serves both directions."""
        return [x for x in self.crosswalks if fingerprint in (x["source"], x["target"])]

    def open(self, rec_or_href, mode="r", **kw):
        """Open a dataset, grid or crosswalk file of this library, finding grids through it."""
        from .file import open_file
        kw.setdefault("grids", self)
        return open_file(self.href(rec_or_href), mode, **kw)

    def open_collection(self, rec_or_href, **kw):
        from .collection import open_collection
        kw.setdefault("grids", self)
        return open_collection(self.href(rec_or_href), **kw)

    def stale(self) -> list[dict]:
        """Records (datasets, grids, crosswalks) whose file is gone or has another committed
        footer than recorded: appended to or compacted since the library was written."""
        out = []
        for rec in [*self.datasets, *self.grids, *self.crosswalks]:
            try:
                r = C.open_reader(self.href(rec))
            except (OSError, C.FormatError):
                out.append(rec)
                continue
            try:
                if _footer(r) != rec.get("footer"):
                    out.append(rec)
            except C.FormatError:
                out.append(rec)
            finally:
                r.close()
        return out


def open_library(location) -> Library:
    """Read a library: a ``gulfo-library.json`` path or URL, or a directory or URL prefix
    (ending in ``/``) that holds one."""
    loc = os.fspath(location)
    if C.is_url(loc):
        if loc.endswith("/"):
            loc += LIBRARY_NAME
        return Library(loc, _fetch_json(loc))
    if os.path.isdir(loc):
        loc = os.path.join(loc, LIBRARY_NAME)
    with open(loc, encoding="utf-8") as fh:
        return Library(loc, json.load(fh))
