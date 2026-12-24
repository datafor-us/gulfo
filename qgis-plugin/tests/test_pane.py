"""The data pane, analyses, opening and the plugin's entry points."""

import json
import shutil

import numpy as np
import pytest
from gulfo_qgis import analysis, layers, loader, source
from gulfo_qgis.dock import DataPane
from gulfo_qgis.drop import is_gulfo_location
from gulfo_qgis.plugin import GulfoPlugin, update_levels
from make_data import stage_value
from qgis.core import Qgis, QgsMapSettings, QgsProject, QgsRectangle
from qgis.PyQt.QtCore import QSize, Qt
from qgis.PyQt.QtWidgets import QLabel

import gulfo


@pytest.fixture(autouse=True)
def clean_project():
    yield
    QgsProject.instance().removeAllMapLayers()


def combo_values(combo):
    """The option values of ``combo`` (group headings have none)."""
    return [json.loads(d) for d in map(combo.itemData, range(combo.count())) if d is not None]


def pick(pane, stage, key, value):
    combo = pane.combos[(stage, key)]
    combo.setCurrentIndex(combo.findData(json.dumps(value)))
    pane.apply_pending()


def raster(layer):
    p = layer.dataProvider()
    blk = p.block(1, layer.extent(), p.xSize(), p.ySize())
    dtype = np.float64 if p.dataType(1) == Qgis.DataType.Float64 else np.float32
    return np.frombuffer(bytes(blk.data()), dtype).reshape(p.ySize(), p.xSize())


def test_pane_file(data):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane()
    assert pane.layer is None and not pane.combos
    pane.set_layer(layer)
    assert list(pane.combos) == [("array", "array"), ("dims", "scenario"), ("dims", "year")]
    assert combo_values(pane.combos[("dims", "year")]) == [2030, 2040, 2050]
    pick(pane, "dims", "scenario", "high")
    # the high scenario has no 2050: only the years it has are offered
    assert combo_values(pane.combos[("dims", "year")]) == [2030, 2040]
    pick(pane, "dims", "year", 2040)
    assert layer.name() == "Stage – Stage (m): High, 2040"
    np.testing.assert_array_equal(raster(layer), stage_value(1, 1))
    # stretch bounds from the data: its extremes, or percentiles of it
    from gulfo_qgis import symbology

    v = stage_value(1, 1).astype(np.float64)
    np.testing.assert_allclose(symbology._stats(layer), (v.min(), v.max()))
    np.testing.assert_allclose(symbology._stats(layer, [2, 98]), np.percentile(v, [2, 98]))
    # several quick changes apply once, together
    year = pane.combos[("dims", "year")]
    pane.combos[("dims", "scenario")].setCurrentIndex(0)
    year.setCurrentIndex(0)
    assert pane._pending is not None
    pane.apply_pending()
    assert layers.spec_of(layer)["selection"]["dims"] == {"scenario": "low", "year": 2030, "run": 1}
    # back on the low scenario, 2050 is offered again
    assert combo_values(pane.combos[("dims", "year")]) == [2030, 2040, 2050]
    # symbology off keeps the user's renderer
    pane.symbology.setChecked(False)
    assert not layers.update_symbology(layer)
    pick(pane, "array", "array", "landcover")
    assert type(layer.renderer()).__name__ == "QgsSingleBandPseudoColorRenderer"
    pane.close_pane()


def test_pane_library(data):
    pane = DataPane()
    layer = layers.create({"source": str(data / "lib")})
    QgsProject.instance().addMapLayer(layer)
    pane.set_layer(layer)
    facet = pane.combos[("facet", "variable")]
    assert [facet.itemText(i) for i in range(facet.count())] == ["Water level", "depth", "twice"]
    assert layers.state_of(layer)["selection"]["facets"]["variable"] == "stage"
    assert layer.providerType() == source.RASTER
    # an irregular-grid dataset replaces the layer with a vector one in place
    pick(pane, "facet", "variable", "depth")
    assert pane.layer is not layer and pane.layer.providerType() == source.VECTOR
    assert [n.layerId() for n in QgsProject.instance().layerTreeRoot().findLayers()] == [pane.layer.id()]
    # the analysis dataset of the library
    pick(pane, "facet", "variable", "twice")
    st = layers.state_of(pane.layer)
    assert st["array"]["kind"] == "analysis"
    # it inherits the input's labels and default (scenario "low")
    np.testing.assert_allclose(raster(pane.layer), 2 * stage_value(0, 0))
    combo = pane.combos[("dims", "scenario")]
    assert [combo.itemText(i) for i in range(combo.count())] == ["Low", "High"]
    # fast reads of overviews (the connection's read mode), kept by copies
    fast = layers.create({**layers.spec_of(pane.layer), "prefer": "speed"})
    QgsProject.instance().addMapLayer(fast)
    np.testing.assert_allclose(raster(fast), 2 * stage_value(0, 0))  # full resolution: the same
    pane.set_layer(fast)
    pane.add_copy()
    assert len(QgsProject.instance().mapLayers()) == 3
    assert layers.spec_of(pane.layer)["prefer"] == "speed"
    pane.close_pane()


def test_pane_groups_and_single_choices(data, tmp_path):
    lib = tmp_path / "lib"
    shutil.copytree(data / "lib", lib)
    labels = [
        {"value": "stage", "label": "Water level", "group": "Variables"},
        {"value": "depth", "label": "Depth", "group": "Variables"},
        {"value": "twice", "label": "Twice", "group": "Derived"},
    ]
    # no dataset has an "origin": its one option is "none"
    gulfo.write_library(lib, facets=[{"name": "origin"}, {"name": "variable", "labels": labels}])
    layer = layers.create({"source": str(lib)})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane()
    pane.set_layer(layer)
    facet = pane.combos[("facet", "variable")]
    assert [facet.itemText(i) for i in range(facet.count())] == ["Variables", "Water level", "Depth", "Derived", "Twice"]
    assert [facet.model().item(i).isEnabled() for i in range(facet.count())] == [False, True, True, False, True]
    assert facet.isEnabled() and facet.currentText() == "Water level"
    assert not pane.combos[("facet", "origin")].isEnabled()
    # one dataset matches: no dataset choice; stage.gulfo has two arrays to choose from
    assert ("dataset", "dataset") not in pane.combos and ("array", "array") in pane.combos
    pick(pane, "facet", "variable", "twice")
    assert layers.state_of(pane.layer)["array"]["kind"] == "analysis"
    assert pane.combos[("facet", "variable")].currentText() == "Twice"
    # the analysis has one output: no array choice
    assert ("array", "array") not in pane.combos
    pane.close_pane()


DIFFERENCE = """gulfo_analysis: 1
title: Difference
label: "Difference: From − B"
params:
  data:      {type: dataset, match: {attrs: {facets: {variable: stage}}}}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data, categorical: false}
  a:         {type: value, of: data.dimension, title: From}
  b:         {type: value, of: data.dimension}
  scale:     {type: float, default: 1, description: A factor}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - calculate: "(x[$dimension = $a] - x[$dimension = $b]) * $scale"
outputs:
  difference:
    attrs: {long_name: Difference, style: {type: stretch, colors: ["#0000ff", "#ffffff", "#ff0000"], center: 0}}
"""


def test_pane_dimension_tool(data, tmp_path):
    lib = tmp_path / "lib"
    shutil.copytree(data / "lib", lib)
    (lib / "difference.gulfo-analysis.yaml").write_text(DIFFERENCE, encoding="utf-8")
    gulfo.write_library(lib, facets=[{"name": "variable"}])
    layer = layers.create({"source": str(lib)})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane()
    errors = []
    pane.show_error = errors.append
    pane.set_layer(layer)
    # the template is a tool, not a dataset
    assert "difference" not in combo_values(pane.combos[("facet", "variable")])
    pick(pane, "facet", "variable", "stage")
    # land cover is categorical: no difference offered
    pick(pane, "array", "array", "landcover")
    assert not pane.tool_buttons
    with pytest.raises(gulfo.AnalysisError, match='array "landcover" of input "x" is not a quantity'):
        gulfo.open_library(lib).open_analysis(
            "difference", params={"data": "stage", "dimension": "source", "array": "landcover", "a": "survey", "b": "survey"}
        )
    pick(pane, "array", "array", "stage")
    assert set(pane.tool_buttons) == {"scenario", "year"}
    menu = pane.tool_buttons["year"].menu()
    assert [a.text() for a in menu.actions()] == ["Value", "Difference"]
    assert [a.isChecked() for a in menu.actions()] == [True, False]
    assert menu.actions()[0].actionGroup().isExclusive()
    pick(pane, "dims", "scenario", "high")
    pick(pane, "dims", "year", 2040)
    pane.tool_buttons["year"].menu().actions()[1].trigger()
    layer = pane.layer
    st = layers.state_of(layer)
    assert st["selection"]["tool"]["params"] == {"a": 2040, "b": 2030, "scale": 1}
    assert ("dims", "year") not in pane.combos and ("param", "a") in pane.combos
    assert set(pane.fields) == {"scale"} and pane.fields["scale"].toolTip() == "A factor"
    assert pane.form.labelForField(pane.combos[("param", "a")]).text() == "From"
    # the year row shows the template's label, and the menu its title
    assert "<i>Difference: From − B</i>" in [w.text() for w in pane.findChildren(QLabel)]
    assert layer.name() == "Stage – Stage (m) – Difference (year: 2040, 2030; Scale 1): High"
    np.testing.assert_allclose(raster(layer), stage_value(1, 1) - stage_value(1, 0))
    assert source.fill_value({"dtype": "int64", "fill_value": "-9223372036854775808"}) == -(2**63)
    assert type(layer.renderer()).__name__ == "QgsSingleBandPseudoColorRenderer"
    # the Browser panel lists no templates; the analysis editor starts from the tool's dataset
    assert "difference" not in [d["id"] for d in source.datasets({"source": str(lib)})]
    assert "dataset: stage" in analysis.context(layer)["template"]
    # swapping a and b, and scaling
    pick(pane, "param", "b", 2040)
    pick(pane, "param", "a", 2030)
    pane.fields["scale"].setValue(2)
    pane.apply_pending()
    np.testing.assert_allclose(raster(pane.layer), 2 * (stage_value(1, 0) - stage_value(1, 1)))
    # a change that keeps the rows updates them in place
    pick(pane, "param", "a", 2040)
    assert pane.combos[("param", "a")].currentText() == "2040"
    assert errors == []
    # back to one value
    pane.tool_buttons["year"].menu().actions()[0].trigger()
    st = layers.state_of(pane.layer)
    assert "tool" not in st["selection"] and ("dims", "year") in pane.combos
    assert errors == []
    pane.close_pane()


MEAN = """gulfo_analysis: 1
title: Mean
params:
  data:      {type: dataset, match: {attrs: {facets: {variable: stage}}}}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data, categorical: false}
  values:    {type: values, of: data.dimension}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - select: {$dimension: $values}
  - reduce: {dimension: $dimension, aggregate: mean}
outputs:
  mean: {}
"""


def test_pane_values_tool(data, tmp_path):
    lib = tmp_path / "lib"
    shutil.copytree(data / "lib", lib)
    (lib / "mean.gulfo-analysis.yaml").write_text(MEAN, encoding="utf-8")
    gulfo.write_library(lib, facets=[{"name": "variable"}])
    layer = layers.create({"source": str(lib)})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane()
    errors = []
    pane.show_error = errors.append
    pane.set_layer(layer)
    pick(pane, "facet", "variable", "stage")
    pick(pane, "array", "array", "stage")
    pick(pane, "dims", "scenario", "low")
    pane.tool_buttons["year"].menu().actions()[1].trigger()
    # every year, as check boxes
    w = pane.lists["values"]
    assert [w.item(i).text() for i in range(w.count())] == ["2030", "2040", "2050"]
    assert all(w.item(i).checkState() == Qt.CheckState.Checked for i in range(3))
    assert pane.layer.name().startswith("Stage – Stage (m) – Mean (year: 2030, 2040, 2050)")
    want = sum(stage_value(0, k) for k in range(3)) / 3
    np.testing.assert_allclose(raster(pane.layer), want, rtol=1e-6)
    # two of them
    w.item(1).setCheckState(Qt.CheckState.Unchecked)
    pane.apply_pending()
    assert layers.state_of(pane.layer)["selection"]["tool"]["params"]["values"] == [2030, 2050]
    np.testing.assert_allclose(raster(pane.layer), (stage_value(0, 0) + stage_value(0, 2)) / 2, rtol=1e-6)
    # the last one stays checked
    w = pane.lists["values"]
    w.item(0).setCheckState(Qt.CheckState.Unchecked)
    pane.apply_pending()
    w = pane.lists["values"]
    w.item(2).setCheckState(Qt.CheckState.Unchecked)
    assert w.item(2).checkState() == Qt.CheckState.Checked
    assert layers.state_of(pane.layer)["selection"]["tool"]["params"]["values"] == [2050]
    assert errors == []
    pane.close_pane()


def test_analysis_editor(data):
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    ctx = analysis.context(layer)
    assert ctx["base"] == str(data) and ctx["library"] is None
    assert "href: stage.gulfo" in ctx["template"] and "array: stage" in ctx["template"]
    ok = analysis.validate(ctx["template"].replace("calculate: x", "calculate: x + 1"), ctx)
    assert ok == {"ok": True, "outputs": [{"name": "result"}]}
    bad = analysis.validate(ctx["template"].replace("calculate: x", "calculate: y"), ctx)
    assert not bad["ok"] and "steps" in bad["error"]

    d = analysis.AnalysisDialog(None, layer)
    d.editor.setPlainText(ctx["template"].replace("calculate: x", "calculate: x + 1"))
    new = d.on_apply()
    assert new is not None and new.id() in QgsProject.instance().mapLayers()
    np.testing.assert_allclose(raster(new), stage_value(0, 0) + 1)  # the input's default scenario
    # reopened on the analysis layer, the editor updates it
    d2 = analysis.AnalysisDialog(None, new)
    assert d2.target is new and "x + 1" in d2.text()
    d2.editor.setPlainText(d2.text().replace("x + 1", "x + 2"))
    assert d2.on_apply() is new
    np.testing.assert_allclose(raster(new), stage_value(0, 0) + 2)
    d2.editor.setPlainText("gulfo_analysis: 1\n")
    assert d2.on_apply() is None and "color:#b00" in d2.status.text()

    lib = layers.create({"source": str(data / "lib")})
    ctx = analysis.context(lib)
    assert ctx["library"] and "dataset: stage" in ctx["template"]
    assert analysis.validate(ctx["template"], ctx)["ok"]


def test_drop_and_open(data, tmp_path):
    assert is_gulfo_location(str(data / "stage.gulfo"))
    assert is_gulfo_location(str(data / "lib"))
    assert is_gulfo_location(str(data / "twice.gulfo-analysis.yaml"))
    assert not is_gulfo_location(str(tmp_path))
    assert not is_gulfo_location(str(data / "x.tif"))


def test_plugin(data):
    from qgis.testing.mocked import get_iface

    iface = get_iface()
    plugin = GulfoPlugin(iface)
    plugin.initGui()
    assert len(plugin.actions) == 3
    plugin.open_location(str(data / "twice.gulfo-analysis.yaml"))
    (layer,) = QgsProject.instance().mapLayers().values()
    assert layer.name().startswith("Twice") and layer.providerType() == source.RASTER
    plugin.open_location(str(data / "missing.gulfo"))
    assert len(QgsProject.instance().mapLayers()) == 1
    from qgis.core import QgsApplication
    from qgis.gui import QgsGui

    assert QgsApplication.dataItemProviderRegistry().provider("Gulfo") is not None
    assert "Gulfo" in [p.name() for p in QgsGui.dataItemGuiProviderRegistry().providers()]
    plugin.unload()
    assert QgsApplication.dataItemProviderRegistry().provider("Gulfo") is None
    assert "Gulfo" not in [p.name() for p in QgsGui.dataItemGuiProviderRegistry().providers()]


def test_levels_follow_scale(data):
    layer = layers.create({"source": str(data / "cells.gulfo")})
    QgsProject.instance().addMapLayer(layer)
    ms = QgsMapSettings()
    ms.setDestinationCrs(layer.crs())
    ms.setOutputSize(QSize(6, 4))
    ms.setExtent(QgsRectangle(500000, 3290000, 503000, 3292000))  # 500 m pixels
    assert update_levels(ms) == [layer]
    lvl = layers.spec_of(layer)["level"]
    assert lvl > 0
    ms.setOutputSize(QSize(3000, 2000))  # 1 m pixels
    assert update_levels(ms) == [layer] and layers.spec_of(layer)["level"] == 0
    assert update_levels(ms) == []


def wait_for_tasks(timeout=20):
    import time

    from qgis.core import QgsApplication
    from qgis.PyQt.QtCore import QCoreApplication

    end = time.time() + timeout
    while (QgsApplication.taskManager().countActiveTasks() or loader._running) and time.time() < end:
        QCoreApplication.processEvents()
        time.sleep(0.01)
    QCoreApplication.processEvents()
    assert not loader._running


def test_pane_loads_on_tasks(data, monkeypatch):
    monkeypatch.setattr(loader, "SYNC", False)
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane()
    pane.set_layer(layer)
    # the choices follow at once; the layer when its load is done
    pick(pane, "dims", "scenario", "high")
    assert layers.spec_of(layer)["selection"]["dims"]["scenario"] == "low"  # still shown
    assert combo_values(pane.combos[("dims", "year")]) == [2030, 2040]
    # a change while loading supersedes it, starting from the selection loading
    pick(pane, "dims", "year", 2040)
    wait_for_tasks()
    assert layers.spec_of(layer)["selection"]["dims"]["scenario"] == "high"
    assert layer.name() == "Stage – Stage (m): High, 2040"
    np.testing.assert_array_equal(raster(layer), stage_value(1, 1))
    # a new layer: created on a task, added when ready
    pane.add_copy()
    assert len(QgsProject.instance().mapLayers()) == 1
    wait_for_tasks()
    assert len(QgsProject.instance().mapLayers()) == 2 and pane.layer.name() == layer.name()
    assert pane.layer is not layer and pane.layer.thread() is layer.thread()
    pane.close_pane()


def test_pane_errors_in_message_bar(data):
    from qgis.testing.mocked import get_iface

    iface = get_iface()
    pushed = []
    iface.messageBar().pushMessage = lambda title, text, level, duration: pushed.append((title, text, level))
    layer = layers.create({"source": str(data / "stage.gulfo"), "selection": {"array": "stage"}})
    QgsProject.instance().addMapLayer(layer)
    pane = DataPane(iface)
    pane.set_layer(layer)
    # a failed change shows once in QGIS's message bar, though the pane rebuilds
    pane._pending = {**layers.spec_of(layer), "source": str(data / "missing.gulfo")}
    pane.apply_pending()
    pane.rebuild()
    assert len(pushed) == 1 and pushed[0][0] == "Gulfo" and pushed[0][2] == Qgis.MessageLevel.Critical
    assert layers.spec_of(layer)["source"] == str(data / "stage.gulfo")
    # the next change shows its own errors
    pane._pending = {**layers.spec_of(layer), "source": str(data / "missing.gulfo")}
    pane.apply_pending()
    assert len(pushed) == 2
    pane.close_pane()
