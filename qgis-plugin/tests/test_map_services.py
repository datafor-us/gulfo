"""Gulfo servers' map services (SERVER.md §8) as QGIS's own providers read them,
without the plugin's providers."""

import sys
from pathlib import Path

import pytest
from osgeo import gdal
from qgis.core import (
    QgsCoordinateReferenceSystem,
    QgsDataSourceUri,
    QgsDateTimeRange,
    QgsMapRendererParallelJob,
    QgsMapSettings,
    QgsNetworkAccessManager,
    QgsPointXY,
    QgsRaster,
    QgsRasterLayer,
    QgsRectangle,
    QgsVectorLayer,
    QgsVectorTileLayer,
)
from qgis.PyQt.QtCore import QDate, QDateTime, QEventLoop, QSize, Qt, QTime, QTimer
from qgis.PyQt.QtGui import QColor

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "crates/gulfo-py/tests"))
import range_server
from make_data import stage_value

GRID = QgsRectangle(500000, 3296000, 506000, 3300000)


@pytest.fixture(scope="module")
def ows(data):
    if range_server.gulfo_server_binary() is None:
        pytest.skip("no gulfo-server binary (cargo build -p gulfo-server, or set GULFO_SERVER)")
    with range_server.gulfo_server(data / "lib") as url:
        yield url.rstrip("/") + "/ows"


def encoded(**params):
    """A data source of ``params`` as this QGIS encodes it, which differs between versions."""
    uri = QgsDataSourceUri()
    for k, v in params.items():
        uri.setParam(k, str(v))
    return bytes(uri.encodedUri()).decode()


def layer(url, **params):
    """A layer of QGIS's WMS provider."""
    out = QgsRasterLayer(encoded(**params, url=url), "l", "wms")
    assert out.isValid(), out.error().summary()
    return out


def draw(lay, extent=GRID, crs="EPSG:26915", size=(60, 40), year=None):
    """The colors a map shows: rows of (r, g, b, a)."""
    s = QgsMapSettings()
    s.setLayers([lay])
    s.setDestinationCrs(QgsCoordinateReferenceSystem(crs))
    s.setOutputSize(QSize(*size))
    s.setBackgroundColor(QColor(0, 0, 0, 0))
    s.setExtent(extent)
    if year is not None:
        at = [QDateTime(QDate(year, m, d), QTime(0, 0), Qt.TimeSpec.UTC) for m, d in ((1, 1), (12, 31))]
        s.setIsTemporal(True)
        s.setTemporalRange(QgsDateTimeRange(*at))
    job = QgsMapRendererParallelJob(s)
    job.start()
    job.waitForFinished()
    assert not job.errors(), [e.message for e in job.errors()]
    im = job.renderedImage()
    return [[im.pixelColor(x, y).getRgb() for x in range(size[0])] for y in range(size[1])]


def check(pixels, e, k):
    """That ``pixels`` are the stage values of entry ``e`` at year ``k``, a cell each, in the
    array's style: black at 0 to white at 30."""
    for row, want in zip(pixels, stage_value(e, k), strict=True):
        for (r, g, b, a), v in zip(row, want, strict=True):
            assert r == g == b and a == 255 and abs(r - v / 30 * 255) <= 1, (r, v)


def test_xyz(ows):
    url = ows + "/stage/{}/tiles/WebMercatorQuad/{{z}}/{{x}}/{{y}}.png"
    web = QgsRectangle(-10350600, 3478700, -10348000, 3480200)
    lay = layer(url.format("stage") + "?scenario=high&year=2030", type="xyz", zmin=0, zmax=16)
    rows = draw(lay, web, "EPSG:3857", (52, 30))
    # entry 1 is about 10 everywhere, a third of the way to white
    assert all(80 <= px[0] <= 95 and px[0] == px[1] == px[2] and px[3] == 255 for row in rows for px in row)
    # there's no data for this combination
    rows = draw(layer(url.format("stage") + "?scenario=high&year=2050", type="xyz", zmin=0, zmax=16), web, "EPSG:3857", (52, 30))
    assert all(px[3] == 0 for row in rows for px in row)


def test_wms(ows):
    p = {"crs": "EPSG:26915", "format": "image/png", "styles": "", "layers": "stage/stage", "dpiMode": 7}
    lay = layer(f"{ows}/wms", **p)
    check(draw(lay), 0, 0)
    lay = layer(f"{ows}/stage/stage/wms?scenario=high&run=2&year=2040", **p)
    check(draw(lay), 1, 1)
    # the temporal controller steps through the time dimension, from the same choices
    time = {**p, "type": "wmst", "timeDimensionExtent": "2030,2040,2050", "allowTemporalUpdates": "true"}
    lay = layer(f"{ows}/stage/stage/wms?", **time)
    assert lay.temporalProperties().isActive()
    for k, year in enumerate((2030, 2040, 2050)):
        check(draw(lay, year=year), 0, k)


def test_copied_urls(ows):
    """The pane copies URLs that show what its layer does."""
    from gulfo_qgis import layers, source
    from gulfo_qgis.dock import DataPane
    from qgis.PyQt.QtWidgets import QApplication

    base = ows.removesuffix("ows")
    try:
        sel = {"dataset": "stage", "array": "stage", "dims": {"scenario": "high", "year": 2040}}
        lay = layers.create({"source": base, "selection": sel})
        pane = DataPane()
        assert not pane.url_button.isEnabled()
        pane.set_layer(lay)
        assert pane.url_button.isEnabled()
        copied = {}
        for act in pane.url_button.menu().actions():
            act.trigger()
            copied[act.text()] = QApplication.clipboard().text()
        assert copied["WMS"] == ows + "/stage/stage/wms?scenario=high&year=2040&run=2"
        assert "{z}/{x}/{y}.png?" in copied["XYZ Tiles"]
        p = {"crs": "EPSG:26915", "format": "image/png", "styles": "", "layers": "stage/stage", "dpiMode": 7}
        check(draw(layer(copied["WMS"], **p)), 1, 1)
        pane.set_layer(layers.create({"source": base, "direct": True, "selection": sel}))
        assert pane.url_button.isEnabled()  # the server draws it all the same
        pane.set_layer(None)
        assert not pane.url_button.isEnabled()
        pane.close_pane()
    finally:
        source.forget()


def test_wms_identify(ows):
    p = {"crs": "EPSG:26915", "format": "image/png", "styles": "", "layers": "stage/stage"}
    lay = layer(f"{ows}/stage/stage/wms?year=2040", **p)
    at = QgsPointXY(GRID.xMinimum() + 1050, GRID.yMaximum() - 550)
    r = lay.dataProvider().identify(at, QgsRaster.IdentifyFormat.IdentifyFormatText, GRID, 60, 40)
    assert r.isValid(), r.error().summary()
    said = "\n".join(str(x) for x in r.results().values())
    assert "year: 2040" in said, said
    value = float(said.split("  stage: ")[1].split()[0])
    assert value == pytest.approx(float(stage_value(0, 1)[5][10]), rel=1e-6)


def test_wms_legend(ows):
    p = {"crs": "EPSG:26915", "format": "image/png", "styles": "", "layers": "stage/stage"}
    lay = layer(f"{ows}/wms", **p)
    get = lay.dataProvider().getLegendGraphicFetcher(None)
    loop, got = QEventLoop(), []
    get.finish.connect(lambda im: (got.append(im), loop.quit()))
    get.error.connect(lambda e: (got.append(e), loop.quit()))
    QTimer.singleShot(20000, loop.quit)
    get.start()
    if not got:
        loop.exec()
    assert got and not isinstance(got[0], str), got
    assert got[0].width() > 100 and got[0].height() > 150


def test_vector_tiles(ows, data):
    """Vector tiles with the server's style look like its own maps."""
    QgsNetworkAccessManager.instance().cache().clear()  # QGIS keeps styles
    at, q = f"{ows}/cells/depth/", "?case=b"
    parts = {
        "type": "xyz",
        "url": at + "tiles/WebMercatorQuad/{z}/{x}/{y}.mvt" + q,
        "zmin": 0,
        "zmax": 15,
        "styleUrl": at + "style.json" + q,
    }
    lay = QgsVectorTileLayer(encoded(**parts), "l")
    assert lay.isValid()
    said, ok = lay.loadDefaultStyle()
    assert ok, said
    # 5 pixels a cell, whose middle one is clear of the smoothed edges
    rows = draw(lay, QgsRectangle(500000, 3290000, 503000, 3292000), size=(60, 40))
    values = by_cell(data)
    for j in range(8):
        for i in range(12):
            v = values[1000 + 12 * j + i]
            # medium, deep, or beyond the classes
            want = (0, 255, 0, 255) if v < 2 else (0, 0, 255, 255) if v <= 5 else (0, 0, 0, 0)
            assert rows[39 - (5 * j + 2)][5 * i + 2] == want, (i, j, v)


def by_cell(data):
    """The depth of each cell by its id, as the plugin reads it from the file: the cells are 12 by
    8 squares, numbered along the rows from the southwest, and stored in an order of their own."""
    from gulfo_qgis import layers, source

    lay = layers.create({"source": str(data / "cells.gulfo")})
    layers.apply(lay, source.select(layers.spec_of(lay), "dims", "case", "b"))
    out = {}
    for f in lay.getFeatures():
        at = f.geometry().boundingBox()
        out[1000 + round((at.yMinimum() - 3290000) / 250) * 12 + round((at.xMinimum() - 500000) / 250)] = f["value"]
    return out


def test_features(ows, data):
    base = ows.removesuffix("ows")
    uri = f"url='{base}ogc/?case=b' typename='cells:depth' version='auto' pagingEnabled='true' pageSize='30'"
    lay = QgsVectorLayer(uri, "l", "OAPIF")
    assert lay.isValid(), lay.error().summary()
    assert lay.crs().authid() == "EPSG:26915"
    got = {f["cell"]: f["value"] for f in lay.getFeatures()}
    want = by_cell(data)
    assert len(got) == 96 and got == want
    first = next(lay.getFeatures(QgsRectangle(500010, 3290010, 500020, 3290020)))
    assert first["cell"] == 1000 and first["value"] == want[1000]
    assert first.geometry().boundingBox() == QgsRectangle(500000, 3290000, 500250, 3290250)


def test_geotiff(ows):
    """GDAL reads a download in place, a band per year."""
    gdal.UseExceptions()
    d = gdal.Open(f"/vsicurl/{ows}/stage/stage/data.tif?scenario=high&run=2&year=2030,2040")
    assert d.RasterCount == 2 and d.GetMetadataItem("LAYOUT", "IMAGE_STRUCTURE") == "COG"
    assert d.GetSpatialRef().GetAuthorityCode(None) == "26915"
    t = d.GetGeoTransform()
    assert (t[0], t[3]) == (GRID.xMinimum(), GRID.yMaximum())
    for k in range(2):
        band = d.GetRasterBand(k + 1)
        got, want = band.ReadAsArray(), stage_value(1, k)
        assert got.shape == (len(want), len(want[0]))
        assert all(abs(a - b) < 1e-4 for r, w in zip(got, want, strict=True) for a, b in zip(r, w, strict=True))


def test_csv(ows, data):
    """QGIS opens a CSV download as a table, as it's sent."""
    lay = QgsVectorLayer(f"CSV:/vsicurl_streaming/{ows}/cells/depth/data.csv?case=b", "l", "ogr")
    assert lay.isValid()
    assert {int(f["cell"]): float(f["value"]) for f in lay.getFeatures()} == by_cell(data)
