"""A vector data provider for arrays on irregular grids: one polygon feature per cell of the
source's overview ``level``, with fields ``cell`` (the cell's index at that level) and
``value``. Feature ids are cell indexes. Rectangle requests read only the cells the grid's
spatial index finds there. Values are read for every cell of the level once and cached;
values equal to the fill value (or NaN) are NULL.
"""

from __future__ import annotations

import math
import threading
from collections import OrderedDict

import numpy as np
from qgis.core import (
    Qgis,
    QgsAbstractFeatureIterator,
    QgsAbstractFeatureSource,
    QgsCoordinateReferenceSystem,
    QgsCoordinateTransform,
    QgsCsException,
    QgsDataProvider,
    QgsFeature,
    QgsFeatureIterator,
    QgsFeatureRequest,
    QgsField,
    QgsFields,
    QgsGeometry,
    QgsMessageLog,
    QgsProviderMetadata,
    QgsRectangle,
    QgsVectorDataProvider,
)
from qgis.PyQt.QtCore import QMetaType

from . import source

INT_TYPES = {"bool", "int8", "uint8", "int16", "uint16", "int32", "uint32", "int64", "uint64"}

_cache_lock = threading.Lock()
_geometries: OrderedDict = OrderedDict()  # (grid fingerprint, level) -> (wkb list, extent)
_values: OrderedDict = OrderedDict()  # (uri, level) -> values of every cell


def _cached(cache, key, make, size):
    with _cache_lock:
        if key in cache:
            cache.move_to_end(key)
            return cache[key]
    v = make()
    with _cache_lock:
        cache[key] = v
        while len(cache) > size:
            cache.popitem(last=False)
    return v


def _field(name, int_type):
    if int_type:
        return QgsField(name, QMetaType.Type.LongLong)
    return QgsField(name, QMetaType.Type.Double)


def _load_geometries(grid, level):
    wkb = grid.grid_geometries(level)
    ext = QgsRectangle()
    ext.setNull()
    for w in wkb:
        if w is not None:
            g = QgsGeometry()
            g.fromWkb(w)
            ext.combineExtentWith(g.boundingBox())
    return wkb, ext


class Cells:
    """The cells of one layer source: geometries, spatial lookups and values. Feature
    sources share it, so iterators in render threads outlive their provider safely."""

    def __init__(self, uri, spec, st, grid, level, wkb, fill):
        self.uri, self.spec, self.st, self.grid, self.level = uri, spec, st, grid, level
        self.wkb, self.fill = wkb, fill
        self.count = len(wkb)
        self.error = ""
        self._geoms = {}
        self._lock = threading.Lock()

    def geometry(self, fid: int):
        with self._lock:
            g = self._geoms.get(fid)
        if g is None:
            w = self.wkb[fid]
            if w is None:
                return None
            g = QgsGeometry()
            g.fromWkb(w)
            g.convertToMultiType()
            with self._lock:
                if len(self._geoms) > 200_000:
                    self._geoms.clear()
                self._geoms[fid] = g
        return g

    def cells_in_rect(self, rect) -> np.ndarray:
        bbox = [rect.xMinimum(), rect.yMinimum(), rect.xMaximum(), rect.yMaximum()]
        return np.asarray(self.grid.cells_in_bbox(self.level, bbox), np.int64)

    def _all_values(self):
        read = self.st.get("read")
        if not read or not self.count:
            return None
        b = source.browser(self.spec)
        return np.asarray(b.read(read, [np.arange(self.count)], self.level, self.spec.get("prefer") or "exact"))

    def values_at(self, ids) -> list:
        """The ``value`` attributes of cells ``ids`` (None where missing)."""
        try:
            data = _cached(_values, (self.uri, self.level), self._all_values, 16)
        except Exception as e:  # noqa: BLE001 - shown to the user
            self.error = str(e)
            QgsMessageLog.logMessage(f"reading {self.st['name']}: {e}", "Gulfo", Qgis.MessageLevel.Warning)
            data = None
        if data is None:
            return [None] * len(ids)
        out = data[ids].tolist()
        fill = self.fill
        for i, x in enumerate(out):
            if (fill is not None and x == fill) or (isinstance(x, float) and math.isnan(x)):
                out[i] = None
        return out


class GulfoFeatureSource(QgsAbstractFeatureSource):
    def __init__(self, provider):
        super().__init__()
        self.cells = provider.cells
        self.fields = QgsFields(provider.fields())
        self.crs = QgsCoordinateReferenceSystem(provider.crs())

    def getFeatures(self, request):
        return QgsFeatureIterator(GulfoFeatureIterator(self, request))


class GulfoFeatureIterator(QgsAbstractFeatureIterator):
    def __init__(self, src, request):
        super().__init__(request)
        self._src = src
        self._request = request if request is not None else QgsFeatureRequest()
        self._transform = QgsCoordinateTransform()
        dest = self._request.destinationCrs()
        if dest.isValid() and dest != src.crs:
            self._transform = QgsCoordinateTransform(src.crs, dest, self._request.transformContext())
        self._ids = np.zeros(0, np.int64)
        self._values = None
        self._i = 0
        try:
            rect = self.filterRectToSourceCrs(self._transform)
        except QgsCsException:
            self._i = -1
            return
        p = src.cells
        r = self._request
        ft = r.filterType()
        if ft == QgsFeatureRequest.FilterType.FilterFid:
            ids = np.array([r.filterFid()], np.int64)
        elif ft == QgsFeatureRequest.FilterType.FilterFids:
            ids = np.array(sorted(r.filterFids()), np.int64)
        else:
            ids = None
        if not rect.isNull():
            hits = p.cells_in_rect(rect)
            ids = hits if ids is None else np.intersect1d(ids, hits)
            self._rect_geom = QgsGeometry.fromRect(rect)
            self._exact = bool(r.flags() & QgsFeatureRequest.Flag.ExactIntersect)
        else:
            self._rect_geom = None
        if ids is None:
            ids = np.arange(p.count, dtype=np.int64)
        self._ids = ids[(ids >= 0) & (ids < p.count)]
        self._need_geom = (
            not (r.flags() & QgsFeatureRequest.Flag.NoGeometry)
            or self._rect_geom is not None
            or bool(r.filterExpression() and r.filterExpression().needsGeometry())
        )
        self._values = p.values_at(self._ids)
        self._expr = r.filterExpression() if ft == QgsFeatureRequest.FilterType.FilterExpression else None
        if self._expr is not None:
            ctx = r.expressionContext()
            self._ctx = ctx
            self._expr.prepare(ctx)

    def fetchFeature(self, f):
        if self._i < 0:
            f.setValid(False)
            return False
        p = self._src.cells
        while self._i < len(self._ids):
            k = self._i
            self._i += 1
            fid = int(self._ids[k])
            geom = p.geometry(fid) if self._need_geom else None
            if self._rect_geom is not None and self._exact and (geom is None or not geom.intersects(self._rect_geom)):
                continue
            f.setFields(self._src.fields, True)
            f.setId(fid)
            v = self._values[k]
            f.setAttributes([fid, v])
            if geom is not None:
                f.setGeometry(QgsGeometry(geom))
            else:
                f.clearGeometry()
            if self._expr is not None:
                self._ctx.setFeature(f)
                if not self._expr.evaluate(self._ctx):
                    continue
            self.geometryToDestinationCrs(f, self._transform)
            f.setValid(True)
            return True
        f.setValid(False)
        return False

    def __iter__(self):
        self._i = 0
        return self

    def __next__(self):
        f = QgsFeature()
        if not self.nextFeature(f):
            raise StopIteration
        return f

    def rewind(self):
        self._i = 0
        return True

    def close(self):
        self._i = -1
        return True


class GulfoVectorProvider(QgsVectorDataProvider):
    def __init__(self, uri="", options=None, flags=None):
        super().__init__(uri, options or QgsDataProvider.ProviderOptions(), flags or QgsDataProvider.ReadFlags())
        self._error = ""
        self._valid = False
        self._fields = QgsFields()
        self._crs = QgsCoordinateReferenceSystem()
        self._extent = QgsRectangle()
        self.cells = Cells(uri, {}, {}, None, 0, [], None)
        try:
            self._load(uri)
        except Exception as e:  # noqa: BLE001 - shown to the user
            self._error = str(e)

    def _load(self, uri):
        self._spec, self._st = source.resolve(source.decode(uri))
        arr = self._st.get("array")
        if arr is None:
            raise ValueError("the selection has no array")
        g = arr["grid"]
        if g["type"] == "regular":
            raise ValueError("the vector provider needs an irregular grid")
        self._level = max(0, min(int(self._spec.get("level") or 0), arr["levels"], g["levels"]))
        self._crs = QgsCoordinateReferenceSystem(g["crs"]) if g["crs"] else QgsCoordinateReferenceSystem()
        self._fields.append(_field("cell", True))
        self._fields.append(_field("value", arr["dtype"] in INT_TYPES))
        grid = source.browser(self._spec).grid(*source.target_of(self._st))
        wkb, self._extent = _cached(_geometries, (g["fingerprint"], self._level), lambda: _load_geometries(grid, self._level), 8)
        self.cells = Cells(uri, self._spec, self._st, grid, self._level, wkb, source.fill_value(arr))
        self._valid = True

    # --- identity ----------------------------------------------------------------------

    @classmethod
    def providerKey(cls):
        return source.VECTOR

    @classmethod
    def description(cls):
        return "Gulfo arrays on irregular grids"

    @classmethod
    def createProvider(cls, uri, options, flags=None):
        return GulfoVectorProvider(uri, options, flags)

    def name(self):
        return source.VECTOR

    def isValid(self):
        return self._valid

    def lastErrorTitle(self):
        return "Gulfo" if self._error else ""

    def lastError(self):
        return self._error

    def storageType(self):
        return "Gulfo"

    def capabilities(self):
        return QgsVectorDataProvider.Capability.SelectAtId

    # --- description -------------------------------------------------------------------

    def wkbType(self):
        return Qgis.WkbType.MultiPolygon

    def fields(self):
        return self._fields

    def crs(self):
        return self._crs

    def extent(self):
        return self._extent

    def featureCount(self):
        return self.cells.count

    def level(self) -> int:
        return self._level

    def featureSource(self):
        return GulfoFeatureSource(self)

    def getFeatures(self, request=None):
        return QgsFeatureIterator(GulfoFeatureIterator(GulfoFeatureSource(self), request or QgsFeatureRequest()))

    def minimumValue(self, index):
        return self._stat(index, np.nanmin)

    def maximumValue(self, index):
        return self._stat(index, np.nanmax)

    def _stat(self, index, fn):
        if index == 0:
            return 0 if fn is np.nanmin else self.featureCount() - 1
        v = [x for x in self.cells.values_at(np.arange(self.featureCount())) if x is not None]
        if not v:
            return None
        return fn(np.asarray(v)).item()


def metadata():
    return QgsProviderMetadata(GulfoVectorProvider.providerKey(), GulfoVectorProvider.description(), GulfoVectorProvider.createProvider)
