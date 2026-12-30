import { createExplorer } from '@gulfo/explorer';
import '@gulfo/explorer/style.css';

import { Notes } from './notes';

// All options: https://github.com/datafor-us/gulfo/blob/main/explorer/README.md#options
createExplorer('#root', {
  title: 'My viewer',
  // A Gulfo server, library, collection, analysis or file. Remove it for a page that asks.
  source: 'https://data.example.org/estuary/',
  features: { requests: false },
  panels: [{ id: 'notes', title: 'Notes', component: Notes, position: 'sidebar' }],
});
