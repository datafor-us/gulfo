# gulfo

Python bindings to the Rust implementation of Gulfo (`crates/gulfo`), imported as `gulfo`. `open`, `create`, `compact` and `open_collection` return objects whose arrays read into selections and take catalog rows as polars DataFrames. Its tests check the files it writes with the independent reader in `reference/` (`gulfo_reference`). Decoding, encoding, overviews and compaction run in Rust and release the GIL.

```python
import numpy as np
import gulfo

with gulfo.create("depth.gulfo", gulfo.RegularGrid("EPSG:26915", [100, 0, 0, 0, -100, 7000], (70, 90))) as f:
    a = f.create_array("depth", "float32", axes={"year": [2030, 2040]}, chunks=(1, 1, 64, 64), overview="mean")
    a.append({"run": [1]}, np.zeros((1, 2, 70, 90), "float32"))

with gulfo.open("depth.gulfo") as f:
    s = f["depth"].read(run=1, year=2040, bbox=(1000, 2000, 4000, 5000))
```

Irregular grids are built with `IrregularGrid.from_geometries` (after `clean_coverage` if the polygons aren't a valid coverage) and written with `create` or `write_grid`; the topology encoding runs in Rust. `gulfo.create` also embeds the grid of an existing file (`grid=<path>`) or references it (`grid_file=<path>`, optionally with `cells=` for a subset).

Files that reference their grid find it through `grids=`. A `gulfo.Grids` takes many kinds of source (grid files, directories of them, a library `.json`, a mapping from fingerprint, a callable, or open files and grids) and keeps each grid it finds, so one `Grids` shared between `open`, `open_collection` and `compact` calls reads each grid once:

```python
grids = gulfo.Grids("grids/")
for path in paths:
    with gulfo.open(path, grids=grids) as f:
        ...
```

Files, grid files, collection indexes and libraries can also be read from http(s) URLs, over range requests (SPEC §6.1). Opening reads the end of the file in one request, which usually holds all the metadata. Chunk reads are merged into a few requests, issued in parallel, and cached. `reader_options` tunes the reader (`tail`, `gap`, `max_request`, `workers`, `cache`, `timeout`, `proxy`, and `fetch` to make the requests with another HTTP client), on `open` and on `open_collection` (for the index and every member), and `io_stats` counts the reads, requests and bytes of a file or a collection's members. Remote files are read-only:

```python
with gulfo.open("https://example.org/data/run.gulfo", grids="https://example.org/grids/") as f:
    ...
```

Crosswalks project values between grids. `write_crosswalk` writes overlay (irregular → irregular) and zones (regular → irregular) crosswalk files, byte for byte as the reference implementation does; `open_crosswalk` reads them, and `Crosswalk.resample` derives one between two regular grids. `project` gives the same results, bit for bit, as the reference implementation (methods `mean`, `sum`, `min`, `max`, `count`, `mode`; forward or `reverse=True`). `Grid.geometries()` returns cell geometries as shapely objects. Building irregular grids, writing crosswalks and reading geometries need shapely: install the `geo` extra (`gulfo[geo]`), which also brings pyproj.

Libraries are built with `build_library` / `write_library` (whose `facets` declares how clients browse the datasets, SPEC §8.3) and read with `open_library`. `lib.dataset(id)` opens a dataset (file, collection or analysis) by id for reading. When a Gulfo server serves the library it reads through the server, which sends only the selected values (SERVER.md); otherwise it reads the file. A `Library` is also a grid source (`grids=lib`), and `lib.open`, `lib.open_collection` and `lib.open_crosswalk` open the files themselves, resolving grids through it. `lib.record(href)` is a dataset's record. The `gulfo` command (also `python -m gulfo`) writes a library (`gulfo library DIR [--title T] [--description D] [--facets FACETS.json]`) and lists the files changed since (`gulfo stale LIBRARY`, exit status 1 if any).

`gulfo.browse` serves selection interfaces such as the QGIS plugin and needs only NumPy: `Browser(location)` opens a library, collection index, file or analysis, `state(selection)` returns the choices to show (dataset facets, array, catalog columns and axes, SPEC §2.8 and §8.3) with what they select, and `read` / `read_window` read the selected map.

```python
gulfo.write_crosswalk("xw.gulfo", "dem.gulfo", "zones.gulfo")
lib = gulfo.open_library("data/")
with lib.open_crosswalk(lib.crosswalks_for(fp)[0]) as x, lib.open("run.gulfo") as f:
    by_zone = x.project(f["depth"].read(run=1), "mean")
```

## Development

```sh
cd crates/gulfo-py
uv run pytest        # builds the extension with maturin, then runs the tests
```

Wheels use Python's stable ABI (abi3): one wheel per platform serves every Python from 3.12 on. Build one with `uvx maturin build --release` and an sdist with `uvx maturin sdist`. `tests/smoke.py` checks an installed `gulfo` without the reference implementation (`--geo` also builds an irregular grid). The `Wheels` workflow builds wheels for Linux (x86_64 and aarch64, manylinux), macOS (arm64 and x86_64) and Windows (x86_64) on version tags, on pull requests that change the packaging, and on demand. It smoke-tests the wheels that run on their build machine with Pythons 3.12 and 3.14, and keeps wheels and sdist as artifacts; nothing is published.

The x86_64 wheels are built for x86-64-v3 (AVX2, BMI2, FMA; Haswell or later). On an older CPU they stop with an illegal-instruction error. The workflow sets this through `CARGO_TARGET_<triple>_RUSTFLAGS`, which applies only to x86_64 targets. To match the wheels in a local build, run `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C target-cpu=x86-64-v3" uvx maturin build --release`. A plain build, like a build from the sdist, targets baseline x86-64.

`tests/test_conformance.py` runs the conformance corpus; `tests/test_cross.py` checks files written by either implementation read the same through both, that both write the same bytes (data files, crosswalk files), and that the `gulfo` command behaves as `gulfo-reference` does.
