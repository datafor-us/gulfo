# Making a viewer of your own

This is for a research group, or someone who works with one, that wants a web page for its data: with its own name and colors, only the controls its readers need, and perhaps a chart that nobody else has. Start with the least that does the job. Each step below builds on the one before.

| You want | You need |
|---|---|
| Better names, units, colors and classes | [Nothing but the data](#1-first-the-data) |
| A title, colors, basemaps, overlays, fewer controls | [A page with options](#2-a-page-with-options) |
| A panel, a button, or something said differently | [A project](#3-a-project) with [components](#4-components) |
| A different page altogether | [`@gulfo/client` and `@gulfo/map`](README.md#the-packages-without-the-explorer) |

## 1. First, the data

The Explorer takes titles, labels, units, color ramps, classes and defaults from the files and the library. Put them there rather than in the page: then the QGIS plugin, `gulfo-server`'s maps and every other viewer show them too. Names of cells belong in the [grid's attributes](../SPEC.md#32-irregular).

## 2. A page with options

A `main.js` holds [the options](README.md#options). `gulfo-server serve DATA --explorer DIR` needs only that file in `DIR`. For another web host, copy `app/dist` and edit the `main.js` in it. There is nothing to install or build.

```js
import { createExplorer } from './gulfo-explorer.js';

createExplorer('#root', {
  title: 'Estuary atlas',
  source: 'https://data.example.org/estuary/',
  features: { open: false, requests: false },
});
```

Small components work here too, without JSX: see [components](README.md#components-panels-and-the-header).

## 3. A project

With TypeScript, JSX or packages from npm, make a project from the [template](template). It has a page, a build and a workflow for GitHub Pages:

```sh
npx degit datafor-us/gulfo/explorer/template my-viewer
cd my-viewer
npm install
npm run dev
```

In a project that you have already, install the package and what it shares with your code:

```sh
npm install @gulfo/explorer @gulfo/client ol react react-dom
```

```tsx
import { createExplorer } from '@gulfo/explorer';
import '@gulfo/explorer/style.css';

createExplorer('#root', { source: 'https://data.example.org/estuary/' });
```

- **The bundler** has to understand `new Worker(new URL(…, import.meta.url))`, because Gulfo runs in a worker with WebAssembly. Vite 8 does, with no settings.
- **Tailwind CSS:** a page that uses Tailwind 4 itself imports `@gulfo/explorer/theme.css` in its own stylesheet, in place of both `style.css` and `tailwindcss`. Its classes can then use the Explorer's colors, such as `bg-card` and `text-muted-foreground`.
- **Host the files yourself.** Browsers don't start workers from another origin, so a CDN doesn't work.
- The page must have one copy of React and of OpenLayers. That is why they are peer dependencies.

## 4. Components

[The example](example) has one of each kind: a chart, a section in the sidebar, a line more at the pointer, a button in the header, and overlays. It is the best place to copy from. Some advice:

- **Turn off with `features`, not with `null`.** A feature goes with all its controls and shortcuts. `null` takes away only the component.
- **Wrap rather than copy.** `DefaultHoverContent` with a line of your own after it keeps getting better with new versions. A copy doesn't.
- **Read through hooks.** `useView`, `usePane` and the others render the component again when something changes. `useExplorer().view.get()` tells what is there once.
- **Use the numbers that are ready.** `usePlaceSeries('day')` gives `lines`, each with `numbers` in the units shown and `NaN` where there are none. `usePlaceValues()` gives `text` and `number`. In `series.data` and `value` they are as stored: they may be scaled integers, with a number that stands for missing.
- **Wait for the pointer to rest** before asking for data: `useHover(250)` is undefined until it does. Pass an `AbortSignal` to each read, and abort it when the component goes on to something else.
- **Say what the panel needs** when the data hasn't got it. Visitors change the dataset while your panel is open.
- **Use the colors you are given** for places and maps, so that a chart matches the marks on the map. CSS variables such as `--foreground`, `--muted-foreground` and `--border` follow the dark theme.

A component that fails shows an error in its place, and an overlay that can't be drawn goes. The browser's console says why.

## 5. Later versions

The packages have the same version as the rest of Gulfo. Until 1.0, a new minor version may change anything, and the [changelog](../CHANGELOG.md) says what. What to expect:

| | |
|---|---|
| Meant to stay | The options, `createExplorer` and what it returns, the hooks, the properties of `HoverContent` and `Chart`, and `Button`, `Input`, `Label`, `Switch`, `Badge` and `Tip` |
| May change with a minor version | The other components in `components`, and what they look like inside |
| Not to be relied on | Anything that `@gulfo/explorer` doesn't export, and the names of CSS classes |

Keep the `package-lock.json`, so that a build next year has what you tested. Before taking a new version, build with it: the type checker finds most of what changed.
