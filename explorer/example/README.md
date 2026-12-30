# An example viewer

A viewer that a research group might make with [`@gulfo/explorer`](../app): Gulfo Explorer, with a few things of the group's own. The browser tests run it, so changes to the Explorer that would break such viewers are noticed here.

| | |
|---|---|
| [`main.tsx`](src/main.tsx) | The options: title, colors, features turned off, overlays, and the components below |
| [`how-often.tsx`](src/how-often.tsx) | A chart that the Explorer doesn't have, as a panel below the map: for how much of the year the water is at least so high |
| [`stations.tsx`](src/stations.tsx) | A section in the sidebar that chooses places on the map and shows their values |
| [`hover.tsx`](src/hover.tsx) | A line more in the note at the pointer, from a request of its own |
| [`lines.ts`](src/lines.ts) | An OpenLayers layer as an overlay |
| [`cite.tsx`](src/cite.tsx) | A button in the header |

To see it, from the repository's root, after [building the Explorer](../README.md#building-it):

```sh
cargo run --release -p gulfo-server -- serve explorer/demo --explorer explorer/example/dist
```

To change it, run a server for the demo and the page beside each other, and `npm run build` in `explorer/` after changes to the Explorer itself:

```sh
cargo run --release -p gulfo-server -- serve explorer/demo --cors-origin '*'
VITE_SOURCE=http://127.0.0.1:8080/ npm run dev -w gulfo-explorer-example    # in explorer/
```

For a viewer in a project of your own, start from the [template](../template) instead.
