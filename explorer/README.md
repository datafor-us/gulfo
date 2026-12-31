# Gulfo Explorer

A web page that opens any Gulfo data by its URL (a Gulfo server, a library, a collection, an analysis or a file, or files on the visitor's own disk) and shows it on a map, in the data's own coordinate system. Gulfo itself runs in the browser as WebAssembly, so files on any web host that allows range requests from other origins (CORS) can be shown without a Gulfo server. To open a library on the disk, choose or drop its folder rather than `gulfo-library.json`: a page can read only the files it is given.

`gulfo-server` has the Explorer built in and opens its library with it: see [SERVER.md §7](../SERVER.md#7-web-pages).

The workspace has three packages, which are published to npm, and an example:

| | |
|---|---|
| [`packages/client`](packages/client) | `@gulfo/client`: opens sources, lists the choices they offer and reads values, in a worker. No user interface |
| [`packages/map`](packages/map) | `@gulfo/map`: draws arrays on an [OpenLayers](https://openlayers.org) map. No framework |
| [`app`](app) | `@gulfo/explorer`: the Explorer, as a page and as a package. React, Tailwind CSS and [shadcn/ui](https://ui.shadcn.com) |
| [`example`](example) | A viewer made with `@gulfo/explorer`, as a research group might have |

## Building it

This needs Node 22 or later, Rust with the `wasm32-unknown-unknown` target, and the `wasm-bindgen` command of the version that `crates/gulfo-wasm/Cargo.toml` names (`npm run wasm` says how to install it).

```sh
npm ci
npm run wasm    # gulfo-wasm, into packages/client/src/wasm
npm run demo    # a small synthetic library, into demo/
npm run build   # app/dist, and the packages
```

`app/dist` is a static site that works at any path of any host. A host should serve `.wasm` files as `application/wasm`. `dist/THIRD_PARTY_LICENSES.txt` has the licenses of what's in the build. Keep it with the site.

While working on it, run a server for the demo and the page beside each other:

```sh
cargo run --release -p gulfo-server -- serve explorer/demo --cors-origin '*'   # from the repository's root
npm run dev    # then open http://127.0.0.1:5173/#url=http://127.0.0.1:8080/
```

`npm run check` checks types and `npm test` runs the unit tests, which need the demo library and `cargo build --release -p gulfo-server`. `npm run e2e` runs the tests in Chromium and Firefox, against a release build of `gulfo-server` with the Explorer in it (`npx playwright install chromium firefox` first). On a machine with no display, use `xvfb-run -a npm run e2e`. `npm run pack` packs what is published to npm, and `npm run check-template` then makes a project from the [template](template) with it.

## Options

`index.html` runs `main.js`, which starts the Explorer and is the file to edit for a page of your own:

```js
import { createExplorer } from './gulfo-explorer.js';

createExplorer('#root', {
  title: 'Estuary atlas',
  source: 'https://data.example.org/estuary/',
  defaultBasemap: null,
  features: { open: false, requests: false, inspect: false },
});
```

With `gulfo-server`, put the `main.js` in a directory and name it with `--explorer DIR`. The server adds the rest. Its own library is at `source: '../'`.

Every option is optional. The page says which ones it can't use, and applies the others.

| Option | |
|---|---|
| `title`, `logo` | The name in the header, and the URL of an image before it |
| `source` | What to open when the address doesn't say: a URL, absolute or relative to the page |
| `grids` | URLs of grid files, for a `source` that names its grids by fingerprint only |
| `examples` | What the start page offers: a list of `{ title, url, description }`, or the URL of a JSON file that holds one. URLs are relative to the page, or to that file. The `main.js` that comes with the Explorer names [Gulfo's samples](https://github.com/datafor-us/gulfo-sample-data); without the option there are none |
| `maxPlaces` | How many places on the map can be chosen at once, from 1 to 8. A click adds one, and a click on one takes it away; where there can be only one, a click elsewhere moves it. By default 8 with a Gulfo server and with files on the disk, and 1 with files on another web host: each place takes reads of its own there |
| `basemaps` | A list of basemaps ([below](#basemaps)) |
| `defaultBasemap` | The `id` of the one shown at first; `null` for none |
| `overlays` | A list of layers over the data ([below](#overlays)) |
| `hover` | What the note at the pointer says besides the value ([below](#the-note-at-the-pointer)) |
| `colorRamps` | The color ramps offered: a list of `{ id, title, colors }`, with hex colors from low to high |
| `defaultTheme` | `system`, `light` or `dark` |
| `cssVars` | CSS variables of the theme: `{ light: { primary: '#0b6e4f' }, dark: {…} }` |
| `features` | `false` turns one off: `open` (other addresses and the visitor's own files), `compare`, `details`, `requests`, `use`, `colors`, `play`, `inspect`, `chart`, `table` (the values as a table), `theme`, `legend` (with the colors), `basemaps`, `projection`, `zoom` (the buttons), `scaleBar` or `statusBar` |
| `components` | Components in place of the Explorer's, or `null` for none ([below](#components-panels-and-the-header)) |
| `panels`, `headerItems` | Sections and buttons to add ([below](#components-panels-and-the-header)) |
| `onReady` | A function that is called once, when what the page opens first is there. It gets what `createExplorer` returns |

`basemaps` and `colorRamps` replace the ones offered otherwise. To add to them, import `defaultBasemaps` and `defaultColorRamps` from the same file: `basemaps: [...defaultBasemaps, mine]`.

Without `basemaps`, visitors can't change the basemap, and `defaultBasemap` still shows. `features` shapes the page; it doesn't protect data. Anyone who can load the page can read what it reads.

### Basemaps

The default basemaps are vector tiles of OpenStreetMap data from [OpenFreeMap](https://openfreemap.org), drawn in the data's own CRS. It is free, without a key or a limit on use, and its [terms](https://openfreemap.org/tos/) promise no availability. A site that needs that can name another service, or tiles of its own, in `basemaps`. The tile host sees the visitor's IP address and what area they look at.

Each item has an `id` and a `title`, and one of the following. The pictures of all but `style` are put into the data's CRS.

- `style`: the URL of a [MapLibre style](https://maplibre.org/maplibre-style-spec/). The layers of its first source of vector tiles are drawn, with text in the page's font. Its tiles name their own attribution.
- `url`: a template of Web Mercator tile pictures with `{z}`, `{x}` and `{y}`. Give their `attribution` (HTML), and `maxZoom` if it isn't 19.
- `wms`: a Web Map Service, as `{ url, layers }`, with `styles`, `format` and other parameters such as `time` if it needs them. It has to answer in EPSG:3857.
- `wmts`: a Web Map Tile Service, as `{ url, layer }`, where `url` is that of its capabilities. It needs a matrix set in Web Mercator.
- `createLayer`: a function that returns an [OpenLayers](https://openlayers.org) layer. It gets `{ projection }`, and is called for each map and again when the map's CRS changes.

The server of `wms`, `wmts` and `url` has to allow requests from other origins (CORS).

`opacity` is optional. `dark` says what the dark theme does: `'invert'` turns a light map dark, and an object such as `{ style: '…' }` is shown instead.

```js
basemaps: [
  {
    id: 'plain',
    title: 'Plain',
    style: 'https://tiles.openfreemap.org/styles/positron',
    dark: { style: 'https://tiles.openfreemap.org/styles/dark' },
  },
],
```

### Overlays

Overlays are drawn over the data and below the chosen places, the last on top. Each has a checkbox in the menu of basemaps. An item has an `id`, a `title`, and `url`, `wms`, `wmts` or `createLayer` as for basemaps, where `url` may also be a GeoJSON file. `visible: true` shows it at first, and `style` is an OpenLayers [flat style](https://openlayers.org/en/latest/apidoc/module-ol_style_flat.html) for GeoJSON:

```js
overlays: [
  { id: 'area', title: 'Study area', url: './area.geojson', visible: true, style: { 'stroke-color': '#b91c1c', 'stroke-width': 2 } },
  { id: 'parcels', title: 'Parcels', wms: { url: 'https://maps.example.org/wms', layers: 'parcels' }, attribution: 'Example County' },
],
```

A GeoJSON file is read whole. For shapes of more than a few megabytes, make a layer of vector tiles with `createLayer`. An overlay that fails to draw is taken off the map, and the browser's console says why.

### The note at the pointer

A grid can carry [attributes of its cells](../SPEC.md#32-irregular), such as their names. The Explorer shows an attribute called `name` in place of the cell's id, wherever it tells about a cell. `hover` adds others to the note at the pointer, and an overlay's `hover` adds properties of its shapes:

```js
hover: { cell: ['county', 'id'] },
overlays: [{ id: 'area', title: 'Study area', url: './area.geojson', hover: ['name', 'manager'] }],
```

`id` stands for the cell's id. A name that the grid or the shape doesn't have is left out. Zoomed out, where a cell on the map stands for several, there are no attributes.

### Components, panels and the header

A page can add [React](https://react.dev) components, and replace the Explorer's. `gulfo-explorer.js` exports React too, because both have to use the same copy:

```js
import { createElement as h, createExplorer, DefaultHoverContent, Fragment, usePlaceValues } from './gulfo-explorer.js';

// what the Explorer says at the pointer, and a line more
const Hover = (props) => h(Fragment, null, h(DefaultHoverContent, props), h('small', null, noteFor(props.hit)));

// the values of the places that were chosen
const List = () => h('ul', null, usePlaceValues().map((v) => h('li', { key: `${v.place} ${v.pane}` }, v.text)));

createExplorer('#root', {
  components: { HoverContent: Hover, StatusBar: null },
  panels: [{ id: 'list', title: 'List', component: List }],
});
```

- **`components`** can have `Header`, `Choices`, `Legend`, `StatusBar`, `PointPanel` (below the map once a place is chosen), `Chart` (inside it), `HoverContent` (the text of the note at the pointer), `Details` and `Welcome` (the start page). A component gets the same properties as the one it replaces, which is exported as `DefaultLegend` and so on, to put something around it. To take a feature away with all its controls, use `features` rather than `null`.
- **`panels`** are `{ id, title, component, position }`. One `below` the map is a tab beside the chart, and shows once a place is chosen. One in the `sidebar` is below the legend and always shows.
- **`headerItems`** are `{ id, component }`.

Components get what they need from hooks, and render again when it changes:

| Hook | |
|---|---|
| `useView((v) => v.pins)` | Something of all that the page shows |
| `usePane()` | The map with the focus: its `state` (choices, title, units, style), `drawn`, `grid` and `scale` |
| `useHover()` | Where the pointer is, and what is there on each map. `useHover(200)` waits until the pointer has rested for 200 ms, for what takes a request of its own |
| `usePlaceValues()` | The exact value at each chosen place, on each map, with its `text`, its `number` in the units shown, and its `color` |
| `usePlaceSeries('year')` | The values along a dimension at each place: `lines`, each with its `numbers` in the units shown. Without a name, along the longest one with an order |
| `useExplorer()` | The object to change things with. `createExplorer` returns the same |

That object has `select({ dataset, dims })`, `setPlaces([[longitude, latitude]])`, `setBasemap`, `setOverlay`, `setPanel`, `setOpacity`, `fit`, `destroy` and [a few more](app/src/lib/api.ts). A component that fails shows an error in its own place, and the rest of the page keeps working.

## Addresses

The part of the page's address after `#` holds all that is shown, so a link or a bookmark shows the same thing:

| | |
|---|---|
| `url`, `grid`, `direct=1` | The source, grid files it needs, and reading files rather than asking the server that serves them |
| `facet.NAME`, `dataset`, `array`, `dim.NAME` | The choices |
| `tool`, `tool.dimension`, `tool.output`, `param.NAME` | A tool in place of a dimension's value, such as a difference |
| `style`, `ramp`, `reverse=1`, `range=LOW,HIGH` | The colors |
| `compare=side` or `swipe`, `b.…` | A second map, whose choices and colors have names that begin with `b.` |
| `at=X,Y,RESOLUTION`, `crs=web` | The place, in the map's CRS, and Web Mercator in place of the data's CRS |
| `place=LONGITUDE,LATITUDE` | A place whose values are shown; repeated for several. (`X,Y` where the data's CRS isn't known) |
| `basemap`, `opacity`, `inspect=1` | The basemap (`none` for none), the data's opacity, and the grid |
| `overlay=ID` | An overlay that shows; repeated for several, and `none` for none |
| `panel=ID` | The panel below the map, when it isn't the first |

A page that embeds the Explorer in a frame can set the address to choose what it shows. A missing choice takes its default, so `#url=https://data.example.org/estuary/&dataset=elevation` is enough.

## Making your own viewer

[The guide](GUIDE.md) goes from a page with a title of its own to one with new charts, and says what to expect of later versions. In short:

1. **Options** (above) change the name, colors, basemaps, overlays and features, with a `main.js` and nothing to build.
2. **A project** with [`@gulfo/explorer`](app) from npm adds components in TypeScript. [`template`](template) is one to start from, and [`example`](example) one with a chart, overlays and more.

### The packages without the Explorer

A page that is something else can use `@gulfo/client` and `@gulfo/map`, in any framework. This shows an array and its value under the pointer:

```ts
import { open, format } from '@gulfo/client';
import { GulfoMap } from '@gulfo/map';
import 'ol/ol.css';

const source = await open('https://data.example.org/estuary/');
const state = await source.state({ dataset: 'elevation', dims: { year: 2050 } });
const { dataset, array } = state.read!;
const grid = await source.grid(dataset, array);

const map = new GulfoMap(document.getElementById('map')!);
map.setSource(source);
map.viewport.setCrs(grid.crs, grid.extent, grid.crs);
if (grid.extent) map.viewport.fit(grid.extent, grid.crs, 0);
await map.show({ state, grid });

map.on('hover', (at) => {
  const v = at?.hit?.value;
  document.getElementById('value')!.textContent = v == null ? '' : format(state.display!, v, state.array!.dtype);
});
```

`state.choices` is the list of dropdowns to offer, each with its options and which of them have data. To change one, call `source.state` with the new selection.
