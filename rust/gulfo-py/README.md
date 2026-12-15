# gulfo

Python bindings to the Rust implementation of GULFo (`rust/gulfo`), imported as `gulfo`. The API follows the reference implementation (`gulfo_reference`, in `src/gulfo_reference`): `open`, `create`, `compact` and `open_collection` return objects with the same methods, selections and polars catalogs. Decoding, encoding, overviews and compaction run in Rust and release the GIL.

```python
import numpy as np
import gulfo

with gulfo.create("depth.gulfo", gulfo.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90))) as f:
    a = f.create_array("depth", "float32", axes={"year": [2030, 2040]}, chunks=(1, 1, 64, 64), overview="mean")
    a.append({"run": [1]}, np.zeros((1, 2, 70, 90), "float32"))

with gulfo.open("depth.gulfo") as f:
    s = f["depth"].read(run=1, year=2040, bbox=(1000, 2000, 4000, 5000))
```

Irregular grids are built with the reference implementation (`gulfo_reference.write_grid`); `gulfo.create` embeds the grid of an existing file (`grid=<path>`) or references it (`grid_file=<path>`, optionally with `cells=` for a subset).

Files that reference their grid find it through `grids=`. A `gulfo.Grids` takes the reference implementation's sources (grid files, directories of them, a library `.json`, a mapping from fingerprint, a callable, or open files and grids) and keeps each grid it finds, so one `Grids` shared between `open`, `open_collection` and `compact` calls reads each grid once:

```python
grids = gulfo.Grids("grids/")
for path in paths:
    with gulfo.open(path, grids=grids) as f:
        ...
```

Files, grid files, collection indexes and libraries can also be read from http(s) URLs, over range requests (SPEC §6.1). Opening reads the end of the file in one request, which usually holds all the metadata. Chunk reads are merged into a few requests, issued in parallel, and cached. `reader_options` tunes the reader (`tail`, `gap`, `max_request`, `workers`, `cache`, `timeout`). Remote files are read-only:

```python
with gulfo.open("https://example.org/data/run.gulfo", grids="https://example.org/grids/") as f:
    ...
```

Crosswalks project values between grids: `open_crosswalk` reads stored overlay and zones crosswalks, and `Crosswalk.resample` derives one between two regular grids. `project` gives the same results, bit for bit, as the reference implementation (methods `mean`, `sum`, `min`, `max`, `count`, `mode`; forward or `reverse=True`). Libraries are built with `build_library` / `write_library` and read with `open_library`; a `Library` is also a grid source (`grids=lib`), and `lib.open`, `lib.open_collection` and `lib.open_crosswalk` resolve grids through it. Writing crosswalks and the `GULFo` command line stay in the reference implementation.

```python
lib = gulfo.open_library("data/")
with lib.open_crosswalk(lib.crosswalks_for(fp)[0]) as x, lib.open("run.gulfo") as f:
    by_zone = x.project(f["depth"].read(run=1), "mean")
```

## Development

```sh
cd rust/gulfo-py
uv run pytest        # builds the extension with maturin, then runs the tests
```

`tests/test_conformance.py` runs the conformance corpus; `tests/test_cross.py` checks files written by either implementation read the same through both.
