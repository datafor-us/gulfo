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
| `--max-body BYTES` | 1 MiB | the largest request body |
| `--timeout SECS` | 60 | how long one request may work before it fails with `timeout` |
| `--concurrency N` | the number of cores | requests that work at once; others wait |
| `--analysis-cache N` | 256 | analyses kept by handle (§5) |
| `--chunk-cache BYTES` | 1 GiB | decoded chunks kept for later reads (0: none; §6) |
| `--watch SECS` | 5 (60 for a URL root) | how often to look for changed files (0: never; §6.1) |
| `--max-age SECS` | none | how long clients and caches may reuse `GET` answers without asking (§6.1) |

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
  "limits": {"max_elements": 16777216, "max_body": 1048576, "timeout": 60.0}
}
```

`gulfo_server` is the protocol version, and `api` is the API's URL relative to the library record. `revision` names the state of the files the server is serving and changes when they change (§6.1). Gulfo readers that know the protocol use the API when they look up datasets by library id: `gulfo_browse::Browser` and `gulfo_browse::open_dataset` (and so the Python `gulfo.browse.Browser`, `Library.dataset` and the QGIS plugin), and analysis inputs given as `{dataset: id}`. Opening a file itself (`gulfo::File`, Python's `Library.open`) still reads the file directly. Older readers ignore the object and read the files.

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

### 4.2 `POST state`

A cascading selection: the body is a selection request and the answer is its state, as `Browser::state` documents (JSON). The state contains the choices at each stage (facet, dataset, array, catalog columns, axes) with the options still available, the full selection, and the read that the selection names. A client can therefore build a selection interface from the server alone.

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
- The server keeps recently decoded chunks, up to `--chunk-cache` bytes, so reads that touch the same chunks again (the next cell's series, a map panned back) skip fetching and decoding them. A chunk larger than a quarter of the budget is not kept.
- Clients keep the values of recent reads of each dataset, up to the HTTP `cache` budget, and read them again from memory (§4.5). A read larger than a quarter of the budget is not kept.

### 6.1 Changing files

Every `--watch` seconds, the server checks whether its files have changed. For a directory, it looks at the path, length and modification time of each file under the root (dotfiles excepted). For a URL root, it reads the library records, the analysis documents they name, and, for each Gulfo file and collection they name, the 32-byte trailer and the header of the footer record it points to. Together these change with every commit and every replaced file (SPEC.md §2.4). That is two small range requests per file, so a URL root is checked less often by default. On Unix, `SIGHUP` makes the server reload at once.

When the files have changed, the server rebuilds its library, catalog and grids and starts answering from the new files. Requests already running finish with the old ones. Open datasets and analysis handles are dropped, so clients post their analyses again (§5). Decoded chunks are kept by file version, so chunks of unchanged files stay in the cache. If the new files can't be read (a library record half written, say), the server keeps serving the old ones and logs the error. It tries again once the files change again.

The server stamps the new files with a new `revision`. Clients notice on their next request:

- `GET` answers carry `ETag: W/"<revision>"`, and the server answers `304 Not Modified` to a request with a matching `If-None-Match`. By default they also carry `Cache-Control: no-cache`, so browsers and caching proxies keep them but check each time. With `--max-age N`, they carry `public, max-age=N` instead, and may be N seconds out of date. `POST` answers carry no cache headers. Grid files from `GET grid` never change, so they are marked `immutable`.
- Read answers carry the `revision`. When it changes, the Rust client drops the reads it kept, and `base` is checked against `rev` (§4.5), so a client never combines values from different files.
- A client keeps the shape and catalog of a dataset it has opened. To see a dataset grow (a new year appended, say), open it again.

To change a library without a moment where it is half written, write new files beside the old ones and rename them into place, as `gulfo.write_library` does. A file appended in place is fine too, because the commit that makes the new data visible is the last thing written.

## 7. Web pages

With `--cors-origin`, pages from those origins may call the API and read the files. Requests may use `GET`, `HEAD`, `POST` and `OPTIONS` with the `Content-Type` and `Range` headers, and the `Content-Range`, `Content-Length`, `Accept-Ranges` and `ETag` headers are exposed. `If-None-Match` is allowed as a request header. The core `gulfo` crate builds for `wasm32-unknown-unknown` without its HTTP client; in a browser, requests go through a `Transport` that calls `fetch`.
