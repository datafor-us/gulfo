// A viewer for one group's data, made of Gulfo Explorer and a few things of its own.

import { createExplorer } from '@gulfo/explorer';
import '@gulfo/explorer/style.css';

import { Cite } from './cite';
import { HowOften } from './how-often';
import { Hover } from './hover';
import { lines } from './lines';
import { Stations } from './stations';
import './viewer.css';

createExplorer('#root', {
  title: 'Estuary atlas',
  // gulfo-server's own library, when it serves this page: --explorer example/dist
  source: import.meta.env.VITE_SOURCE ?? '../',
  features: { open: false, requests: false },
  hover: { cell: ['shore'] },
  cssVars: { light: { primary: '#0b6e4f' }, dark: { primary: '#4cc79c' } },
  overlays: [
    {
      id: 'reserves',
      title: 'Reserves',
      url: './reserves.geojson',
      visible: true,
      hover: ['name', 'manager'],
      style: { 'stroke-color': '#b4236a', 'stroke-width': 2, 'stroke-line-dash': [6, 4] },
    },
    { id: 'lines', title: 'Longitude and latitude', createLayer: lines },
  ],
  components: { HoverContent: Hover },
  panels: [
    { id: 'how-often', title: 'How often', component: HowOften },
    { id: 'stations', title: 'Stations', component: Stations, position: 'sidebar' },
  ],
  headerItems: [{ id: 'cite', component: Cite }],
});
