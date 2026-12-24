"""Gulfo data in the QGIS Browser panel.

- A **Gulfo** root lists connections (``connections``): libraries, collection indexes,
  files and analyses, by path or URL, with how to read them (the way to reach remote data
  from the Browser panel). Its context menu has New Connection…, and a connection's has
  Edit Connection… and Remove Connection….
- In folders, Gulfo files and analyses show as items, and folders holding a
  ``gulfo-library.json`` show as libraries.
- A library expands to its datasets.

Double-clicking an item, or dragging it onto the map, adds a layer and shows the data pane.
"""

from __future__ import annotations

from pathlib import Path

from qgis.core import (
    Qgis,
    QgsDataCollectionItem,
    QgsDataItemProvider,
    QgsErrorItem,
    QgsMimeDataUtils,
)
from qgis.gui import QgsDataItemGuiProvider
from qgis.PyQt import sip
from qgis.PyQt.QtGui import QIcon
from qgis.PyQt.QtWidgets import QAction, QMessageBox

from . import connections, network, source
from .connections import display_name
from .drop import is_gulfo_location

KEY = "gulfo"
ROOT_PATH = "gulfo:"
ICON = str(Path(__file__).with_name("icon.svg"))
_Cap = Qgis.BrowserItemCapability


def is_library(location: str) -> bool:
    if network.is_url(location):
        return location.endswith(("/", "gulfo-library.json"))
    p = Path(location)
    return p.name == "gulfo-library.json" or (p / "gulfo-library.json").is_file()


def mime_uri(spec: dict, name: str):
    """A drag-and-drop URI that the plugin's drop handler opens (``handleCustomUriDrop``)."""
    u = QgsMimeDataUtils.Uri()
    u.layerType = "custom"
    u.providerKey = KEY
    u.name = name
    u.uri = source.encode(spec)
    return u


class _Item(QgsDataCollectionItem):
    """A Gulfo item that opens ``spec`` (``gulfo_spec``) when double-clicked or dropped."""

    def __init__(self, parent, name, path, spec, fertile):
        super().__init__(parent, name, path, KEY)
        self.gulfo_spec = spec
        self.setIcon(QIcon(ICON))
        if not fertile:
            self.setCapabilitiesV2(_Cap.Fast)
            self.setState(Qgis.BrowserItemState.Populated)

    def hasDragEnabled(self):
        return True

    def mimeUris(self):
        return [mime_uri(self.gulfo_spec, self.name())]


SERVED = "Read through a Gulfo server"
FILES = "Reads the files"


class LocationItem(_Item):
    """A library, collection index, file or analysis (in a folder, or a saved connection
    ``conn``); a library lists its datasets."""

    def __init__(self, parent, location: str, path: str | None = None, conn: dict | None = None):
        self.location = location
        self.conn = conn
        spec = connections.spec_for(conn) if conn else {"source": location}
        name = conn["name"] if conn else display_name(location)
        super().__init__(parent, name, path or location, spec, is_library(location))
        self.setToolTip(location)
        if path is None:  # an item in a folder
            self.setCapabilitiesV2(self.capabilities2() | _Cap.ItemRepresentsFile)

    def createChildren(self):
        if not is_library(self.location):
            return []
        try:
            found = source.datasets(self.gulfo_spec)
            served = source.browser(self.gulfo_spec).served
        except Exception as e:  # noqa: BLE001 - shown in the Browser panel
            return [QgsErrorItem(self, str(e), self.path() + "/error")]
        self.setToolTip(f"{self.location}\n{SERVED if served else FILES}")
        return [DatasetItem(self, d) for d in found]


class DatasetItem(_Item):
    """A library dataset: opens the library with it selected."""

    def __init__(self, parent: LocationItem, record: dict):
        spec = {**parent.gulfo_spec, "selection": {"dataset": record["id"]}}
        super().__init__(parent, record.get("title") or record["id"], f"{parent.path()}/{record['id']}", spec, False)
        tip = [f"{record['id']} ({record.get('kind', 'file')})"]
        if record.get("description"):
            tip.append(record["description"])
        tip += [f"{k}: {v}" for k, v in (record.get("facets") or {}).items()]
        self.setToolTip("\n".join(tip))


class RootItem(QgsDataCollectionItem):
    """The connections."""

    def __init__(self):
        super().__init__(None, "Gulfo", ROOT_PATH, KEY)
        self.setIcon(QIcon(ICON))
        self.setCapabilitiesV2(_Cap.Fast | _Cap.Fertile)

    def createChildren(self):
        return [LocationItem(self, c["location"], f"{ROOT_PATH}{c['name']}", conn=c) for c in connections.saved()]


class ItemProvider(QgsDataItemProvider):
    """Creates the Gulfo root and the items for Gulfo files and libraries in folders."""

    def __init__(self):
        super().__init__()
        self.roots = []

    def name(self):
        return "Gulfo"

    def dataProviderKey(self):
        return KEY

    def capabilities(self):
        c = Qgis.DataItemProviderCapability
        return c.Files | c.Directories | c.NetworkSources

    def handlesDirectoryPath(self, path):
        return (Path(path) / "gulfo-library.json").is_file()

    def createDataItem(self, path, parentItem):
        if not path:
            root = RootItem()
            self.roots = [r for r in self.roots if not _deleted(r)] + [root]
            return root
        if not is_gulfo_location(path) or Path(path).name == "gulfo-library.json":
            return None  # a library's JSON shows as its folder
        return LocationItem(parentItem, path)

    def refresh_roots(self):
        for r in self.roots:
            if not _deleted(r):
                r.refresh()


def _deleted(obj) -> bool:
    return sip.isdeleted(obj)


class GuiProvider(QgsDataItemGuiProvider):
    """Double-click and context menu actions for Gulfo items. ``edit_connection(conn)``
    shows the connection dialog for ``conn`` (a dict of starting values; with a ``name``,
    the connection to edit) and returns the connection set, or None."""

    def __init__(self, open_spec, edit_connection, item_provider):
        super().__init__()
        self._open = open_spec
        self._edit = edit_connection
        self._items = item_provider

    def name(self):
        return "Gulfo"

    def handleDoubleClick(self, item, context):
        spec = getattr(item, "gulfo_spec", None)
        if spec is None:
            return False
        self._open(spec)
        return True

    def populateContextMenu(self, item, menu, selectedItems, context):
        def add(text, slot):
            a = QAction(text, menu)
            a.triggered.connect(slot)
            menu.addAction(a)

        if isinstance(item, RootItem):
            add("New Connection…", lambda: self.new_connection())
            return
        spec = getattr(item, "gulfo_spec", None)
        if spec is None:
            return
        add("Add Layer", lambda: self._open(spec))
        if isinstance(item, LocationItem):
            menu.addSeparator()
            if item.conn:
                add("Edit Connection…", lambda: self.edit_connection(item.conn["name"]))
                add("Remove Connection…", lambda: self.remove_connection(item.conn["name"]))
            else:
                add("New Gulfo Connection…", lambda: self.new_connection(item.location))

    def new_connection(self, location: str = ""):
        conn = self._edit({"location": location} if location else None)
        if conn:
            connections.save(conn)
            self._items.refresh_roots()

    def edit_connection(self, name: str):
        old = connections.get(name)
        if old is None:
            return
        conn = self._edit(old)
        if conn:
            connections.save(conn, replacing=name)
            source.forget()  # sessions read with the old options
            self._items.refresh_roots()

    def remove_connection(self, name: str):
        if self.confirm("Remove Connection", f"Remove the Gulfo connection {name!r}?"):
            connections.remove(name)
            self._items.refresh_roots()

    def confirm(self, title: str, text: str) -> bool:
        b = QMessageBox.StandardButton
        return QMessageBox.question(None, title, text, b.Yes | b.No, b.No) == b.Yes
