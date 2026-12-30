# Gulfo QGIS plugin

A QGIS plugin for browsing and displaying Gulfo data: single files (`.gulfo`), collections (`.gulfoc`), libraries (directories with `gulfo-library.json`) and analyses (`*.gulfo-analysis.yaml`). It supports the current QGIS LTR (3.44, Qt 5) and the latest release (4.x, Qt 6).

## Features

- **Open** a location with *Gulfo ▸ Open Gulfo Data…* (a path or URL, with recent ones, and the connection settings below), by dragging it onto the map, or from a connection in the Browser panel. Regular grids become raster layers and irregular grids become polygon layers. Both read Gulfo directly through Python data providers, so the data isn't converted.
- **Browser panel:** Gulfo files, analyses and libraries show in folders, and a library expands to its datasets. The *Gulfo* root lists connections (right-click it for *New Connection…*; right-click a connection for *Edit Connection…* and *Remove Connection…*, or a Gulfo item in a folder for *New Gulfo Connection…*). A connection has a name, a path or URL, a *Read mode*, an *HTTP client* and an *Authentication* configuration. Layers opened from it keep its settings in their source. Double-click an item or drag it onto the map to open it.
- **Remote data:** locations can be `http(s)://` URLs, read with range requests through QGIS's network access manager. They follow QGIS's network settings (*Settings ▸ Options ▸ Network*: the proxy, its excluded URLs or the system's proxy, the timeout), custom certificate authorities and SSL exceptions, and show in the network logger. A connection's QGIS authentication configuration (basic auth, tokens, client certificates…) applies to each request. Setting a connection's *HTTP client* to *Gulfo* reads with Gulfo's own client instead: faster (about 1 ms less per request), with QGIS's proxy for the URL and its timeout, but without QGIS's authentication configurations, SSL settings or network logger.
- **Gulfo servers:** a URL served by `gulfo-server` (SERVER.md) is detected automatically and read through its API: smaller reads, and analyses run on the server. A connection's tooltip in the Browser panel says whether it reads through a server or reads the files. *Read files directly* (URLs only) reads a served library's files with range requests instead, as for a plain HTTP server.
- **Loading in the background:** opening data and changing a selection load on a QGIS task (`loader.py`), with a progress bar in the status bar, so QGIS stays responsive over slow connections. The task also reads what the map shows, so the old data stays on the map until the new is ready to draw. The pane updates its choices at once, and a newer change supersedes one still loading.
- **Data pane** with cascading choices: library facets, then dataset, array, catalog columns and axes. Each choice lists only the options the earlier ones leave available, under group headings when the labels give groups (SPEC §2.8). A choice with one option is shown disabled, and the dataset and array choices are left out when there's nothing to choose. A sorted axis with many values also gets a slider. A change updates the active layer in place. If it switches between a raster and a vector dataset, the pane replaces the layer at the same position in the layer tree. *Add as New Layer* keeps the current view and opens a copy.
- **Dimension tools:** a library's templates that take a dataset, one of its dimensions and values along it (ANALYSIS §8.4), such as a difference between two years, are offered on each dimension row through its *ƒ* menu. Choosing one replaces that row with the tool's parameters (*A* and *B* for a difference, check boxes for a parameter that takes several values, nothing for a spread), under the template's `label` if it has one (*Difference: A − B*), and shows the tool's result in place of the dataset. *Value* goes back to one value. Templates aren't listed as datasets.
- **Overviews:** raster layers read the overview level that matches the screen resolution. Vector layers switch to coarser cell geometries when zoomed out.
- **Decoded-chunk cache:** the plugin keeps up to 256 MiB of decoded chunks (`gulfo.set_chunk_cache`), so panning back, identifying nearby cells and stepping through a series reuse chunks instead of fetching and decoding them again.
- **Symbology:** the dataset's default style (categories, ramp, classes or stretch) is applied when a layer is created and whenever its selection changes. Clear *Update symbology* to keep your own style. If the data are stored in other units than they should be shown in (SPEC §2.8 `display`), the legend is in the units shown; identify, expressions and exports give the values as stored.
- **Attribution:** the credits in the data (SPEC §2.7 `attribution`) become the layer's attribution, in *Layer Properties ▸ QGIS Server*, and follow the selection unless you edit them. QGIS keeps one text and one link per layer, so several credits are joined, without a link. QGIS doesn't draw attributions by itself:
  - in a print layout, add a label with `[% array_to_string(array_distinct(map_credits()), ', ') %]`;
  - on the map, turn on *View ▸ Decorations ▸ Copyright Label* with `[% array_to_string(array_distinct(array_remove_all(array_foreach(@map_layers, layer_property(@element, 'attribution')), '')), ', ') %]`.
- **Analyses:** *Gulfo ▸ Gulfo Analysis…* opens an editor with a template for the active layer's dataset. It can validate, save as `.gulfo-analysis.yaml`, and add or update the layer. For analysis datasets that have overviews, the connection's *Read mode* chooses between *Exact* (computed from full resolution) and *Fast* (computed from the inputs' overviews). The pane shows a badge when the displayed values are approximate.
- **Copy Map URL:** for data a Gulfo server serves, copies a URL of the selection shown for other map software: WMS, XYZ tiles, TileJSON or a PNG image, drawn by the server in the dataset's default style (SERVER.md §8).
- **Export** works through QGIS: *Export ▸ Save As…* writes the current selection to GeoTIFF, GeoPackage and other formats.

## Layout

| Module | Purpose |
|---|---|
| `gulfo_qgis/source.py` | Layer source URIs (JSON specs: location or analysis, selection, connection options, level), cached `gulfo.browse.Browser` objects and selection state |
| `gulfo_qgis/raster_provider.py` | `gulfo_raster` provider for regular grids: block reads at the matching overview level |
| `gulfo_qgis/vector_provider.py` | `gulfo_vector` provider for irregular grids: cell polygons with `cell` and `value` fields |
| `gulfo_qgis/symbology.py` | Gulfo styles mapped to QGIS renderers |
| `gulfo_qgis/layers.py` | Creating layers and applying a new selection to an existing one |
| `gulfo_qgis/loader.py` | Layer loads on QGIS tasks, off the main thread |
| `gulfo_qgis/dock.py` | The data pane |
| `gulfo_qgis/analysis.py` | The analysis editor |
| `gulfo_qgis/connections.py` | Saved connections: name, location, read mode, HTTP client, authentication configuration and whether to read a server's files directly |
| `gulfo_qgis/connection_dialog.py` | The New/Edit Gulfo Connection and Open Gulfo Data dialog |
| `gulfo_qgis/browser_items.py` | Browser panel items, their provider, and double-click and context menu actions |
| `gulfo_qgis/network.py` | Gulfo's HTTP requests made with QGIS's network access manager (with authentication configurations) on a pool of threads, or reader options for Gulfo's own client with QGIS's proxy |
| `gulfo_qgis/drop.py` | Drops of files, folders and Browser items onto the map |
| `gulfo_qgis/plugin.py` | Menus, registration, overview level updates when the map scale changes |

The selection logic (facets, choices, defaults, styles) lives in the Rust crate [gulfo-browse](../crates/gulfo-browse), which the plugin uses through `gulfo.browse`. The plugin itself contains only QGIS glue.

## Building

The plugin needs the `gulfo` Python package, vendored into `gulfo_qgis/ext/`:

```sh
python3 qgis-plugin/build.py                  # build a wheel for this platform with maturin and vendor it
python3 qgis-plugin/build.py --wheel W.whl    # vendor existing wheels (repeatable, one per platform)
python3 qgis-plugin/build.py --zip            # also write qgis-plugin/dist/gulfo_qgis-<version>.zip
```

The wheel is abi3 (Python 3.12 and later), so one build works with both QGIS versions. `gulfo.browse` needs only numpy, which QGIS ships. Install the zip with *Plugins ▸ Manage and Install Plugins ▸ Install from ZIP*. For development, symlink `gulfo_qgis` into the profile's `python/plugins` directory.

## Tests

The tests run headless (`QT_QPA_PLATFORM=offscreen`) under the QGIS Python and need pytest. QGIS's Python lacks shapely, so the synthetic test data is written by `tests/make_data.py` through the gulfo-py development environment (`uv run --project crates/gulfo-py`). The tests do this automatically. To reuse data between runs, set `GULFO_QGIS_TEST_DATA` to a directory that `make_data.py` has written.

```sh
# latest QGIS, from the system packages
/usr/bin/python3 -m venv --system-site-packages /tmp/qgis-venv && /tmp/qgis-venv/bin/python -m pip install pytest
cd qgis-plugin && /tmp/qgis-venv/bin/python -m pytest tests

# LTR, e.g. from conda-forge (qgis=3.44 pytest); point PYTHONPATH at <prefix>/share/qgis/python
cd qgis-plugin && PYTHONPATH=$PREFIX/share/qgis/python QGIS_PREFIX_PATH=$PREFIX $PREFIX/bin/python -m pytest tests
```

CI (the `qgis` job in `.github/workflows/ci.yml`) runs them on QGIS 3.44 and 4.4 from conda-forge, after `build.py` has vendored the package.

## Limitations

- The vendored package is built for one platform. Releases need a zip per platform, or wheels whose native modules have different names.
- A dataset with several arrays opens on the first one alphabetically.
- Editing a connection doesn't change layers already opened from it; open them again to use the new settings.
