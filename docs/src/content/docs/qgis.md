---
title: Use it in QGIS
description: Browse and style Gulfo data in QGIS with the Gulfo plugin.
---

The Gulfo plugin opens Gulfo data in QGIS 3.44 (the long-term release) and QGIS 4. Pixels become raster layers and polygons become vector layers, with nothing to convert.

## Install it

The plugin isn't in the QGIS plugin repository yet. For now, you build it from the source, which needs [Rust](https://rustup.rs) and [uv](https://docs.astral.sh/uv/):

```sh
git clone https://github.com/datafor-us/gulfo
cd gulfo
python3 qgis-plugin/build.py --zip
```

Then, in QGIS, choose **Plugins ▸ Manage and Install Plugins ▸ Install from ZIP**, and pick the file in `qgis-plugin/dist/`.

## Open data

Choose **Gulfo ▸ Open Gulfo Data…** and give a file or a web address. To try it, use a sample:

```text
https://datafor-us.github.io/gulfo-sample-data/us-climate/
```

You can also drag a `.gulfo` file onto the map.

## Choose what to show

The **Gulfo** panel lists the choices: the dataset, the scenario, the year. When you change one, the map changes with it. **Add as New Layer** keeps the current map and opens another beside it.

To save what you see as a GeoTIFF or GeoPackage, right-click the layer and choose **Export ▸ Save As…**.
