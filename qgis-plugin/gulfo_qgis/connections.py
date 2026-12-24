"""Gulfo connections: named locations with how to read them, saved in the QGIS settings.

A connection is a dict:

- ``name``: shown in the Browser panel;
- ``location``: a library, collection index, file or analysis path or URL;
- ``authcfg``: the id of a QGIS authentication configuration for a URL ("" for none);
- ``prefer``: ``"exact"`` or ``"speed"`` reads of analysis overviews (``source``);
- ``client``: ``"qgis"`` to read URLs with QGIS's network stack, or ``"gulfo"`` for
  Gulfo's own HTTP client (faster, but without QGIS authentication or SSL settings);
- ``direct``: read the files of a library a Gulfo server serves with range requests,
  instead of asking the server for the values (SERVER.md).

A layer opened from a connection carries its options (not its name) in its source.
"""

from __future__ import annotations

import json

from qgis.core import QgsSettings

KEY = "gulfo/connections"
DEFAULTS = {"authcfg": "", "prefer": "exact", "client": "qgis", "direct": False}


def normalized(conn: dict) -> dict:
    out = {**DEFAULTS, **{k: v for k, v in conn.items() if v is not None}}
    return {k: out[k] for k in ("name", "location", *DEFAULTS) if k in out}


def saved() -> list[dict]:
    try:
        found = json.loads(QgsSettings().value(KEY, "[]") or "[]")
    except (TypeError, ValueError):
        return []
    return [normalized(c) for c in found if isinstance(c, dict) and c.get("name") and c.get("location")]


def get(name: str) -> dict | None:
    return next((c for c in saved() if c["name"] == name), None)


def names() -> list[str]:
    return [c["name"] for c in saved()]


def save(conn: dict, replacing: str | None = None) -> None:
    """Save ``conn``, in place of the connection named ``replacing`` (or its own name)."""
    conn = normalized(conn)
    old = saved()
    at = next((i for i, c in enumerate(old) if c["name"] in (replacing, conn["name"])), len(old))
    rest = [c for c in old if c["name"] not in (replacing, conn["name"])]
    rest.insert(min(at, len(rest)), conn)
    QgsSettings().setValue(KEY, json.dumps(rest))


def remove(name: str) -> None:
    QgsSettings().setValue(KEY, json.dumps([c for c in saved() if c["name"] != name]))


def display_name(location: str) -> str:
    """The last path segment of a location (a library's folder for ``gulfo-library.json``)."""
    parts = [x for x in location.rstrip("/").replace("\\", "/").split("/") if x]
    if len(parts) > 1 and parts[-1] == "gulfo-library.json":
        parts.pop()
    return parts[-1] if parts else location


def spec_options(conn: dict) -> dict:
    """The layer source keys for a connection's options (defaults left out)."""
    return {k: conn[k] for k in DEFAULTS if conn.get(k) and conn[k] != DEFAULTS[k]}


def spec_for(conn: dict) -> dict:
    return {"source": conn["location"], **spec_options(conn)}
