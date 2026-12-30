"""Raster and vector layers: reading, overviews, identify, export, symbology."""

import re
from pathlib import Path

import numpy as np
import pytest
from gulfo_qgis import layers, source
from make_data import depth_value, landcover, stage_value
from osgeo import gdal, ogr
from qgis.core import (
    Qgis,
    QgsCategorizedSymbolRenderer,
    QgsCoordinateReferenceSystem,
    QgsExpression,
    QgsExpressionContext,
    QgsExpressionContextUtils,
    QgsFeatureRequest,
    QgsGraduatedSymbolRenderer,
    QgsLayoutItemLabel,
    QgsLayoutItemMap,
    QgsMapRendererSequentialJob,
    QgsMapSettings,
    QgsPalettedRasterRenderer,
    QgsPointXY,
    QgsPrintLayout,
    QgsProject,
    QgsRasterBlock,
    QgsRasterFileWriter,
    QgsRasterPipe,
    QgsRectangle,
    QgsRenderContext,
    QgsSingleBandPseudoColorRenderer,
    QgsVectorFileWriter,
)
from qgis.PyQt.QtCore import QSize
from qgis.PyQt.QtGui import QColor

gdal.UseExceptions()


def block_array(blk: QgsRasterBlock, dtype):
    return np.frombuffer(bytes(blk.data()), dtype).reshape(blk.height(), blk.width())


def render(layer, extent, size=(120, 80), crs=None):
    ms = QgsMapSettings()
    ms.setLayers([layer])
    ms.setDestinationCrs(crs or layer.crs())
    ms.setOutputSize(QSize(*size))
    ms.setBackgroundColor(QColor(0, 0, 0, 0))
    ms.setExtent(extent)
    job = QgsMapRendererSequentialJob(ms)
    job.start()
    job.waitForFinished()
    return job.renderedImage()


def test_raster_reads(data):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    assert layer.isValid() and layer.providerType() == source.RASTER
    assert layer.name() == "Stage – Stage (m): Low, 2030"
    p = layer.dataProvider()
    assert (p.xSize(), p.ySize()) == (60, 40)
    assert layer.crs() == QgsCoordinateReferenceSystem("EPSG:26915")
    ext = layer.extent()
    assert (ext.xMinimum(), ext.yMinimum(), ext.xMaximum(), ext.yMaximum()) == (500000, 3296000, 506000, 3300000)
    full = block_array(p.block(1, ext, 60, 40), np.float32)
    np.testing.assert_array_equal(full, stage_value(0, 0))
    # a window, at native resolution
    w = QgsRectangle(500000 + 1000, 3300000 - 500, 500000 + 3000, 3300000 - 200)
    np.testing.assert_array_equal(block_array(p.block(1, w, 20, 3), np.float32), stage_value(0, 0)[2:5, 10:30])
    # zoomed out: the 2x overview (a mean of 2x2 cells)
    half = block_array(p.block(1, ext, 30, 20), np.float32)
    want = stage_value(0, 0).reshape(20, 2, 30, 2).mean(axis=(1, 3))
    np.testing.assert_allclose(half, want, rtol=1e-6)
    assert p.level_for(400) == 2 and p.level_for(150) == 0
    # beyond the grid: no data
    out = p.block(1, QgsRectangle(499000, 3296000, 501000, 3297000), 4, 2)
    assert out.isNoData(0, 0) and not out.isNoData(0, 3)
    # identify
    r = p.identify(QgsPointXY(500050 + 100 * 7, 3300000 - 50 - 100 * 3), Qgis.RasterIdentifyFormat.Value).results()
    assert r[1] == pytest.approx(stage_value(0, 0)[3, 7])


def test_raster_selection_and_export(data, tmp_path):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    QgsProject.instance().addMapLayer(layer)
    spec = source.select(layers.spec_of(layer), "dims", "scenario", "high")
    spec = source.select(spec, "dims", "year", 2040)
    assert layers.apply(layer, spec) is layer
    assert layer.name() == "Stage – Stage (m): High, 2040"
    p = layer.dataProvider()
    np.testing.assert_array_equal(block_array(p.block(1, layer.extent(), 60, 40), np.float32), stage_value(1, 1))
    assert isinstance(layer.renderer(), QgsSingleBandPseudoColorRenderer)
    items = layer.renderer().shader().rasterShaderFunction().colorRampItemList()
    assert [i.value for i in items] == [0, 30] and items[1].color == QColor("#ffffff")
    # export at the native resolution
    pipe = QgsRasterPipe()
    pipe.set(p.clone())
    out = str(tmp_path / "stage.tif")
    w = QgsRasterFileWriter(out)
    assert w.writeRaster(pipe, 60, 40, layer.extent(), layer.crs(), QgsProject.instance().transformContext()) == 0
    ds = gdal.Open(out)
    np.testing.assert_array_equal(ds.ReadAsArray(), stage_value(1, 1))
    assert ds.GetGeoTransform() == (500000, 100, 0, 3300000, 0, -100)
    # a renamed layer keeps its name; switching the array changes the style
    layer.setName("mine")
    spec = source.select(layers.spec_of(layer), "array", "array", "landcover")
    layers.apply(layer, spec)
    assert layer.name() == "mine"
    assert isinstance(layer.renderer(), QgsPalettedRasterRenderer)
    QgsProject.instance().removeMapLayer(layer.id())


def test_raster_categories_and_nodata(data):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "landcover"}})
    p = layer.dataProvider()
    assert p.dataType(1) == Qgis.DataType.Byte and p.sourceHasNoDataValue(1) and p.sourceNoDataValue(1) == 0
    blk = p.block(1, layer.extent(), 60, 40)
    np.testing.assert_array_equal(block_array(blk, np.uint8), landcover())
    assert blk.isNoData(0, 0) and not blk.isNoData(0, 20)
    r = layer.renderer()
    assert isinstance(r, QgsPalettedRasterRenderer)
    assert [(c.value, c.label) for c in r.classes()] == [(1, "Water"), (2, "Marsh"), (3, "Upland")]
    img = render(layer, layer.extent(), (60, 40))
    assert QColor(img.pixel(25, 2)) == QColor("#0000ff")  # class 1
    assert img.pixelColor(5, 2).alpha() == 0  # no data


def test_raster_reprojected_render(data):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    crs = QgsCoordinateReferenceSystem("EPSG:4326")
    from qgis.core import QgsCoordinateTransform

    ext = QgsCoordinateTransform(layer.crs(), crs, QgsProject.instance()).transformBoundingBox(layer.extent())
    img = render(layer, ext, (100, 100), crs)
    assert img.pixelColor(50, 50).alpha() == 255


def test_vector_features(data, tmp_path):
    layer = layers.create({"source": str(data / "cells.gulfo")})
    assert layer.isValid() and layer.providerType() == source.VECTOR
    assert layer.featureCount() == 96 and layer.wkbType() == Qgis.WkbType.MultiPolygon
    assert [f.name() for f in layer.fields()] == ["cell", "value"]
    ext = layer.extent()
    assert (ext.xMinimum(), ext.yMinimum(), ext.xMaximum(), ext.yMaximum()) == (500000, 3290000, 503000, 3292000)
    feats = {f.id(): f for f in layer.getFeatures()}
    assert len(feats) == 96
    want = depth_value(0)
    assert all(feats[i]["value"] == pytest.approx(want[i]) for i in range(96))
    # a rectangle: only the cells there
    rect = QgsRectangle(500010, 3290010, 500490, 3290240)
    got = sorted(f.id() for f in layer.getFeatures(QgsFeatureRequest().setFilterRect(rect)))
    assert got and all(feats[i].geometry().intersects(rect) for i in got) and len(got) < 96
    exact = sorted(
        f.id() for f in layer.getFeatures(QgsFeatureRequest().setFilterRect(rect).setFlags(QgsFeatureRequest.Flag.ExactIntersect))
    )
    assert exact == [i for i in range(96) if feats[i].geometry().intersects(rect)]
    # by id and by expression
    assert [f["value"] for f in layer.getFeatures(QgsFeatureRequest(5))] == [pytest.approx(want[5])]
    hi = [f.id() for f in layer.getFeatures(QgsFeatureRequest().setFilterExpression('"value" > 4.5'))]
    assert hi == [i for i in range(96) if want[i] > 4.5]
    # classes style -> graduated renderer
    r = layer.renderer()
    assert isinstance(r, QgsGraduatedSymbolRenderer) and [x.label() for x in r.ranges()] == ["shallow", "medium", "deep"]
    img = render(layer, layer.extent(), (120, 80))
    assert img.pixelColor(2, 77) == QColor("#ff0000")  # cell 0, value 0: shallow
    # export
    out = str(tmp_path / "cells.gpkg")
    opts = QgsVectorFileWriter.SaveVectorOptions()
    opts.driverName = "GPKG"
    res = QgsVectorFileWriter.writeAsVectorFormatV3(layer, out, QgsProject.instance().transformContext(), opts)
    assert res[0] == QgsVectorFileWriter.WriterError.NoError, res
    ds = ogr.Open(out)
    lyr = ds.GetLayer(0)
    assert lyr.GetFeatureCount() == 96
    vals = sorted(f.GetField("value") for f in lyr)
    np.testing.assert_allclose(vals, np.sort(want))


def test_vector_selection_and_levels(data):
    layer = layers.create({"source": str(data / "cells.gulfo")})
    QgsProject.instance().addMapLayer(layer)
    spec = source.select(layers.spec_of(layer), "dims", "case", "b")
    layers.apply(layer, spec)
    assert layer.name() == "Cells: b"
    vals = [f["value"] for f in layer.getFeatures()]
    np.testing.assert_allclose(vals, depth_value(1))
    assert layers.level_for(layer, 10) == 0
    lvl = layers.level_for(layer, 400)
    assert lvl > 0
    renderer = type(layer.renderer())
    assert layers.set_level(layer, lvl)
    assert layer.featureCount() < 96 and isinstance(layer.renderer(), renderer)
    assert not layers.set_level(layer, lvl)
    QgsProject.instance().removeMapLayer(layer.id())


def test_categorized_vector(data):
    from gulfo_qgis import symbology

    layer = layers.create({"source": str(data / "cells.gulfo")})
    symbology.apply(layer, {"kind": "categories", "classes": [{"value": 0.0, "label": "zero", "color": [1, 2, 3, 255]}]})
    assert isinstance(layer.renderer(), QgsCategorizedSymbolRenderer)
    symbology.apply(layer, {"kind": "stretch"})
    r = layer.renderer()
    assert isinstance(r, QgsGraduatedSymbolRenderer)
    assert r.ranges()[0].lowerValue() < 0.01 and r.ranges()[-1].upperValue() > 4.7


def legend(layer):
    """The labels of a layer's legend entries (without a raster's band name)."""
    from qgis.core import QgsLayerTreeLayer, QgsSimpleLegendNode

    nodes = layer.legend().createLayerTreeModelLegendNodes(QgsLayerTreeLayer(layer))
    return [n.data(0) for n in nodes if not isinstance(n, QgsSimpleLegendNode)]


def test_repeated_categories(data):
    """Categories with the same label and color are one legend entry, and all are drawn."""
    from gulfo_qgis import symbology

    red, blue = [255, 0, 0, 255], [0, 0, 255, 255]
    classes = [
        {"value": 1, "label": "Loss", "color": red},
        {"value": 2, "label": "Gain", "color": blue},
        {"value": 3, "label": "Loss", "color": red},
    ]
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "landcover"}})
    symbology.apply(layer, {"kind": "categories", "classes": classes})
    assert legend(layer) == ["Loss", "Gain"]
    img, cover = render(layer, layer.extent(), (60, 40)), landcover()
    for value, color in ((1, red), (2, blue), (3, red)):
        y, x = np.argwhere(cover == value)[0]
        assert list(img.pixelColor(int(x), int(y)).getRgb()) == color

    layer = layers.create({"source": str(data / "cells.gulfo")})
    values = sorted({f["value"] for f in layer.getFeatures() if isinstance(f["value"], float)})[:3]
    symbology.apply(layer, {"kind": "categories", "classes": [{**c, "value": v} for c, v in zip(classes, values, strict=True)]})
    assert legend(layer) == ["Loss", "Gain"]
    r = layer.renderer()
    context = QgsRenderContext()
    r.startRender(context, layer.fields())
    colors = {f["value"]: s.color() for f in layer.getFeatures() if (s := r.symbolForFeature(f, context))}
    r.stopRender(context)
    assert [list(colors[v].getRgb()) for v in values] == [red, blue, red]
    symbology.apply(layer, {"kind": "categories", "classes": [{**c, "color": [i, 0, 0, 255]} for i, c in enumerate(classes)]})
    assert legend(layer) == ["Loss", "Gain", "Loss"]  # another color is another entry


def test_raster_stretch(data):
    from gulfo_qgis import symbology

    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "landcover"}})
    symbology.apply(layer, {"kind": "stretch"})
    items = layer.renderer().shader().rasterShaderFunction().colorRampItemList()
    assert (items[0].value, items[-1].value) == (1, 3)  # the fill value 0 is no data


def test_labels_in_the_units_shown(data):
    from gulfo_qgis import symbology

    style = {"kind": "ramp", "stops": [[0.0, [0, 0, 0, 255]], [1500.0, [255, 255, 255, 255]]]}
    metres = {"units": "m", "scale": 0.001, "decimals": 2}
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    symbology.apply(layer, style, metres)
    shader = layer.renderer().shader().rasterShaderFunction()
    assert [(i.value, i.label) for i in shader.colorRampItemList()] == [(0, "0.00 m"), (1500, "1.50 m")]
    assert not shader.legendSettings().useContinuousLegend()
    symbology.apply(layer, style, {"units": "m", "scale": 1.0})
    shader = layer.renderer().shader().rasterShaderFunction()
    assert [i.label for i in shader.colorRampItemList()] == ["0", "1500"]
    assert shader.legendSettings().useContinuousLegend()
    layer = layers.create({"source": str(data / "cells.gulfo")})
    symbology.apply(layer, style, metres)
    r = layer.renderer().ranges()[1]
    assert (r.lowerValue(), r.upperValue(), r.label()) == (125, 250, "0.12 – 0.25 m")


def test_create_for_view_and_adopt(data):
    def view(layer, upp):
        ms = QgsMapSettings()
        ms.setLayers([layer])
        ms.setDestinationCrs(layer.crs())
        ext = layer.extent()
        ms.setOutputSize(QSize(max(1, round(ext.width() / upp)), max(1, round(ext.height() / upp))))
        ms.setExtent(ext)
        return ms

    # a vector layer gets the level for the view it will be drawn in
    base = layers.create({"source": str(data / "cells.gulfo")})
    QgsProject.instance().addMapLayer(base)
    lvl = layers.level_for(base, 400)
    new = layers.create(layers.spec_of(base), view=view(base, 400))
    assert layers.spec_of(new)["level"] == lvl
    # adopting takes the new source and style, and keeps a style the user chose
    spec = source.select(layers.spec_of(base), "dims", "case", "b")
    assert layers.adopt(base, layers.create(spec, view=view(base, 10))) is base
    assert base.name() == "Cells: b" and layers.spec_of(base)["selection"]["dims"]["case"] == "b"
    np.testing.assert_allclose([f["value"] for f in base.getFeatures()], depth_value(1))
    layers.set_update_symbology(base, False)
    mine = base.renderer().clone()
    mine.setUsingSymbolLevels(True)
    base.setRenderer(mine)
    layers.adopt(base, layers.create(source.select(spec, "dims", "case", "a")))
    assert base.renderer().usingSymbolLevels() and base.name() == "Cells: a"
    # a raster, read ahead for its view; another provider replaces the layer
    r = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}}, view=view(base, 100))
    assert r.isValid()
    bid = base.id()
    assert layers.adopt(base, r) is r and QgsProject.instance().mapLayer(bid) is None
    QgsProject.instance().removeAllMapLayers()


def attribution(layer):
    p = layer.serverProperties()
    return p.attribution(), p.attributionUrl()


AGENCY = ("Example Agency", "https://example.org/stage")


@pytest.mark.parametrize("adopt", [False, True])
def test_attribution(data, adopt):
    def show(layer, spec):
        return layers.adopt(layer, layers.create(spec)) if adopt else layers.apply(layer, spec)

    stage = {"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}}
    landcover = {**stage, "selection": {"array": "landcover"}}
    layer = layers.create(stage)
    assert attribution(layer) == AGENCY
    show(layer, landcover)  # several credits: one text, no link
    assert attribution(layer) == ("Example Agency, Survey team", "")
    show(layer, stage)
    assert attribution(layer) == AGENCY
    # the user's own text or link is kept
    layer.serverProperties().setAttributionUrl("https://example.org/mine")
    show(layer, landcover)
    assert attribution(layer) == ("Example Agency", "https://example.org/mine")
    # an analysis credits its inputs
    assert attribution(layers.create({"source": str(data / "twice.gulfo-analysis.yaml")})) == AGENCY


def test_attribution_vector(data):
    layer = layers.create({"source": str(data / "cells.gulfo")})
    assert attribution(layer) == ("", "")
    layer.serverProperties().setAttribution("Mine")
    assert layers.set_level(layer, 1)
    assert attribution(layer) == ("Mine", "")


def test_attribution_expressions(data):
    """The expressions the README gives for print layouts and the Copyright Label decoration."""
    readme = (Path(__file__).parents[1] / "README.md").read_text(encoding="utf-8")
    on_layout, on_map = re.findall(r"`(\[% array_to_string.*? %\])`", readme)
    stage = {"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}}
    shown = [layers.create(stage), layers.create(stage), layers.create({"source": str(data / "cells.gulfo")})]
    project = QgsProject.instance()
    project.addMapLayers(shown)
    try:
        layout = QgsPrintLayout(project)
        layout.initializeDefaults()
        item = QgsLayoutItemMap(layout)
        item.setLayers(shown)
        layout.addLayoutItem(item)
        label = QgsLayoutItemLabel(layout)
        layout.addLayoutItem(label)
        label.setText(on_layout)
        assert label.currentText() == "Example Agency"
        ms = QgsMapSettings()
        ms.setLayers(shown)
        context = QgsExpressionContext([QgsExpressionContextUtils.mapSettingsScope(ms)])
        assert QgsExpression.replaceExpressionText(on_map, context) == "Example Agency"
    finally:
        project.removeMapLayers([x.id() for x in shown])
