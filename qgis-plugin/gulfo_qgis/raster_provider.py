"""A raster data provider for arrays on regular grids.

Each block request is read at the coarsest overview level whose cells are no larger than
the requested pixels, and only at the rows and columns the request samples, so zoomed-out
views and remote files read little. Values equal to the fill value (or NaN) are no data.
"""

from __future__ import annotations

import math
import threading

import numpy as np
from qgis.core import (
    Qgis,
    QgsCoordinateReferenceSystem,
    QgsDataProvider,
    QgsMessageLog,
    QgsProviderMetadata,
    QgsRasterBlock,
    QgsRasterDataProvider,
    QgsRectangle,
)
from qgis.PyQt import sip

from . import source

DT = Qgis.DataType
# gulfo dtype -> (QGIS type, NumPy type the block holds)
TYPES = {
    "bool": (DT.Byte, np.uint8),
    "uint8": (DT.Byte, np.uint8),
    "int8": (DT.Int8, np.int8),
    "int16": (DT.Int16, np.int16),
    "uint16": (DT.UInt16, np.uint16),
    "int32": (DT.Int32, np.int32),
    "uint32": (DT.UInt32, np.uint32),
    "int64": (DT.Float64, np.float64),
    "uint64": (DT.Float64, np.float64),
    "float32": (DT.Float32, np.float32),
    "float64": (DT.Float64, np.float64),
}

# Python clones handed to QGIS. QGIS owns and deletes them, but the Python wrappers must
# outlive that or virtual calls crash; entries are dropped once QGIS has deleted them.
_clones: list = []
_clones_lock = threading.Lock()


def _keep(p):
    with _clones_lock:
        _clones[:] = [c for c in _clones if not sip.isdeleted(c)]
        _clones.append(p)


def _log(msg):
    QgsMessageLog.logMessage(msg, "Gulfo", Qgis.MessageLevel.Warning)


class GulfoRasterProvider(QgsRasterDataProvider):
    def __init__(self, uri="", options=None, flags=None):
        super().__init__(uri, options or QgsDataProvider.ProviderOptions(), flags or QgsDataProvider.ReadFlags())
        self._error = ""
        self._valid = False
        self._spec = self._st = None
        self._crs = QgsCoordinateReferenceSystem()
        self._extent = QgsRectangle()
        self._shapes = [(0, 0)]
        self._qtype, self._np = DT.Float32, np.float32
        self._nodata = None
        try:
            self._load(uri)
        except Exception as e:  # noqa: BLE001 - an invalid layer, with the reason shown by QGIS
            self._error = str(e)

    def _load(self, uri):
        self._spec, self._st = source.resolve(source.decode(uri))
        arr = self._st.get("array")
        if arr is None:
            raise ValueError("the selection has no array")
        g = arr["grid"]
        if g["type"] != "regular":
            raise ValueError("the raster provider needs a regular grid")
        a, b, c, d, e, f = g["transform"]
        if b or d:
            raise ValueError("rotated grids are not supported")
        self._a, self._c, self._e, self._f = a, c, e, f
        self._levels = min(arr["levels"], g["levels"])
        self._shapes = [tuple(s) for s in g["shapes"]]
        rows, cols = self._shapes[0]
        x1, y1 = c + a * cols, f + e * rows
        self._extent = QgsRectangle(min(c, x1), min(f, y1), max(c, x1), max(f, y1))
        self._crs = QgsCoordinateReferenceSystem(g["crs"]) if g["crs"] else QgsCoordinateReferenceSystem()
        self._qtype, self._np = TYPES.get(arr["dtype"], (DT.Float64, np.float64))
        fill = source.fill_value(arr)
        if np.issubdtype(self._np, np.floating):
            self._nodata = math.nan
        elif fill is not None and not isinstance(fill, bool) and isinstance(fill, (int, float)):
            self._nodata = fill
        self._fill = fill
        self._valid = True

    # --- provider identity -------------------------------------------------------------

    @classmethod
    def providerKey(cls):
        return source.RASTER

    @classmethod
    def description(cls):
        return "Gulfo arrays on regular grids"

    @classmethod
    def createProvider(cls, uri, options, flags=None):
        return GulfoRasterProvider(uri, options, flags)

    def name(self):
        return source.RASTER

    def clone(self):
        p = GulfoRasterProvider(self.dataSourceUri(), QgsDataProvider.ProviderOptions())
        _keep(p)
        return p

    def isValid(self):
        return self._valid

    def lastErrorTitle(self):
        return "Gulfo" if self._error else ""

    def lastError(self):
        return self._error

    def htmlMetadata(self):
        if not self._valid:
            return ""
        arr = self._st["array"]
        rows = [
            ("Source", self._spec.get("source") or "analysis"),
            ("Array", arr["title"]),
            ("Type", arr["dtype"]),
            ("Overview levels", self._levels),
        ]
        rows += [(k, v) for k, v in arr["attrs"].items() if isinstance(v, (str, int, float))]
        return "".join(f"<tr><td class='highlight'>{k}</td><td>{v}</td></tr>" for k, v in rows)

    # --- raster description ------------------------------------------------------------

    def crs(self):
        return self._crs

    def extent(self):
        return self._extent

    def bandCount(self):
        return 1

    def dataType(self, band):
        return self._qtype

    def sourceDataType(self, band):
        return self._qtype

    def xSize(self):
        return self._shapes[0][1]

    def ySize(self):
        return self._shapes[0][0]

    def sourceHasNoDataValue(self, band):
        return self._nodata is not None

    def sourceNoDataValue(self, band):
        return math.nan if self._nodata is None else float(self._nodata)

    def capabilities(self):
        c = Qgis.RasterInterfaceCapability
        return Qgis.RasterInterfaceCapabilities(c.Size | c.Identify | c.IdentifyValue)

    def generateBandName(self, band):
        return self._st["array"]["title"] if self._valid else "value"

    # --- reading -----------------------------------------------------------------------

    def level_for(self, pixel_size: float) -> int:
        """The overview level a request with ``pixel_size`` map units per pixel reads."""
        size = abs(self._a)
        lvl = 0
        while lvl < self._levels and size * 2 ** (lvl + 1) <= pixel_size * (1 + 1e-9):
            lvl += 1
        return lvl

    def block(self, band, extent, width, height, feedback=None):
        blk = QgsRasterBlock(self._qtype, width, height)
        out = np.zeros((height, width), self._np)
        if self._nodata is not None:
            out[:] = self._nodata
        rect = None
        read = self._st.get("read") if self._valid else None
        if read and width > 0 and height > 0:
            try:
                rect = self._fill_block(out, read, extent, width, height)
            except Exception as e:  # noqa: BLE001 - shown to the user
                self._error = str(e)
                _log(f"reading {self._st['name']}: {e}")
        blk.setData(out.tobytes())
        if self._nodata is not None:
            blk.setNoDataValue(self._nodata)
        if rect != (0, 0, width, height):
            self._mark_outside(blk, rect, width, height)
        return blk

    def _fill_block(self, out, read, extent, width, height):
        """Read the cells under each pixel centre into ``out``; return the filled rectangle
        ``(col0, row0, ncols, nrows)``, or None."""
        px = extent.width() / width
        lvl = self.level_for(min(px, extent.height() / height))
        rows, cols = self._shapes[lvl]
        cw, ch = self._a * 2**lvl, self._e * 2**lvl
        xs = extent.xMinimum() + (np.arange(width) + 0.5) * px
        ys = extent.yMaximum() - (np.arange(height) + 0.5) * (extent.height() / height)
        ci = np.floor((xs - self._c) / cw).astype(np.int64)
        ri = np.floor((ys - self._f) / ch).astype(np.int64)
        vc = np.nonzero((ci >= 0) & (ci < cols))[0]
        vr = np.nonzero((ri >= 0) & (ri < rows))[0]
        if not len(vc) or not len(vr):
            return None
        uc, ic = np.unique(ci[vc], return_inverse=True)
        ur, ir = np.unique(ri[vr], return_inverse=True)
        data = source.browser(self._spec).read(read, [ur, uc], lvl, self._spec.get("prefer") or "exact")
        sub = np.asarray(data)[np.ix_(ir.ravel(), ic.ravel())]
        if self._fill is not None and not isinstance(self._fill, (str, bool)):
            missing = sub == self._fill
        else:
            missing = None
        sub = sub.astype(self._np, copy=False)
        if missing is not None and self._nodata is not None and missing.any():
            sub = np.where(missing, np.asarray(self._nodata, self._np), sub)
        out[vr[0] : vr[-1] + 1, vc[0] : vc[-1] + 1] = sub
        return (int(vc[0]), int(vr[0]), len(vc), len(vr))

    def _mark_outside(self, blk, rect, width, height):
        """Mark pixels outside the grid as no data where the type has no no-data value."""
        if self._nodata is not None:
            return
        from qgis.PyQt.QtCore import QRect

        if rect is None:
            blk.setIsNoData()
        else:
            blk.setIsNoDataExcept(QRect(*rect))


def metadata():
    return QgsProviderMetadata(GulfoRasterProvider.providerKey(), GulfoRasterProvider.description(), GulfoRasterProvider.createProvider)
