# Gulfo server

A Gulfo server runs next to a library of Gulfo files, or in front of a library at another host. It reads the files for its clients and sends just the values they select, not whole chunks. It evaluates analyses where the data are and sends only the results, and it answers catalog queries.

Clients that read files directly keep working: the server still serves the files as they are, with range requests. Gulfo clients find the server's API in the library record and use it instead, with no change to their code.

This document describes the server (`crates/gulfo-server`) and protocol version 1.

## 1. Running a server

```sh
cargo run --release -p gulfo-server -- serve /data/library            # a directory
cargo run --release -p gulfo-server -- serve https://example.org/lib/  # a library at another host
```

The root is either a directory or the URL of a directory that holds `gulfo-library.json`. For a directory without a library record, the server builds one in memory, as `gulfo.write_library` would. The server listens on `--addr` (default `127.0.0.1:8080`).

| Option | Default | |
|---|---|---|
| `--no-custom-analyses` | off | evaluate only the library's analyses, not documents that clients send (§5) |
| `--no-files` | off | serve the library record but not the files; clients must then use the API |
| `--cors-origin ORIGIN` | none | allow web pages from `ORIGIN` (repeatable; `*` for any) to call the server |
| `--max-elements N` | 2²⁴ | the most elements one read may select |
| `--max-download N` | 2²⁷ | the most values one download may hold (§8.7) |
| `--max-body BYTES` | 1 MiB | the largest request body |
| `--timeout SECS` | 60 | how long one request may work before it fails with `timeout` |
| `--concurrency N` | the number of cores | requests that work at once; others wait |
| `--analysis-cache N` | 256 | analyses kept by handle (§5) |
| `--chunk-cache BYTES` | 1 GiB | decoded chunks kept for later reads (0: none; §6) |
| `--map-cache BYTES` | 512 MiB | projected grids and drawn maps kept (§8) |
| `--download-cache BYTES` | 10 GiB | downloads made as files kept on disk (§8.7) |
| `--download-keep SECS` | 3600 | how long such a file is kept after it was last asked for (0: not at all) |
| `--temp-dir DIR` | the system's | where the server makes its directory for temporary files. On systems where the default, usually `/tmp`, is in memory, name one on disk |
| `--public-url URL` | from each request | the server's URL as clients see it, for the absolute URLs map services give out (§8) |
| `--watch SECS` | 5 (60 for a URL root) | how often to look for changed files (0: never; §6.1) |
| `--max-age SECS` | none | how long clients and caches may reuse `GET` answers without asking (§6.1) |
| `--no-explorer` | off | don't serve Gulfo Explorer at `explorer/` (§7.1) |
| `--no-samples` | off | don't offer the public sample datasets in the Explorer (§7.1) |
| `--explorer DIR` | the built-in one | serve the web files in `DIR` at `explorer/`, and the built-in Explorer's for those it doesn't have |

With a URL root, the server reads the upstream files with range requests, so they stay cached close to the server. Requests for files are redirected to the upstream host.

The server has no authentication. To restrict access, put it behind a reverse proxy that authenticates requests (nginx, Caddy, an OAuth proxy, and so on). The proxy should pass through `POST` requests and the `Range` header. If the server is reached under a path prefix, the proxy must strip that prefix: all URLs the server gives out are relative to the library record.

## 2. Discovery

A client opens `gulfo-library.json` as usual. The server adds a `server` object to it:

```json
"server": {
  "gulfo_server": 1,
  "api": "api/v1/",
  "revision": "3f9a0c2e71b4d855",
  "custom_analyses": true,
  "files": true,
  "limits": {"max_elements": 16777216, "max_body": 1048576, "timeout": 60.0},
  "maps": {"root": "ows/", "wms": "ows/wms"},
  "features": "ogc/",
  "zarr": "zarr/",
  "stac": "stac/"
}
```

`gulfo_server` is the protocol version, and `api` is the API's URL relative to the library record. `revision` names the state of the files the server is serving and changes when they change (§6.1). `maps` holds the relative URLs of the map services (§8), in servers built with them: `wms` is the whole library's, and an array's are under `{root}{dataset}/{array}/`. `gulfo_browse::urls` writes them for a selection, and `Browser.state` gives them as `maps`, always written the same way so that caches see one URL per map. `features` is the OGC API's URL (§8.6), `zarr` is where the Zarr stores are (§8.8), and `stac` is the STAC catalog's URL (§8.9). Gulfo readers that know the protocol use the API when they look up datasets by library id: `gulfo_browse::Browser` and `gulfo_browse::open_dataset` (and so the Python `gulfo.browse.Browser`, `Library.dataset` and the QGIS plugin), and analysis inputs given as `{dataset: id}`. Opening a file itself (`gulfo::File`, Python's `Library.open`) still reads the file directly. Older readers ignore the object and read the files.

Clients can still read the files directly: set `HttpOptions.direct` in Rust, or `reader_options={"direct": True}` in Python. A server reading an upstream library always reads its files directly.

`GET api/v1/` returns the `server` object with the library's `title` and the server's `version`.

## 3. Requests and messages

Every endpoint takes its parameters either as a query string (`GET`) or as a JSON object body (`POST`). The two forms are equivalent. Clients use `GET`, which caches, unless the URL would be longer than 2000 bytes; then they use `POST`.

Most datasets are named in one of three ways:

- `id`: a dataset id in the library;
- `path`: a file, collection or analysis relative to the library record (SPEC.md §6.3). This is refused with `forbidden` when the server runs with `--no-files`;
- `analysis`: a handle from `POST analyses` (§5).

### 3.1 Bundles

Binary answers are bundles, with media type `application/vnd.gulfo-frame`:

| Bytes | |
|---|---|
| 4 | `GFRM` |
| 1 | version, 1 |
| 4 | header length *n*, u32 little-endian |
| *n* | header, JSON |
| rest | payload |

The header refers to parts of the payload as `{"offset", "length"}`, counted from the start of the payload. An array is such a reference plus `dtype`, `shape` and `pipeline`, a codec pipeline as in SPEC.md. The pipeline is pcodec where it applies, otherwise bytes and zstd. Every pipeline is lossless, so reads through a server give the same bits as reading the files.

### 3.2 Positions

A selection is one list of positions per dimension. Dimensions are separated by `;` and positions by `,`. A run of consecutive positions is written `a-b`, and `*` means every position of the dimension. For example, `0;2,5;100-199;*` selects position 0 of the first dimension, positions 2 and 5 of the second, 100 through 199 of the third, and all of the fourth. Positions may be in any order and may repeat; the result follows the order given.

## 4. Endpoints

All paths are relative to the API URL.

### 4.1 `GET datasets`

The library's datasets, for browsing: the list `gulfo_browse::Browser::datasets` gives (JSON).

### 4.2 `state`

A cascading selection. In a `POST`, the body is a selection request and the answer is its state, as `Browser::state` documents (JSON). The state contains the choices at each stage (facet, dataset, array, catalog columns, axes) with the options still available, the full selection, and the read that the selection names. A client can therefore build a selection interface from the server alone.

If the server draws maps (§8), the state also has `maps`, the URLs of what's selected: `wms`, `xyz` (a template), `tilejson`, `image` and `legend` (JSON, §8.5). For an array on an irregular grid there's also `cells`, a template of the grid's own vector tiles (§8.3).

A `GET` gives the same answer for a selection in the URL, and can be cached (§6.1). A web page on another origin can send it without a preflight request:

```
state?dataset=stage&array=stage&scenario=b&year=2030
```

| Parameter | |
|---|---|
| `dataset`, `array` | the dataset's id and the array's name |
| `facet_{name}` | a facet's value, as text |
| a dimension's name, or `dim_{name}` | its value, as in map URLs (§8.1) |
| `tool` | a dimension tool: the request's `tool`, as JSON |
| `compact=true` | gives long choices as ranges |

As in a `POST`, everything is optional, and what names nothing the library has is ignored.

**Long choices.** An axis of the days of decades has thousands of options, which take a megabyte. With `compact=true` in the URL, or `"compact": true` in the body, a choice of more than 100 options that are whole numbers or times at regular steps has `ranges` in place of `options`:

```json
"ranges": [{"first": "2020-01-01", "last": "2024-12-31", "step": "P1D", "count": 1827}]
```

They hold the available values, in order: a gap between two ranges has none. `step` is a number or an ISO 8601 period, and is left out of a range of one value. A choice keeps its `options` if any of them has a label, description or group of its own, if the values don't go up, or if there would be more than one range for every ten options.

### 4.3 `dataset`

Everything a client needs to plan reads of a dataset (`id`, `path` or `analysis`), as a bundle whose header holds:

- `kind` (`file`, `collection`, `analysis`), `title`, `attrs`, `identity`;
- `grid`: `{"fingerprint"}` of the dataset's grid. For a subset grid, it also holds `subset`, a reference to the full grid's cell numbers (uint64);
- `arrays`: for each array, `name`, `grid`, `dtype`, `fill`, `levels`, `chunks`, `attrs`, `overview`, and:
  - `catalog`: a reference to the catalog table encoded as in SPEC.md, plus `catalog_rows`;
  - `axes`: each axis with `name`, `sorted`, `dtype`, `attrs`, `extra`, and references to `values` and `bounds` (or null);
  - `exact`: `{"exact": [...], "speed": [...]}`, a flag per level saying whether a read at that level with that preference gives exact values (ANALYSIS.md).

### 4.4 `GET grid?fingerprint=F`

A Gulfo file holding the grid with fingerprint `F`, which supports range requests. It is the library's grid file when the library lists one (for an upstream root, a redirect to it), else a file the server writes for the grid. Clients read it the way they read grid files directly: the tail first, then only the parts they use, such as cell geometry when drawing. Clients ask for each grid once and keep it in their grid cache.

### 4.5 `read`

Values of one array: `array`, `idx` (§3.2), the dataset, and optionally:

- `level`: the overview level (default 0);
- `prefer`: `exact` or `speed`, for analyses (ANALYSIS.md). Without it, analyses read exactly;
- `enc`: `pco` (default), `zstd` or `raw`;
- `base`: positions (§3.2) the client has already read, with as many positions in each dimension as `idx`;
- `rev`: the revision (§6.1) of the files the client read `base` from. If it isn't the current one, the server ignores `base`.

The answer is a bundle with the result under `array`, `exact` (whether the values are exact) and `revision`, the revision of the files it was read from. A read that selects more than `max_elements` fails with `limit`. Clients split large reads along their longest dimension and send the pieces at once, so a single map or time series never hits the limit.

With `base`, the server may answer with the difference from the values at `base` instead, marked `"delta": true`. Integers are differences with wrapping (`x - base`, in the array's type). Floats are the XOR of their bits, as `uint32` or `uint64`. The client restores the values exactly: `base + d`, or `base ^ d`. The server sends the difference only when it encodes to less than nine tenths of the values themselves. Stepping along an axis, such as one year to the next, often changes few values, so the difference is much smaller. Clients keep recent reads and name as `base` the latest read that differs from the new one in at most one dimension. A repeated read is answered from memory for 30 seconds. After that it is sent with the kept read as its base, so while the files are unchanged the answer is a difference of zeros, a few bytes long.

### 4.6 `coverage`

For an array of a collection (`array` and the dataset): the catalog rows that have data, as a bundle with `coverage`, an int64 array with one row per entry, or null when every row has data.

### 4.7 Errors

Errors are JSON, `{"error": message, "kind": kind}`:

| Kind | Status | |
|---|---|---|
| `value` | 400 | a bad parameter, position or value |
| `analysis` | 400 | an analysis that doesn't build or evaluate |
| `forbidden` | 403 | refused by the server's options (custom analyses, paths) |
| `not_found` | 404 | no such dataset, grid or endpoint |
| `handle` | 404 | an analysis handle the server no longer has: post the analysis again |
| `limit` | 413 | a read over `max_elements` |
| `timeout` | 503 | the request ran out of time |
| `format`, `grid`, `collection`, `io` | 500 | a problem reading the data |

Messages never contain the server's local paths. The Rust client turns errors back into Gulfo errors: `value`, `limit` and `forbidden` become value errors, `not_found` and `handle` become not-found I/O errors, and `timeout` becomes a timeout error.

## 5. Analyses

`POST analyses` builds an analysis on the server. The body is one of:

- `{"id": ..., "params": {...}}`: an analysis or template in the library, with its parameters;
- `{"doc": ..., "format": "yaml" | "json", "params": {...}}`: an analysis document (ANALYSIS.md). It is refused with `forbidden` under `--no-custom-analyses`.

The answer is `{"handle", "outputs"}`. The handle names the analysis in `dataset`, `read` and `coverage` requests. It is derived from the body, so the same analysis always gets the same handle. The server keeps the last `--analysis-cache` analyses, and their caches, in memory. When a request names a handle the server no longer has, it fails with kind `handle`, and the client posts the analysis again and retries. Clients don't need to clean up handles.

A document's inputs resolve inside the server's root. Inputs may name library datasets by `dataset` id, or files by `href` relative to the root. An `href` that leads outside the root (with `..`, an absolute path, or another host) fails.

Gulfo clients use the server for analyses automatically:

- a library analysis opened by id, or a dimension tool's instance, is posted by id;
- in `gulfo_browse`, an analysis document whose inputs are all library datasets is posted as a document when the server accepts custom analyses. Otherwise the client evaluates it locally, reading its inputs through the server.

Either way, the results have the same bits as evaluating the analysis locally.

## 6. Limits and caching

- Each request runs with a deadline of `--timeout`. Analyses and reads check it between chunks and fail with `timeout` when it passes.
- At most `--concurrency` requests work at once; the rest wait their turn.
- The server keeps open datasets, grids and analyses in memory, until the files change (§6.1).
- The server keeps recently decoded chunks, up to `--chunk-cache` bytes, so reads that touch the same chunks again (the next cell's series, a map panned back) skip fetching and decoding them. Requests that need the same chunk at the same time decode it once. When a small part of a chunk is needed and its encoding lets that part be decoded alone, only the part is decoded the first time, and the whole chunk is decoded and kept when it's needed again. A chunk larger than a quarter of the budget is not kept, nor are the chunks of a large download.
- Clients keep the values of recent reads of each dataset, up to the HTTP `cache` budget, and read them again from memory (§4.5). A read larger than a quarter of the budget is not kept.
- The server keeps the polygons of irregular grids, projected for drawing, and recently drawn maps, up to `--map-cache` bytes.
- JSON answers and the library record are compressed with Zstandard or gzip for clients that send `Accept-Encoding`, in a server built with map services (§8). Bundles (§3.1) hold compressed values already.
- The server keeps downloads it has made as files on disk, up to `--download-cache` bytes and for `--download-keep` seconds (§8.7).

### 6.1 Changing files

Every `--watch` seconds, the server checks whether its files have changed. For a directory, it looks at the path, length and modification time of each file under the root (dotfiles excepted). For a URL root, it reads the library records, the analysis documents they name, and, for each Gulfo file and collection they name, the 32-byte trailer and the header of the footer record it points to. Together these change with every commit and every replaced file (SPEC.md §2.4). That is two small range requests per file, so a URL root is checked less often by default. On Unix, `SIGHUP` makes the server reload at once.

When the files have changed, the server rebuilds its library, catalog and grids and starts answering from the new files. Requests already running finish with the old ones. Open datasets and analysis handles are dropped, so clients post their analyses again (§5). Decoded chunks are kept by file version, so chunks of unchanged files stay in the cache. If the new files can't be read (a library record half written, say), the server keeps serving the old ones and logs the error. It tries again once the files change again.

The server stamps the new files with a new `revision`. Clients notice on their next request:

- `GET` answers carry `ETag: W/"<revision>"`, and the server answers `304 Not Modified` to a request with a matching `If-None-Match`. Downloads made as files (§8.7) carry a strong tag of their own instead, `"<revision>…"`. By default they also carry `Cache-Control: no-cache`, so browsers and caching proxies keep them but check each time. With `--max-age N`, they carry `public, max-age=N` instead, and may be N seconds out of date. `POST` answers carry no cache headers. Grid files from `GET grid` never change, so they are marked `immutable`.
- Read answers carry the `revision`. When it changes, the Rust client drops the reads it kept, and `base` is checked against `rev` (§4.5), so a client never combines values from different files.
- A client keeps the shape and catalog of a dataset it has opened. To see a dataset grow (a new year appended, say), open it again.

To change a library without a moment where it is half written, write new files beside the old ones and rename them into place, as `gulfo.write_library` does. A file appended in place is fine too, because the commit that makes the new data visible is the last thing written.

## 7. Web pages

### 7.1 Gulfo Explorer

[Gulfo Explorer](explorer/README.md) is a web page that shows the server's data on a map, with a dropdown for each choice. It is at `explorer/`, and `/` sends browsers there. It reads through the API, and so works with `--no-files` too. Only its *Storage* details need the files.

The Explorer is part of a server that was built when `explorer/app/dist` was there:

```sh
cd explorer && npm ci && npm run wasm && npm run build && cd ..   # explorer/README.md says what this needs
cargo build --release -p gulfo-server
```

A server built without it works the same otherwise, and `explorer/` says how to include it. `GULFO_EXPLORER_DIST` names another directory to include as it is at build time, or none when it's empty. Building with `--no-default-features --features ows` leaves out the feature `explorer` and its options.

`--explorer DIR` changes it. A directory with nothing but a `main.js` is enough, to set the title, colors, basemaps, features and so on ([the options](explorer/README.md#options)):

```js
import { createExplorer } from './gulfo-explorer.js';

createExplorer('#root', { source: '../', title: 'Estuary atlas', features: { requests: false } });
```

`source: '../'` is the server's own library. Files in the directory come before the built-in ones of the same name, and are read again for each visit. The built-in `index.html` lets the page run only scripts from this server; a directory with an `index.html` of its own, such as [a whole viewer](explorer/GUIDE.md), sets its own rules.

The *Open* dialog also offers [sample datasets](https://github.com/datafor-us/gulfo-sample-data) on GitHub Pages. The visitor's browser gets their list from there with each visit, and their data when one is opened. `--no-samples` leaves them out, for private servers and networks without internet access. A `main.js` of your own has them only if it sets `examples`.

Visitors can open other addresses and their own files with it, which their browser reads without this server; `features: { open: false }` turns that off. The default basemap comes from [OpenFreeMap](https://openfreemap.org), which is free to use but promises no availability: [the options](explorer/README.md#basemaps) can name another.

A directory named `explorer` in the root can't be reached while the Explorer is on.

### 7.2 Other pages

With `--cors-origin`, pages from those origins may call the API and read the files. Requests may use `GET`, `HEAD`, `POST` and `OPTIONS` with the `Content-Type` and `Range` headers, and the `Content-Range`, `Content-Length`, `Accept-Ranges` and `ETag` headers are exposed, as are the `Content-Crs`, `Content-Bbox` and `Content-Datetime` of OGC API maps (§8.6). `If-None-Match` and `If-Range` are allowed as request headers. The core `gulfo` crate builds for `wasm32-unknown-unknown` without its HTTP client; in a browser, requests go through a `Transport` that calls `fetch`.

## 8. Maps and downloads

The server draws maps of any array, and gives its values in common formats, for GIS programs, web maps and scripts that don't read Gulfo files. They're under `/ows/`, `/ogc/`, `/zarr/` and `/stac/`, in the default Cargo feature `ows`. A URL's path names a library dataset and one of its arrays, and its query says what to show:

```
/ows/{dataset}/{array}/map.png?scenario=b&year=2030
```

A dataset id may hold `/`. Analyses in the library work as datasets do. These URLs need no session, and the same URL always shows the same thing until the files change. Answers carry an `ETag` (§6.1).

### 8.1 Choosing what to show

Each catalog column and axis of the array is a query parameter of its name, with the value the data stores: `scenario=b&year=2030`. An analysis's parameters are given the same way, and come before a dimension of the same name.

- Whatever isn't given takes its default, as in `state` (§4.2): the array's declared default, else the first value that has data with the choices made.
- Names match whatever their case. Numbers match by value (`2030.0` is `2030`).
- `dim_{name}` always names a dimension, and `param_{name}` an analysis's parameter. They're needed when the name is also a parameter of a map service, such as `width` or `time`: `dim_time=3`. One that names nothing is an error.
- `time` chooses along the dimension that holds times: an axis or column of dates or timestamps, else one of whole years whose name contains `year`. It takes a year, a date or a time (`2030`, `2030-06-01T00:00:00Z`), `current` for the latest, or a range `start/end` for the first time in it.
- Other unknown parameters are ignored, as map clients add their own. When a parameter is repeated, the last one counts, and `dim_{name}` and `time` count before a plain name.
- A value or combination the array has no data for draws a transparent image, not an error, so a map can step through choices that have gaps. (WMS can report them: §8.4.)

### 8.2 `map.png`

One image of any extent and size.

| Parameter | Default | |
|---|---|---|
| `bbox` | the array's extent | `xmin,ymin,xmax,ymax` in `crs`, always with x (longitude) first |
| `crs` | the grid's | an EPSG code (`EPSG:3857`), or `CRS:84` for longitude and latitude |
| `width`, `height` | 512 on the longer side | in pixels, up to 4096. With one of them, pixels are square |
| `style` | `default` | the array's own style (its `style` or `categories` attribute), the name of one of its `styles` (SPEC §2.8), or a style written as JSON |
| `range` | the style's | `low,high`: the values the ends of a `stretch` or `ramp` style stand for, as they're stored |
| `transparent`, `bgcolor` | `true` | `transparent=false` fills what has no data with white, or with `bgcolor=0xRRGGBB` |

**Styles.** The server has no color ramps of its own to choose from: colors come from the data's metadata or from the request. (An array without a style, and a `stretch` without `colors`, are drawn in Viridis.) A request can write out any style that the `style` attribute can hold (SPEC §2.8), as percent-encoded JSON of up to 8192 bytes:

```
style={"type":"stretch","colors":["#d53e4f","#ffffff","#3288bd"],"min":-5,"max":5}
```

Values are in the array's stored units. This works wherever `style` does: images, tiles, TileJSON, MapLibre styles, legends, WMS and OGC API Maps. Links in the server's answers repeat it.

Each pixel shows the one cell under its centre. Values are never blended, so categories keep their exact colors. Zoomed out, the server reads the coarsest overview whose cells are no wider than a pixel. A style that spreads its colors over the data's own range uses the range of the whole array at the choice made, so every part of a map is colored alike.

The first map of a large irregular grid takes longer, as the server decodes and projects its polygons. Later maps in the same CRS reuse them, whatever array they show.

Coordinates are transformed without datum grids: NAD83 and WGS 84 count as the same, which may place data up to about 1 m from where PROJ would with its grids.

### 8.3 Tiles

```
/ows/{dataset}/{array}/tiles/WebMercatorQuad/{z}/{x}/{y}.png
```

Tiles are 256 pixels a side, with row 0 at the top. They're the web's usual ones (`EPSG:3857`), at zoom levels 0 to 24, and take `style`, `range`, `transparent` and `bgcolor` as `map.png` does. The URL suits anything that takes an XYZ template: QGIS, Leaflet, MapLibre, OpenLayers, ArcGIS.

A level or a tile that doesn't exist is an error. One outside the data is transparent.

`/ows/{dataset}/{array}/tilejson.json` is a [TileJSON 3.0](https://github.com/mapbox/tilejson-spec/tree/master/3.0.0) description of the Web Mercator tiles, with their bounds and useful zoom levels. The tile URLs in it repeat the choices in its own query. `attribution` comes from the array's or the file's attribute of that name (SPEC §2.7), as HTML with its links, and `legend` is an HTML `<img>` of the legend (§8.5).

**Vector tiles.** The cells of irregular grids also come as [Mapbox vector tiles](https://github.com/mapbox/vector-tile-spec), so that a web map can color them itself and show their values:

```
/ows/{dataset}/{array}/tiles/WebMercatorQuad/{z}/{x}/{y}.mvt
```

A tile has one layer, named after the array, with a feature per cell that has data. A feature's id is the cell's, and its properties are:

| Property | |
|---|---|
| `value` | the cell's value |
| `label` | its category's label, if there is one |
| `cell` | the cell's id |
| each attribute of the grid's cells | its value (`cell_{name}` if it's one of the names above) |
| each time, such as `2030` | with `series=true`, and where times are an axis: the value then |

Zoomed out, where cells are two pixels wide or less, tiles hold an overview's cells, which have no id or attributes. `tilejson.json?format=mvt` describes the vector tiles, with the properties they have. An array on a regular grid has none.

**Tiles of a grid.** These tiles hold a grid's cells without values:

```
/ows/grids/{fingerprint}/tiles/WebMercatorQuad/{z}/{x}/{y}.mvt
```

They're for web maps that color the cells themselves. The map loads the cells once, then fetches only values, such as `data.csv?year=2030&columns=cell,value` (§8.7), and joins them by cell id (in MapLibre, with `setFeatureState`). Every array on the grid shares the tiles, and because a grid with a given fingerprint never changes, clients and proxies may keep them for good (`Cache-Control: immutable`). A library's record gives each dataset's `grid`.

| Layer | Features |
|---|---|
| `cells` | the cells' polygons |
| `labels` | a point in each cell, for text: it's in one tile only, so no label is drawn twice |

A feature's id and its property `cell` are the cell's id. Unlike the tiles of an array, these always hold the grid's own cells, not an overview's, and leave out cells too small to see. `/ows/grids/{fingerprint}/tilejson.json` describes them. Regular grids have none.

`/ows/{dataset}/{array}/style.json` is a [MapLibre style](https://maplibre.org/maplibre-style-spec/) that draws the array: from its vector tiles on an irregular grid, else from its images. It takes `style` and `range`. Colors are a `case` of comparisons, as QGIS reads no other kind of expression in full, so a ramp becomes bands too fine to see. In QGIS, add it with *Layer > Add Layer > Add Vector Tile Layer > New Generic Connection*, as the style URL next to the `.mvt` one. QGIS 3.44 doesn't draw partly transparent colors from it; QGIS 4 does.

### 8.4 WMS

| URL | |
|---|---|
| `/ows/wms` | every array of the library |
| `/ows/{dataset}/{array}/wms` | one array |

This is WMS 1.3.0. `GetCapabilities`, `GetMap`, `GetFeatureInfo` and `GetLegendGraphic` are supported, and the capabilities document is always a 1.3.0 one. `GetMap` and `GetFeatureInfo` also take 1.1's parameters: `srs`, with x (longitude) always first, and `x` and `y` for `i` and `j`. In 1.3.0, a `bbox` in `EPSG:4326` has latitude first, as in any WMS.

Layers are named `{dataset}/{array}`, and styles are those of `map.png`. The capabilities list `default` and the array's `styles`, except those whose names hold a comma. `styles` can also be one style written as JSON, for a map of a single layer. Several layers draw over each other, the first at the bottom. Every layer is offered in `EPSG:3857`, `EPSG:4326`, `CRS:84` and its grid's CRS, and any other EPSG code the server knows works too. Images are `image/png`, up to 4096 pixels a side. Unlike `map.png`, they have a white background unless the request says `transparent=true`, as WMS prescribes.

The dimension that holds times is `time`; the others are asked for as `dim_{name}`. Those whose values hold a comma or a slash can't be listed, but can still be chosen. Regular times, if there are many, are listed as `start/end/step`. Choices in the URL of an array's WMS become its defaults, for clients that can't set a dimension: `/ows/{dataset}/{array}/wms?scenario=b&year=2030`. In a request for several layers, a `dim_{name}` that only some of them have applies to those.

The library's document leaves out arrays that can't be drawn: those whose CRS isn't known, whose file doesn't open, whose name holds a comma, or that come from an analysis with parameters that have no default. The server prints which. Such an analysis has a WMS of its own once its parameters are given in the URL.

**Values at a point.** `GetFeatureInfo` reads the cell under the centre of a pixel at full resolution, however far the map is zoomed out. `info_format` is `text/plain`, `text/html` or `application/json`: a GeoJSON feature per layer, the top one first, with a null geometry and these properties:

| Property | |
|---|---|
| `dataset`, `array` | the layer |
| `value` | the cell's value in the units the array is shown in (SPEC §2.8), or null where data is missing |
| `label`, `units` | a category's label and those units, if there are any |
| `cell` | the cell's id, in an irregular grid |
| `series` | with `series=true`, and where times are an axis: `{"dimension": name, "at": [...], "values": [...]}` over all of it |
| each dimension's name | the choice shown (`dim_{name}` if it's one of the names above) |

A layer whose grid isn't at the point has no feature.

**Errors** are service exception reports, sent with status 200, as many clients show the message only then. `exceptions=INIMAGE` draws the message on the image and `exceptions=BLANK` gives an empty one. If `exceptions` asks for XML, a map none of whose layers have data at the choice made is an `InvalidDimensionValue` error instead of an empty image.

### 8.5 Legends

`/ows/{dataset}/{array}/legend.png` is an image of the array's legend in a `style` and `range`: a swatch per category or class, or a color bar. Entries with the same label and color are shown once. It takes the same choices as `map.png`, as a style may spread its colors over the data's range. It's drawn over white unless `transparent=true`. TileJSON and WMS documents link to it.

`legend.json` is the same legend as data, for clients that draw their own:

| Key | |
|---|---|
| `title` | what the image has at the top: the array's name with its units |
| `name`, `units` | each alone; no `units` if there are none |
| `scale`, `decimals` | if the array's `display` (SPEC §2.8) has them: what to multiply values by to get them in `units`, and the decimals to show them with |
| `type` | `categories`, `classes` or `ramp` |
| `entries` | for `categories`, `{"value", "label", "color"}`; for `classes`, `{"min", "max", "label", "color"}`. A value in a class is less than its `max`, except in the last class, which holds its `max` too |
| `stops` | for `ramp`, `{"value", "color"}` in increasing order, with colors interpolated between them |
| `clip` | for `ramp`, whether values outside the stops aren't drawn. Otherwise they take the nearest stop's color |
| `ticks` | for `ramp`, round values to mark, `{"value", "label"}` |

Values here are as stored, like those in tiles and downloads. Labels, ticks and `units` are what people see. Colors are `#rrggbb`, or `#rrggbbaa` if they aren't opaque.

### 8.6 OGC API

`/ogc/` serves the arrays by the [OGC API](https://ogcapi.ogc.org/) standards. Each array is a collection:

| Standard | What it gives | For |
|---|---|---|
| [Features](https://ogcapi.ogc.org/features/) | cells, as GeoJSON | arrays on irregular grids |
| [Maps](https://ogcapi.ogc.org/maps/) | an image of any extent and size | every array |
| [Tiles](https://ogcapi.ogc.org/tiles/) | map tiles; vector tiles of cells | every array; those on irregular grids |
| [Environmental Data Retrieval](https://ogcapi.ogc.org/edr/) (EDR) | values at points, in polygons and in boxes, over time, as [CoverageJSON](https://covjson.org/) | every array |

QGIS (*WFS / OGC API - Features*), ArcGIS and GDAL (`OAPIF:https://example.com/ogc/`) open the features, and any program that reads GeoJSON can use their URLs. GDAL opens the map tiles of a collection as `OGCAPI:https://example.com/ogc/collections/water:depth`.

| URL | |
|---|---|
| `/ogc/` | the landing page |
| `/ogc/conformance`, `/ogc/api` | what the service conforms to, and its OpenAPI definition |
| `/ogc/collections` | the arrays |
| `/ogc/collections/{collection}` | one array, with its extent and its `dimensions` |
| `/ogc/collections/{collection}/items` | its cells, as GeoJSON |
| `/ogc/collections/{collection}/items/{cell}` | one cell |
| `/ogc/collections/{collection}/map` | a map |
| `/ogc/collections/{collection}/map/tiles`, `…/tiles` | the tilesets of the map, and of the cells |
| `…/tiles/WebMercatorQuad` | one tileset, with the tiles it has at each zoom level |
| `…/tiles/WebMercatorQuad/{z}/{row}/{col}` | a tile. The row comes before the column, unlike in §8.3 |
| `/ogc/collections/{collection}/position`, `…/area`, `…/cube` | values (EDR) |
| `/ogc/tileMatrixSets/WebMercatorQuad` | what the numbers of tiles mean |

A collection is named `{dataset}:{array}`, with any `/` in the dataset's id written as `:`. Its choices are parameters, as in §8.1: `/ogc/collections/water:depth/items?scenario=b&year=2030`. Links in answers repeat them, so a client given `/ogc/?scenario=b` sees that scenario throughout, in the arrays that have it.

`datetime` chooses the time as `time` does in §8.1: `datetime=2030-01-01T00:00:00Z`.

**Features.** `items` takes these parameters too:

| Parameter | Default | |
|---|---|---|
| `limit` | 1000 | features a page, up to 10,000. The `next` link leads to the next page |
| `offset` | 0 | features to skip |
| `bbox` | | `xmin,ymin,xmax,ymax`: only the cells that meet it |
| `bbox-crs` | `CRS84` | the CRS of `bbox`, as a URI |
| `crs` | `CRS84` | the CRS of the coordinates, as a URI: one the collection lists |
| `series` | `false` | `true` adds the value at each time |

Features have the properties of vector tiles, except that a cell without data is there too, with a null `value`. Those of `EPSG` CRSs have the axis order the CRS defines, so latitude first in `EPSG:4326`, but not in `CRS84`.

**Maps** take `width`, `height`, `bbox`, `bbox-crs`, `crs`, `bgcolor`, `transparent`, and the `style` and `range` of `map.png` (§8.2). A map is in the grid's own CRS and shows all of it unless the request says otherwise. The headers `Content-Crs`, `Content-Bbox` and `Content-Datetime` say what it shows. Tiles are the same as those in §8.3.

**Values.** These answer with a CoverageJSON coverage, or a collection of them if the choices leave several combinations of dimensions other than time:

| | |
|---|---|
| `position?coords=POINT(x y)` | the values at a point, or at each of a `MULTIPOINT`'s: up to 1000 |
| `area?coords=POLYGON((x y,…))` | the values of the cells with centres in a polygon or `MULTIPOLYGON` |
| `cube?bbox=xmin,ymin,xmax,ymax` | the values of the cells that meet a box |

For example, the depths at a place in every year of a scenario:

```
/ogc/collections/water:depth/position?coords=POINT(-90.1%2029.5)&scenario=b
```

They hold every time unless `datetime` or the dimension's own parameter says which: `datetime=2030/2050` is a range. Other dimensions may name several values, as in §8.7. `crs` is the CRS of the coordinates given, and is longitude and latitude (`CRS84`) by default. On a regular grid, `area` and `cube` answer with the grid's own rows and columns, in its CRS. On an irregular one, the values are at the cells' centres, and the member `gulfo:cells` holds the cells' ids. A place without any cells is a 404 error, and an answer is limited to 4,194,304 values (less if `--max-elements` is).

### 8.7 Downloads

```
/ows/{dataset}/{array}/data.{csv,ndjson,tif,parquet,gulfo}
```

These are the values the array stores, not a picture of them, as a file: `/ows/water/depth/data.csv?scenario=b&year=*`.

| File | Holds |
|---|---|
| `data.csv`, `data.ndjson` | a row per value: the catalog columns, the axes, where the cell is, and `value` |
| `data.parquet` | the same rows in their own types, with the cells' outlines as [GeoParquet](https://geoparquet.org/). Only from a server built with the Cargo feature `parquet` |
| `data.tif` | a cloud-optimized GeoTIFF of an array on a regular grid: a band per combination of dimensions, named after it, and the array's overviews if the file has the whole grid |
| `data.gulfo` | a Gulfo file of the selection |

**Dimensions** are chosen as in §8.1, and a parameter may also name several values: `scenario=a,b`, `year=*` for all of them, or `year=2030/2050` for a range (`2030/..` for one without an end). `all=true` takes every value of each dimension that isn't given. Unlike a map, a download of a value or combination that has no data is a 404 error, as is one of a value the array doesn't have.

**Cells** are chosen by:

| Parameter | |
|---|---|
| `bbox` | `xmin,ymin,xmax,ymax`: the cells that overlap it |
| `bbox-crs` | the CRS of `bbox`; the grid's by default |
| `cell` | ids separated by commas, on an irregular grid |
| `points` | `x,y;x,y;…`, up to 1,000: the cell that each point is in. There's a row for each point, or for each combination of dimensions and point, with its number, counted from 0, in the column `point`. Two points in a cell get a row each, and one outside the grid gets none. It isn't combined with `bbox` or `cell` |
| `points-crs` | the CRS of `points`; longitude and latitude by default. x comes first, whatever the CRS |
| `overview` | the overview level to read; 0, the array itself, by default |

**Rows** say where a cell is by `cell`, its id, on an irregular grid, and by `row` and `col` on a regular one, counted from 0 in the whole grid. `x` and `y` are its centre, in the grid's CRS. A dimension that has one of the names of these columns is written as `dim_{name}`. Rows for missing data are left out. More parameters:

| Parameter | |
|---|---|
| `columns={a},{b}` | gives these columns only, in this order. Names that aren't there are an error, which lists those that are |
| `units=display` | gives values in the units the array's `display` asks for (SPEC §2.8), not rounded, instead of those they're stored in. Integers become floats |
| `missing=true` | keeps the rows without data, with an empty (null) value |
| `wide={axis}` | gives an axis a column per value, instead of a row |
| `attributes=true` | adds the attributes of the cells of an irregular grid (`cell_{name}` if there's a column of that name) |
| `geometry=true`, `false` | in Parquet, whether rows have their cell's outline, in longitude and latitude. By default they do if each cell is on one row |

Without a column of values, `columns` gives a row for each combination of what its columns are of, whether or not there's data: `columns=point,cell&points=…` finds the cells that points are in, and `columns=cell,name` lists the cells with an attribute. `points`, `columns` and `units` aren't for GeoTIFF and Gulfo files.

**GeoTIFFs** are for looking at from afar as well as for reading whole. These parameters suit them to other uses:

| Parameter | |
|---|---|
| `overviews=false` | leaves the overviews out. The file is smaller and is made sooner, but a map of all of it is slower to draw |
| `compression` | `zstd`, the default, or `deflate` for software that can't read Zstandard in a TIFF. Such files take longer to make |

**Gulfo files** of all of an irregular grid's cells hold the grid as well; `grid=false` leaves it out. Files of some of its cells refer to it by fingerprint, so opening them needs the grid: `/api/v1/grid?fingerprint=…` (§4.4) sends it. Part of a regular grid gets a smaller grid of its own.

A download of more than `--max-download` values is refused with status 413. The server reads the rest a block of a few million values at a time, so the memory a download takes doesn't grow with its size. An array whose chunks are very large, or `wide` over an axis with very many values, takes more.

**CSV and NDJSON** are sent as they're written, and always whole. They're compressed with Zstandard or gzip for clients that send `Accept-Encoding`. GDAL and QGIS open such a CSV as `CSV:/vsicurl_streaming/https://…/data.csv?year=2030`. If the server fails partway, for example because `--timeout` passes for one block, the connection breaks off, so an answer that ended normally is complete.

**GeoTIFF, Parquet and Gulfo files** are made on disk first, then sent from there. The answer starts when the file is finished, and making it must take less than `--timeout`. The server keeps the file for others who ask for the same, until nobody has for `--download-keep` seconds, the files in the library change, or `--download-cache` is full and it's the one unused the longest. So `Range` requests work, a download that broke off can be resumed, and GDAL can open a GeoTIFF or Parquet file in place, as `/vsicurl/https://example.com/ows/water/depth/data.tif?year=2030`. Each file has an `ETag` of its own. A file made again after it was removed gets a new one, so clients that send `If-Range` never join pieces of two files.

A file larger than `--download-cache` isn't kept: it's sent whole, even to a request with a `Range`, and removed. Files being made or sent take space on top of the budget, and if the disk fills up, the request fails with status 507. The server removes its temporary directory when it stops, and removes one left by a server that was killed when it next needs one itself.

### 8.8 Zarr

Every array is also a [Zarr v3](https://zarr-specs.readthedocs.io/en/latest/v3/core/index.html) store, made as it's read, so that xarray, zarr-python, GDAL and other Zarr readers can open it without knowing Gulfo:

```python
xr.open_zarr("https://example.com/zarr/water/depth")
xr.open_datatree("https://example.com/zarr/water", engine="zarr")
```

| URL | |
|---|---|
| `/zarr/{dataset}/{array}` | a group with the array, its coordinates and its CRS |
| `/zarr/{dataset}/{array}/overviews` | the same for each overview level, as the groups `0` (the array itself), `1`, `2`, …, described by the [multiscales](https://github.com/zarr-conventions/multiscales) convention. Only if the array has overviews |
| `/zarr/{dataset}` | a group with a group for each of the dataset's arrays, without their overviews |

Each group's `zarr.json` holds the metadata of all that's in it (consolidated metadata). A group's own URL isn't a page; readers add `/zarr.json` and the keys of chunks to it.

- **Dimensions** are the catalog entries, each axis, then `y` and `x` or `cell`. The first is named after the catalog's column if there's one and its values are distinct, and else is `entry`. A name that's taken already becomes `dim_{name}`, or `cell_{name}` for an attribute of the cells, and a `/` in a name becomes `_`.
- **Coordinates** are the catalog's columns, the axes, the centres of rows and columns (unless the grid is rotated), and on irregular grids the cells' ids, centroids and attributes. Dates and times are encoded as CF has them. A null is an empty string, NaN, or for whole numbers the column's `_FillValue`. Columns of lists and of bytes are left out, and cells' outlines aren't given; `data.parquet` has them (§8.7).
- **CRS**: `spatial_ref`, as CF, rioxarray and GDAL have it, and the [proj](https://github.com/zarr-conventions/proj) and [spatial](https://github.com/zarr-conventions/spatial) conventions' attributes.
- **Chunks** are those the file stores, split if they'd hold more than `--max-elements` values, and compressed with Zstandard. One without data isn't there (404), which readers take as filled with the fill value. A chunk is always sent whole, so reading one map from an array whose chunks hold many times reads all of those times. For single maps, `map.png` (§8.2), `data.tif` (§8.7) or an overview level suits better.

Values are exactly the file's. An analysis's arrays are computed a chunk at a time, with the default of each of its parameters. One with a parameter that has no default can't be opened this way: use its Gulfo or GeoTIFF download. The stores are read-only.

GDAL opens an array as `ZARR:"/vsicurl/https://example.com/zarr/water/depth":/depth`, and one map of it with an index for each of the first dimensions after that: `…:/depth:1:2`.

### 8.9 STAC

`/stac/` is a [STAC API](https://github.com/radiantearth/stac-api-spec) of the library, for finding data and getting to the other services. QGIS lists it as a STAC connection, and pystac-client and GDAL read it:

```python
from pystac_client import Client
catalog = Client.open("https://example.com/stac/")
items = catalog.search(collections=["water"], query={"scenario": {"eq": "b"}}).item_collection()
```

Each dataset is a collection, whose id is the dataset's with any `/` written as `:`. Each entry of each of its arrays' catalogs is an item, whose id is the array's name and the values that set the entry apart: `depth_b`. Its times are those of the entry, or of the array's time axis; a dataset without either has the time it was last updated.

| URL | |
|---|---|
| `/stac/` | the catalog |
| `/stac/conformance`, `/stac/api` | what the API conforms to, and its OpenAPI definition |
| `/stac/collections`, `/stac/collections/{dataset}` | the datasets |
| `/stac/collections/{dataset}/items`, `…/items/{item}` | a dataset's items |
| `/stac/search` | a search of all of them, by `GET` or `POST` |

An item has the catalog's columns and the dataset's facets as properties named `gulfo:{name}`, and the grid's CRS, shape and transform as the [projection](https://github.com/stac-extensions/projection) extension has them. Its assets are a `thumbnail`, a `legend`, the array as `zarr`, and the entry's values as `geotiff` on a regular grid, or as `csv` (and `parquet`, where the server has it) on an irregular one. A GeoTIFF that would hold more than `--max-download` values is of the finest overview level that isn't. A collection's assets are its Zarr group and, unless `--no-files` is set, its Gulfo file. Links of the [web map links](https://github.com/stac-extensions/web-map-links) extension lead to an item's tiles, TileJSON and WMS.

`search` and `items` take:

| Parameter | |
|---|---|
| `bbox` | `west,south,east,north`. West is greater than east in a box across the antimeridian |
| `intersects` | a GeoJSON geometry, instead of `bbox`. An item's own geometry is the box around its grid |
| `datetime` | an RFC 3339 time with its time zone, or a range `start/end`, with `..` for an open end |
| `collections`, `ids` | ids separated by commas (lists, in a `POST` body) |
| `query` | the [query](https://github.com/stac-api-extensions/query) extension's conditions on properties, as JSON: `{"scenario": {"in": ["a", "b"]}}`. `gulfo:` may be left out |
| `limit`, `offset` | the items a page holds (10 by default, up to 10,000) and the items before it. The `next` link leads to the next page |

### 8.10 Behind a proxy

TileJSON, styles, WMS, OGC API and STAC documents hold absolute URLs. The server takes them from `--public-url`, or else from the `X-Forwarded-Proto`, `X-Forwarded-Host` and `X-Forwarded-Prefix` headers and the request's `Host`. Set `--public-url` when the proxy doesn't send those, or when clients can reach the server without the proxy, as they could then send the headers themselves.
