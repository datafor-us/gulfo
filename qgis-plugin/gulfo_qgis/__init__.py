"""Gulfo QGIS plugin."""


def classFactory(iface):
    from .plugin import GulfoPlugin

    return GulfoPlugin(iface)
