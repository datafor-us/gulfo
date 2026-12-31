# @gulfo/client

Read Gulfo servers, libraries, collections, analyses and files from a web page. Gulfo runs as WebAssembly in a worker, and reads only the parts of files it needs.

```ts
import { open } from '@gulfo/client';

const source = await open('https://data.example.org/estuary/');
const { read, choices, style } = await source.state({ dataset: 'elevation', dims: { year: 2050 } });
const values = await source.read(read!, { level: 0, ranges: [0, 512, 0, 512] }); // rows, then columns
```

- `source.state(selection)` gives everything a page shows for a selection: the choices there are, the selection with its defaults filled in, what to read, the style, and the units.
- `source.read` reads values, `series` those along a dimension at one place, and `percentiles` the range of a map.
- `source.grid` and `source.mesh` give an array's extent and its polygons, `attributes` what the grid tells about its cells, such as their names, `chunks` and `storage` how a file is laid out, and `about` its metadata.
- `localSource(chosenFiles(input.files))` opens files from the visitor's disk.
- Every read takes an `AbortSignal`. `source.close()` frees the memory.

The host of the files must answer range requests, and allow the page's origin (`Access-Control-Allow-Origin`). GitHub Pages does both. A host that also allows the `Range` request header and exposes the `Content-Range` response header saves the page a request or two for each file. If a file can't be read, `open` tells what the host lacks.

Bundlers that understand `new Worker(new URL(…, import.meta.url))` (Vite, webpack 5, Rollup with a plugin) need no configuration. See the [Explorer](https://github.com/datafor-us/gulfo/blob/main/explorer/README.md#the-packages-without-the-explorer) for a whole viewer. `THIRD_PARTY_LICENSES` lists the Rust crates in the WebAssembly.
