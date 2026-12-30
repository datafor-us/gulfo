"""Write the synthetic test data for the plugin tests into a directory.

Run with the gulfo-py development environment, which has shapely for irregular grids:
``uv run --project crates/gulfo-py python qgis-plugin/tests/make_data.py DIR``.

- ``stage.gulfo``: a regular 40×60 grid (100 m cells, EPSG:26915, 2 overview levels), array
  ``stage`` (float32, m) with catalog ``scenario`` (low/high) and ``run``, axis ``year``
  (2030/2040/2050; the high scenario has no 2050), display metadata and a ramp style;
  array ``landcover`` (uint8 classes with categories, fill 0). The file has a credit with a
  link, ``landcover`` two credits.
- ``cells.gulfo``: an irregular grid of 12×8 squares (250 m), array ``depth`` with two
  entries and a classes style, and no credit.
- ``lib/``: a library of copies of both with facets, a child library, and an analysis.
"""

import shutil
import sys
from pathlib import Path

import numpy as np

import gulfo

DIMS = [
    {"name": "scenario", "long_name": "Scenario", "labels": [{"value": "low", "label": "Low"}, {"value": "high", "label": "High"}]},
    "year",
]
CREDIT = {"text": "Example Agency", "url": "https://example.org/stage"}
RAMP = {"type": "ramp", "stops": [[0, "#000000"], [30, "#ffffff"]]}
CATS = [
    {"value": 1, "label": "Water", "color": "#0000ff"},
    {"value": 2, "label": "Marsh", "color": "#00ff00"},
    {"value": 3, "label": "Upland"},
]
CLASSES = {"type": "classes", "breaks": [0, 1, 2, 5], "colors": ["#ff0000", "#00ff00", "#0000ff"], "labels": ["shallow", "medium", "deep"]}


def stage_value(e, k):
    """The stage values of entry ``e`` at year position ``k`` (rows × columns)."""
    return (
        np.full((40, 60), 10 * e + k, np.float32) + np.arange(60, dtype=np.float32) / 100 + np.arange(40, dtype=np.float32)[:, None] / 1000
    )


def landcover():
    lc = (np.arange(40)[:, None] // 10 + np.arange(60)[None] // 20) % 4
    return lc.astype(np.uint8)  # 0 is the fill value: no data


def write_stage(path, facets=None):
    grid = gulfo.RegularGrid("EPSG:26915", [100, 0, 500000, 0, -100, 3300000], (40, 60), levels=2)
    with gulfo.create(path, grid, attrs={"title": "Stage", "attribution": CREDIT, **({"facets": facets} if facets else {})}) as f:
        a = f.create_array(
            "stage",
            "float32",
            axes={"year": np.array([2030, 2040, 2050], np.int32)},
            chunks=(1, 1, 20, 20),
            overview="mean",
            attrs={"units": "m", "long_name": "Stage", "dimensions": DIMS, "style": RAMP, "default": {"scenario": "low"}},
        )
        a.append({"scenario": ["low", "high"], "run": [1, 2]})
        for e, years in [(0, (0, 1, 2)), (1, (0, 1))]:
            for k in years:
                a.write(stage_value(e, k)[None, None], entry=e, year=k)
        lc = f.create_array(
            "landcover",
            "uint8",
            chunks=(1, 20, 20),
            overview="mode",
            fill_value=0,
            attrs={"long_name": "Land cover", "categories": CATS, "attribution": [CREDIT, "Survey team"]},
        )
        lc.append({"source": ["survey"]})
        lc.write(landcover()[None], entry=0)


def depth_value(e):
    return (np.arange(96, dtype=np.float64) / 20 + e).astype(np.float64)


def write_cells(path, facets=None):
    import shapely  # only here: QGIS Pythons importing this module for the values may lack it

    geoms = [
        shapely.box(500000 + 250 * i, 3290000 + 250 * j, 500000 + 250 * (i + 1), 3290000 + 250 * (j + 1))
        for j in range(8)
        for i in range(12)
    ]
    grid = gulfo.IrregularGrid.from_geometries(np.arange(96) + 1000, geoms, "EPSG:26915", min_cells=8)
    with gulfo.create(path, grid, attrs={"title": "Cells", **({"facets": facets} if facets else {})}) as f:
        a = f.create_array(
            "depth", "float64", chunks=(1, 32), overview="mean", attrs={"units": "m", "long_name": "Depth", "style": CLASSES}
        )
        a.append({"case": ["a", "b"]})
        for e in range(2):
            a.write(depth_value(e)[None], entry=e)


ANALYSIS = """gulfo_analysis: 1
title: Twice
attrs: {facets: {variable: twice}}
inputs:
  s: {dataset: stage, array: stage}
steps:
  - calculate: s * 2
outputs:
  twice: {}
"""


def main(out):
    out = Path(out)
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    write_stage(out / "stage.gulfo")
    write_cells(out / "cells.gulfo")
    lib = out / "lib"
    (lib / "sub").mkdir(parents=True)
    write_stage(lib / "stage.gulfo", {"variable": "stage"})
    write_cells(lib / "sub" / "cells.gulfo", {"variable": "depth"})
    (lib / "twice.gulfo-analysis.yaml").write_text(ANALYSIS, encoding="utf-8")
    gulfo.write_library(lib / "sub", facets=[{"name": "variable"}])
    gulfo.write_library(lib, facets=[{"name": "variable", "long_name": "Variable", "labels": [{"value": "stage", "label": "Water level"}]}])
    (out / "twice.gulfo-analysis.yaml").write_text(ANALYSIS.replace("dataset: stage", "href: stage.gulfo"), encoding="utf-8")


if __name__ == "__main__":
    main(sys.argv[1])
