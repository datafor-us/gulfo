"""Opening Gulfo data dropped on the map or layer list."""

from __future__ import annotations

from pathlib import Path

from qgis.gui import QgsCustomDropHandler

SUFFIXES = (".gulfo", ".gulfoc", ".gulfo-analysis.yaml", ".gulfo-analysis.yml", ".gulfo-analysis.json")


def is_gulfo_location(path: str) -> bool:
    p = Path(path)
    if p.is_dir():
        return (p / "gulfo-library.json").is_file()
    return p.name == "gulfo-library.json" or p.name.endswith(SUFFIXES)


class DropHandler(QgsCustomDropHandler):
    def __init__(self, open_location, open_spec):
        super().__init__()
        self._open = open_location
        self._open_spec = open_spec

    def customUriProviderKey(self):
        return "gulfo"

    def handleCustomUriDrop(self, uri):
        """An item dragged from the Browser panel (``browser_items.mime_uri``)."""
        from . import source

        self._open_spec(source.decode(uri.uri))

    def handleFileDrop(self, file):
        if not is_gulfo_location(file):
            return False
        self._open(file)
        return True
