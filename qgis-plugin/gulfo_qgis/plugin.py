"""The plugin: providers, menu and toolbar actions, the data pane, drag and drop, and
overview levels of vector layers that follow the map scale. (Raster layers choose their
level for each block they read.)"""

from __future__ import annotations

from pathlib import Path

from qgis.core import (
    Qgis,
    QgsApplication,
    QgsMessageLog,
    QgsProject,
    QgsProviderRegistry,
)
from qgis.gui import QgsGui
from qgis.PyQt.QtCore import Qt, QTimer
from qgis.PyQt.QtGui import QIcon
from qgis.PyQt.QtWidgets import QAction

from . import browser_items, connections, layers, loader, raster_provider, source, vector_provider

MENU = "&Gulfo"
_registered = False


def register_providers() -> None:
    """Register the Gulfo raster and vector providers (once per process; QGIS cannot
    unregister a provider, so they stay registered when the plugin unloads)."""
    global _registered
    if _registered:
        return
    reg = QgsProviderRegistry.instance()
    for key, md in ((source.RASTER, raster_provider.metadata), (source.VECTOR, vector_provider.metadata)):
        if reg.providerMetadata(key) is None:
            reg.registerProvider(md())
    _registered = True


def update_levels(map_settings, project=None) -> list:
    """Set each Gulfo vector layer's overview level for ``map_settings``; the changed layers."""
    changed = []
    for layer in (project or QgsProject.instance()).mapLayers().values():
        if layer.providerType() != source.VECTOR or not layer.isValid():
            continue
        try:
            if layers.set_level(layer, layers.level_for(layer, layers.units_per_pixel(layer, map_settings))):
                changed.append(layer)
        except Exception as e:  # noqa: BLE001 - one bad layer must not stop the others
            QgsMessageLog.logMessage(f"choosing a level for {layer.name()}: {e}", "Gulfo", Qgis.MessageLevel.Warning)
    return changed


class GulfoPlugin:
    def __init__(self, iface):
        self.iface = iface
        self.actions = []
        self.dock = None
        self.drop_handler = None
        self.item_provider = None
        self.item_gui_provider = None
        self._level_timer = None

    def initGui(self):
        register_providers()
        from .dock import DataPane
        from .drop import DropHandler

        icon = QIcon(str(Path(__file__).with_name("icon.svg")))
        self.dock = DataPane(self.iface)
        self.iface.addDockWidget(Qt.DockWidgetArea.RightDockWidgetArea, self.dock)
        self.dock.hide()
        for text, slot, tool in (
            ("Open Gulfo Data…", self.open_data, True),
            ("Gulfo Analysis…", self.new_analysis, False),
            ("Gulfo Data Pane", self.toggle_pane, False),
        ):
            a = QAction(icon, text, self.iface.mainWindow())
            a.triggered.connect(slot)
            self.iface.addPluginToMenu(MENU, a)
            if tool:
                self.iface.addToolBarIcon(a)
            self.actions.append(a)
        self.drop_handler = DropHandler(self.open_location, self.open_spec)
        self.iface.registerCustomDropHandler(self.drop_handler)
        self.item_provider = browser_items.ItemProvider()
        QgsApplication.dataItemProviderRegistry().addProvider(self.item_provider)
        self.item_gui_provider = browser_items.GuiProvider(self.open_spec, self.edit_connection, self.item_provider)
        QgsGui.dataItemGuiProviderRegistry().addProvider(self.item_gui_provider)
        self._level_timer = QTimer()
        self._level_timer.setSingleShot(True)
        self._level_timer.setInterval(200)
        self._level_timer.timeout.connect(self._update_levels)
        self.iface.mapCanvas().extentsChanged.connect(self._level_timer.start)

    def unload(self):
        for a in self.actions:
            self.iface.removePluginMenu(MENU, a)
            self.iface.removeToolBarIcon(a)
        self.actions = []
        if self._level_timer is not None:
            self.iface.mapCanvas().extentsChanged.disconnect(self._level_timer.start)
            self._level_timer.stop()
            self._level_timer = None
        if self.drop_handler is not None:
            self.iface.unregisterCustomDropHandler(self.drop_handler)
            self.drop_handler = None
        if self.item_gui_provider is not None:
            QgsGui.dataItemGuiProviderRegistry().removeProvider(self.item_gui_provider)
            self.item_gui_provider = None
        if self.item_provider is not None:
            QgsApplication.dataItemProviderRegistry().removeProvider(self.item_provider)
            self.item_provider = None
        if self.dock is not None:
            self.dock.close_pane()
            self.iface.removeDockWidget(self.dock)
            self.dock.deleteLater()
            self.dock = None

    def _update_levels(self):
        update_levels(self.iface.mapCanvas().mapSettings())

    def edit_connection(self, conn: dict | None = None, named: bool = True) -> dict | None:
        """The connection set in the connection dialog (``connection_dialog``), or None."""
        from .connection_dialog import ConnectionDialog

        d = ConnectionDialog(self.iface.mainWindow(), conn, named)
        return d.connection() if d.exec() else None

    def open_data(self):
        conn = self.edit_connection(named=False)
        if conn:
            self.open_spec(connections.spec_for(conn))

    def open_location(self, location: str) -> None:
        """Add a layer for a library, collection, file or analysis and show the data pane."""
        self.open_spec({"source": location})

    def open_spec(self, spec: dict) -> None:
        """Add a layer for a source (``source`` module) and show the data pane. The layer
        loads on a task (``loader``); a failure is shown in the message bar."""
        where = spec.get("source") or "the analysis"

        def done(layer, error):
            if error is not None:
                self.iface.messageBar().pushMessage("Gulfo", f"Cannot open {where}: {error}", Qgis.MessageLevel.Critical, 10)
                return
            QgsProject.instance().addMapLayer(layer)
            self.iface.setActiveLayer(layer)
            self.dock.show()
            self.dock.raise_()

        loader.load(f"Opening {where.rsplit('/', 1)[-1]}", spec, done, view=self.iface.mapCanvas().mapSettings())

    def new_analysis(self):
        self.dock.show()
        self.dock.edit_analysis()

    def toggle_pane(self):
        self.dock.setVisible(not self.dock.isVisible())
