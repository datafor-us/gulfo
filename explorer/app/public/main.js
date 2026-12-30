// The options are listed in https://github.com/datafor-us/gulfo/blob/main/explorer/README.md#options
import { createExplorer } from './gulfo-explorer.js';

createExplorer('#root', {
  examples: 'https://datafor-us.github.io/gulfo-sample-data/samples.json',
});
