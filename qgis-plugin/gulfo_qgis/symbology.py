"""Renderers from resolved Gulfo styles (``gulfo.browse.resolve_style``):

- ``categories``: paletted raster / categorized vector renderer;
- ``ramp``: pseudocolor raster (interpolated) / graduated vector renderer;
- ``classes``: pseudocolor raster (discrete) / graduated vector renderer;
- ``stretch``: ``colors`` (Viridis without them) over ``min``..``max`` (from the data when
  missing: its ``percentiles`` or extremes), symmetric about ``center`` if given.
"""

from __future__ import annotations

import itertools
import math

import numpy as np
from qgis.core import (
    Qgis,
    QgsCategorizedSymbolRenderer,
    QgsColorRampLegendNodeSettings,
    QgsColorRampShader,
    QgsFeatureRequest,
    QgsFillSymbol,
    QgsGradientColorRamp,
    QgsGraduatedSymbolRenderer,
    QgsMessageLog,
    QgsPalettedRasterRenderer,
    QgsRasterLayer,
    QgsRasterShader,
    QgsRendererCategory,
    QgsRendererRange,
    QgsSingleBandPseudoColorRenderer,
    QgsStyle,
)
from qgis.PyQt.QtGui import QColor

FIELD = "value"
_DT = Qgis.DataType
_NUMPY = {
    _DT.Byte: np.uint8,
    _DT.Int8: np.int8,
    _DT.Int16: np.int16,
    _DT.UInt16: np.uint16,
    _DT.Int32: np.int32,
    _DT.UInt32: np.uint32,
    _DT.Float32: np.float32,
    _DT.Float64: np.float64,
}
RAMP_CLASSES = 12


def _color(rgba) -> QColor:
    return QColor(*[int(c) for c in rgba])


def _mix(a, b, t):
    return [a[i] + (b[i] - a[i]) * t for i in range(4)]


def _ramp_color(stops, v):
    """The color of value ``v`` on a ramp's stops (``[[value, rgba], ...]``)."""
    if v <= stops[0][0]:
        return stops[0][1]
    for (v0, c0), (v1, c1) in itertools.pairwise(stops):
        if v <= v1:
            return _mix(c0, c1, (v - v0) / (v1 - v0) if v1 > v0 else 0)
    return stops[-1][1]


def _fmt(v, display=None) -> str:
    """A stored value as text, in the units ``display`` shows it in."""
    d = display or {}
    scale, decimals = d.get("scale", 1), d.get("decimals")
    if scale != 1:
        v = float(v) * scale
    if decimals is not None:
        return f"{v:.{decimals}f}"
    return f"{v:g}" if isinstance(v, float) else str(v)


def _suffix(display) -> str:
    """The units after a label, where they aren't those of the layer's values."""
    d = display or {}
    return f" {d['units']}" if d.get("scale", 1) != 1 and d.get("units") else ""


def _viridis():
    ramp = QgsStyle.defaultStyle().colorRamp("Viridis")
    return ramp or QgsGradientColorRamp(QColor(68, 1, 84), QColor(253, 231, 37))


def stretch_stops(st_min, st_max, n=5, colors=None):
    """Stops over ``st_min``..``st_max``: ``colors`` (RGBA lists) spread evenly, else ``n``
    Viridis colors."""
    if st_max <= st_min:
        st_max = st_min + 1
    if colors:
        k = len(colors) - 1
        return [[st_min + (st_max - st_min) * i / k, list(c)] for i, c in enumerate(colors)]
    ramp = _viridis()
    return [[st_min + (st_max - st_min) * i / (n - 1), list(ramp.color(i / (n - 1)).getRgb())] for i in range(n)]


def _stats(layer, percentiles=None):
    """Low and high bounds of a layer's values (the raster's at a coarse sample, or the
    features'): the ``percentiles`` ``[low, high]`` of them, or their min and max."""
    if isinstance(layer, QgsRasterLayer):
        p = layer.dataProvider()
        ext = p.extent()
        w = max(1, min(p.xSize(), 512))
        h = max(1, min(p.ySize(), round(w * ext.height() / max(ext.width(), 1e-300))))
        blk = p.block(1, ext, w, h)  # coarse: read from an overview
        a = np.frombuffer(bytes(blk.data()), _NUMPY[blk.dataType()]).astype(np.float64)
        valid = np.isfinite(a)
        if blk.hasNoDataValue() and math.isfinite(blk.noDataValue()):
            valid &= a != blk.noDataValue()
        a = a[valid]
    else:
        idx = layer.fields().indexOf(FIELD)
        vals = (
            f.attribute(idx)
            for f in layer.getFeatures(QgsFeatureRequest().setSubsetOfAttributes([idx]).setFlags(QgsFeatureRequest.Flag.NoGeometry))
        )
        a = np.array([float(v) for v in vals if isinstance(v, (int, float)) and not isinstance(v, bool)], np.float64)
        a = a[np.isfinite(a)]
    if not a.size:
        return 0.0, 1.0
    if percentiles:
        lo, hi = np.percentile(a, percentiles)
        return float(lo), float(hi)
    return float(a.min()), float(a.max())


def _finite(v, default):
    try:
        v = float(v)
    except (TypeError, ValueError):
        return default
    return v if math.isfinite(v) else default


def apply(layer, style: dict, display: dict | None = None) -> None:
    """Give ``layer`` (a Gulfo raster or vector layer) the renderer for ``style``, its labels
    in the units of ``display`` (the state's: ``units``, ``scale``, ``decimals``)."""
    if style.get("warning"):
        QgsMessageLog.logMessage(f"{layer.name()}: {style['warning']}", "Gulfo", Qgis.MessageLevel.Warning)
    kind = style.get("kind")
    if kind == "stretch":
        lo, hi = style.get("min"), style.get("max")
        if lo is None or hi is None:
            slo, shi = _stats(layer, style.get("percentiles"))
            lo = slo if lo is None else lo
            hi = shi if hi is None else hi
        lo, hi = _finite(lo, 0.0), _finite(hi, 1.0)
        if style.get("center") is not None:
            c = float(style["center"])
            r = max(abs(lo - c), abs(hi - c)) or 1.0
            lo, hi = c - r, c + r
        stops = stretch_stops(lo, hi, colors=style.get("colors"))
        style = {"kind": "ramp", "stops": stops, "clip": False, "opacity": style.get("opacity", 1.0)}
        kind = "ramp"
    if isinstance(layer, QgsRasterLayer):
        _raster(layer, kind, style, display)
    else:
        _vector(layer, kind, style, display)
    layer.triggerRepaint()


def _raster(layer, kind, style, display):
    p = layer.dataProvider()
    if kind == "categories":
        classes = [QgsPalettedRasterRenderer.Class(float(c["value"]), _color(c["color"]), c["label"]) for c in style["classes"]]
        r = QgsPalettedRasterRenderer(p, 1, classes)
    else:
        shader = QgsColorRampShader()
        if kind == "ramp":
            stops = style["stops"]
            shader.setColorRampType(QgsColorRampShader.Type.Interpolated)
            items = [QgsColorRampShader.ColorRampItem(float(v), _color(c), _fmt(v, display) + _suffix(display)) for v, c in stops]
            if (display or {}).get("scale", 1) != 1:
                # a continuous legend shows the values stored, not the items' labels
                legend = QgsColorRampLegendNodeSettings(shader.legendSettings())
                legend.setUseContinuousLegend(False)
                shader.setLegendSettings(legend)
            shader.setClip(bool(style.get("clip")))
            lo, hi = stops[0][0], stops[-1][0]
        else:
            b, cols, labels = style["breaks"], style["colors"], style["labels"]
            shader.setColorRampType(QgsColorRampShader.Type.Discrete)
            items = [QgsColorRampShader.ColorRampItem(float(b[i + 1]), _color(cols[i]), labels[i]) for i in range(len(cols))]
            shader.setClip(True)
            lo, hi = b[0], b[-1]
        shader.setColorRampItemList(items)
        shader.setMinimumValue(float(lo))
        shader.setMaximumValue(float(hi))
        rs = QgsRasterShader()
        rs.setRasterShaderFunction(shader)
        r = QgsSingleBandPseudoColorRenderer(p, 1, rs)
        r.setClassificationMin(float(lo))
        r.setClassificationMax(float(hi))
    r.setOpacity(float(style.get("opacity", 1.0)))
    layer.setRenderer(r)


def _symbol(rgba):
    """A fill with a hairline outline of the same color, so neighbouring cells show no
    antialiasing seams."""
    s = QgsFillSymbol.createSimple({"outline_style": "solid", "outline_width": "0"})
    c = _color(rgba)
    s.setColor(c)
    s.symbolLayer(0).setStrokeColor(c)
    return s


def _vector(layer, kind, style, display):
    if kind == "categories":
        # values with the same label and color are one category (the paletted raster renderer
        # merges them itself), so the legend shows them once
        entries = {}
        for c in style["classes"]:
            entries.setdefault((c["label"], tuple(c["color"])), []).append(c["value"])
        cats = [
            QgsRendererCategory(values if len(values) > 1 else values[0], _symbol(color), label)
            for (label, color), values in entries.items()
        ]
        r = QgsCategorizedSymbolRenderer(FIELD, cats)
    elif kind == "ramp":
        stops = style["stops"]
        lo, hi = stops[0][0], stops[-1][0]
        n = RAMP_CLASSES
        edges = [lo + (hi - lo) * i / n for i in range(n + 1)]
        ranges = []
        for i in range(n):
            a, b = edges[i], edges[i + 1]
            ra = -1.7976931348623157e308 if i == 0 and not style.get("clip") else a
            rb = 1.7976931348623157e308 if i == n - 1 and not style.get("clip") else b
            label = f"{_fmt(a, display)} – {_fmt(b, display)}{_suffix(display)}"
            ranges.append(QgsRendererRange(ra, rb, _symbol(_ramp_color(stops, (a + b) / 2)), label))
        r = QgsGraduatedSymbolRenderer(FIELD, ranges)
    else:
        b, cols, labels = style["breaks"], style["colors"], style["labels"]
        ranges = [QgsRendererRange(float(b[i]), float(b[i + 1]), _symbol(cols[i]), labels[i]) for i in range(len(cols))]
        r = QgsGraduatedSymbolRenderer(FIELD, ranges)
    layer.setRenderer(r)
    layer.setOpacity(float(style.get("opacity", 1.0)))
