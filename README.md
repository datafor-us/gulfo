# Gulfo: Geospatial Unified Lattice Format

Gulfo is a single-file format for many attribute sets (simulation runs, scenarios, …) on one fixed grid, either regular (masked raster) or irregular (a polygon coverage stored as an arc-node topology). It has a columnar catalog of entries, balanced multidimensional chunks, lossless per-chunk codec selection, COG-like overviews for both grid types, external grid files referenced by fingerprint, and append support.

**New here? Start with the [documentation](https://datafor-us.github.io/gulfo/).** This page and the ones below have the details.

- [SPEC.md](SPEC.md): format specification, draft 0.1
- [ANALYSIS.md](ANALYSIS.md): analysis files, pipelines that derive arrays from Gulfo datasets, draft 0.1, implemented by the Rust crate (feature `analysis`), the Python module and the C API
- [crates/gulfo](crates/gulfo): the Rust implementation (reader and writer)
- [crates/gulfo-py](crates/gulfo-py): its Python module, `gulfo`, and the `gulfo` command
- [crates/gulfo-browse](crates/gulfo-browse): selection logic for interfaces that browse Gulfo data (dataset facets, catalog and axis choices, default symbology, overview level for a map scale), shared by the QGIS plugin, `gulfo-server` and the Explorer
- [crates/gulfo-wasm](crates/gulfo-wasm): `gulfo-browse` compiled to WebAssembly, for web pages
- [explorer](explorer): Gulfo Explorer, a web page that opens any Gulfo data and shows it on a map ([use it](https://datafor-us.github.io/gulfo/explorer/)), and the TypeScript packages it's made of, for viewers of your own
- [crates/gulfo-c](crates/gulfo-c): its C ABI ([gulfo.h](crates/gulfo-c/include/gulfo.h)) and Fortran module ([gulfo.f90](crates/gulfo-c/fortran/gulfo.f90))
- [qgis-plugin](qgis-plugin): a QGIS plugin (3.44 LTR and 4.x) for browsing and displaying Gulfo files, collections, libraries and analyses
- [reference](reference): `gulfo_reference`, an independent Python reader and checker written from the spec alone, which the Rust implementation's files are checked against
- [conformance](conformance): files a reader must decode or reject, for checking implementations
- [docs](docs): the documentation site
- [benchmarks](benchmarks): scripts that reproduce the figures in SPEC.md, this README and the documentation site, on synthetic data

`gulfo` is the module to use. `gulfo_reference` only reads and validates files (`python -m gulfo_reference check FILE`).

## Usage

```python
import numpy as np, gulfo

# irregular grid as a shared grid file (Hilbert storage order + quadtree overview cells).
# Clean once into a valid coverage (the result is the canonical grid), then store it as a
# topology. Building grids needs shapely (gulfo[geo]).
geoms = gulfo.clean_coverage(shapely_geoms, quantum=1e-4)       # 0.1 mm
grid = gulfo.IrregularGrid.from_geometries(ids, geoms, "EPSG:32615")   # -> topology encoding
gulfo.write_grid("grids/zones_v001.gulfo", grid).close()

with gulfo.create("temp_daily.gulfo", grid_file="grids/zones_v001.gulfo") as f:
    # dims (entry, calendar_day, cell): the catalog identifies runs, axes are shared by all runs
    a = f.create_array("temp", "float32", axes={"calendar_day": days},
                       chunks=(1, 366, 256), overview="mean")
    a.append(catalog_df, values)            # values: (entries, days, cells)

# the data file references the grid by fingerprint only; the reader says where grids are
# (a grid file, a directory of them, a {fingerprint: path or URL} mapping, a grid object, ...)
grids = gulfo.Grids("grids/")

with gulfo.open("temp_daily.gulfo", "a", grids=grids) as f:  # later: more runs, or later years
    f["temp"].append(more_catalog)                           # rows only; data comes later
    f["temp"].write(one_year, entry=4, calendar_day=366)     # region write at axis positions
    f["temp"].coverage()                    # catalog + runs of days with data, per entry
gulfo.compact("temp_daily.gulfo", grids=grids)  # once the run is complete: rewrites only the tail

with gulfo.open("temp_daily.gulfo", grids=grids) as f:
    a = f["temp"]
    m = a.read(run_id=500, calendar_day=np.datetime64("2020-07-01"))   # map
    s = a.read(cells=[350])                                                     # ensemble series
    y = a.read(cells=[350], calendar_day=(np.datetime64("2020-01-01"), np.datetime64("2020-12-31")))
    o = a.read(entries=0, calendar_day=np.datetime64("2020-07-01"), level=2)    # overview map
    df = s.to_polars()                                                          # long format
```

Float `mean` and `sum` overviews are rounded to the decimal places of the first data written (here, values with 2 decimals give overviews with 2), since finer digits are float noise that no codec compresses. Pass `overview_decimals=` to `create_array` to set the places yourself, or `None` to keep the unrounded results.

An array can have any number of axes, including none. Here a categorical axis and a year axis make the catalog one row per run:

```python
a = f.create_array("damage", "float64",
                   axes={"asset_type": gulfo.Axis([1, 2, 3, 4, 5], sorted=False), "calendar_year": years},
                   chunks=(1, 5, 6, 8192), overview="sum")      # dims (entry, asset_type, calendar_year, cell)
a.read(scenario_id=7, asset_type=[1, 3], calendar_year=2050)   # catalog columns and axes select alike
a.extend_axis("asset_type", [6])                               # append values; existing chunks stay valid
```

A file can also hold arrays over some cells of a grid only, such as the answer to a query for a few hundred cells: `gulfo.create(path, grid_file=grid, cells=ids)` with the cell ids in the grid's storage order (sort them by `grid.index_of(ids)`). It references the whole grid's fingerprint, lists its cells, and has no overview levels; `f.grid.type` is then `"subset"`.

For regular grids, use `gulfo.RegularGrid(crs, transform, (h, w), mask=...)` with chunks like `(entry, calendar_year, y, x)` or `(entry, y, x)`, and `window=` or `bbox=` selection. `gulfo.create(path, grid, stream=True)` writes a file that can be sent while it is written (an HTTP response, say): it only ever appends, and each `flush()` is a commit point that a cut-off copy still opens at. Streams are read as they arrive with `gulfo.stream.iter_stream(fileobj)` (`import gulfo.stream`).

### Compaction

Chunks, slices, overview tiles and compaction merges are encoded, and chunks read are decoded, on a thread pool (`workers=` on `create`, `open` and `compact`; default up to 8). The records are written in the same order as with one thread, so the file is byte-identical.

Writes that fill part of a chunk are stored as slices: just the new part, encoded quickly, without reading the chunk. They stay slices until compaction, which merges each chunk's slices into one fully encoded chunk, so a run written one year per session leaves little dead space (only per-session metadata). Compact explicitly once a run is complete. To compact in the middle of a run, pass `merge="full"`: it merges only the chunks whose slices cover them (for a run written one year per session, those with all their years) and leaves the chunks still filling as slices, so no chunk is merged twice. `gulfo.open(path, "a", merge_full=True)` does this automatically when the session fills a chunk. On a synthetic 45-year raster with 15-year chunks (`benchmarks/raster_figures.py`), that spread most of the merging over the run: the final compaction took 3 s instead of 10 s, and the file peaked at 0.23 GB instead of 0.25 GB. (`compact_threshold=2.0` compacts when the file is twice its live size instead, but slices count as live, so it rarely triggers while a run is written.)

- `gulfo.compact(path)` works in place. Records before the first dead region stay where they are, and only the tail is rewritten, through a journal file so a crash can't corrupt the file. Readers must not have the file open while it runs.
- `gulfo.compact(src, dst)` writes a fully compacted copy, which you can `os.replace` over the original while readers are active.

Compaction rewrites the tail from the first chunk that changed, so its cost depends on whether runs share chunks. With a synthetic 4-run dataset (ten years of daily float32 values on 2,000 polygons, chunks `(entry, 366, 256)`; `benchmarks/daily_figures.py`), written one year per session and compacted after each run:

| Entry chunk | Rewritten per compaction (runs 1-4) | Final size |
|---|---|---|
| 1 run | 6.8, 6.8, 6.8, 6.8 MB | 27.3 MB |
| 4 runs | 9.2, 13.9, 22.6, 27.0 MB (the whole file) | 27.0 MB |

So for compact-per-run workflows, make the entry chunk no larger than the set of runs that finish together. Sharing chunks across runs saved only about 1% here.

Most of compaction's time goes into encoding the merged chunks. By default each chunk ranks the array's codec pipelines and keeps the smallest result. When you know which pipeline suits your data, declaring just that one makes compaction faster for a small cost in size. On the same synthetic integer raster (0.22 GB compacted), `pipelines=[[{"name": "delta", "axis": 1}, {"name": "pcodec", "level": 8}]]` compacted in 8 s instead of 10 s, and the file was 0.04% larger. For integer arrays with a time axis, `codec_selection="first"` gives the same result with the default list, which puts that pipeline first. When a merged chunk follows one already compacted along the time axis (as with `merge_full`), it reuses that chunk's pipeline instead of ranking, falling back to ranking if the result is more than 25% larger per value. On that raster, every chunk picks the same pipeline as the time block before it, so this cut the second mid-run compaction from 4 s to 2 s, with no change in size.

Compact before publishing a file. Until then, each partly written chunk is a set of slices, and reading a chunk costs one record per slice. Compaction may not shrink the file much: slices use the array's first pipeline, and for these float series that is already the one that wins, so with an entry chunk of 1 run the file was 27.3 MB both just before the last compaction and after it.

### Memory

`max_memory=` (bytes, on `create`, `open`, `compact` and `open_collection`) trades speed for a lower peak. It caps the chunks being worked on at once: decoded, encoded, merged, or aggregated into an overview. It also caps the bytes fetched per read batch and, for URLs, the cache and request size (unless set in `reader_options`). The cost of each chunk is estimated from the chunk shape. One chunk at a time is the floor, so a budget smaller than about 8 chunks runs serially. Smaller chunks lower that floor.

The budget doesn't cover arrays you hold yourself. Write large regions in windows (`write(..., window_origin=...)`), and read large selections in parts or into an array you provide, such as a memory map. `gulfo` doesn't copy these arrays when they are C-contiguous and of the array's dtype: it encodes `append` and `write` data straight from them, and fills `out=` in place:

```python
f = gulfo.open("big.gulfo", max_memory=256 << 20)
out = np.lib.format.open_memmap("year.npy", "w+", dtype="int32", shape=(1, 1, 8000, 8000))
f["depth"].read(run=3, year=2040, out=out)
```

Measured with `benchmarks/memory_figures.py` (`gulfo`, each phase in a fresh process) on a synthetic 2048×2048 int32 raster with 15 years (a 240 MB array; chunks `(1, 15, 512, 512)`, 15 MB each; 8 workers). Each value is peak memory above the arrays the caller holds:

| `max_memory` | Write | Overviews | Read | Compact (15 one-year slices per chunk) |
|---|---|---|---|---|
| none | 556 MB, 0.7 s | 160 MB, 0.9 s | 196 MB, 0.1 s | 557 MB, 0.9 s |
| 512 MB | 333 MB, 0.8 s | 264 MB, 0.8 s | 136 MB, 0.1 s | 343 MB, 0.9 s |
| 256 MB | 196 MB, 1.1 s | 236 MB, 0.9 s | 68 MB, 0.1 s | 179 MB, 1.3 s |
| 128 MB or less | 85 MB, 2.2 s | 96 MB, 1.3 s | 34 MB, 0.2 s | 83 MB, 2.2 s |

Peaks vary by about 10% between runs. Overviews vary more, because they are built in the same process right after the write (69 to 160 MB without a budget).

The budget doesn't cover the catalog or the index pages read so far either. They are small next to the chunks.

### Collections

When a single file would grow too large, or several writers produce data independently, write one file per run (or per scenario) on a shared grid file and read them as one:

```python
c = gulfo.open_collection(sorted(glob.glob("depth/depth_*.gulfo")), grids="grids/")   # or an index file / URL
a = c["depth"]                                      # same select/read API as a single file
a.read(run_id=501, window=(0, 512, 0, 512))         # reads only the member file holding run 501
a.read(window=(4500, 4501, 9500, 9501))             # point series across every member, one array
a.members(run_id=501)                               # member file of each entry
gulfo.write_collection_index("depth/depth.gulfoc", sorted(glob.glob("depth/depth_*.gulfo")), grids="grids/")
c = gulfo.open_collection("depth/depth.gulfoc", grids="grids/")   # combined catalog + axes, opens in one read
```

Splitting lets runs be written concurrently and compacted on their own. It isn't needed to keep opens or commits fast: the chunk index is paged by entry chunk, so a commit rewrites only the pages it changed and a read loads only the pages it needs (SPEC.md §4.6).

Members must share the grid, dtype, fill value, catalog schema and axes. A sorted axis (such as years) may be shorter in some members, and the missing positions read as the fill value. The index records each member's footer. A member that was only appended to (more years, same entries) keeps the index valid. Anything else makes opening that member raise `CollectionError` until the index is rewritten.

### Libraries

A library is a `gulfo-library.json` listing the Gulfo files under a directory: datasets with their arrays, catalog values, axes and coverage; grids with bounding boxes; and crosswalks. It is written from the files' footers alone, and serving the directory over HTTP makes it a browsable catalog (SPEC.md §8.3):

```python
gulfo.write_library("outputs/", title="Model outputs")   # or: gulfo library outputs/ --title "Model outputs"
lib = gulfo.open_library("https://example.org/outputs/")  # a path, a directory, or a URL prefix
[d["id"] for d in lib.datasets]
ds = lib.dataset("stage")                                 # by id: reads only what you select
ds["stage"].read(year=2040, window=(0, 512, 0, 512))
f = lib.open("stage/annual.gulfo")                        # the file itself; grids are found through the library
f = gulfo.open(url, grids=lib)                            # or pass a library (or its path / URL) as grids=
lib.stale()                                              # records whose file changed since (`gulfo stale outputs/`)
```

A subdirectory with its own `gulfo-library.json` is linked as a child rather than scanned, so build nested libraries from the leaves up.

### Crosswalks

A crosswalk says which cells of one grid overlap which cells of another, and by how much, so values can be projected from one grid onto the other (SPEC.md §1.7, §3.8, §3.9). Irregular → irregular crosswalks (`overlay`: overlapping cell pairs and their intersection areas) and regular → irregular ones (`zones`: the cell holding each pixel's centre) are stored in crosswalk files; regular → regular ones (`resample`) follow from the two grids and aren't stored. Each serves both directions:

```python
gulfo.write_crosswalk("xw/dem_to_zones.gulfo", "grids/dem_grid.gulfo", "grids/zones_v001.gulfo")   # needs shapely
with gulfo.open_crosswalk("xw/dem_to_zones.gulfo", grids="grids/") as x, gulfo.open("depth.gulfo", grids="grids/") as f:
    by_zone = x.project(f["depth"].read(run=1), "mean")        # also sum, min, max, count, mode
    back = x.project(by_zone, "mean", reverse=True)              # zones -> pixels
x = gulfo.Crosswalk.resample(fine, coarse)                        # two open files on regular grids
```

Building irregular grids, cell geometries (`f.grid.geometries()`) and writing crosswalks need shapely; install `gulfo[geo]`, which also brings pyproj for comparing CRSs and for the WGS84 boxes in libraries.

### Analyses

An analysis file (ANALYSIS.md) derives arrays from Gulfo datasets through a pipeline of steps: expressions, selections, reductions over catalog columns or axes, and projections to another grid. Its outputs are read like arrays, and a read computes only the selection it asks for:

```python
a = gulfo.open_analysis(text="""
gulfo_analysis: 1
inputs:
  depth: {href: depth.gulfo, array: depth}
steps:
  - calculate: "depth > 1"
  - reduce: {by: [scenario], aggregate: mean}
outputs:
  exceedance: {overview: mean}
""", base="runs/")
p = a["exceedance"].read(scenario="s2", window=(0, 512, 0, 512))   # computed on read
q = a["exceedance"].read(level=2, prefer="speed")                    # from the inputs' overviews
a.materialize("exceedance.gulfo")                                     # exact overviews; later reads use it
```

`benchmarks/analysis_figures.py` compares the engine with the same computation in NumPy on full reads, and in Polars on a frame built beforehand with one row per valid value. The dataset is a synthetic float32 depth on a 1024×1024 masked raster (about 70% of cells inside the mask), with 16 entries (4 scenarios × 4 runs) and 5 years: 335 MB, chunks `(1, 5, 256, 256)`. The engine and NumPy columns include reading and decoding; the Polars column doesn't. On 12 cores, best of 5:

| Analysis | Engine | NumPy | Polars (long) |
|---|---:|---:|---:|
| calculate: `where(depth > 0.3, depth * 3.2808, 0)` | 0.50 s | 0.83 s | 0.60 s |
| reduce: mean over the runs of each scenario | 0.60 s | 0.79 s | 2.59 s |
| probability: fraction of runs with depth > 1 | 0.67 s | 0.94 s | 2.52 s |
| domain: cells with depth > 1, per entry and year | 0.45 s | 0.31 s | 0.15 s |
| probability, 128×128 window | 57 ms | 58 ms | 43 ms |
| probability, overview level 2, `prefer="speed"` | 52 ms | 59 ms | |
| probability, overview level 2, exact | 0.64 s | | |

Materializing the probability with its overviews took 1.6 s; an exact level 2 read from the result then took 6 ms. The engine evaluates in blocks of whole chunks, in parallel, and runs each block's chain of steps, from decoded values to output, over cache-sized tiles; reductions and projections fold their sources a tile at a time. It computes in float64 and tracks missing values only where some are missing. It is faster than NumPy on whole-array calculations and reductions, slower on the domain sum, and faster than a long frame on reductions. Selections read only the chunks they need.

### Remote reading

`gulfo.open` and `gulfo.open_collection` accept `http(s)://` URLs and read them with HTTP range requests:

```python
f = gulfo.open("https://example.org/depth/depth_000.gulfo",
              grids={fingerprint: "https://example.org/grids/dem_grid.gulfo"},
              reader_options={"tail": 1 << 20, "gap": 1 << 16, "workers": 8,
                              "max_request": 8 << 20, "cache": 128 << 20})
```

- The first request fetches the last `tail` bytes. Writers and compaction place all the metadata needed to open a file just before the footer, so this one request usually holds everything.
- Chunk reads whose ranges are less than `gap` apart are merged into requests of up to `max_request` bytes, and up to `workers` requests run in parallel. The cap spreads a large read (a whole map at full resolution) over the connections instead of sending it as one long response.
- Chunk ranges read are kept in an LRU cache of up to `cache` bytes. A chunk spans several positions of the named axes, so stepping along them (the next year of the same window) usually needs no requests.
- `open_collection` takes the same `reader_options`, for the index and every member.
- Requests go through the proxy that `ALL_PROXY`, `HTTPS_PROXY` or `HTTP_PROXY` names, except for `NO_PROXY` hosts. `reader_options={"proxy": url}` sets another (`http`, `https`, `socks4`, `socks4a` or `socks5`), and `"proxy": ""` connects directly.
- `reader_options={"fetch": f}` hands the requests to another HTTP client, such as a host application's (for its proxies, authentication and certificates). `f` takes a list of `(url, range)` pairs (`range` is a `Range` header value, or None for the whole resource), plus `(url, None, body)` triples for a POST of a JSON body to a Gulfo server, and returns, in order, a `(status, content_range, body)` tuple or an exception for each. Gulfo still checks the statuses and ranges, merges, splits and caches. One call carries all the ranges a read needs, so `f` should make them concurrently. In Rust, the same is a `Transport` in `HttpOptions`; without the `http` feature, a transport is the only way to read URLs.
- Grid sources at URLs take their own options: `gulfo.Grids(url, reader_options=...)`.
- `f.io_stats` reports the ranges asked for, the requests issued and the bytes they returned; a collection's `io_stats` sums them over the members opened so far.

Remote files are read-only. Don't compact a file in place while it is being served (§6.1 in SPEC.md); compact it to a new name and swap.

### Servers

Reading files over HTTP fetches whole chunks, which is slow on slow connections and for analyses that read a lot of data. A Gulfo server (SERVER.md) runs next to a library and sends just the values a read selects. It evaluates analyses next to the data and sends only the results:

```sh
cargo run --release -p gulfo-server -- serve /data/library
```

With the Explorer built in (SERVER.md §7.1), opening the server's address in a browser shows the library on a map.

Clients need no changes. The library record the server serves names its API. `gulfo.browse.Browser` (and so the QGIS plugin) and analyses whose inputs are library datasets read selections, browse the catalog and run analyses through the API, and get the same bits as reading the files. In Python, `Library.dataset(id)` reads through the server too. The files are still served as they are, so `Library.open` still returns a `File` that reads its file directly. `gulfo.open_library(url, reader_options={"direct": True})` makes everything read the files.

### Speed

`benchmarks/speed_figures.py` times `gulfo` on two synthetic datasets: a 2048×2048 int32 raster with 15 years (240 MB, chunks `(1, 15, 512, 512)`) and 10 years of daily float32 values for 2 runs on a 10,000-polygon topology grid (290 MB, chunks `(1, 366, 256)`). Reads are timed locally and over HTTP from a local range server that adds 20 ms per request and sends each response at 100 MB/s. On 12 cores, best of 3 for reads:

| Operation | Local | HTTP (requests) |
|---|---|---|
| raster: write, with overviews | 1.5 s | |
| raster: write one year per session, then compact | 1.3 + 1.2 s | |
| raster: read the whole array | 0.10 s | 0.21 s (4) |
| raster: read one year | 0.03 s | 0.13 s (4) |
| raster: 256×256 window, all years | 0.01 s | 0.05 s (2) |
| daily: build and write the grid | 5.6 s | |
| daily: write, with overviews | 2.8 s | |
| daily: cell geometries, level 0 | 0.08 s | 0.14 s (2) |
| daily: one cell, all runs and days | 0.01 s | 0.10 s (20) |
| daily: one day, all cells and runs | 0.01 s | 0.08 s (2) |
| daily: overview level 2, all days | 0.01 s | 0.08 s (18) |

Most of the raster's time goes into the codecs (pcodec, zstd). Over HTTP, reads are dominated by the per-request latency, so they cost a few requests each: chunk reads that are adjacent in the file are merged into one request.

The x86_64 `gulfo` wheels are built for x86-64-v3 (AVX2, BMI2 and FMA), so they need an Intel Haswell or AMD Excavator CPU (2013–2015) or later. On an older CPU, `gulfo` stops with an illegal-instruction error. The arm64 wheels have no such requirement. Decoding pcodec chunks is the main gain: reading the whole raster takes about 20% less time on one worker and about 10% less with the default workers. The figures above come from builds for baseline x86-64. Builds from source (the sdist, `maturin develop`) also target baseline x86-64 unless you set `RUSTFLAGS="-C target-cpu=x86-64-v3"`.

## Tests

```sh
cargo test                              # the Rust implementation and its C ABI
(cd crates/gulfo-py && uv run pytest)   # the gulfo module, its files checked with the independent reader
(cd reference && uv run pytest)         # the independent reader and checker
```

`conformance/` holds a corpus of Gulfo files with the values a reader must decode from them and the files it must reject, for checking other implementations against the format ([conformance/README.md](conformance/README.md)). The corpus is written by the Rust implementation (through `gulfo`), and its expected values are read with the independent reader. The tests check that both readers pass it and that rebuilding it reproduces the committed files byte for byte. After an intended format or writer change, rebuild it with `uv run --project crates/gulfo-py python conformance/generate.py`, and check the independent reader against it with `uv run --project reference python conformance/generate.py --check`.

GitHub Actions runs all of this on every push and pull request (`.github/workflows/ci.yml`), along with rustfmt, clippy in both feature configurations, a build with the oldest supported Rust (`rust-version` in `Cargo.toml`), the Explorer's tests in Chromium and Firefox, the Python tests on the oldest and newest supported Pythons, ruff, and the license files (below). `.github/workflows/wheels.yml` builds the `gulfo` wheels (see [crates/gulfo-py](crates/gulfo-py/README.md#development)).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

The `gulfo` wheels contain compiled code from the Rust crates they depend on. `crates/gulfo-py/THIRD_PARTY_LICENSES` lists those crates with their licenses and notices, and is included in every wheel and sdist. `explorer/packages/client/THIRD_PARTY_LICENSES` does the same for the Explorer's WebAssembly. After changing dependencies, regenerate both with `python crates/gulfo-py/about/generate.py` (needs `cargo install --locked cargo-about --features cli`); CI checks that they are up to date.
