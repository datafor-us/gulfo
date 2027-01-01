"""The figures of the documentation's comparison with other formats (docs/): the same data in
each, and what it takes to read parts of them over HTTP.

    uv run --project crates/gulfo-py --with h5py --with 'zarr>=3' --with fsspec --with aiohttp --with requests \\
        --with geopandas --with pyogrio --with rasterio python benchmarks/format_figures.py [OUT_DIR]

- polygons: a value a year for 50 years, from each of 12 runs, for 10,000 polygons;
- raster: 10 years from each of 6 runs, on 1024x1024 cells.

Every format has the cells in the same order, and those with chunks have the same chunks. Each
is read with the usual Python client, from a server on this computer that counts requests and
the bytes it sends. Every read opens the data anew. The result is written to
docs/src/data/formats.json too.
"""

import argparse
import importlib.util
import json
import multiprocessing
import os
import pathlib
import shutil
import signal
import sqlite3
import sys
import warnings

import fsspec
import geopandas
import h5py
import numpy as np
import pandas as pd
import pyarrow.parquet as pq
import rasterio
import shapely
import zarr

import gulfo

ROOT = pathlib.Path(__file__).parents[1]
sys.path.insert(0, os.path.dirname(__file__))
import synthetic as S

ap = argparse.ArgumentParser()
ap.add_argument("out", nargs="?", default="/tmp/gulfo-bench/formats")
OUT = pathlib.Path(ap.parse_args().out)
shutil.rmtree(OUT, ignore_errors=True)
OUT.mkdir(parents=True)

spec = importlib.util.spec_from_file_location("range_server", ROOT / "crates/gulfo-py/tests/range_server.py")
range_server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(range_server)


fork = multiprocessing.get_context("fork")
requests, sent = fork.Value("q", 0), fork.Value("q", 0)


class Counting(range_server.RangeHandler):
    def parse_request(self):
        ok = super().parse_request()
        with requests.get_lock():
            requests.value += 1
        return ok

    def send_header(self, key, value):
        if key == "Content-Length" and self.command == "GET":
            with sent.get_lock():
                sent.value += int(value)
        super().send_header(key, value)


def serve(url):
    range_server.RangeHandler = Counting
    _srv, address = range_server.serve(str(OUT))
    url.send(address)
    signal.pause()


# in a process of its own: GDAL's Python packages hold the interpreter while they wait for it
here, there = fork.Pipe()
server = fork.Process(target=serve, args=(there,), daemon=True)
server.start()
URL = here.recv()
os.environ.update(GDAL_DISABLE_READDIR_ON_OPEN="EMPTY_DIR", CPL_VSIL_CURL_ALLOWED_EXTENSIONS=".gpkg,.tif")
warnings.filterwarnings("ignore", message="Consolidated metadata")
results = {"polygons": [], "raster": []}


def stored(*names):
    files = [p for n in names for p in ([OUT / n] if (OUT / n).is_file() else (OUT / n).rglob("*")) if p.is_file()]
    return {"files": len(files), "bytes": sum(p.stat().st_size for p in files)}


def counted(read, want):
    requests.value = sent.value = 0
    got = np.asarray(read())
    n = {"requests": requests.value, "bytes": sent.value}
    np.testing.assert_allclose(got, want, atol=1e-6)
    return n


def report(kind, name, files, reads):
    row = {"format": name, **stored(*files), **{k: counted(*r) for k, r in reads.items()}}
    results[kind].append(row)
    print(kind, name, f"{row['files']} files {row['bytes'] / 1e6:.1f} MB", *(f"| {k}: {row[k]['requests']} req {row[k]['bytes'] / 1e6:.2f} MB" for k in reads), flush=True)


def remote(name):
    """A file for h5py and pyarrow, which read small pieces: fetched in blocks of 256 KB."""
    return fsspec.open(URL + name, block_size=1 << 18, cache_type="blockcache").open()


# --- polygons ---------------------------------------------------------------------------------------
RUNS, YEARS = 12, np.arange(2020, 2070)
CHUNK = (4, 10, 1024)
ids, geoms = S.coverage(10_000, seed=3)
grid = gulfo.IrregularGrid.from_geometries(ids, geoms, S.CRS, quantum=S.QUANTUM)
order = pd.Series(np.arange(len(ids)), ids)[grid.ids(0)].to_numpy()
ids, geoms = ids[order], geoms[order]
rng = np.random.default_rng(0)
xy = shapely.get_coordinates(shapely.centroid(geoms))
u, v = (xy[:, 0] - S.X0) / S.W, (xy[:, 1] - S.Y0) / S.H
level = 3 * np.sin(5 * u) * np.cos(4 * v) + v
rate = 0.01 * (1 + np.sin(7 * u + 2) * np.cos(6 * v))
t = (YEARS - YEARS[0])[None, :, None]
r = np.arange(RUNS)[:, None, None]
values = np.round(level - rate * t * (1 + r / 4) + rng.normal(0, 0.03, (RUNS, len(YEARS), len(ids))), 2).astype("float32")
print(f"{values.size:,} values on {len(ids):,} polygons with {shapely.get_num_coordinates(geoms).sum():,} vertices")
RUN, YEAR, CELL = 7, 30, 4321
one_map, one_cell = values[RUN, YEAR], values[:, :, CELL]

with gulfo.create(OUT / "p.gulfo", grid) as f:
    a = f.create_array("level", "float32", axes={"year": YEARS}, chunks=CHUNK, overview="mean")
    a.append({"run": np.arange(RUNS)}, values)


def gulfo_map():
    with gulfo.open(URL + "p.gulfo") as f:
        assert len(f.grid.geometries(0)) == len(ids)
        return f["level"].read(run=RUN, year=int(YEARS[YEAR])).data.reshape(-1)


def gulfo_cell():
    with gulfo.open(URL + "p.gulfo") as f:
        return f["level"].read(cells=[int(ids[CELL])]).data.reshape(RUNS, -1)


report("polygons", "Gulfo", ["p.gulfo"], {"map": (gulfo_map, one_map), "series": (gulfo_cell, one_cell)})

# coordinates of all polygons one after the other, and how many each has
kind, flat, offsets = shapely.to_ragged_array(np.array([shapely.MultiPolygon(shapely.get_parts(g)) for g in geoms]))


def polygons(read):
    parts = [read(f"offsets{i}") for i in range(3)]
    assert len(shapely.from_ragged_array(kind, read("xy"), tuple(parts))) == len(ids)


with h5py.File(OUT / "p.nc", "w", libver="latest") as h:
    h.create_dataset("level", data=values, chunks=CHUNK, compression="gzip", compression_opts=6, shuffle=True)
    h.create_dataset("cell", data=ids, compression="gzip", shuffle=True)
    h.create_dataset("xy", data=flat, chunks=(65536, 2), compression="gzip", shuffle=True)
    for i, o in enumerate(offsets):
        h.create_dataset(f"offsets{i}", data=o, compression="gzip", shuffle=True)


def nc_map():
    with remote("p.nc") as fh, h5py.File(fh) as h:
        polygons(lambda n: h[n][:])
        return h["level"][RUN, YEAR]


def nc_cell():
    with remote("p.nc") as fh, h5py.File(fh) as h:
        return h["level"][:, :, CELL]


report("polygons", "NetCDF-4 / HDF5", ["p.nc"], {"map": (nc_map, one_map), "series": (nc_cell, one_cell)})

z = zarr.open_group(OUT / "p.zarr", mode="w")
z.create_array("level", data=values, chunks=CHUNK)
z.create_array("cell", data=ids)
z.create_array("xy", data=flat, chunks=(65536, 2))
for i, o in enumerate(offsets):
    z.create_array(f"offsets{i}", data=o)
zarr.consolidate_metadata(OUT / "p.zarr")


def zarr_map():
    z = zarr.open_group(URL + "p.zarr", mode="r")
    polygons(lambda n: z[n][:])
    return z["level"][RUN, YEAR]


report("polygons", "Zarr", ["p.zarr"], {
    "map": (zarr_map, one_map), "series": (lambda: zarr.open_group(URL + "p.zarr", mode="r")["level"][:, :, CELL], one_cell)})

wide = {f"run{i}_{y}": values[i, j] for i in range(RUNS) for j, y in enumerate(YEARS)}
geopandas.GeoDataFrame({"cell": ids, **wide}, geometry=geoms, crs=S.CRS).to_parquet(OUT / "p.parquet", compression="zstd", row_group_size=1024)


def parquet_map():
    with remote("p.parquet") as fh:
        t = pq.ParquetFile(fh, pre_buffer=True).read([f"run{RUN}_{YEARS[YEAR]}", "geometry"])
        assert len(shapely.from_wkb(t["geometry"].to_numpy())) == len(ids)
        return t[0].to_numpy()


def parquet_cell():
    with remote("p.parquet") as fh:
        t = pq.ParquetFile(fh, pre_buffer=True).read_row_group(CELL // 1024, columns=list(wide))
        return np.array([c[CELL % 1024].as_py() for c in t.columns]).reshape(RUNS, -1)


report("polygons", "GeoParquet", ["p.parquet"], {"map": (parquet_map, one_map), "series": (parquet_cell, one_cell)})

geopandas.GeoDataFrame({"cell": ids}, geometry=geoms, crs=S.CRS).to_file(OUT / "p.gpkg", layer="cells", engine="pyogrio")
i, j, k = np.indices(values.shape).reshape(3, -1)
long = pd.DataFrame({"run": i, "year": YEARS[j], "cell": ids[k], "value": np.round(values.reshape(-1).astype(float), 2)})
with sqlite3.connect(OUT / "p.gpkg") as db:
    long.to_sql("level", db, index=False, chunksize=500_000)
    db.execute("CREATE INDEX by_run ON level (run, year)")
    db.execute("CREATE INDEX by_cell ON level (cell)")
    db.execute("INSERT INTO gpkg_contents (table_name, data_type, identifier) VALUES ('level', 'attributes', 'level')")
db.close()
at = pd.Series(np.arange(len(ids)), ids)


def gpkg(sql):
    from pyogrio import read_dataframe

    return read_dataframe("/vsicurl/" + URL + "p.gpkg", sql=sql, use_arrow=True)


def gpkg_map():
    assert len(gpkg("SELECT * FROM cells")) == len(ids)
    d = gpkg(f"SELECT cell, value FROM level WHERE run = {RUN} AND year = {YEARS[YEAR]}")
    return d["value"].to_numpy()[np.argsort(at[d["cell"]].to_numpy())]


report("polygons", "GeoPackage", ["p.gpkg"], {
    "map": (gpkg_map, one_map),
    "series": (lambda: gpkg(f"SELECT * FROM level WHERE cell = {ids[CELL]} ORDER BY run, year")["value"].to_numpy().reshape(RUNS, -1), one_cell)})

# --- raster -----------------------------------------------------------------------------------------
RUNS, N, YEARS = 6, 1024, np.arange(2020, 2030)
base = np.stack([d for _, d in S.annual_raster((N, N), len(YEARS))])
yy, xx = np.mgrid[0:N, 0:N]
values = np.stack([base - (np.arange(len(YEARS))[:, None, None] * i * (1 + np.sin(xx / 300))).astype("int32") for i in range(RUNS)])
CHUNK = (1, len(YEARS), 256, 256)
transform = (10.0, 0, S.X0, 0, -10.0, S.Y0 + N * 10)
RUN, YEAR, ROW, COL = 3, 6, 500, 700
one_map, one_cell = values[RUN, YEAR], values[:, :, ROW, COL]

with gulfo.create(OUT / "r.gulfo", gulfo.RegularGrid(S.CRS, list(transform), (N, N), levels=2)) as f:
    a = f.create_array("level", "int32", axes={"year": YEARS}, chunks=CHUNK, fill_value=-9999, overview="mean")
    a.append({"run": np.arange(RUNS)}, values)


def gulfo_read(**kw):
    with gulfo.open(URL + "r.gulfo") as f:
        return f["level"].read(**kw).data


report("raster", "Gulfo", ["r.gulfo"], {
    "map": (lambda: gulfo_read(run=RUN, year=int(YEARS[YEAR])).reshape(N, N), one_map),
    "series": (lambda: gulfo_read(window=(ROW, ROW + 1, COL, COL + 1)).reshape(RUNS, -1), one_cell)})

with h5py.File(OUT / "r.nc", "w", libver="latest") as h:
    h.create_dataset("level", data=values, chunks=CHUNK, compression="gzip", compression_opts=6, shuffle=True)


def nc(*idx):
    with remote("r.nc") as fh, h5py.File(fh) as h:
        return h["level"][idx]


report("raster", "NetCDF-4 / HDF5", ["r.nc"], {"map": (lambda: nc(RUN, YEAR), one_map), "series": (lambda: nc(slice(None), slice(None), ROW, COL), one_cell)})

zarr.open_group(OUT / "r.zarr", mode="w").create_array("level", data=values, chunks=CHUNK)
zarr.consolidate_metadata(OUT / "r.zarr")
level = lambda: zarr.open_group(URL + "r.zarr", mode="r")["level"]
report("raster", "Zarr", ["r.zarr"], {"map": (lambda: level()[RUN, YEAR], one_map), "series": (lambda: level()[:, :, ROW, COL], one_cell)})

(OUT / "cog").mkdir()
name = lambda i, y: f"cog/run{i}_{y}.tif"
for i in range(RUNS):
    for j, y in enumerate(YEARS):
        with rasterio.open(OUT / name(i, y), "w", driver="COG", width=N, height=N, count=1, dtype="int32", crs=S.CRS, transform=rasterio.Affine(*transform),
                           compress="ZSTD", predictor=2, blocksize=256, nodata=-9999, overview_resampling="average") as f:
            f.write(values[i, j], 1)


def cog(i, y, window=None):
    with rasterio.open(URL + name(i, y)) as f:
        return f.read(1, window=window)


report("raster", "GeoTIFF (COG)", ["cog"], {
    "map": (lambda: cog(RUN, YEARS[YEAR]), one_map),
    "series": (lambda: np.array([[cog(i, y, ((ROW, ROW + 1), (COL, COL + 1)))[0, 0] for y in YEARS] for i in range(RUNS)]), one_cell)})

server.terminate()
to = ROOT / "docs/src/data/formats.json"
to.parent.mkdir(parents=True, exist_ok=True)
to.write_text(json.dumps(results, indent=1) + "\n")
