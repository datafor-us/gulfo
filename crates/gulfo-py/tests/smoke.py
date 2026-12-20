"""Check an installed gulfo (a wheel, say) without the independent reader: write and read
a regular grid file and, with the geo extra, an irregular one; run the command.

    python tests/smoke.py [--geo]
"""

import subprocess
import sys
import tempfile
from pathlib import Path

import gulfo
import numpy as np
import polars as pl


def regular(d: Path):
    grid = gulfo.RegularGrid("EPSG:26915", [10, 0, 500000, 0, -10, 3300000], (300, 200))
    data = np.arange(2 * 300 * 200, dtype=np.float32).reshape(2, 300, 200)
    with gulfo.create(d / "r.gulfo", grid) as f:
        a = f.create_array("v", "float32", chunks=(1, 128, 128), fill_value=-1.0, overview="mean")
        a.append(pl.DataFrame({"run": [1, 2]}), data)
    with gulfo.open(d / "r.gulfo") as f:
        assert f.grid.levels == 9  # up to the first level of shape 1x1 (SPEC §1.2)
        assert f["v"].levels == 1
        assert (f["v"].read().data == data).all()


def irregular(d: Path):
    import shapely

    geoms = np.array([shapely.box(i, j, i + 1, j + 1) for j in range(20) for i in range(20)], dtype=object)
    grid = gulfo.IrregularGrid.from_geometries(np.arange(len(geoms)), geoms, "EPSG:26915", min_cells=16)
    assert grid.geometry_encoding == "topology" and grid.levels == 2
    gulfo.write_grid(d / "g.gulfo", grid).close()
    with gulfo.create(d / "v.gulfo", grid_file=d / "g.gulfo") as f:
        a = f.create_array("v", "int32", chunks=(1, 64), fill_value=-1, overview="max")
        a.append(pl.DataFrame({"run": [1]}), np.arange(len(geoms), dtype=np.int32)[None])
    with gulfo.open(d / "v.gulfo", grids=d / "g.gulfo") as f:
        got = shapely.to_wkb(f.grid.geometries())
        assert list(got) == list(shapely.to_wkb(grid.geometries()))
        assert sorted(f["v"].read().data.ravel()) == list(range(len(geoms)))
    out = subprocess.run([sys.executable, "-m", "gulfo", "library", str(d)], capture_output=True, text=True, check=False)
    assert out.returncode == 0, out.stderr


def main():
    with tempfile.TemporaryDirectory() as d:
        regular(Path(d))
        if "--geo" in sys.argv[1:]:
            irregular(Path(d))
    print(f"gulfo {gulfo.__version__} ok on Python {sys.version.split()[0]}")


if __name__ == "__main__":
    main()
