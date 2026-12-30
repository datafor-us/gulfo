# @gulfo/explorer

Gulfo Explorer: a web page that shows [Gulfo](https://github.com/datafor-us/gulfo) data on a map, to set up, change and add to. The data can be on any web host. No Gulfo server is needed.

```sh
npm install @gulfo/explorer @gulfo/client ol react react-dom
```

```tsx
import { createExplorer, usePlaceValues } from '@gulfo/explorer';
import '@gulfo/explorer/style.css';

const Values = () => <ul>{usePlaceValues().map((v) => <li key={`${v.place} ${v.pane}`}>{v.text}</li>)}</ul>;

createExplorer('#root', {
  title: 'Estuary atlas',
  source: 'https://data.example.org/estuary/',
  features: { requests: false },
  panels: [{ id: 'values', title: 'Values', component: Values, position: 'sidebar' }],
});
```

Vite 8 needs no settings for it. Other bundlers have to understand `new Worker(new URL(…, import.meta.url))`.

- [Making a viewer of your own](https://github.com/datafor-us/gulfo/blob/main/explorer/GUIDE.md), the guide
- [All options, components and hooks](https://github.com/datafor-us/gulfo/blob/main/explorer/README.md#options)
- [A template](https://github.com/datafor-us/gulfo/tree/main/explorer/template) to start from, and [an example](https://github.com/datafor-us/gulfo/tree/main/explorer/example) with a chart, overlays and more

For a page that isn't the Explorer, see [`@gulfo/client`](https://www.npmjs.com/package/@gulfo/client), which reads the data, and [`@gulfo/map`](https://www.npmjs.com/package/@gulfo/map), which draws it.
