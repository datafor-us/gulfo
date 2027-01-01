---
title: Use polygons
description: Store values for counties, marsh units, mesh cells or any other set of polygons.
---

Pixels aren't the only choice. A grid can also be a set of polygons, such as counties, watersheds or the cells of a model.

Building one needs a few extra packages:

```sh
pip install 'gulfo[geo]'
```

## Make the grid

You give each polygon a whole number as its ID. Here are six squares, but any shapes will do:

```python
import numpy as np
import shapely
import gulfo

ids = np.arange(1, 7)
shapes = [shapely.box(c * 100, r * 100, c * 100 + 100, r * 100 + 100)
          for r in range(2) for c in range(3)]

grid = gulfo.IrregularGrid.from_geometries(ids, shapes, "EPSG:32615")
```

With GeoPandas, use `df["id"].to_numpy()` and `df.geometry.to_numpy()`.

:::tip[Shapes that should touch, but don't quite]
Real layers often have thin gaps and overlaps. `gulfo.clean_coverage(shapes, quantum=0.01)` closes them, here on a 1 cm grid. Shared borders are then stored once, which makes the file smaller.
:::

## Write the values

Gulfo sorts the polygons so that neighbors are close together in the file. Put your values in the same order, which `grid.ids()` gives:

```python
values = np.random.default_rng(0).random((2, 3, 6)).astype("float32")   # runs, years, polygons

position = {id: i for i, id in enumerate(ids)}
order = [position[id] for id in grid.ids()]

with gulfo.create("zones.gulfo", grid) as f:
    a = f.create_array("share", "float32", axes={"year": [2030, 2040, 2050]},
                       chunks=(1, 3, 1024), overview="mean")
    a.append({"scenario": ["low", "high"]}, values[:, :, order])
```

## Read them back

Ask for polygons by ID:

```python
with gulfo.open("zones.gulfo") as f:
    one = f["share"].read(scenario="high", cells=[4])   # polygon 4, every year
    print(one.to_polars())

    shapes = f.grid.geometries()                        # the polygons, as Shapely shapes
```

## Share one grid between files

If several files use the same polygons, store the polygons once:

```python
gulfo.write_grid("zones-grid.gulfo", grid).close()

with gulfo.create("rainfall.gulfo", grid_file="zones-grid.gulfo") as f:
    ...

f = gulfo.open("rainfall.gulfo", grids="zones-grid.gulfo")
```

Each file records a fingerprint of its grid, so it can't be opened with the wrong one by mistake.
