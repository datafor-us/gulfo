"""Layer sources: what a Gulfo layer shows, encoded in its data source URI.

A source is a dict, stored as compact JSON in the layer's URI so projects reopen it:

- ``source``: a library, collection index, file or analysis path or URL; or
- ``analysis``: ``{"text", "base", "library", "json"}`` for an analysis written in the
  plugin, with ``base`` the directory relative paths resolve against;
- ``selection``: ``{"facets", "dataset", "array", "dims"}`` (``gulfo.browse``);
- ``prefer``: ``"exact"`` (default) or ``"speed"`` reads of analysis overviews;
- ``authcfg``: a QGIS authentication configuration for reading URLs;
- ``client``: ``"gulfo"`` to read URLs with Gulfo's own HTTP client (default QGIS's);
- ``direct``: true to read a served library's files rather than through its server;
- ``level``: the overview level vector layers draw (raster layers choose per request).

Browsing sessions and resolved states are cached and shared by layers, their provider
clones and the data pane. Sessions are thread safe and release the GIL while reading. A
session for a URL reads through QGIS's network access manager, or Gulfo's own client
(``network``).

``prefer``, ``authcfg``, ``client`` and ``direct`` come from the connection a layer was opened from
(``connections``), and pass on to layers made from it (copies and analyses).
"""

from __future__ import annotations

import json
import threading
from collections import OrderedDict

from . import network
from .vendor import ensure

browse = ensure()

RASTER = "gulfo_raster"
VECTOR = "gulfo_vector"
PROVIDERS = (RASTER, VECTOR)

_lock = threading.Lock()
_browsers: dict[str, object] = {}  # source key: session
_states: OrderedDict[str, dict] = OrderedDict()
_MAX_STATES = 256


def encode(spec: dict) -> str:
    return json.dumps(spec, sort_keys=True, separators=(",", ":"))


def decode(uri: str) -> dict:
    spec = json.loads(uri)
    if not isinstance(spec, dict) or not ("source" in spec or "analysis" in spec):
        raise ValueError("not a Gulfo layer source")
    return spec


OPTIONS = ("prefer", "authcfg", "client", "direct")


def options(spec: dict) -> dict:
    """A source's connection options (``OPTIONS``), to pass on to sources made from it."""
    return {k: spec[k] for k in OPTIONS if spec.get(k)}


def _browser_key(spec: dict) -> str:
    return encode({k: spec.get(k) for k in ("source", "analysis", "authcfg", "client", "direct")})


def reader_options(spec: dict, where: str | None = None) -> dict | None:
    """The reader options for a source (or for ``where`` read with its options)."""
    opts = network.reader_options(where or location(spec), spec.get("authcfg") or "", spec.get("client") or "qgis")
    if opts is not None and spec.get("direct"):
        opts["direct"] = True
    return opts


def location(spec: dict) -> str | None:
    """Where a source's data is: its path or URL, or an analysis's library or base."""
    if spec.get("analysis"):
        a = spec["analysis"]
        return a.get("library") or a.get("base")
    return spec.get("source")


def browser(spec: dict):
    """The (shared) browsing session for a source."""
    key = _browser_key(spec)
    with _lock:
        found = _browsers.get(key)
    if found is not None:
        return found
    opts = reader_options(spec)
    if spec.get("analysis"):
        a = spec["analysis"]
        b = browse.Browser.from_analysis(
            a["text"],
            a["base"],
            json_doc=bool(a.get("json")),
            library=a.get("library"),
            id=a.get("id") or "analysis",
            reader_options=opts,
        )
    else:
        b = browse.Browser(spec["source"], opts)
    with _lock:
        return _browsers.setdefault(key, b)


def datasets(spec: dict) -> list[dict]:
    """The datasets of a source's library (or its one dataset), for listing."""
    return browser(spec).datasets()


def forget(spec: dict | None = None) -> None:
    """Drop cached sessions (all, or one source's) so data is read afresh."""
    with _lock:
        if spec is None:
            _browsers.clear()
        else:
            _browsers.pop(_browser_key(spec), None)
        _states.clear()


def state(spec: dict) -> dict:
    """The resolved state (``Browser.state``) of a source's selection."""
    key = encode({"b": _browser_key(spec), "s": spec.get("selection") or {}})
    with _lock:
        st = _states.get(key)
        if st is not None:
            _states.move_to_end(key)
            return st
    st = browser(spec).state(spec.get("selection") or {})
    with _lock:
        _states[key] = st
        while len(_states) > _MAX_STATES:
            _states.popitem(last=False)
    return st


def resolve(spec: dict) -> tuple[dict, dict]:
    """The source with its selection completed, and its state."""
    st = state(spec)
    spec = {**spec, "selection": st["selection"]}
    return spec, st


def provider_for(st: dict) -> str:
    """The provider that draws a state's array: raster for regular grids, vector otherwise."""
    return RASTER if st["array"]["grid"]["type"] == "regular" else VECTOR


def select(spec: dict, stage: str, key: str, value) -> dict:
    """The source with one choice changed. Changing a facet lets the dataset follow; other
    choices keep their values where they still apply."""
    sel = json.loads(json.dumps(spec.get("selection") or {}))
    if stage == "facet":
        sel.setdefault("facets", {})[key] = value
        sel.pop("dataset", None)
    elif stage == "dataset":
        sel["dataset"] = value
    elif stage == "array":
        sel["array"] = value
    elif stage == "param" and sel.get("tool"):
        sel["tool"].setdefault("params", {})[key] = value
    elif stage == "output" and sel.get("tool"):
        sel["tool"]["output"] = value
    else:
        sel.setdefault("dims", {})[key] = value
    return {**spec, "selection": sel}


def select_tool(spec: dict, dimension: str, tool: str | None) -> dict:
    """The source with dimension tool ``tool`` (an id) used along ``dimension``, or with no
    tool. A new tool starts from its default parameters."""
    sel = json.loads(json.dumps(spec.get("selection") or {}))
    if tool is None:
        sel.pop("tool", None)
    else:
        sel["tool"] = {"id": tool, "dimension": dimension}
    return {**spec, "selection": sel}


def fill_value(arr: dict):
    """An array's fill value, with 64-bit integers (given as strings, for JSON) as ints."""
    fill = arr.get("fill_value")
    if isinstance(fill, str) and arr.get("dtype", "").startswith(("int", "uint")):
        return int(fill)
    return fill


def target_of(st: dict) -> tuple[str, str]:
    """The dataset and array a state reads: a dimension tool's result, or the selection's."""
    r = st.get("read") or st["selection"]
    return r["dataset"], r["array"]


def is_exact(spec: dict, st: dict, level: int) -> bool:
    if not st.get("read"):
        return True
    return browser(spec).is_exact(st["read"], level, spec.get("prefer") or "exact")
