"""Creating Gulfo layers and changing what they show.

A layer's source URI holds its full source (``source.encode``), so projects reopen it.
Custom properties keep the "Update symbology" setting and the last automatic name and
attribution (ones the user changed are left alone).
"""

from __future__ import annotations

from qgis.core import (
    QgsCoordinateTransform,
    QgsCsException,
    QgsDataProvider,
    QgsFeatureRequest,
    QgsPointXY,
    QgsProject,
    QgsRasterLayer,
    QgsVectorLayer,
)

from . import source, symbology

SYMBOLOGY = "gulfo/update_symbology"
AUTO_NAME = "gulfo/auto_name"
AUTO_ATTRIBUTION = "gulfo/auto_attribution"
MIN_PIXELS = 4.0  # vector cells drawn at least this many pixels wide


def is_gulfo(layer) -> bool:
    try:
        return layer is not None and layer.providerType() in source.PROVIDERS
    except RuntimeError:  # deleted
        return False


def spec_of(layer) -> dict:
    return source.decode(layer.source())


def state_of(layer) -> dict:
    return source.state(spec_of(layer))


def _error(layer) -> str:
    p = layer.dataProvider()
    msg = p.lastError() if p is not None else ""
    return msg or layer.error().summary() or "the layer is invalid"


def _attribution(st: dict) -> tuple[str, str]:
    """The credits of a state's array as the one text and one link a QGIS layer holds:
    several credits are joined, without a link, as it would seem to be for all of them."""
    credits = st["array"].get("attribution") or []
    url = credits[0].get("url") or "" if len(credits) == 1 else ""
    return ", ".join(c["text"] for c in credits), url


def _set_attribution(layer, text: str, url: str) -> None:
    """Set the layer's attribution, unless the user changed it since it was last set."""
    p = layer.serverProperties()
    if f"{p.attribution()}\n{p.attributionUrl()}".strip() != layer.customProperty(AUTO_ATTRIBUTION, ""):
        return
    p.setAttribution(text)
    p.setAttributionUrl(url)
    layer.setCustomProperty(AUTO_ATTRIBUTION, f"{text}\n{url}".strip())


def create(spec: dict, update_symbology: bool = True, view=None):
    """A new layer for ``spec`` (its selection completed), styled from its metadata.

    With ``view``, the map settings it will be drawn with (``QgsMapSettings``), a vector
    layer gets the overview level for them, and what they show is read ahead so the map
    draws from cache. That can run on a task's thread (``loader``)."""
    spec, st = source.resolve(spec)
    if st.get("array") is None:
        raise ValueError("nothing to show: the selection has no dataset or array")
    prov = source.provider_for(st)
    uri = source.encode(spec)
    layer = (QgsRasterLayer if prov == source.RASTER else QgsVectorLayer)(uri, st["name"], prov)
    if not layer.isValid():
        raise ValueError(_error(layer))
    if view is not None and prov == source.VECTOR:
        set_level(layer, level_for(layer, _view_units_per_pixel(layer, view)))
    layer.setCustomProperty(SYMBOLOGY, update_symbology)
    layer.setCustomProperty(AUTO_NAME, st["name"])
    _set_attribution(layer, *_attribution(st))
    symbology.apply(layer, st["style"], st["display"])
    if view is not None:
        _read_ahead(layer, view)
    return layer


def units_per_pixel(layer, map_settings) -> float:
    """Map units per screen pixel of ``map_settings`` in ``layer``'s CRS, near the centre."""
    mupp = map_settings.mapUnitsPerPixel()
    dest = map_settings.destinationCrs()
    if not dest.isValid() or not layer.crs().isValid() or dest == layer.crs():
        return mupp
    t = QgsCoordinateTransform(dest, layer.crs(), map_settings.transformContext())
    c = map_settings.extent().center()
    try:
        a = t.transform(c)
        b = t.transform(QgsPointXY(c.x() + 100 * mupp, c.y()))
    except QgsCsException:
        return mupp
    return a.distance(b) / 100


def _view_units_per_pixel(layer, view) -> float:
    if view.layers():
        return units_per_pixel(layer, view)
    return layer.extent().width() / max(view.outputSize().width(), 1)  # QGIS zooms to a first layer


def _read_ahead(layer, view) -> None:
    """Read what ``view`` shows of ``layer``, as drawing it would, to warm the caches."""
    if not view.layers():  # QGIS zooms to a first layer
        ext = layer.extent()
    else:
        try:
            t = QgsCoordinateTransform(view.destinationCrs(), layer.crs(), view.transformContext())
            ext = t.transformBoundingBox(view.visibleExtent())
        except QgsCsException:
            return
    vis = ext.intersect(layer.extent())
    if vis.isEmpty() or ext.width() <= 0 or ext.height() <= 0:
        return
    if isinstance(layer, QgsRasterLayer):
        size = view.outputSize() * view.devicePixelRatio()
        w = max(1, round(size.width() * vis.width() / ext.width()))
        h = max(1, round(size.height() * vis.height() / ext.height()))
        layer.dataProvider().block(1, vis, w, h)
    else:  # the first feature reads the values of every cell of the level
        next(layer.getFeatures(QgsFeatureRequest().setFilterRect(vis).setLimit(1)), None)


def adopt(layer, new):
    """Show in ``layer`` what ``new`` (from ``create``, not in a project) shows, with its
    style when updating symbology: nothing is read again. Returns the layer showing it:
    ``layer``, or ``new`` in its place when the provider differs (raster ↔ vector)."""
    if new.providerType() != layer.providerType():
        new.setCustomProperty(SYMBOLOGY, update_symbology(layer))
        return _put_in_place(layer, new)
    old_name = layer.name()
    auto = layer.customProperty(AUTO_NAME, "")
    renderer = None if update_symbology(layer) else (layer.renderer().clone() if layer.renderer() else None)
    layer.setDataSource(new.source(), old_name, new.providerType(), QgsDataProvider.ProviderOptions())
    if not layer.isValid():
        raise ValueError(_error(layer))
    name = new.customProperty(AUTO_NAME, new.name())
    if not auto or auto == old_name:
        layer.setName(name)
        layer.setCustomProperty(AUTO_NAME, name)
    credit = new.serverProperties()
    _set_attribution(layer, credit.attribution(), credit.attributionUrl())
    if update_symbology(layer):
        layer.setRenderer(new.renderer().clone())
        if isinstance(layer, QgsVectorLayer):
            layer.setOpacity(new.opacity())
    elif renderer is not None:
        layer.setRenderer(renderer)
    layer.triggerRepaint()
    return layer


def update_symbology(layer) -> bool:
    return str(layer.customProperty(SYMBOLOGY, True)).lower() not in ("false", "0")


def set_update_symbology(layer, on: bool) -> None:
    layer.setCustomProperty(SYMBOLOGY, bool(on))


def apply(layer, spec: dict):
    """Show ``spec`` in ``layer``. Returns the layer showing it: ``layer`` itself, or a new
    layer that replaced it in the project when the grid kind changed (regular ↔ irregular)."""
    spec, st = source.resolve(spec)
    if st.get("array") is None:
        raise ValueError("nothing to show: the selection has no dataset or array")
    prov = source.provider_for(st)
    if prov != layer.providerType():
        return _replace(layer, spec)
    old_name = layer.name()
    auto = layer.customProperty(AUTO_NAME, "")
    layer.setDataSource(source.encode(spec), old_name, prov, QgsDataProvider.ProviderOptions())
    if not layer.isValid():
        raise ValueError(_error(layer))
    if not auto or auto == old_name:
        layer.setName(st["name"])
        layer.setCustomProperty(AUTO_NAME, st["name"])
    _set_attribution(layer, *_attribution(st))
    if update_symbology(layer):
        symbology.apply(layer, st["style"], st["display"])
    else:
        layer.triggerRepaint()
    return layer


def _replace(layer, spec):
    return _put_in_place(layer, create(spec, update_symbology(layer)))


def _put_in_place(layer, new):
    """Add ``new`` to ``layer``'s project at its place in the layer tree, removing it."""
    project = layer.project() or QgsProject.instance()
    root = project.layerTreeRoot()
    node = root.findLayer(layer.id())
    project.addMapLayer(new, False)
    if node is not None:
        parent = node.parent()
        parent.insertLayer(parent.children().index(node), new)
    else:
        root.insertLayer(0, new)
    project.removeMapLayer(layer.id())
    return new


def set_level(layer, level: int) -> bool:
    """Draw a vector layer at overview ``level``; True when it changed."""
    spec = spec_of(layer)
    if int(spec.get("level") or 0) == level:
        return False
    spec["level"] = level
    renderer = layer.renderer().clone() if layer.renderer() else None
    layer.setDataSource(source.encode(spec), layer.name(), layer.providerType(), QgsDataProvider.ProviderOptions())
    if renderer is not None:
        layer.setRenderer(renderer)
    layer.triggerRepaint()
    return True


def level_for(layer, map_units_per_pixel: float) -> int:
    """The overview level to draw a vector layer at, ``map_units_per_pixel`` in the
    layer's CRS units."""
    spec = spec_of(layer)
    dataset, array = source.target_of(source.state(spec))
    return source.browser(spec).level_for(dataset, array, map_units_per_pixel, MIN_PIXELS)
