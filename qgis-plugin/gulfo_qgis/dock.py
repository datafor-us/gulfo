"""The data pane: cascading dropdowns for the active Gulfo layer.

The choices come from ``gulfo.browse`` (facets, dataset, array, catalog columns, axes).
Each lists only the options the earlier choices leave available, under their groups'
headings if the labels give groups. A choice with one option is shown disabled, and the
dataset and array choices are left out when there is nothing to choose. Each change updates
the layer after a short pause, so stepping through values with the keyboard or a slider
stays smooth.

A dimension row whose dataset has dimension tools (ANALYSIS §8.4) gets a menu of them: picking
one shows the tool's result instead, with its parameters (such as the two values a
difference compares) on rows below.
"""

from __future__ import annotations

import json

from qgis.core import Qgis, QgsMessageLog, QgsProject
from qgis.gui import QgsDockWidget
from qgis.PyQt.QtCore import Qt, QTimer
from qgis.PyQt.QtGui import QStandardItem

try:  # Qt 6
    from qgis.PyQt.QtGui import QActionGroup
except ImportError:  # Qt 5 (QGIS LTR)
    from qgis.PyQt.QtWidgets import QActionGroup
from qgis.PyQt.QtWidgets import (
    QApplication,
    QCheckBox,
    QComboBox,
    QDoubleSpinBox,
    QFormLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QListWidget,
    QListWidgetItem,
    QMenu,
    QPushButton,
    QScrollArea,
    QSlider,
    QSpinBox,
    QToolButton,
    QVBoxLayout,
    QWidget,
)

from . import layers, loader, source

DEBOUNCE_MS = 150
SLIDER_MIN_OPTIONS = 6


# what "Copy Map URL" offers, with their keys in a state's ``maps``
MAP_URLS = [("WMS", "wms"), ("XYZ Tiles", "xyz"), ("TileJSON", "tilejson"), ("Image (PNG)", "image")]


class DataPane(QgsDockWidget):
    def __init__(self, iface=None, parent=None):
        super().__init__("Gulfo Data", parent)
        self.setObjectName("GulfoDataPane")
        self.iface = iface
        self.layer = None
        self._pending = None
        self._error_shown = False  # for the current change (show_error)
        self._loads = {}  # layer id -> (token, spec) of the load in flight for it (``loader``)
        self._token = 0
        self._building = False
        self._timer = QTimer(self)
        self._timer.setSingleShot(True)
        self._timer.setInterval(DEBOUNCE_MS)
        self._timer.timeout.connect(self.apply_pending)

        body = QWidget()
        outer = QVBoxLayout(body)
        self.title = QLabel()
        self.title.setWordWrap(True)
        self.title.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        outer.addWidget(self.title)
        self.form_host = QWidget()
        self.form = QFormLayout(self.form_host)
        self.form.setContentsMargins(0, 0, 0, 0)
        outer.addWidget(self.form_host)

        self.symbology = QCheckBox("Update symbology")
        self.symbology.setToolTip("Restyle the layer from the data's metadata when the selection changes")
        self.symbology.toggled.connect(self._symbology_toggled)
        outer.addWidget(self.symbology)

        self.badge = QLabel()
        self.badge.setWordWrap(True)
        outer.addWidget(self.badge)

        buttons = QHBoxLayout()
        self.add_button = QPushButton("Add as New Layer")
        self.add_button.setToolTip("Add another layer with this selection, to compare it with others")
        self.add_button.clicked.connect(self.add_copy)
        buttons.addWidget(self.add_button)
        self.analysis_button = QPushButton("Analysis…")
        self.analysis_button.setToolTip("Write an analysis of this source, or edit this layer's")
        self.analysis_button.clicked.connect(self.edit_analysis)
        buttons.addWidget(self.analysis_button)
        self.url_button = QToolButton()
        self.url_button.setText("Copy Map URL")
        self.url_button.setPopupMode(QToolButton.ToolButtonPopupMode.InstantPopup)
        menu = QMenu(self.url_button)
        for name, key in MAP_URLS:
            menu.addAction(name).triggered.connect(lambda _on, k=key: self.copy_url(k))
        self.url_button.setMenu(menu)
        buttons.addWidget(self.url_button)
        outer.addLayout(buttons)
        outer.addStretch(1)

        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setWidget(body)
        self.setWidget(scroll)
        self.combos: dict[tuple[str, str], QComboBox] = {}
        self.fields: dict[str, QWidget] = {}  # literal tool parameters without choices
        self.lists: dict[str, QListWidget] = {}  # tool parameters that take several values
        self.tool_buttons: dict[str, QToolButton] = {}
        self._signature = None

        if iface is not None:
            iface.currentLayerChanged.connect(self.set_layer)
        QgsProject.instance().layerWillBeRemoved.connect(self._layer_removed)
        self.set_layer(iface.activeLayer() if iface is not None else None)

    def close_pane(self):
        self._timer.stop()
        if self.iface is not None:
            try:
                self.iface.currentLayerChanged.disconnect(self.set_layer)
            except TypeError:
                pass
        try:
            QgsProject.instance().layerWillBeRemoved.disconnect(self._layer_removed)
        except TypeError:
            pass

    # --- binding to a layer ------------------------------------------------------------

    def _layer_removed(self, layer_id):
        if self.layer is not None and not _deleted(self.layer) and self.layer.id() == layer_id:
            self.set_layer(None)

    def set_layer(self, layer):
        self.apply_pending()
        self.layer = layer if layers.is_gulfo(layer) else None
        self._error_shown = False
        self.rebuild()

    def rebuild(self):
        """Rebuild the controls from the layer's state."""
        self._building = True
        try:
            enabled = self.layer is not None
            for w in (self.symbology, self.add_button):
                w.setEnabled(enabled)
            self._offer_urls(None)
            self.badge.clear()
            if not enabled:
                self._clear()
                self.title.setText("Select a Gulfo layer, or open Gulfo data from the Gulfo menu.")
                return
            spec = self._loading(self.layer) or layers.spec_of(self.layer)
            st = source.state(spec)
            b = source.browser(spec)
            self.title.setText(f"<b>{_esc(b.title)}</b><br><small>{_esc(b.location or 'analysis')}</small>")
            shown = [v for v in map(visible, st["choices"]) if v is not None]
            sig = [(c["stage"], c["key"], c.get("tool"), [json.dumps(o["value"]) for o in c.get("options") or []]) for c in shown]
            if sig == self._signature:
                for c in shown:  # same choices: update in place (keeps a slider being dragged)
                    self._update_choice(c)
            else:
                self._clear()
                for c in shown:
                    self._add_choice(c)
                self._signature = sig
            self.symbology.setChecked(layers.update_symbology(self.layer))
            self._update_badge(spec, st)
            self._offer_urls(st)
            if st.get("error"):
                self.show_error(st["error"])
        except Exception as e:  # noqa: BLE001 - shown to the user
            self.show_error(f"Cannot read this layer's source: {e}")
        finally:
            self._building = False

    def _clear(self):
        self.combos = {}
        self.fields = {}
        self.lists = {}
        self.tool_buttons = {}
        self._signature = None
        while self.form.rowCount():
            self.form.removeRow(0)

    def _add_choice(self, c):
        if c["stage"] == "param" and c.get("options") is None:
            return self._add_field(c)
        if c.get("multiple"):
            return self._add_list(c)
        if c.get("tool"):  # the tool's parameters, on the rows below, stand in for the value
            tool = next((t for t in c.get("tools") or [] if t["id"] == c["tool"]), {"title": c["tool"]})
            # the template's label (e.g. "Difference: A − B") names the row; the menu uses its title
            name = QLabel(f"<i>{_esc(tool.get('label') or tool['title'])}</i>")
            if tool.get("description"):
                name.setToolTip(tool["description"])
            self.form.addRow(QLabel(c.get("long_name") or c["key"]), self._with_tools(name, c))
            return
        combo = QComboBox()
        combo.setSizeAdjustPolicy(QComboBox.SizeAdjustPolicy.AdjustToMinimumContentsLengthWithIcon)
        current = -1
        group = None
        for o in c["options"]:
            if o.get("group") is not None and o["group"] != group:
                group = o["group"]
                _add_heading(combo, str(group))
            combo.addItem(str(o["label"]), json.dumps(o["value"]))
            i = combo.count() - 1
            if o.get("description"):
                combo.setItemData(i, o["description"], Qt.ItemDataRole.ToolTipRole)
            if json.dumps(o["value"]) == json.dumps(c["value"]):
                current = i
        combo.setCurrentIndex(current)
        combo.setEnabled(len(c["options"]) > 1)
        tip = c.get("description") or ""
        if c.get("units"):
            tip = f"{tip} ({c['units']})".strip()
        label = QLabel(c.get("long_name") or c["key"])
        if c["stage"] == "param":
            label.setIndent(12)
        if tip:
            label.setToolTip(tip)
            combo.setToolTip(tip)
        stage, key = c["stage"], c["key"]
        combo.currentIndexChanged.connect(lambda i, s=stage, k=key, cb=combo: self._changed(s, k, cb))
        self.combos[(stage, key)] = combo
        if c.get("sorted") and group is None and len(c["options"]) >= SLIDER_MIN_OPTIONS:
            slider = QSlider(Qt.Orientation.Horizontal)
            slider.setRange(0, len(c["options"]) - 1)
            slider.setValue(max(0, current))
            slider.valueChanged.connect(combo.setCurrentIndex)
            combo.currentIndexChanged.connect(slider.setValue)
            host = QWidget()
            col = QVBoxLayout(host)
            col.setContentsMargins(0, 0, 0, 0)
            col.addWidget(combo)
            col.addWidget(slider)
            self.form.addRow(label, self._with_tools(host, c))
        else:
            self.form.addRow(label, self._with_tools(combo, c))

    def _with_tools(self, widget, c):
        """``widget``, with a menu of the row's dimension tools beside it if it has any."""
        if not c.get("tools") or (not c.get("tool") and len(c["options"]) < 2):
            return widget
        button = QToolButton()
        button.setText("ƒ")
        button.setToolTip("Show a tool's result along this dimension instead of one value")
        button.setPopupMode(QToolButton.ToolButtonPopupMode.InstantPopup)
        menu = QMenu(button)
        group = QActionGroup(menu)  # exclusive: shown as radio buttons
        group.setExclusive(True)
        for tool in [None, *c["tools"]]:
            act = menu.addAction("Value" if tool is None else tool["title"])
            act.setCheckable(True)
            group.addAction(act)
            act.setChecked((tool and tool["id"]) == c.get("tool") or (tool is None and not c.get("tool")))
            if tool and tool.get("description"):
                act.setToolTip(tool["description"])
            act.triggered.connect(lambda _on, k=c["key"], t=tool and tool["id"]: self._tool_changed(k, t))
        button.setMenu(menu)
        self.tool_buttons[c["key"]] = button
        host = QWidget()
        row = QHBoxLayout(host)
        row.setContentsMargins(0, 0, 0, 0)
        row.addWidget(widget, 1)
        row.addWidget(button)
        return host

    def _add_field(self, c):
        """An input for a literal tool parameter without choices."""
        kind, key, v = c.get("kind"), c["key"], c["value"]
        if kind == "bool":
            w = QCheckBox()
            w.setChecked(bool(v))
            w.toggled.connect(lambda on, k=key: self._param_changed(k, bool(on)))
        elif kind in ("int", "float"):
            w = QSpinBox() if kind == "int" else QDoubleSpinBox()
            if kind == "float":
                w.setDecimals(6)
            big = 2**31 - 1 if kind == "int" else 1e300
            w.setRange(c.get("min", -big), c.get("max", big))
            w.setValue(v)
            w.setKeyboardTracking(False)
            w.valueChanged.connect(lambda x, k=key: self._param_changed(k, x))
        else:
            w = QLineEdit(str(v))
            w.editingFinished.connect(lambda k=key, e=w: self._param_changed(k, e.text()))
        self.fields[key] = w
        label = QLabel(c.get("long_name") or key)
        label.setIndent(12)
        if c.get("description"):
            label.setToolTip(c["description"])
            w.setToolTip(c["description"])
        self.form.addRow(label, w)

    def _add_list(self, c):
        """Check boxes for a tool parameter that takes several values of the dimension."""
        w = QListWidget()
        chosen = {json.dumps(v) for v in c["value"]}
        for o in c["options"]:
            item = QListWidgetItem(str(o["label"]))
            item.setData(Qt.ItemDataRole.UserRole, json.dumps(o["value"]))
            flags = Qt.ItemFlag.ItemIsUserCheckable
            if o.get("available") is not False:
                flags |= Qt.ItemFlag.ItemIsEnabled
            item.setFlags(flags)
            item.setCheckState(Qt.CheckState.Checked if json.dumps(o["value"]) in chosen else Qt.CheckState.Unchecked)
            if o.get("description"):
                item.setToolTip(o["description"])
            w.addItem(item)
        rows = min(len(c["options"]), 6)
        w.setFixedHeight(w.sizeHintForRow(0) * rows + 2 * w.frameWidth() + 2)
        key = c["key"]
        w.itemChanged.connect(lambda item, k=key, lw=w: self._list_changed(k, lw, item))
        self.lists[key] = w
        label = QLabel(c.get("long_name") or key)
        label.setIndent(12)
        if c.get("description"):
            label.setToolTip(c["description"])
            w.setToolTip(c["description"])
        self.form.addRow(label, w)

    def _list_changed(self, key, w, item):
        if self._building:
            return
        values = [
            json.loads(w.item(i).data(Qt.ItemDataRole.UserRole))
            for i in range(w.count())
            if w.item(i).checkState() == Qt.CheckState.Checked
        ]
        if not values:  # at least one value: the last one stays checked
            w.blockSignals(True)
            item.setCheckState(Qt.CheckState.Checked)
            w.blockSignals(False)
            return
        self._param_changed(key, values)

    def _update_choice(self, c):
        if c["key"] in self.fields and c["stage"] == "param":
            return  # the field holds what was typed
        if c["key"] in self.lists and c["stage"] == "param":
            w, chosen = self.lists[c["key"]], {json.dumps(v) for v in c["value"]}
            w.blockSignals(True)
            try:
                for i in range(w.count()):
                    on = w.item(i).data(Qt.ItemDataRole.UserRole) in chosen
                    w.item(i).setCheckState(Qt.CheckState.Checked if on else Qt.CheckState.Unchecked)
            finally:
                w.blockSignals(False)
            return
        if c.get("tool"):
            return  # the tool's row has no value of its own
        combo = self.combos[(c["stage"], c["key"])]
        i = combo.findData(json.dumps(c["value"]))
        if i >= 0 and combo.currentIndex() != i:
            combo.setCurrentIndex(i)

    # --- changes -----------------------------------------------------------------------

    def _changed(self, stage, key, combo):
        if self._building or self.layer is None or combo.currentIndex() < 0 or combo.currentData() is None:
            return
        value = json.loads(combo.currentData())
        base = self._base()
        self._pending = source.select(base, stage, key, value)
        self._timer.start()

    def _param_changed(self, key, value):
        if self._building or self.layer is None:
            return
        base = self._base()
        self._pending = source.select(base, "param", key, value)
        self._timer.start()

    def _tool_changed(self, dimension, tool):
        if self.layer is None:
            return
        base = self._base()
        self._pending = source.select_tool(base, dimension, tool)
        self.apply_pending()

    def _symbology_toggled(self, on):
        if self._building or self.layer is None:
            return
        layers.set_update_symbology(self.layer, on)
        if on:
            from . import symbology

            st = layers.state_of(self.layer)
            symbology.apply(self.layer, st["style"], st["display"])

    def _loading(self, layer):
        """The spec being loaded for ``layer``, if a load is in flight."""
        load = self._loads.get(layer.id()) if layer is not None and not _deleted(layer) else None
        return load and load[1]

    def _view(self):
        """The map settings layers are drawn with, if there's a map."""
        return self.iface.mapCanvas().mapSettings() if self.iface is not None else None

    def _base(self):
        """The current layer's spec, with the changes waiting or loading."""
        return self._pending or self._loading(self.layer) or layers.spec_of(self.layer)

    def apply_pending(self):
        """Apply a waiting change (the debounce timer calls this). The new source loads on a
        task (``loader``) and is applied to the layer when it's ready; a later change to the
        same layer supersedes it. The choices update at once."""
        self._timer.stop()
        spec, self._pending = self._pending, None
        if spec is None or self.layer is None or _deleted(self.layer):
            return
        layer, lid = self.layer, self.layer.id()
        self._token += 1
        token = self._token
        self._loads[lid] = (token, spec)
        self._error_shown = False
        self.rebuild()

        def done(prepared, error):
            if self._loads.get(lid, (None,))[0] != token:
                return  # superseded
            del self._loads[lid]
            if _deleted(self) or _deleted(layer) or QgsProject.instance().mapLayer(lid) is None:
                return
            current = layer is self.layer
            try:
                if error is not None:
                    raise error
                new = layers.adopt(layer, prepared)
            except Exception as e:  # noqa: BLE001 - shown to the user
                self.show_error(f"{layer.name()}: {e}")
                if current:
                    self.rebuild()
                return
            if not current:
                return
            if new is not self.layer:
                self.layer = new
                if self.iface is not None:
                    self.iface.setActiveLayer(new)
            self.rebuild()

        loader.load(f"Loading {layer.name()}", spec, done, layers.update_symbology(layer), self._view())

    def _update_badge(self, spec, st):
        arr = st.get("array") or {}
        if arr.get("kind") != "analysis" or not arr.get("levels"):
            return
        if not source.is_exact(spec, st, 1):
            self.badge.setText(
                "<i>Overviews are approximate in the Fast read mode (set in the connection); full-resolution views are exact.</i>"
            )

    def show_error(self, text):
        """Show an error in QGIS's message bar (the message log without one): the first for
        each change, since the pane rebuilds and loads for it, and both may fail."""
        if self._error_shown:
            return
        self._error_shown = True
        if self.iface is not None:
            self.iface.messageBar().pushMessage("Gulfo", text, Qgis.MessageLevel.Critical, 10)
        else:
            QgsMessageLog.logMessage(text, "Gulfo", Qgis.MessageLevel.Critical)

    # --- actions -----------------------------------------------------------------------

    def add_copy(self):
        if self.layer is None:
            return
        self.apply_pending()

        def done(layer, error):
            if _deleted(self):
                return
            if error is not None:
                self._error_shown = False  # a new action
                self.show_error(str(error))
                return
            QgsProject.instance().addMapLayer(layer)
            if self.iface is not None:
                self.iface.setActiveLayer(layer)
            else:
                self.set_layer(layer)

        loader.load(f"Loading {self.layer.name()}", self._base(), done, layers.update_symbology(self.layer), self._view())

    def _offer_urls(self, st):
        """Offer the URLs of maps of the state ``st``, if a Gulfo server draws them."""
        self._urls = (st or {}).get("maps") or {}
        self.url_button.setEnabled(bool(self._urls))
        self.url_button.setToolTip(
            "Copy a URL that shows this selection in other map software, drawn by the Gulfo server"
            if self._urls
            else "Only for library data that a Gulfo server serves"
        )

    def copy_url(self, kind):
        """Copy the URL of ``kind`` (``MAP_URLS``) of the selection shown."""
        self.apply_pending()
        url = self._urls.get(kind)
        if url:
            QApplication.clipboard().setText(url)

    def edit_analysis(self):
        from .analysis import AnalysisDialog

        self.apply_pending()
        d = AnalysisDialog(self, self.layer)
        d.layer_ready.connect(self._analysis_layer)
        d.show()
        self._analysis_dialog = d

    def _analysis_layer(self, layer):
        if self.iface is not None:
            self.iface.setActiveLayer(layer)
        else:
            self.set_layer(layer)


def visible(c: dict) -> dict | None:
    """Choice ``c`` as the pane shows it: its available options (and the chosen one), or
    None for a dataset or array choice with nothing to choose."""
    if c.get("options") is None:
        return c
    chosen = json.dumps(c["value"])
    opts = [o for o in c["options"] if o.get("available", True) or json.dumps(o["value"]) == chosen]
    if c["stage"] in ("dataset", "array") and len(opts) < 2:
        return None
    return {**c, "options": opts}


def _add_heading(combo, text):
    """A group heading in ``combo``: bold, and neither selectable nor enabled."""
    item = QStandardItem(text)
    item.setFlags(Qt.ItemFlag.NoItemFlags)
    font = item.font()
    font.setBold(True)
    item.setFont(font)
    combo.model().appendRow(item)


def _deleted(obj) -> bool:
    from qgis.PyQt import sip

    try:
        return sip.isdeleted(obj)
    except TypeError:
        return False


def _esc(s) -> str:
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
