"""Browsing Gulfo data for selection interfaces (SPEC §2.8, §8.3), such as the QGIS plugin.

A :class:`Browser` opens a library, collection index, file or analysis. :meth:`Browser.state`
takes a selection (``{"facets", "dataset", "array", "dims"}``, each optional) and returns
the choices to show, each with its options and which of them are available, the full
selection they make, and a ``read`` object that :meth:`Browser.read` reads. The logic lives
in Rust (``gulfo-browse``) so other clients share it. This module needs only NumPy.
"""

from __future__ import annotations

import json
import os

import numpy as np

from . import _gulfo

__all__ = ["Browser", "grid_info", "resolve_style"]


def _positions(p) -> np.ndarray:
    return np.ascontiguousarray(np.asarray(p, dtype=np.int64).ravel())


class Browser:
    """A browsing session. ``reader_options`` are as for :func:`gulfo.open`."""

    def __init__(self, location, reader_options=None, *, _native=None):
        self._n = _native if _native is not None else _gulfo.Browser(os.fspath(location), reader_options)

    @classmethod
    def from_analysis(cls, text: str, base, *, json_doc=False, library=None, id="analysis", reader_options=None) -> Browser:
        """A session over an analysis document's text, with paths relative to ``base`` and
        dataset ids looked up in the library at ``library``."""
        lib = None if library is None else os.fspath(library)
        return cls(None, _native=_gulfo.Browser.from_analysis(text, json_doc, os.fspath(base), lib, id, reader_options))

    @property
    def kind(self) -> str:
        """``"library"``, ``"file"``, ``"collection"`` or ``"analysis"``."""
        return self._n.kind

    @property
    def title(self) -> str:
        return self._n.title

    @property
    def location(self) -> str:
        return os.fsdecode(self._n.location)

    @property
    def library(self) -> str | None:
        lib = self._n.library
        return None if lib is None else os.fsdecode(lib)

    @property
    def served(self) -> bool:
        """Whether reads go through a Gulfo server (SERVER.md) rather than to the files."""
        return self._n.served

    def datasets(self) -> list[dict]:
        """The datasets offered, in library order: ``{id, title, kind, description?, facets}``."""
        return json.loads(self._n.datasets())

    def state(self, selection: dict | None = None) -> dict:
        """The choices for ``selection`` and what they select (``gulfo_browse::Browser::state``)."""
        return json.loads(self._n.state(json.dumps(selection or {})))

    def read(self, read: dict, spatial, level=0, prefer="exact") -> np.ndarray:
        """Read ``read`` (from :meth:`state`) at the cross product of the ``spatial``
        positions (rows and columns of a regular grid, or cell indexes) at ``level``."""
        return self._n.read(json.dumps(read), [_positions(p) for p in spatial], level, prefer)

    def read_window(self, read: dict, window, level=0, prefer="exact") -> np.ndarray:
        """Read rows ``row0:row1`` and columns ``col0:col1`` (``window``) of a regular grid."""
        r0, r1, c0, c1 = window
        return self.read(read, [np.arange(r0, r1), np.arange(c0, c1)], level, prefer)

    def is_exact(self, read: dict, level=0, prefer="exact") -> bool:
        return self._n.is_exact(json.dumps(read), level, prefer)

    def grid(self, dataset: str, array: str):
        """The native grid of an array (``grid_geometries``, ``grid_mask``, ``cells_in_bbox``...)."""
        return self._n.grid(dataset, array)

    def level_for(self, dataset: str, array: str, pixel_size: float, min_pixels=1.0) -> int:
        """The coarsest overview level whose cells are at most ``min_pixels`` screen pixels
        of ``pixel_size`` map units wide."""
        return self._n.level_for(dataset, array, float(pixel_size), float(min_pixels))

    def validate_analysis(self, text: str, base, json_doc=False) -> dict:
        """``{"ok": True, "outputs": [...]}`` or ``{"ok": False, "error": ...}``."""
        return json.loads(self._n.validate_analysis(text, json_doc, os.fspath(base)))


def grid_info(grid) -> dict:
    """A native grid's ``type``, ``crs``, ``levels``, ``shapes`` and (regular) ``transform``."""
    return json.loads(_gulfo.browse_grid_info(grid))


def resolve_style(attrs: dict) -> dict:
    """The symbology for array ``attrs`` (``categories`` or ``style``), colors as RGBA lists."""
    return json.loads(_gulfo.resolve_style(json.dumps(attrs)))
